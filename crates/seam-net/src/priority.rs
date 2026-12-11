//! Cross-platform OS thread priority elevation (and scoped Windows timer-resolution helper
//! for active latency benchmarking).

/// Elevate the calling OS thread to a high-priority / user-interactive scheduling class
/// (best-effort; silently ignored if the OS declines).
pub fn set_current_thread_high_priority() {
    #[cfg(windows)]
    {
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        extern "system" {
            fn GetCurrentThread() -> *mut core::ffi::c_void;
            fn SetThreadPriority(hthread: *mut core::ffi::c_void, npriority: i32) -> i32;
        }
        // SAFETY: `GetCurrentThread` returns a valid pseudo-handle for the calling thread and
        // `SetThreadPriority` is safe to invoke on it with standard priority constants.
        unsafe {
            let handle = GetCurrentThread();
            let _ = SetThreadPriority(handle, THREAD_PRIORITY_HIGHEST);
        }
    }

    #[cfg(target_os = "macos")]
    {
        // `QOS_CLASS_USER_INTERACTIVE` = 0x21 (highest interactive scheduling tier on macOS).
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: `pthread_set_qos_class_self_np` is a standard macOS libpthread API taking
        // scalar arguments with no memory safety preconditions.
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
}

/// Keep a dedicated UDP worker eligible for multimedia scheduling while bulk file I/O is active.
pub(crate) struct UdpThreadPriority {
    #[cfg(windows)]
    task: *mut core::ffi::c_void,
}

#[cfg(windows)]
#[link(name = "avrt")]
extern "system" {
    fn AvSetMmThreadCharacteristicsA(
        name: *const core::ffi::c_char,
        index: *mut u32,
    ) -> *mut core::ffi::c_void;
    fn AvRevertMmThreadCharacteristics(handle: *mut core::ffi::c_void) -> i32;
}

impl UdpThreadPriority {
    pub(crate) fn acquire() -> Self {
        set_current_thread_high_priority();
        Self {
            #[cfg(windows)]
            // SAFETY: the task name is terminated and the index is writable for this call.
            task: unsafe { AvSetMmThreadCharacteristicsA(c"Games".as_ptr(), &mut 0) },
        }
    }
}

#[cfg(windows)]
impl Drop for UdpThreadPriority {
    fn drop(&mut self) {
        if !self.task.is_null() {
            // SAFETY: the worker drops its own successful registration before it exits.
            unsafe { AvRevertMmThreadCharacteristics(self.task) };
        }
    }
}

/// RAII guard requesting 1 ms timer resolution on Windows (`timeBeginPeriod(1)`) while active
/// (e.g., during an active `seam-cli bench` run so 250 Hz pacing isn't quantized to 15.6 ms).
/// No-op on non-Windows targets.
pub struct ScopedTimerResolution {
    #[cfg(windows)]
    active: bool,
}

impl ScopedTimerResolution {
    pub fn acquire_1ms() -> Self {
        #[cfg(windows)]
        {
            #[link(name = "winmm")]
            extern "system" {
                fn timeBeginPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: standard WinMM API with no memory preconditions; paired with
            // `timeEndPeriod(1)` in `Drop`.
            let rc = unsafe { timeBeginPeriod(1) };
            Self { active: rc == 0 }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for ScopedTimerResolution {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if self.active {
                #[link(name = "winmm")]
                extern "system" {
                    fn timeEndPeriod(uperiod: u32) -> u32;
                }
                // SAFETY: matches the successful `timeBeginPeriod(1)` call in `acquire_1ms`.
                unsafe {
                    let _ = timeEndPeriod(1);
                }
            }
        }
    }
}
