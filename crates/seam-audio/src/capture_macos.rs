//! macOS 15+ Core Audio process tap capture (`CATapDescription` + `AudioHardwareCreateProcessTap`
//! + private aggregate device + IOProc).
//!
//! Captures all system audio output excluding Seam's own process, using `CATapMuted` (`muteBehavior
//! = 1`) when `mute_local` is requested so the Mac's own speakers are silenced while streaming!
//!
//! Requires the "System Audio Recording Only" TCC permission (`NSAudioCaptureUsageDescription` in
//! `Info.plist`). Permission denial is detected and reported as [`AudioError::PermissionNeeded`].

use std::ffi::{c_void, CStr};
use std::process::Command;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArray, CFDictionary,
    CFMutableDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_foundation::{NSArray, NSNumber, NSString, NSUUID};

use crate::capture::{DeviceClock, TimedCaptureCallback};
use crate::resample::StereoResampler;
use crate::{AudioError, CaptureStream, FRAME_FLOATS, SAMPLE_RATE};
use objc2_core_audio_types::{AudioTimeStamp, AudioTimeStampFlags};
use std::time::{Duration, Instant};

type OSStatus = i32;
type AudioObjectID = u32;
type AudioDeviceID = AudioObjectID;
type AudioDeviceIOProcID = *mut c_void;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;

// FourCC helpers.
const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT: u32 = fourcc(b"id2p");
const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = fourcc(b"nsrt");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = fourcc(b"glob");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

// Common OSStatus codes returned when System Audio Recording permission is denied or unavailable.
const K_AUDIO_HARDWARE_ILLEGAL_OPERATION_ERROR: OSStatus = fourcc(b"nope") as i32;
const K_AUDIO_DEVICE_PERMISSIONS_ERROR: OSStatus = fourcc(b"!hog") as i32;
const K_AUDIO_UNIT_UNAUTHORIZED: OSStatus = -10847;

/// `CATapMuteBehavior`: 0 = unmuted, 1 = muted (`CATapMuted`), 2 = muted when tapped.
const CA_TAP_UNMUTED: isize = 0;
const CA_TAP_MUTED: isize = 1;

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    number_buffers: u32,
    buffers: [AudioBuffer; 1],
}

type AudioDeviceIOProc = unsafe extern "C" fn(
    in_device: AudioDeviceID,
    in_now: *const AudioTimeStamp,
    in_input_data: *const AudioBufferList,
    in_input_time: *const AudioTimeStamp,
    out_output_data: *mut AudioBufferList,
    in_output_time: *const AudioTimeStamp,
    in_client_data: *mut c_void,
) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioGetCurrentHostTime() -> u64;
    fn AudioConvertHostTimeToNanos(ticks: u64) -> u64;
    fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;

    fn AudioHardwareCreateAggregateDevice(
        in_description: *const c_void,
        out_device_id: *mut AudioDeviceID,
    ) -> OSStatus;

    fn AudioHardwareDestroyAggregateDevice(in_device_id: AudioDeviceID) -> OSStatus;

    fn AudioDeviceCreateIOProcID(
        in_device: AudioDeviceID,
        in_proc: AudioDeviceIOProc,
        in_client_data: *mut c_void,
        out_io_proc_id: *mut AudioDeviceIOProcID,
    ) -> OSStatus;

    fn AudioDeviceDestroyIOProcID(
        in_device: AudioDeviceID,
        in_io_proc_id: AudioDeviceIOProcID,
    ) -> OSStatus;

    fn AudioDeviceStart(in_device: AudioDeviceID, in_proc_id: AudioDeviceIOProcID) -> OSStatus;

    fn AudioDeviceStop(in_device: AudioDeviceID, in_proc_id: AudioDeviceIOProcID) -> OSStatus;
}

type CreateProcessTapFn = unsafe extern "C" fn(
    in_description: *mut AnyObject,
    out_tap_id: *mut AudioObjectID,
) -> OSStatus;
type DestroyProcessTapFn = unsafe extern "C" fn(in_tap_id: AudioObjectID) -> OSStatus;

unsafe fn resolve_process_tap_fns() -> Option<(CreateProcessTapFn, DestroyProcessTapFn)> {
    let create_sym = CStr::from_bytes_with_nul(b"AudioHardwareCreateProcessTap\0").ok()?;
    let destroy_sym = CStr::from_bytes_with_nul(b"AudioHardwareDestroyProcessTap\0").ok()?;
    let create_ptr = libc::dlsym(libc::RTLD_DEFAULT, create_sym.as_ptr());
    let destroy_ptr = libc::dlsym(libc::RTLD_DEFAULT, destroy_sym.as_ptr());
    if create_ptr.is_null() || destroy_ptr.is_null() {
        return None;
    }
    Some((
        std::mem::transmute::<*mut c_void, CreateProcessTapFn>(create_ptr),
        std::mem::transmute::<*mut c_void, DestroyProcessTapFn>(destroy_ptr),
    ))
}

struct IoProcContext {
    rate: Arc<AtomicU32>,
    stopped: AtomicBool,
    state: Mutex<IoProcState>,
}

struct IoProcState {
    device_clock: DeviceClock,
    resampler: StereoResampler,
    on_pcm: TimedCaptureCallback,
    interleaved: Vec<f32>,
    out_stereo: Vec<f32>,
}

unsafe extern "C" fn io_proc_callback(
    _in_device: AudioDeviceID,
    _in_now: *const AudioTimeStamp,
    in_input_data: *const AudioBufferList,
    in_input_time: *const AudioTimeStamp,
    _out_output_data: *mut AudioBufferList,
    _in_output_time: *const AudioTimeStamp,
    in_client_data: *mut c_void,
) -> OSStatus {
    if in_input_data.is_null() || in_client_data.is_null() {
        return 0;
    }
    let ctx = &*(in_client_data as *const IoProcContext);
    if ctx.stopped.load(Ordering::Acquire) {
        return 0;
    }
    let Ok(mut st) = ctx.state.try_lock() else {
        return 0;
    };

    let list = &*in_input_data;
    let num_bufs = list.number_buffers as usize;
    if num_bufs == 0 {
        return 0;
    }
    let buffers = std::slice::from_raw_parts(list.buffers.as_ptr(), num_bufs);

    st.interleaved.clear();
    let channels;
    if num_bufs == 1 {
        // Interleaved buffer.
        let b = &buffers[0];
        if b.data.is_null() || b.data_byte_size == 0 {
            return 0;
        }
        channels = (b.number_channels as usize).max(1);
        let float_count = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
        let slice = std::slice::from_raw_parts(b.data as *const f32, float_count);
        st.interleaved.extend_from_slice(slice);
    } else {
        // Non-interleaved planar buffers (one buffer per channel).
        let ch0 = &buffers[0];
        if ch0.data.is_null() || ch0.data_byte_size == 0 {
            return 0;
        }
        let frames = (ch0.data_byte_size as usize) / std::mem::size_of::<f32>();
        channels = num_bufs.min(2);
        let l = std::slice::from_raw_parts(ch0.data as *const f32, frames);
        let r = if channels >= 2 && !buffers[1].data.is_null() {
            let r_frames = (buffers[1].data_byte_size as usize) / std::mem::size_of::<f32>();
            std::slice::from_raw_parts(buffers[1].data as *const f32, r_frames.min(frames))
        } else {
            l
        };
        st.interleaved.reserve(frames * 2);
        for i in 0..frames {
            st.interleaved.push(l[i]);
            st.interleaved.push(r.get(i).copied().unwrap_or(l[i]));
        }
    }

    let IoProcState {
        device_clock,
        resampler,
        on_pcm,
        interleaved,
        out_stereo,
    } = &mut *st;
    out_stereo.clear();
    resampler.set_input_rate(ctx.rate.load(Ordering::Relaxed));
    resampler.process_interleaved(interleaved, channels, out_stereo);
    if !out_stereo.is_empty() {
        let host = AudioGetCurrentHostTime();
        let now = Instant::now();
        let reading = in_input_time
            .as_ref()
            .filter(|ts| {
                ts.mHostTime != 0 && ts.mFlags.contains(AudioTimeStampFlags::HostTimeValid)
            })
            .and_then(|ts| {
                let delta = host.checked_sub(ts.mHostTime)?;
                Some((
                    ts.mHostTime,
                    Duration::from_nanos(AudioConvertHostTimeToNanos(delta)),
                ))
            });
        on_pcm(
            out_stereo,
            device_clock.first_sample(now, reading, out_stereo.len()),
        );
    }
    0
}

/// Active macOS Core Audio process tap + private aggregate device stream.
pub struct CoreAudioTapStream {
    rate_stop: Arc<AtomicBool>,
    rate_watcher: Option<std::thread::JoinHandle<()>>,
    tap_id: AudioObjectID,
    destroy_tap: DestroyProcessTapFn,
    agg_device_id: AudioDeviceID,
    io_proc_id: AudioDeviceIOProcID,
    ctx: *mut IoProcContext,
    stopped: bool,
}

// SAFETY: only the owning stream stops the device and releases its HAL objects. The IOProc
// accesses the heap-allocated context until AudioDeviceStop and AudioDeviceDestroyIOProcID return.
unsafe impl Send for CoreAudioTapStream {}

impl CaptureStream for CoreAudioTapStream {
    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.rate_stop.store(true, Ordering::Release);
        if let Some(thread) = self.rate_watcher.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        unsafe {
            if !self.ctx.is_null() {
                (*self.ctx).stopped.store(true, Ordering::Release);
            }
            if self.agg_device_id != K_AUDIO_OBJECT_UNKNOWN && !self.io_proc_id.is_null() {
                let _ = AudioDeviceStop(self.agg_device_id, self.io_proc_id);
                let _ = AudioDeviceDestroyIOProcID(self.agg_device_id, self.io_proc_id);
                self.io_proc_id = ptr::null_mut();
            }
            if self.agg_device_id != K_AUDIO_OBJECT_UNKNOWN {
                let _ = AudioHardwareDestroyAggregateDevice(self.agg_device_id);
                self.agg_device_id = K_AUDIO_OBJECT_UNKNOWN;
            }
            if self.tap_id != K_AUDIO_OBJECT_UNKNOWN {
                let _ = (self.destroy_tap)(self.tap_id);
                self.tap_id = K_AUDIO_OBJECT_UNKNOWN;
            }
            if !self.ctx.is_null() {
                drop(Box::from_raw(self.ctx));
                self.ctx = ptr::null_mut();
            }
        }
    }
}

impl Drop for CoreAudioTapStream {
    fn drop(&mut self) {
        self.stop();
    }
}

fn translate_self_pid_to_audio_object() -> Option<AudioObjectID> {
    let mut pid: libc::pid_t = unsafe { libc::getpid() };
    let mut obj_id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
    let mut out_size = std::mem::size_of::<AudioObjectID>() as u32;
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            std::mem::size_of::<libc::pid_t>() as u32,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut out_size,
            (&mut obj_id as *mut AudioObjectID).cast(),
        )
    };
    if status == 0 && obj_id != K_AUDIO_OBJECT_UNKNOWN {
        Some(obj_id)
    } else {
        None
    }
}

fn query_device_sample_rate(device_id: AudioDeviceID) -> Option<u32> {
    let mut rate: f64 = f64::from(SAMPLE_RATE);
    let mut size = std::mem::size_of::<f64>() as u32;
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut rate as *mut f64).cast(),
        )
    };
    if status == 0 && rate.is_finite() && rate >= 8_000.0 && rate <= 384_000.0 {
        Some(rate.round() as u32)
    } else {
        None
    }
}

/// Start a macOS 15+ Core Audio global process tap excluding Seam's own process.
pub fn start_process_tap(
    mute_local: bool,
    on_pcm: crate::CaptureCallback,
) -> Result<Box<dyn CaptureStream>, AudioError> {
    start_process_tap_timed(mute_local, crate::capture::with_pcm_only(on_pcm))
}

pub(crate) fn start_process_tap_timed(
    mute_local: bool,
    on_pcm: TimedCaptureCallback,
) -> Result<Box<dyn CaptureStream>, AudioError> {
    let (create_tap, destroy_tap) = unsafe { resolve_process_tap_fns() }.ok_or_else(|| {
        AudioError::Backend("Core Audio process taps require macOS 15.0 or newer".to_string())
    })?;

    let tap_desc_cls = AnyClass::get(c"CATapDescription").ok_or_else(|| {
        AudioError::Backend("CATapDescription class unavailable (macOS 15+ required)".into())
    })?;

    // Exclude Seam's own AudioObjectID so we never capture our own playback if ever toggled.
    let self_obj = translate_self_pid_to_audio_object().ok_or_else(|| {
        AudioError::Backend("Core Audio could not resolve Seam's process for tap exclusion".into())
    })?;
    let excluded = NSArray::from_retained_slice(&[NSNumber::new_u32(self_obj)]);

    let tap_desc: *mut AnyObject = unsafe {
        let alloc: *mut AnyObject = msg_send![tap_desc_cls, alloc];
        msg_send![alloc, initStereoGlobalTapButExcludeProcesses: &*excluded]
    };
    if tap_desc.is_null() {
        return Err(AudioError::Backend(
            "CATapDescription initStereoGlobalTapButExcludeProcesses returned nil".into(),
        ));
    }

    let tap_uuid = NSUUID::new();
    let tap_uuid_str: Retained<NSString> = tap_uuid.UUIDString();
    unsafe {
        let _: () = msg_send![tap_desc, setUUID: &*tap_uuid];
        let name = NSString::from_str("Seam System Audio Tap");
        let _: () = msg_send![tap_desc, setName: &*name];
        let _: () = msg_send![tap_desc, setPrivate: true];
        let _: () = msg_send![tap_desc, setMuteBehavior: if mute_local { CA_TAP_MUTED } else { CA_TAP_UNMUTED }];
    }

    let mut tap_id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
    let status = unsafe { create_tap(tap_desc, &mut tap_id) };
    unsafe {
        let _: () = msg_send![tap_desc, release];
    }

    if status != 0 || tap_id == K_AUDIO_OBJECT_UNKNOWN {
        if is_permission_status(status) {
            return Err(AudioError::PermissionNeeded);
        }
        return Err(AudioError::Backend(format!(
            "AudioHardwareCreateProcessTap failed with OSStatus {status}"
        )));
    }

    // Build private Core Audio aggregate device referencing our tap UUID.
    let agg_dict = build_aggregate_device_dict(&tap_uuid_str.to_string()).ok_or_else(|| {
        unsafe {
            let _ = destroy_tap(tap_id);
        }
        AudioError::Backend("failed to build Core Audio aggregate device dictionary".into())
    })?;

    let mut agg_device_id: AudioDeviceID = K_AUDIO_OBJECT_UNKNOWN;
    let agg_status = unsafe {
        AudioHardwareCreateAggregateDevice(
            (&*agg_dict as *const CFDictionary).cast(),
            &mut agg_device_id,
        )
    };
    if agg_status != 0 || agg_device_id == K_AUDIO_OBJECT_UNKNOWN {
        unsafe {
            let _ = destroy_tap(tap_id);
        }
        if is_permission_status(agg_status) {
            return Err(AudioError::PermissionNeeded);
        }
        return Err(AudioError::Backend(format!(
            "AudioHardwareCreateAggregateDevice failed with OSStatus {agg_status}"
        )));
    }

    let sample_rate = query_device_sample_rate(agg_device_id).unwrap_or(SAMPLE_RATE);
    let rate = Arc::new(AtomicU32::new(sample_rate));
    let ctx = Box::into_raw(Box::new(IoProcContext {
        rate: Arc::clone(&rate),
        stopped: AtomicBool::new(false),
        state: Mutex::new(IoProcState {
            device_clock: DeviceClock::default(),
            resampler: StereoResampler::new(sample_rate, SAMPLE_RATE),
            on_pcm,
            interleaved: Vec::with_capacity(FRAME_FLOATS * 4),
            out_stereo: Vec::with_capacity(FRAME_FLOATS * 4),
        }),
    }));

    let mut io_proc_id: AudioDeviceIOProcID = ptr::null_mut();
    let proc_status = unsafe {
        AudioDeviceCreateIOProcID(agg_device_id, io_proc_callback, ctx.cast(), &mut io_proc_id)
    };
    if proc_status != 0 || io_proc_id.is_null() {
        unsafe {
            let _ = AudioHardwareDestroyAggregateDevice(agg_device_id);
            let _ = destroy_tap(tap_id);
            drop(Box::from_raw(ctx));
        }
        return Err(AudioError::Backend(format!(
            "AudioDeviceCreateIOProcID failed with OSStatus {proc_status}"
        )));
    }

    let start_status = unsafe { AudioDeviceStart(agg_device_id, io_proc_id) };
    if start_status != 0 {
        unsafe {
            let _ = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
            let _ = AudioHardwareDestroyAggregateDevice(agg_device_id);
            let _ = destroy_tap(tap_id);
            drop(Box::from_raw(ctx));
        }
        if is_permission_status(start_status) {
            return Err(AudioError::PermissionNeeded);
        }
        return Err(AudioError::Backend(format!(
            "AudioDeviceStart failed with OSStatus {start_status}"
        )));
    }

    let rate_stop = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&rate_stop);
    // HAL property reads stay off the IOProc. Joining before aggregate destruction
    // also prevents a late property read against a recycled device ID.
    let rate_watcher = std::thread::Builder::new()
        .name("seam-tap-format".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if let Some(value) = query_device_sample_rate(agg_device_id) {
                    rate.store(value, Ordering::Relaxed);
                }
                std::thread::park_timeout(Duration::from_secs(1));
            }
        })
        .ok();
    Ok(Box::new(CoreAudioTapStream {
        rate_stop,
        rate_watcher,
        tap_id,
        destroy_tap,
        agg_device_id,
        io_proc_id,
        ctx,
        stopped: false,
    }))
}

fn is_permission_status(status: OSStatus) -> bool {
    matches!(
        status,
        K_AUDIO_DEVICE_PERMISSIONS_ERROR
            | K_AUDIO_HARDWARE_ILLEGAL_OPERATION_ERROR
            | K_AUDIO_UNIT_UNAUTHORIZED
    )
}

fn build_aggregate_device_dict(tap_uuid: &str) -> Option<CFRetained<CFDictionary>> {
    unsafe {
        let tap_entry = CFMutableDictionary::new(
            None,
            4,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )?;
        let k_tap_uid = CFString::from_static_str("uid");
        let v_tap_uid = CFString::from_str(tap_uuid);
        let k_tap_drift = CFString::from_static_str("drift");
        let v_one = CFNumber::new_i32(1);
        CFMutableDictionary::set_value(
            Some(&tap_entry),
            (&*k_tap_uid as *const CFString).cast(),
            (&*v_tap_uid as *const CFString).cast(),
        );
        CFMutableDictionary::set_value(
            Some(&tap_entry),
            (&*k_tap_drift as *const CFString).cast(),
            (&*v_one as *const CFNumber).cast(),
        );

        let tap_entry_cf: CFRetained<CFType> = CFRetained::cast_unchecked(tap_entry);
        let tap_list_vals: [&CFType; 1] = [&*tap_entry_cf];
        let tap_list = CFArray::from_objects(&tap_list_vals);

        let agg = CFMutableDictionary::new(
            None,
            8,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )?;

        let k_name = CFString::from_static_str("name");
        let v_name = CFString::from_static_str("Seam Audio Tap Aggregate");
        let k_uid = CFString::from_static_str("uid");
        let v_uid = CFString::from_str(&format!("app.seam.audio.tap.{tap_uuid}"));
        let k_private = CFString::from_static_str("private");
        let k_tap_list = CFString::from_static_str("taps");
        let k_tap_auto = CFString::from_static_str("tapautostart");

        CFMutableDictionary::set_value(
            Some(&agg),
            (&*k_name as *const CFString).cast(),
            (&*v_name as *const CFString).cast(),
        );
        CFMutableDictionary::set_value(
            Some(&agg),
            (&*k_uid as *const CFString).cast(),
            (&*v_uid as *const CFString).cast(),
        );
        CFMutableDictionary::set_value(
            Some(&agg),
            (&*k_private as *const CFString).cast(),
            (&*v_one as *const CFNumber).cast(),
        );
        CFMutableDictionary::set_value(
            Some(&agg),
            (&*k_tap_auto as *const CFString).cast(),
            (&*v_one as *const CFNumber).cast(),
        );
        CFMutableDictionary::set_value(
            Some(&agg),
            (&*k_tap_list as *const CFString).cast(),
            (&*tap_list as *const CFArray<CFType>).cast(),
        );

        // Upcast CFMutableDictionary -> CFDictionary.
        let dict_ptr: NonNull<CFDictionary> = NonNull::from(&*agg).cast();
        let retained: CFRetained<CFDictionary> = CFRetained::retain(dict_ptr);
        Some(retained)
    }
}

/// Open macOS System Settings → Privacy & Security → System Audio Recording Only.
pub fn request_audio_capture_permission() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture")
        .spawn();
}
