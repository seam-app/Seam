//! Scheduling for the threads that actually produce and consume PCM.

#[cfg(windows)]
struct MmcssTask(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for MmcssTask {
    fn drop(&mut self) {
        // MMCSS registration belongs to the calling thread. Its TLS destructor runs here.
        unsafe {
            let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

/// Register once on this audio thread. An unavailable scheduler leaves audio operational.
pub fn prioritize_audio_thread() -> bool {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;

        thread_local! {
            static TASK: Option<MmcssTask> = unsafe {
                AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut 0).ok().map(MmcssTask)
            };
        }
        TASK.with(Option::is_some)
    }
    #[cfg(target_os = "macos")]
    {
        // Core Audio owns its time-constrained I/O callbacks. Only our own workers call this.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
                == 0
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}
