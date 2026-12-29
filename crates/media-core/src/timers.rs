//! Windows wakes sleeping threads every 15.6 ms, unless a program asks for more.
//! Media needs more: a large picture leaves in portions, one per wakeup, and the
//! speakers want new sound every 10 ms.

/// While it exists, sleeping is accurate to about a millisecond. Does nothing on
/// other systems, which always are.
#[derive(Debug)]
pub struct PreciseTimers(());

impl PreciseTimers {
    pub fn new() -> Self {
        #[cfg(windows)]
        // SAFETY: plain calls, with a structure of the size that is given.
        unsafe {
            use windows::Win32::System::Threading::*;
            // Windows 11 takes both back from a program whose window is hidden,
            // say behind a game. Not on Windows 10, where this may fail.
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
                    | PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: 0,
            };
            let size = size_of_val(&state) as u32;
            let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, (&raw const state).cast(), size);
            windows::Win32::Media::timeBeginPeriod(1);
        }
        Self(())
    }
}

impl Default for PreciseTimers {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreciseTimers {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: undoes the call above; Windows counts them.
        unsafe {
            windows::Win32::Media::timeEndPeriod(1);
        }
    }
}
