use libloading::{Library, Symbol};
use std::cell::Cell;
use std::ffi::c_void;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct NvmlSample {
    pub card_used_mb: u32,
    pub gpu_util_pct: u32,
    pub mem_util_pct: u32,
    pub temp_c: u32,
    pub power_dw: u32,      // 0.1 W units (e.g. 741 = 74.1 W)
    pub gpu_clock_mhz: u32,
    pub throttle_mask: u32, // lower 32 bits of NVML throttle reasons
    pub pcie_tx_kb: u32,    // KB/s
    pub pcie_rx_kb: u32,    // KB/s
}

type FnInitV2 = unsafe extern "C" fn() -> i32;
type FnShutdown = unsafe extern "C" fn() -> i32;
type FnGetHandle = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type FnGetName = unsafe extern "C" fn(*mut c_void, *mut u8, u32) -> i32;
type FnGetMemory = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;
type FnGetUtil = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type FnGetTemp = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type FnGetPower = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type FnGetClock = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type FnGetThrottle = unsafe extern "C" fn(*mut c_void, *mut u64) -> i32;
type FnGetPcie = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;

pub struct NvmlSensor {
    _lib: Library,
    device: *mut c_void,
    fn_shutdown: FnShutdown,
    fn_get_memory: FnGetMemory,
    fn_get_util: FnGetUtil,
    fn_get_temp: FnGetTemp,
    fn_get_power: FnGetPower,
    fn_get_clock: FnGetClock,
    fn_get_throttle: Option<FnGetThrottle>,
    fn_get_pcie: Option<FnGetPcie>,
    pub gpu_name: String,
    pub card_total_mb: u32,
    last_ext_at: Cell<Option<Instant>>,
    cached_temp_c: Cell<u32>,
    cached_power_dw: Cell<u32>,
    cached_throttle_mask: Cell<u32>,
    throttle_cached: Cell<bool>,
    ext_fail_streak: Cell<u8>,
}

unsafe impl Send for NvmlSensor {}

impl NvmlSensor {
    pub fn try_init(gpu_index: u32) -> Option<Self> {
        let lib = unsafe {
            Library::new("nvml.dll")
                .or_else(|_| Library::new(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll"))
                .ok()?
        };

        unsafe {
            let fn_init: Symbol<FnInitV2> = lib.get(b"nvmlInit_v2\0").ok()?;
            let fn_shutdown: FnShutdown = *lib.get::<FnShutdown>(b"nvmlShutdown\0").ok()?;
            let fn_get_handle: Symbol<FnGetHandle> =
                lib.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
            let fn_get_name: Option<FnGetName> =
                lib.get::<FnGetName>(b"nvmlDeviceGetName\0").ok().map(|s| *s);
            let fn_get_memory: FnGetMemory =
                *lib.get::<FnGetMemory>(b"nvmlDeviceGetMemoryInfo\0").ok()?;
            let fn_get_util: FnGetUtil = *lib
                .get::<FnGetUtil>(b"nvmlDeviceGetUtilizationRates\0")
                .ok()?;
            let fn_get_temp: FnGetTemp = *lib
                .get::<FnGetTemp>(b"nvmlDeviceGetTemperature\0")
                .ok()?;
            let fn_get_power: FnGetPower = *lib
                .get::<FnGetPower>(b"nvmlDeviceGetPowerUsage\0")
                .ok()?;
            let fn_get_clock: FnGetClock = *lib
                .get::<FnGetClock>(b"nvmlDeviceGetClockInfo\0")
                .ok()?;
            let fn_get_throttle: Option<FnGetThrottle> = lib
                .get::<FnGetThrottle>(b"nvmlDeviceGetCurrentClocksThrottleReasons\0")
                .ok()
                .map(|s| *s);
            let fn_get_pcie: Option<FnGetPcie> = lib
                .get::<FnGetPcie>(b"nvmlDeviceGetPcieThroughput\0")
                .ok()
                .map(|s| *s);

            if fn_init() != 0 {
                return None;
            }
            let mut device: *mut c_void = std::ptr::null_mut();
            if fn_get_handle(gpu_index, &mut device) != 0 || device.is_null() {
                fn_shutdown();
                return None;
            }

            let mut name_buf = [0u8; 96];
            let gpu_name = if let Some(f) = fn_get_name {
                if f(device, name_buf.as_mut_ptr(), name_buf.len() as u32) == 0 {
                    let end = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
                    String::from_utf8_lossy(&name_buf[..end]).to_string()
                } else {
                    "NVIDIA GPU".to_string()
                }
            } else {
                "NVIDIA GPU".to_string()
            };

            let mut mem = NvmlMemory::default();
            let card_total_mb = if fn_get_memory(device, &mut mem) == 0 {
                (mem.total / (1024 * 1024)) as u32
            } else {
                0
            };

            Some(Self {
                _lib: lib,
                device,
                fn_shutdown,
                fn_get_memory,
                fn_get_util,
                fn_get_temp,
                fn_get_power,
                fn_get_clock,
                fn_get_throttle,
                fn_get_pcie,
                gpu_name,
                card_total_mb,
                last_ext_at: Cell::new(None),
                cached_temp_c: Cell::new(0),
                cached_power_dw: Cell::new(0),
                cached_throttle_mask: Cell::new(0),
                throttle_cached: Cell::new(false),
                ext_fail_streak: Cell::new(0),
            })
        }
    }

    pub fn poll(&self, include_ext: bool, include_pcie: bool) -> NvmlSample {
        let mut s = NvmlSample::default();
        unsafe {
            let mut mem = NvmlMemory::default();
            if (self.fn_get_memory)(self.device, &mut mem) == 0 {
                s.card_used_mb = (mem.used / (1024 * 1024)) as u32;
            }
            let mut util = NvmlUtilization::default();
            if (self.fn_get_util)(self.device, &mut util) == 0 {
                s.gpu_util_pct = util.gpu;
                s.mem_util_pct = util.memory;
            }
            let mut clk = 0u32;
            if (self.fn_get_clock)(self.device, 0, &mut clk) == 0 {
                s.gpu_clock_mhz = clk;
            }
            let now = Instant::now();
            let need_throttle = include_ext && !self.throttle_cached.get();
            // 80ms threshold: tolerates +-20ms scheduling jitter at 10Hz while still rate-limiting 20Hz to ~10Hz
            let should_refresh = match self.last_ext_at.get() {
                None => true,
                Some(prev) => now.duration_since(prev) >= Duration::from_millis(80),
            };
            if should_refresh || need_throttle {
                if should_refresh {
                    let mut temp = 0u32;
                    let temp_ok = (self.fn_get_temp)(self.device, 0, &mut temp) == 0;
                    if temp_ok {
                        self.cached_temp_c.set(temp);
                    }
                    let mut pwr_mw = 0u32;
                    let pwr_ok = (self.fn_get_power)(self.device, &mut pwr_mw) == 0;
                    if pwr_ok {
                        self.cached_power_dw.set(mw_to_decawatt(pwr_mw));
                    }
                    if temp_ok || pwr_ok {
                        self.ext_fail_streak.set(0);
                    } else {
                        let streak = self.ext_fail_streak.get().saturating_add(1);
                        self.ext_fail_streak.set(streak);
                        if streak >= 5 {
                            self.cached_temp_c.set(0);
                            self.cached_power_dw.set(0);
                            self.cached_throttle_mask.set(0);
                        }
                    }
                    self.last_ext_at.set(Some(now));
                    if !include_ext {
                        self.throttle_cached.set(false);
                    }
                }
                if include_ext {
                    if let Some(f) = self.fn_get_throttle {
                        let mut mask = 0u64;
                        if f(self.device, &mut mask) == 0 {
                            self.cached_throttle_mask.set((mask & 0xFFFF_FFFF) as u32);
                        }
                    }
                    self.throttle_cached.set(true);
                }
            }
            s.temp_c = self.cached_temp_c.get();
            s.power_dw = self.cached_power_dw.get();
            if include_ext {
                s.throttle_mask = self.cached_throttle_mask.get();
                if include_pcie {
                    if let Some(f) = self.fn_get_pcie {
                        let mut tx = 0u32;
                        let mut rx = 0u32;
                        // Note: nvmlDeviceGetPcieThroughput blocks ~20ms per direction inside driver!
                        if f(self.device, 0, &mut tx) == 0 {
                            s.pcie_tx_kb = tx;
                        }
                        if f(self.device, 1, &mut rx) == 0 {
                            s.pcie_rx_kb = rx;
                        }
                    }
                }
            }
        }
        s
    }
}

impl Drop for NvmlSensor {
    fn drop(&mut self) {
        unsafe {
            (self.fn_shutdown)();
        }
    }
}

#[inline]
fn mw_to_decawatt(pwr_mw: u32) -> u32 {
    pwr_mw.saturating_add(50) / 100
}

pub fn decode_throttle_reasons(mask: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    if mask & 0x0000_0001 != 0 { v.push("GpuIdle"); }
    if mask & 0x0000_0002 != 0 { v.push("AppClocksSetting"); }
    if mask & 0x0000_0004 != 0 { v.push("SwPowerCap"); }
    if mask & 0x0000_0008 != 0 { v.push("HwSlowdown"); }
    if mask & 0x0000_0010 != 0 { v.push("SyncBoost"); }
    if mask & 0x0000_0020 != 0 { v.push("SwThermal"); }
    if mask & 0x0000_0040 != 0 { v.push("HwThermal"); }
    if mask & 0x0000_0080 != 0 { v.push("HwPowerBrake"); }
    if mask & 0x0000_0100 != 0 { v.push("DisplayClock"); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mw_to_decawatt_rounds_and_saturates() {
        assert_eq!(mw_to_decawatt(0), 0);
        assert_eq!(mw_to_decawatt(74_149), 741);
        assert_eq!(mw_to_decawatt(74_150), 742);
        assert_eq!(mw_to_decawatt(u32::MAX), u32::MAX / 100);
    }

    #[test]
    fn decode_throttle_reasons_maps_known_bits() {
        assert!(decode_throttle_reasons(0).is_empty());
        assert_eq!(
            decode_throttle_reasons(0x0000_0025),
            vec!["GpuIdle", "SwPowerCap", "SwThermal"]
        );
        assert_eq!(
            decode_throttle_reasons(0x8000_0008),
            vec!["HwSlowdown"]
        );
    }
}
