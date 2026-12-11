//! Windows WASAPI shared-mode event-driven loopback capture on the default render endpoint.
//!
//! Follows default render device changes automatically (handles `AUDCLNT_E_DEVICE_INVALIDATED`
//! and periodic default endpoint ID checks) and resamples captured audio to 48 kHz stereo `f32`.
//!
//! ## Local Speaker Silencing Note (Windows WASAPI)
//! A stream owns only the mute it applies. It checks loopback after muting and falls back
//! to local playback if the active endpoint also silences capture.

mod mute;
pub use mute::recover_local_mute;

use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

use crate::capture::{DeviceClock, TimedCaptureCallback};
use crate::resample::StereoResampler;
use crate::{AudioError, CaptureStream, FRAME_FLOATS, SAMPLE_RATE};
use windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;

/// Handle to a running Windows WASAPI loopback capture thread.
pub struct WasapiLoopbackStream {
    stop: Arc<AtomicBool>,
    unsupported: Arc<AtomicBool>,
    stop_event: usize,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStream for WasapiLoopbackStream {
    fn local_mute_unsupported(&self) -> bool {
        self.unsupported.load(Ordering::Acquire)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.stop_event != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut _));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if self.stop_event != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event as *mut _));
            }
            self.stop_event = 0;
        }
    }
}

impl Drop for WasapiLoopbackStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start event-driven WASAPI loopback capture on the current default render endpoint.
pub fn start_wasapi_loopback(
    mute_local: bool,
    config_dir: Option<PathBuf>,
    on_pcm: crate::CaptureCallback,
) -> Result<Box<dyn CaptureStream>, AudioError> {
    start_wasapi_loopback_timed(
        mute_local,
        config_dir,
        crate::capture::with_pcm_only(on_pcm),
    )
}

pub(crate) fn start_wasapi_loopback_timed(
    mute_local: bool,
    config_dir: Option<PathBuf>,
    mut on_pcm: TimedCaptureCallback,
) -> Result<Box<dyn CaptureStream>, AudioError> {
    let stop_handle = unsafe {
        CreateEventW(None, true, false, None)
            .map_err(|e| AudioError::Backend(format!("CreateEventW failed: {e}")))?
    };
    let stop_event_raw = stop_handle.0 as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let unsupported = Arc::new(AtomicBool::new(false));
    let mute_status = Arc::clone(&unsupported);

    let (init_tx, init_rx) = flume::bounded::<Result<(), AudioError>>(1);
    let thread = std::thread::Builder::new()
        .name("seam-audio-wasapi".into())
        .spawn(move || {
            crate::scheduling::prioritize_audio_thread();
            let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let com_inited = com_hr.is_ok();
            let res = run_wasapi_loop(
                stop_c,
                stop_event_raw,
                &mut on_pcm,
                Some(init_tx),
                mute_local,
                config_dir.as_deref(),
                &mute_status,
            );
            if let Err(err) = res {
                tracing::debug!(error = %err, "WASAPI loopback thread exited");
            }
            if com_inited {
                unsafe { CoUninitialize() };
            }
        })
        .map_err(|e| {
            unsafe {
                let _ = CloseHandle(stop_handle);
            }
            AudioError::Backend(format!("failed to spawn WASAPI capture thread: {e}"))
        })?;

    match init_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(WasapiLoopbackStream {
            stop,
            unsupported,
            stop_event: stop_event_raw,
            thread: Some(thread),
        })),
        Ok(Err(err)) => {
            let mut s = WasapiLoopbackStream {
                stop,
                unsupported,
                stop_event: stop_event_raw,
                thread: Some(thread),
            };
            s.stop();
            Err(err)
        }
        Err(_) => {
            let mut s = WasapiLoopbackStream {
                stop,
                unsupported,
                stop_event: stop_event_raw,
                thread: Some(thread),
            };
            s.stop();
            Err(AudioError::Backend(
                "WASAPI loopback thread exited during startup".into(),
            ))
        }
    }
}

#[derive(Clone, Copy)]
enum SampleKind {
    F32,
    I16,
    I24,
    I32,
}

fn run_wasapi_loop(
    stop: Arc<AtomicBool>,
    stop_event_raw: usize,
    on_pcm: &mut TimedCaptureCallback,
    mut init_tx: Option<flume::Sender<Result<(), AudioError>>>,
    mute_local: bool,
    config_dir: Option<&Path>,
    unsupported: &Arc<AtomicBool>,
) -> Result<(), AudioError> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
            let err = AudioError::Backend(format!("CoCreateInstance(MMDeviceEnumerator): {e}"));
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(AudioError::Backend(err.to_string())));
            }
            err
        })?;

    while !stop.load(Ordering::Acquire) {
        let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(dev) => dev,
            Err(_) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Err(AudioError::NoDevice));
                    return Err(AudioError::NoDevice);
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
        };

        let dev_id = device_id_string(&device);
        match capture_on_device(
            &enumerator,
            &device,
            &dev_id,
            &stop,
            stop_event_raw,
            on_pcm,
            &mut init_tx,
            mute_local,
            config_dir,
            unsupported,
        ) {
            Ok(()) => break,
            Err(AudioError::DeviceChanged) => {
                tracing::info!("Windows default audio render device changed; reattaching loopback");
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            Err(err) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Err(AudioError::Backend(err.to_string())));
                    return Err(err);
                }
                tracing::warn!(error = %err, "WASAPI loopback error; retrying");
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
    Ok(())
}

fn device_id_string(device: &IMMDevice) -> String {
    unsafe {
        device
            .GetId()
            .ok()
            .and_then(|pw| {
                let s = pw.to_string().ok();
                CoTaskMemFree(Some(pw.0 as *const _));
                s
            })
            .unwrap_or_default()
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_on_device(
    enumerator: &IMMDeviceEnumerator,
    device: &IMMDevice,
    dev_id: &str,
    stop: &Arc<AtomicBool>,
    stop_event_raw: usize,
    on_pcm: &mut TimedCaptureCallback,
    init_tx: &mut Option<flume::Sender<Result<(), AudioError>>>,
    mute_local: bool,
    config_dir: Option<&Path>,
    unsupported: &Arc<AtomicBool>,
) -> Result<(), AudioError> {
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| AudioError::Backend(format!("IMMDevice::Activate(IAudioClient): {e}")))?;

    let mix_ptr = unsafe { audio_client.GetMixFormat() }
        .map_err(|e| AudioError::Backend(format!("IAudioClient::GetMixFormat: {e}")))?;

    // SAFETY: GetMixFormat owns a WAVEFORMATEX with cbSize trailing bytes until CoTaskMemFree.
    let Some((sample_rate, channels, sample_kind)) = (unsafe { parse_wave_format(mix_ptr) }) else {
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        return Err(AudioError::Backend(
            "unsupported WASAPI render mix format".into(),
        ));
    };

    // 20 ms shared-mode buffer (in 100-ns reference time units).
    let buffer_duration = 200_000i64;
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let init_res = unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buffer_duration,
            0,
            mix_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
    init_res.map_err(|e| AudioError::Backend(format!("IAudioClient::Initialize: {e}")))?;

    if let Ok(buffer_frames) = unsafe { audio_client.GetBufferSize() } {
        tracing::debug!(sample_rate, buffer_frames, "WASAPI loopback buffer");
    }

    let data_event = unsafe {
        CreateEventW(None, false, false, None)
            .map_err(|e| AudioError::Backend(format!("CreateEventW(data): {e}")))?
    };

    if let Err(e) = unsafe { audio_client.SetEventHandle(data_event) } {
        unsafe {
            let _ = CloseHandle(data_event);
        }
        return Err(AudioError::Backend(format!(
            "IAudioClient::SetEventHandle: {e}"
        )));
    }

    let capture_client: IAudioCaptureClient = match unsafe { audio_client.GetService() } {
        Ok(c) => c,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(data_event);
            }
            return Err(AudioError::Backend(format!(
                "IAudioClient::GetService(IAudioCaptureClient): {e}"
            )));
        }
    };

    if let Err(e) = unsafe { audio_client.Start() } {
        unsafe {
            let _ = CloseHandle(data_event);
        }
        return Err(AudioError::Backend(format!("IAudioClient::Start: {e}")));
    }

    unsupported.store(false, Ordering::Release);
    let local_mute = if mute_local && !dev_id.is_empty() {
        config_dir
            .and_then(|dir| mute::MuteMonitor::start(dir, dev_id, Arc::clone(unsupported)).ok())
    } else {
        None
    };
    if mute_local && local_mute.is_none() {
        unsupported.store(true, Ordering::Release);
    }
    if let Some(tx) = init_tx.take() {
        let _ = tx.send(Ok(()));
    }

    let mut resampler = StereoResampler::new(sample_rate, SAMPLE_RATE);
    let mut raw_f32: Vec<f32> = Vec::with_capacity(FRAME_FLOATS * 4);
    let mut out_stereo: Vec<f32> = Vec::with_capacity(FRAME_FLOATS * 4);
    let mut frequency = 0;
    let mut device_clock = DeviceClock::default();
    let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
    let handles = [HANDLE(stop_event_raw as *mut _), data_event];
    let mut last_dev_check = Instant::now();
    let mut result = Ok(());

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        // Wait up to 20 ms for either stop_event or new WASAPI audio buffer.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 20) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if last_dev_check.elapsed() >= std::time::Duration::from_secs(1) {
            last_dev_check = Instant::now();
            let default_device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) };
            if !default_device.is_ok_and(|cur| device_id_string(&cur) == dev_id) {
                result = Err(AudioError::DeviceChanged);
                break;
            }
        }
        // An event timeout need not mean an empty endpoint. Drain real packets first.
        let mut drained = false;
        loop {
            let packet_len = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    result = Err(AudioError::DeviceChanged);
                    break;
                }
                Err(e) => {
                    result = Err(AudioError::Backend(format!("GetNextPacketSize: {e}")));
                    break;
                }
            };
            if packet_len == 0 {
                break;
            }

            let mut data_ptr = std::ptr::null_mut();
            let mut frames_avail = 0u32;
            let mut flags = 0u32;
            let mut qpc_100ns = 0;
            let hr = unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut frames_avail,
                    &mut flags,
                    None,
                    Some(&mut qpc_100ns),
                )
            };
            if let Err(e) = hr {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    result = Err(AudioError::DeviceChanged);
                } else {
                    result = Err(AudioError::Backend(format!("GetBuffer: {e}")));
                }
                break;
            }

            drained = true;
            let n_frames = frames_avail as usize;
            let n_samples = n_frames * channels;
            raw_f32.clear();
            if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                raw_f32.resize(n_samples, 0.0);
            } else {
                unsafe {
                    decode_samples(data_ptr, n_samples, sample_kind, &mut raw_f32);
                }
            }

            let _ = unsafe { capture_client.ReleaseBuffer(frames_avail) };

            if let Some(mute) = &local_mute {
                mute.observe(&raw_f32, Instant::now());
            }
            out_stereo.clear();
            resampler.process_interleaved(&raw_f32, channels, &mut out_stereo);
            if !out_stereo.is_empty() {
                let mut ticks = 0;
                let valid = frequency > 0
                    && qpc_100ns != 0
                    && flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0
                    && unsafe { QueryPerformanceCounter(&mut ticks) }.is_ok();
                let now = Instant::now();
                let age = valid
                    .then(|| i128::from(ticks) * 10_000_000 / i128::from(frequency))
                    .and_then(|counter| u64::try_from(counter).ok())
                    .and_then(|counter| counter.checked_sub(qpc_100ns))
                    .map(|delta| std::time::Duration::from_nanos(delta.saturating_mul(100)));
                let start = device_clock.first_sample(
                    now,
                    age.map(|age| (qpc_100ns, age)),
                    out_stereo.len(),
                );
                on_pcm(&out_stereo, start);
            }
        }

        if wait == WAIT_TIMEOUT && !drained && result.is_ok() {
            let now = Instant::now();
            if let Some(mute) = &local_mute {
                mute.observe(&[], now);
            }
            on_pcm(&[], now);
        }
        if result.is_err() {
            break;
        }
    }

    let _ = unsafe { audio_client.Stop() };
    unsafe {
        let _ = CloseHandle(data_event);
    }
    result
}

unsafe fn parse_wave_format(mix_ptr: *const WAVEFORMATEX) -> Option<(u32, usize, SampleKind)> {
    let wf = *mix_ptr;
    let rate = wf.nSamplesPerSec;
    let channels = usize::from(wf.nChannels);
    let float = if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if wf.wFormatTag == WAVE_FORMAT_PCM as u16 {
        false
    } else if wf.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE {
        if usize::from(wf.cbSize) < size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>() {
            return None;
        }
        let sub = (*mix_ptr.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            false
        } else {
            return None;
        }
    } else {
        return None;
    };
    let kind = match (float, wf.wBitsPerSample) {
        (true, 32) => SampleKind::F32,
        (false, 16) => SampleKind::I16,
        (false, 24) => SampleKind::I24,
        (false, 32) => SampleKind::I32,
        _ => return None,
    };
    (rate > 0
        && channels > 0
        && usize::from(wf.nBlockAlign) == channels * usize::from(wf.wBitsPerSample / 8))
    .then_some((rate, channels, kind))
}

unsafe fn decode_samples(ptr: *const u8, count: usize, kind: SampleKind, out: &mut Vec<f32>) {
    out.reserve(count);
    match kind {
        SampleKind::F32 => {
            let slice = std::slice::from_raw_parts(ptr as *const f32, count);
            out.extend_from_slice(slice);
        }
        SampleKind::I16 => {
            let slice = std::slice::from_raw_parts(ptr as *const i16, count);
            for &s in slice {
                out.push(f32::from(s) / 32768.0);
            }
        }
        SampleKind::I32 => {
            let slice = std::slice::from_raw_parts(ptr as *const i32, count);
            for &s in slice {
                out.push((s as f64 / 2_147_483_648.0) as f32);
            }
        }
        SampleKind::I24 => {
            // SAFETY: the validated block alignment provides three bytes per packed PCM sample.
            for s in std::slice::from_raw_parts(ptr.cast::<[u8; 3]>(), count) {
                out.push(i32::from_le_bytes([0, s[0], s[1], s[2]]) as f32 / 2_147_483_648.0);
            }
        }
    }
}
