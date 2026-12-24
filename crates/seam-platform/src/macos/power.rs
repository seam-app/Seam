use crate::{EnvironmentSink, InputBlock};
use block2::RcBlock;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidSleepNotification,
    NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
};
use objc2_core_foundation::{
    kCFRunLoopCommonModes, CFAbsoluteTimeGetCurrent, CFBoolean, CFRunLoop, CFRunLoopSource,
    CFRunLoopTimer, CFString,
};
use objc2_core_graphics::{CGDisplayIsAsleep, CGSessionCopyCurrentDictionary};
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSString};
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IORegisterForSystemPower(
        ctx: *mut c_void,
        port: *mut *mut c_void,
        cb: extern "C" fn(*mut c_void, u32, u32, *mut c_void),
        notifier: *mut u32,
    ) -> u32;
    fn IOAllowPowerChange(root: u32, token: isize) -> i32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IOServiceClose(root: u32) -> i32;
    fn IONotificationPortGetRunLoopSource(port: *mut c_void) -> *const CFRunLoopSource;
    fn IONotificationPortDestroy(port: *mut c_void);
    fn IOPMAssertionDeclareUserActivity(name: *const CFString, ty: u32, id: *mut u32) -> i32;
}

pub(super) fn note_activity() {
    static ASSERTION: Mutex<u32> = Mutex::new(0);
    let name = CFString::from_static_str("Seam input");
    let mut id = ASSERTION.lock().unwrap_or_else(|e| e.into_inner());
    // IOKit expires this declaration after the configured user-idle interval.
    unsafe {
        IOPMAssertionDeclareUserActivity(&*name, 0, &mut *id);
    }
}

struct SystemPower {
    sink: EnvironmentSink,
    root: u32,
}

const RECHECK_SECS: f64 = 3.0;
const CAN_SLEEP: u32 = 0xe0000270;
const WILL_SLEEP: u32 = 0xe0000280;
const DID_WAKE: u32 = 0xe0000300;

fn screens_asleep() -> bool {
    // A foreign function cannot be handed to `all`, and Clippy rejects a closure around it.
    fn asleep(id: u32) -> bool {
        CGDisplayIsAsleep(id)
    }
    let ids = super::displays::active_display_ids();
    ids.is_empty() || ids.into_iter().all(asleep)
}

fn check_session(sink: &EnvironmentSink, last_locked: &AtomicBool) {
    let session = CGSessionCopyCurrentDictionary();
    let flag = |name| {
        let key = CFString::from_static_str(name);
        session.as_ref().and_then(|s| unsafe {
            s.value((&*key as *const CFString).cast())
                .cast::<CFBoolean>()
                .as_ref()
                .map(CFBoolean::value)
        })
    };
    sink(
        InputBlock::Session,
        session.is_none() || flag("kCGSessionOnConsoleKey") == Some(false),
    );
    let locked = flag("CGSSessionScreenIsLocked") == Some(true);
    if last_locked.swap(locked, Ordering::AcqRel) != locked {
        sink(InputBlock::Lock, locked);
    }
}

extern "C" fn changed(ctx: *mut c_void, _: u32, msg: u32, token: *mut c_void) {
    // Delivered on the registered run loop, before its stack context is dropped.
    let ctx = unsafe { &*ctx.cast::<SystemPower>() };
    match msg {
        CAN_SLEEP | WILL_SLEEP => {
            if msg == WILL_SLEEP {
                (ctx.sink)(InputBlock::System, true);
            }
            unsafe {
                IOAllowPowerChange(ctx.root, token as isize);
            }
        }
        DID_WAKE => {
            (ctx.sink)(InputBlock::Display, screens_asleep());
            (ctx.sink)(InputBlock::System, false);
        }
        _ => {}
    }
}

pub(super) fn run(run_loop: &CFRunLoop, sink: EnvironmentSink) {
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let mut ctx = SystemPower {
        sink: sink.clone(),
        root: 0,
    };
    let mut port = ptr::null_mut();
    let mut notifier = 0;
    // The context and the registrations live until CFRunLoop::run returns.
    unsafe {
        ctx.root =
            IORegisterForSystemPower((&raw mut ctx).cast(), &mut port, changed, &mut notifier);
    }
    let source = if port.is_null() {
        None
    } else {
        unsafe { IONotificationPortGetRunLoopSource(port).as_ref() }
    };
    if let Some(source) = source {
        run_loop.add_source(Some(source), unsafe { kCFRunLoopCommonModes });
    }
    let mut observers = Vec::new();
    let mut events = unsafe {
        vec![
            (
                NSWorkspaceScreensDidSleepNotification,
                InputBlock::Display,
                true,
            ),
            (
                NSWorkspaceScreensDidWakeNotification,
                InputBlock::Display,
                false,
            ),
            (
                NSWorkspaceSessionDidResignActiveNotification,
                InputBlock::Session,
                true,
            ),
            (
                NSWorkspaceSessionDidBecomeActiveNotification,
                InputBlock::Session,
                false,
            ),
        ]
    };
    if ctx.root == 0 {
        events.extend(unsafe {
            [
                (NSWorkspaceWillSleepNotification, InputBlock::System, true),
                (NSWorkspaceDidWakeNotification, InputBlock::System, false),
            ]
        });
    }
    for (name, reason, blocked) in events {
        let sink = sink.clone();
        let callback = RcBlock::new(move |_: NonNull<NSNotification>| sink(reason, blocked));
        observers.push(unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &callback)
        });
    }
    let last_locked = Arc::new(AtomicBool::new(false));
    let distributed = NSDistributedNotificationCenter::defaultCenter();
    let mut lock_observers = Vec::new();
    for (name, locked) in [
        ("com.apple.screenIsLocked", true),
        ("com.apple.screenIsUnlocked", false),
    ] {
        let sink = sink.clone();
        let last_locked = Arc::clone(&last_locked);
        let callback = RcBlock::new(move |_: NonNull<NSNotification>| {
            last_locked.store(locked, Ordering::Release);
            sink(InputBlock::Lock, locked);
        });
        lock_observers.push(unsafe {
            distributed.addObserverForName_object_queue_usingBlock(
                Some(&NSString::from_str(name)),
                None,
                None,
                &callback,
            )
        });
    }
    check_session(&sink, &last_locked);
    sink(InputBlock::Display, screens_asleep());
    // A lost or early wake notification must not leave this Mac marked asleep.
    let last_poll = std::cell::Cell::new(crate::uptime_ms());
    let recheck = RcBlock::new(move |_: *mut CFRunLoopTimer| {
        check_session(&sink, &last_locked);
        sink(InputBlock::Display, screens_asleep());
        let now = crate::uptime_ms();
        if now.saturating_sub(last_poll.replace(now)) >= 7000 {
            sink(InputBlock::System, false);
        }
    });
    let timer = unsafe {
        CFRunLoopTimer::with_handler(
            None,
            CFAbsoluteTimeGetCurrent() + RECHECK_SECS,
            RECHECK_SECS,
            0,
            0,
            Some(&recheck),
        )
    };
    run_loop.add_timer(timer.as_deref(), unsafe { kCFRunLoopCommonModes });
    CFRunLoop::run();
    if let Some(timer) = timer {
        timer.invalidate();
    }
    for obs in lock_observers {
        unsafe {
            distributed.removeObserver(obs.as_ref());
        }
    }
    for obs in observers {
        unsafe {
            center.removeObserver(obs.as_ref());
        }
    }
    if let Some(source) = source {
        run_loop.remove_source(Some(source), unsafe { kCFRunLoopCommonModes });
    }
    unsafe {
        if notifier != 0 {
            IODeregisterForSystemPower(&mut notifier);
        }
        if ctx.root != 0 {
            IOServiceClose(ctx.root);
        }
        if !port.is_null() {
            IONotificationPortDestroy(port);
        }
    }
}
