//! macOS display enumeration and debounced reconfiguration watcher.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, Result};
use objc2::rc::autoreleasepool;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_core_foundation::{
    kCFRunLoopCommonModes, CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, CGRect,
};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayOrigin, CGConfigureOption, CGDirectDisplayID, CGDisplayBounds,
    CGDisplayChangeSummaryFlags, CGDisplayConfigRef, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
    CGGetActiveDisplayList, CGMainDisplayID,
};
use objc2_foundation::{NSNumber, NSString};
use seam_proto::DisplayInfo;

use super::ffi;
use super::logic::normalize_macos_origins;
use crate::{DisplayPosition, Displays};

/// Debounce quiet window for coalescing bursts of `CGDisplayReconfigurationCallBack` events.
const RECONFIG_DEBOUNCE: Duration = Duration::from_millis(150);

/// Wrapper around `CFRetained<CFRunLoop>` allowing cross-thread `CFRunLoop::stop` + `wake_up`.
///
/// Apple documents `CFRunLoopStop` and `CFRunLoopWakeUp` as thread-safe operations on any
/// live `CFRunLoopRef`.
struct SendRunLoop(CFRetained<CFRunLoop>);

// SAFETY: `SendRunLoop` is only used to call thread-safe `CFRunLoopStop`/`CFRunLoopWakeUp` and
// release the retain count when shutting down the watcher thread.
unsafe impl Send for SendRunLoop {}
// SAFETY: `CFRunLoopStop`/`CFRunLoopWakeUp` are internally synchronized by CoreFoundation.
unsafe impl Sync for SendRunLoop {}

/// Shared state between the `CGDisplayReconfigurationCallBack`, the CFRunLoop thread,
/// and the debounce worker thread.
struct WatchSignal {
    generation: AtomicU64,
    stopped: AtomicBool,
    lock: Mutex<()>,
    cvar: Condvar,
}

impl WatchSignal {
    fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            lock: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    fn notify_change(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        // Lock briefly only to avoid missed wakeups on `cvar`. This runs only on rare display
        // hotplug/arrangement changes, never on the input hot path.
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_one();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_all();
    }
}

struct WatcherHandle {
    signal: Arc<WatchSignal>,
    run_loop: Option<SendRunLoop>,
    cf_thread: Option<JoinHandle<()>>,
    debounce_thread: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    fn shutdown(mut self) {
        self.signal.stop();
        if let Some(rl) = self.run_loop.take() {
            rl.0.stop();
            rl.0.wake_up();
        }
        if let Some(t) = self.cf_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.debounce_thread.take() {
            let _ = t.join();
        }
    }
}

/// macOS [`Displays`] backend backed by CoreGraphics + NSScreen / CoreDisplay.
pub struct MacDisplays {
    watcher: Mutex<Option<WatcherHandle>>,
}

impl MacDisplays {
    pub fn new() -> Self {
        Self {
            watcher: Mutex::new(None),
        }
    }
}

impl Drop for MacDisplays {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.watcher.lock() {
            if let Some(handle) = guard.take() {
                handle.shutdown();
            }
        }
    }
}

pub(crate) use super::logic::DisplayRect;

/// Query all active displays and their Quartz point bounds.
pub(crate) fn active_display_rects() -> Vec<DisplayRect> {
    let ids = active_display_ids();
    let main_id = CGMainDisplayID();
    let mut rects = Vec::with_capacity(ids.len());

    for id in ids {
        let bounds: CGRect = CGDisplayBounds(id);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            continue;
        }
        rects.push(DisplayRect {
            id,
            x: bounds.origin.x,
            y: bounds.origin.y,
            w: bounds.size.width,
            h: bounds.size.height,
            primary: id == main_id,
        });
    }
    rects
}

pub(super) fn active_display_ids() -> Vec<CGDirectDisplayID> {
    let mut count: u32 = 0;
    // SAFETY: Passing `max_displays = 0` and `active_displays = NULL` queries the active display
    // count into the valid stack pointer `&mut count`.
    let err = unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut count) };
    if err != CGError::Success || count == 0 {
        return Vec::new();
    }

    // Allocate a small headroom in case a display came online between the two calls.
    let capacity = count.saturating_add(4);
    let mut ids = vec![0u32; capacity as usize];
    let mut actual: u32 = 0;
    // SAFETY: `ids` has length `capacity`, and `&mut actual` is a valid writable pointer.
    let err = unsafe { CGGetActiveDisplayList(capacity, ids.as_mut_ptr(), &mut actual) };
    if err != CGError::Success {
        return Vec::new();
    }
    ids.truncate(actual as usize);
    ids
}

pub(super) fn display_scale(id: CGDirectDisplayID) -> f32 {
    CGDisplayCopyDisplayMode(id)
        .map(|mode| {
            let points_w = CGDisplayMode::width(Some(&mode));
            let pixels_w = CGDisplayMode::pixel_width(Some(&mode));
            if points_w > 0 && pixels_w > 0 {
                pixels_w as f32 / points_w as f32
            } else {
                1.0
            }
        })
        .unwrap_or(1.0)
}

/// If running on the main thread, collect `CGDirectDisplayID -> NSScreen.localizedName` once.
///
/// `NSScreen` is `MainThreadOnly` in AppKit; off the main thread we return an empty map and fall
/// back to `CoreDisplay_DisplayCreateInfoDictionary` and then `"Display <id>"`.
fn main_thread_screen_names() -> HashMap<CGDirectDisplayID, String> {
    let Some(mtm) = MainThreadMarker::new() else {
        return HashMap::new();
    };

    autoreleasepool(|_| {
        let screens = NSScreen::screens(mtm);
        let key = NSString::from_str("NSScreenNumber");
        let count = screens.count();
        let mut names = HashMap::with_capacity(count);

        for idx in 0..count {
            let screen = screens.objectAtIndex(idx);
            let desc = screen.deviceDescription();
            if let Some(obj) = desc.objectForKey(&key) {
                if let Some(num) = obj.downcast_ref::<NSNumber>() {
                    let id = num.unsignedIntValue();
                    let name = screen.localizedName().to_string();
                    if !name.is_empty() {
                        names.insert(id, name);
                    }
                }
            }
        }
        names
    })
}

fn resolve_display_name(
    id: CGDirectDisplayID,
    nsscreen_names: &HashMap<CGDirectDisplayID, String>,
) -> String {
    if let Some(name) = nsscreen_names.get(&id) {
        return name.clone();
    }
    if let Some(name) = ffi::core_display_product_name(id) {
        return name;
    }
    format!("Display {id}")
}

impl Displays for MacDisplays {
    fn cue_surface(&self) -> Option<Box<dyn crate::CueSurface>> {
        Some(Box::new(super::cue::MacCueSurface::new()))
    }

    fn list(&self) -> Vec<DisplayInfo> {
        let rects = active_display_rects();
        let nsscreen_names = main_thread_screen_names();

        rects
            .into_iter()
            .map(|r| DisplayInfo {
                id: r.id,
                name: resolve_display_name(r.id, &nsscreen_names),
                local_x: r.x.round() as i32,
                local_y: r.y.round() as i32,
                width: r.w.round().max(0.0) as u32,
                height: r.h.round().max(0.0) as u32,
                scale: display_scale(r.id),
                primary: r.primary,
            })
            .collect()
    }

    fn watch(&self, cb: Box<dyn Fn() + Send>) {
        self.watch_with_environment(cb, Arc::new(|_, _| {}));
    }

    fn watch_with_environment(&self, cb: Box<dyn Fn() + Send>, sink: crate::EnvironmentSink) {
        // Shut down any previously registered watcher cleanly before installing the new one.
        if let Ok(mut guard) = self.watcher.lock() {
            if let Some(old) = guard.take() {
                old.shutdown();
            }

            let signal = Arc::new(WatchSignal::new());

            // 1. Debounce thread: coalesces multi-display reconfiguration bursts into one `cb()`.
            let debounce_sig = Arc::clone(&signal);
            let debounce_thread = thread::Builder::new()
                .name("seam-mac-display-debounce".into())
                .spawn(move || {
                    let mut last_seen = debounce_sig.generation.load(Ordering::Acquire);
                    let mut guard = debounce_sig.lock.lock().unwrap_or_else(|e| e.into_inner());

                    loop {
                        while !debounce_sig.stopped.load(Ordering::Acquire)
                            && debounce_sig.generation.load(Ordering::Acquire) == last_seen
                        {
                            guard = debounce_sig
                                .cvar
                                .wait(guard)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                        if debounce_sig.stopped.load(Ordering::Acquire) {
                            break;
                        }

                        // Wait for `RECONFIG_DEBOUNCE` of quiet time before invoking `cb`.
                        loop {
                            last_seen = debounce_sig.generation.load(Ordering::Acquire);
                            let (g, _) = debounce_sig
                                .cvar
                                .wait_timeout(guard, RECONFIG_DEBOUNCE)
                                .unwrap_or_else(|e| e.into_inner());
                            guard = g;

                            if debounce_sig.stopped.load(Ordering::Acquire) {
                                return;
                            }
                            if debounce_sig.generation.load(Ordering::Acquire) == last_seen {
                                break;
                            }
                        }

                        // Invoke user callback without holding our internal lock.
                        drop(guard);
                        cb();
                        guard = debounce_sig.lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                })
                .ok();

            // 2. CFRunLoop thread hosting `CGDisplayRegisterReconfigurationCallback`.
            let cf_sig = Arc::clone(&signal);
            let (rl_tx, rl_rx) = mpsc::sync_channel::<Option<SendRunLoop>>(1);
            let cf_thread = thread::Builder::new()
                .name("seam-mac-display-watch".into())
                .spawn(move || {
                    let Some(run_loop) = CFRunLoop::current() else {
                        let _ = rl_tx.send(None);
                        return;
                    };

                    // Add a version-0 keep-alive source so `CFRunLoop::run()` stays parked until
                    // `WatcherHandle::shutdown` explicitly calls `CFRunLoop::stop()`.
                    let mut src_ctx = CFRunLoopSourceContext {
                        version: 0,
                        info: ptr::null_mut(),
                        retain: None,
                        release: None,
                        copyDescription: None,
                        equal: None,
                        hash: None,
                        schedule: None,
                        cancel: None,
                        perform: None,
                    };
                    // SAFETY: `src_ctx` is a valid initialized version-0 `CFRunLoopSourceContext`.
                    let keepalive_src = unsafe { CFRunLoopSource::new(None, 0, &mut src_ctx) };
                    if let Some(ref src) = keepalive_src {
                        // SAFETY: `kCFRunLoopCommonModes` is an immutable CF static.
                        run_loop.add_source(Some(src), unsafe { kCFRunLoopCommonModes });
                    }

                    // Transfer an Arc clone to the raw callback user_info; reclaimed strictly
                    // AFTER `CGDisplayRemoveReconfigurationCallback` returns below.
                    let user_info = Arc::into_raw(cf_sig).cast::<c_void>().cast_mut();
                    // SAFETY: `display_reconfig_callback` has the required `extern "C-unwind"`
                    // ABI and `user_info` points to a live `Arc<WatchSignal>`.
                    let err = unsafe {
                        CGDisplayRegisterReconfigurationCallback(
                            Some(display_reconfig_callback),
                            user_info,
                        )
                    };
                    if err != CGError::Success {
                        tracing::warn!(?err, "CGDisplayRegisterReconfigurationCallback failed");
                        // SAFETY: Registration failed so CoreGraphics will never invoke the
                        // callback; reclaim the `Arc` immediately.
                        unsafe {
                            let _ = Arc::from_raw(user_info.cast::<WatchSignal>());
                        }
                        if let Some(ref src) = keepalive_src {
                            // SAFETY: `kCFRunLoopCommonModes` is an immutable CF static.
                            run_loop.remove_source(Some(src), unsafe { kCFRunLoopCommonModes });
                            src.invalidate();
                        }
                        let _ = rl_tx.send(None);
                        return;
                    }

                    let _ = rl_tx.send(Some(SendRunLoop(run_loop.clone())));
                    super::power::run(&run_loop, sink);

                    // SAFETY: Unregister the exact `(callback, user_info)` pair registered above.
                    let _ = unsafe {
                        CGDisplayRemoveReconfigurationCallback(
                            Some(display_reconfig_callback),
                            user_info,
                        )
                    };
                    // SAFETY: Callback is now unregistered; reclaim the `Arc<WatchSignal>`.
                    unsafe {
                        let _ = Arc::from_raw(user_info.cast::<WatchSignal>());
                    }
                    if let Some(ref src) = keepalive_src {
                        // SAFETY: `kCFRunLoopCommonModes` is an immutable CF static.
                        run_loop.remove_source(Some(src), unsafe { kCFRunLoopCommonModes });
                        src.invalidate();
                    }
                })
                .ok();

            let run_loop = rl_rx.recv().ok().flatten();
            *guard = Some(WatcherHandle {
                signal,
                run_loop,
                cf_thread,
                debounce_thread,
            });
        }
    }

    fn apply_arrangement(&self, positions: &[DisplayPosition]) -> Result<()> {
        let current = self.list();
        let origins = normalize_macos_origins(&current, positions)?;
        if origins.len() <= 1 {
            return Ok(());
        }

        let mut config: CGDisplayConfigRef = ptr::null_mut();
        // SAFETY: `&mut config` is a valid writable out-pointer for `CGBeginDisplayConfiguration`.
        let begin_err = unsafe { CGBeginDisplayConfiguration(&mut config) };
        if begin_err != CGError::Success || config.is_null() {
            return Err(anyhow!(
                "CGBeginDisplayConfiguration failed: {begin_err:?}"
            ));
        }

        for (display_id, x, y) in origins {
            // SAFETY: `config` was returned by `CGBeginDisplayConfiguration` and is active until
            // completed or cancelled below.
            let cfg_err = unsafe { CGConfigureDisplayOrigin(config, display_id, x, y) };
            if cfg_err != CGError::Success {
                // SAFETY: Cancel the in-progress transaction on error.
                let _ = unsafe { CGCancelDisplayConfiguration(config) };
                return Err(anyhow!(
                    "CGConfigureDisplayOrigin(display={display_id}, x={x}, y={y}) failed: {cfg_err:?}"
                ));
            }
        }

        // SAFETY: Commits and releases `config` permanently (persists across reboots like System Settings).
        let complete_err =
            unsafe { CGCompleteDisplayConfiguration(config, CGConfigureOption::Permanently) };
        if complete_err != CGError::Success {
            return Err(anyhow!(
                "CGCompleteDisplayConfiguration(Permanently) failed: {complete_err:?}"
            ));
        }
        Ok(())
    }
}

/// CoreGraphics display reconfiguration callback.
///
/// macOS invokes this twice per display change: once with `BeginConfigurationFlag` BEFORE
/// applying changes and once WITHOUT it AFTER applying changes. We ignore the pre-notification
/// and signal the debounce worker on post-notifications.
unsafe extern "C-unwind" fn display_reconfig_callback(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
        return;
    }
    if user_info.is_null() {
        return;
    }
    // SAFETY: `user_info` was created via `Arc::into_raw` in `MacDisplays::watch` and stays alive
    // until after `CGDisplayRemoveReconfigurationCallback` completes.
    let signal = unsafe { &*user_info.cast::<WatchSignal>() };
    signal.notify_change();
}
