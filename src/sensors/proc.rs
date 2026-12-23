use std::mem::{size_of, zeroed};
use std::time::Instant;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE};
use windows_sys::Win32::System::ProcessStatus::{
    EmptyWorkingSet, EnumProcesses, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessHandleCount, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Default, Clone, Copy, Debug)]
pub struct ProcSample {
    pub sys_ram_avail_mb: u32,
    pub target_ram_ws_mb: u32,
    pub target_ram_pm_mb: u32,
    pub target_handles: u32,
    pub target_cpu_dpct: u32, // 0.1% units of total logical CPU (e.g., 254 = 25.4%)
}

pub fn get_logical_cpu_count() -> u32 {
    unsafe {
        let mut info: SYSTEM_INFO = zeroed();
        GetSystemInfo(&mut info);
        info.dwNumberOfProcessors.max(1)
    }
}

pub fn get_sys_ram_avail_mb() -> u32 {
    unsafe {
        let mut ms: MEMORYSTATUSEX = zeroed();
        ms.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            (ms.ullAvailPhys / (1024 * 1024)) as u32
        } else {
            0
        }
    }
}

/// Ask Windows to trim cold initialization pages (e.g. nvml.dll / pdh.dll init code)
/// from our physical working set right after startup.
pub fn trim_working_set() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

pub fn get_self_memory_mb() -> (f64, f64) {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            pmc.cb,
        ) != 0
        {
            (
                pmc.WorkingSetSize as f64 / (1024.0 * 1024.0),
                pmc.PrivateUsage as f64 / (1024.0 * 1024.0),
            )
        } else {
            (0.0, 0.0)
        }
    }
}

pub fn get_process_name_by_pid(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 260];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(h);
        if ok == 0 || size == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        let file = full.rsplit('\\').next().unwrap_or(&full);
        let stem = file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file);
        Some(stem.to_string())
    }
}

/// Find first PID matching process name (case-insensitive, with or without `.exe`).
/// Zero heap allocations during the PID scan loop.
pub fn find_pid_by_name(target: &str) -> Option<u32> {
    let want = target.trim().to_ascii_lowercase();
    let want_stem = want.strip_suffix(".exe").unwrap_or(&want);
    let want_bytes = want_stem.as_bytes();
    if want_bytes.is_empty() {
        return None;
    }

    let mut pids = [0u32; 2048];
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * size_of::<u32>()) as u32,
            &mut bytes_returned,
        )
    };
    if ok == 0 {
        return None;
    }
    let count = ((bytes_returned as usize) / size_of::<u32>()).min(pids.len());
    let mut name_buf = [0u16; 260];
    for &pid in &pids[..count] {
        if pid == 0 {
            continue;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                continue;
            }
            let mut size = name_buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, name_buf.as_mut_ptr(), &mut size);
            CloseHandle(h);
            if ok == 0 || size == 0 {
                continue;
            }
            let slice = &name_buf[..size as usize];
            // Find basename after last '\'
            let start = slice
                .iter()
                .rposition(|&c| c == b'\\' as u16)
                .map(|p| p + 1)
                .unwrap_or(0);
            let mut base = &slice[start..];
            // Strip `.exe` / `.EXE` suffix if present
            if base.len() >= 4 {
                let tail = &base[base.len() - 4..];
                if tail[0] == b'.' as u16
                    && (tail[1] as u8).to_ascii_lowercase() == b'e'
                    && (tail[2] as u8).to_ascii_lowercase() == b'x'
                    && (tail[3] as u8).to_ascii_lowercase() == b'e'
                {
                    base = &base[..base.len() - 4];
                }
            }
            if base.len() == want_bytes.len()
                && base
                    .iter()
                    .zip(want_bytes.iter())
                    .all(|(&w, &b)| w < 128 && (w as u8).to_ascii_lowercase() == b)
            {
                return Some(pid);
            }
        }
    }
    None
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub struct TargetProcessHandle {
    pub pid: u32,
    handle: HANDLE,
    logical_cpus: f64,
    prev_cpu_100ns: Option<u64>,
    prev_wall: Option<Instant>,
}

impl TargetProcessHandle {
    pub fn open(pid: u32) -> Option<Self> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        Some(Self {
            pid,
            handle,
            logical_cpus: get_logical_cpu_count() as f64,
            prev_cpu_100ns: None,
            prev_wall: None,
        })
    }

    pub fn is_alive(&self) -> bool {
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(self.handle, &mut code) != 0 && code == STILL_ACTIVE as u32 }
    }

    pub fn poll(&mut self, include_ram: bool, include_cpu: bool, include_handles: bool) -> ProcSample {
        let mut s = ProcSample {
            sys_ram_avail_mb: if include_ram { get_sys_ram_avail_mb() } else { 0 },
            ..Default::default()
        };

        if include_ram {
            unsafe {
                let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
                pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                if GetProcessMemoryInfo(
                    self.handle,
                    &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
                    pmc.cb,
                ) != 0
                {
                    s.target_ram_ws_mb = (pmc.WorkingSetSize / (1024 * 1024)) as u32;
                    s.target_ram_pm_mb = (pmc.PrivateUsage / (1024 * 1024)) as u32;
                }
            }
            if include_handles {
                let mut hcount = 0u32;
                unsafe {
                    if GetProcessHandleCount(self.handle, &mut hcount) != 0 {
                        s.target_handles = hcount;
                    }
                }
            }
        }

        if include_cpu {
            let now = Instant::now();
            unsafe {
                let mut creation: FILETIME = zeroed();
                let mut exit: FILETIME = zeroed();
                let mut kernel: FILETIME = zeroed();
                let mut user: FILETIME = zeroed();
                if GetProcessTimes(self.handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                    let total_100ns = filetime_to_u64(kernel) + filetime_to_u64(user);
                    if let (Some(prev_cpu), Some(prev_t)) = (self.prev_cpu_100ns, self.prev_wall) {
                        let dt_100ns = now.duration_since(prev_t).as_nanos() as f64 / 100.0;
                        if dt_100ns > 1000.0 && total_100ns >= prev_cpu {
                            let dcpu = (total_100ns - prev_cpu) as f64;
                            let pct = (dcpu / (dt_100ns * self.logical_cpus)) * 100.0;
                            s.target_cpu_dpct = (pct.clamp(0.0, 100.0) * 10.0).round() as u32;
                        }
                    }
                    self.prev_cpu_100ns = Some(total_100ns);
                    self.prev_wall = Some(now);
                }
            }
        }

        s
    }
}

impl Drop for TargetProcessHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}
