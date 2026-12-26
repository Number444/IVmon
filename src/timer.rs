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

    #[inline]
    fn sleep_100ns(&self, duration_100ns: i64) {
        if duration_100ns <= 0 {
            return;
        }
        if !self.handle.is_null() {
            // Negative value = relative time in 100-nanosecond intervals
            let due_time: i64 = -duration_100ns;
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
        let us = (duration_100ns / 10).max(1) as u64;
        std::thread::sleep(std::time::Duration::from_micros(us));
    }

    /// Sleep for `duration_us` microseconds using the kernel high-res waitable timer.
    #[allow(dead_code)]
    pub fn sleep_us(&self, duration_us: i64) {
        if duration_us <= 0 {
            return;
        }
        self.sleep_100ns(duration_us.saturating_mul(10));
    }

    pub fn sleep_until(&self, deadline: std::time::Instant) {
        let now = std::time::Instant::now();
        if let Some(rem) = deadline.checked_duration_since(now) {
            let ticks_100ns = (rem.as_nanos() / 100).min(i64::MAX as u128) as i64;
            if ticks_100ns > 0 {
                self.sleep_100ns(ticks_100ns);
            }
        }
    }
}

impl Default for HighResTimer {
    fn default() -> Self {
        Self::new()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn non_positive_and_past_sleeps_return_immediately() {
        let timer = HighResTimer::new();
        let t0 = Instant::now();
        timer.sleep_us(0);
        timer.sleep_us(-500);
        timer.sleep_until(t0);
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn sleep_until_future_is_bounded_and_non_panicking() {
        let timer = HighResTimer::new();
        let start = Instant::now();
        let target = start + Duration::from_millis(10);
        timer.sleep_until(target);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(5));
        assert!(elapsed < Duration::from_millis(200));
    }
}
