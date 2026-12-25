use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
    TIMER_ALL_ACCESS, TIMER_MODIFY_STATE,
};

/// Drift-free high-resolution waitable timer (~1 ms precision, zero spin CPU).
pub struct HighResTimer {
    handle: HANDLE,
}

impl HighResTimer {
    pub fn new() -> Self {
        let mut handle = unsafe {
            CreateWaitableTimerExW(
                null_mut(),
                null_mut(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        if handle.is_null() {
            handle = unsafe {
                CreateWaitableTimerExW(
                    null_mut(),
                    null_mut(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
        }
        Self { handle }
    }

    pub fn is_high_res(&self) -> bool {
        !self.handle.is_null()
    }

    /// Sleep for `duration_us` microseconds using the kernel high-res waitable timer.
    pub fn sleep_us(&self, duration_us: i64) {
        if duration_us <= 0 {
            return;
        }
        if !self.handle.is_null() {
            // Negative value = relative time in 100-nanosecond intervals
            let due_time: i64 = -(duration_us.saturating_mul(10));
            let ok = unsafe {
                SetWaitableTimer(self.handle, &due_time, 0, None, null_mut::<c_void>(), 0)
            };
            if ok != 0 {
                unsafe {
                    WaitForSingleObject(self.handle, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(duration_us as u64));
    }

    pub fn sleep_until(&self, deadline: std::time::Instant) {
        let now = std::time::Instant::now();
        if let Some(rem) = deadline.checked_duration_since(now) {
            let us = rem.as_micros().min(i64::MAX as u128) as i64;
            self.sleep_us(us);
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}
