use crate::sensors::proc::get_process_name_by_pid;
use std::collections::HashMap;
use std::ptr::null_mut;
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_MORE_DATA,
};

#[derive(Default, Clone, Debug)]
pub struct PdhSample {
    pub adapter_ded_mb: u32,
    pub target_local_mb: u32,
    pub target_shared_mb: u32,
    pub other_local_mb: u32,
    pub other_shared_mb: u32,
    pub top_others: Option<String>,
}

pub struct PdhGpuSensor {
    query: isize,
    c_local: isize,
    c_shared: isize,
    c_adapter_ded: isize,
    buf_local: Vec<u8>,
    buf_shared: Vec<u8>,
    buf_ded: Vec<u8>,
    pub luid_filter: String,
    proc_name_cache: HashMap<u32, String>,
    other_scratch: HashMap<u32, u64>,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn extract_luid(name: &str) -> Option<&str> {
    let idx = name.find("luid_0x")?;
    let rest = &name[idx..];
    // luid_0xXXXXXXXX_0xXXXXXXXX_phys_N
    let mut underscores = 0;
    for (i, b) in rest.bytes().enumerate() {
        if b == b'_' {
            underscores += 1;
            if underscores == 5 {
                return Some(&rest[..i]);
            }
        }
    }
    Some(rest)
}

fn extract_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    let end = rest.find('_')?;
    rest[..end].parse::<u32>().ok()
}

impl PdhGpuSensor {
    pub fn try_init() -> Option<Self> {
        let mut query: isize = 0;
        let status = unsafe { PdhOpenQueryW(null_mut(), 0, &mut query) };
        if status != 0 || query == 0 {
            return None;
        }

        let mut c_local: isize = 0;
        let mut c_shared: isize = 0;
        let mut c_adapter_ded: isize = 0;

        let p_loc = to_wide(r"\GPU Process Memory(*)\Local Usage");
        let p_shd = to_wide(r"\GPU Process Memory(*)\Shared Usage");
        let p_ded = to_wide(r"\GPU Adapter Memory(*)\Dedicated Usage");

        unsafe {
            let s1 = PdhAddEnglishCounterW(query, p_loc.as_ptr(), 0, &mut c_local);
            let s2 = PdhAddEnglishCounterW(query, p_shd.as_ptr(), 0, &mut c_shared);
            let s3 = PdhAddEnglishCounterW(query, p_ded.as_ptr(), 0, &mut c_adapter_ded);
            if s1 != 0 || s2 != 0 || s3 != 0 {
                PdhCloseQuery(query);
                return None;
            }
            // Warm-up collect
            PdhCollectQueryData(query);
        }

        let mut s = Self {
            query,
            c_local,
            c_shared,
            c_adapter_ded,
            buf_local: vec![0u8; 32 * 1024],
            buf_shared: vec![0u8; 32 * 1024],
            buf_ded: vec![0u8; 4 * 1024],
            luid_filter: String::new(),
            proc_name_cache: HashMap::with_capacity(64),
            other_scratch: HashMap::with_capacity(64),
        };
        s.resolve_luid(None);
        Some(s)
    }

    fn fetch_array<'a>(
        counter: isize,
        buf: &'a mut Vec<u8>,
    ) -> &'a [PDH_FMT_COUNTERVALUE_ITEM_W] {
        let mut size = buf.len() as u32;
        let mut count = 0u32;
        let mut status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &mut size,
                &mut count,
                buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W,
            )
        };
        if status == PDH_MORE_DATA {
            buf.resize(size as usize + 4096, 0);
            size = buf.len() as u32;
            count = 0;
            status = unsafe {
                PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_LARGE,
                    &mut size,
                    &mut count,
                    buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W,
                )
            };
        }
        if status != 0 || count == 0 {
            return &[];
        }
        unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                count as usize,
            )
        }
    }

    pub fn resolve_luid(&mut self, target_pid: Option<u32>) -> bool {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return false;
            }
        }
        // Prefer LUID where target_pid has > 50 MB local VRAM
        if let Some(tpid) = target_pid {
            let items = Self::fetch_array(self.c_local, &mut self.buf_local);
            let mut best_val = 50 * 1024 * 1024i64;
            let mut best_luid = String::new();
            for it in items {
                let val = unsafe { it.FmtValue.Anonymous.largeValue };
                if val > best_val {
                    let name = wide_ptr_to_string(it.szName);
                    if extract_pid(&name) == Some(tpid) {
                        if let Some(luid) = extract_luid(&name) {
                            best_val = val;
                            best_luid = luid.to_string();
                        }
                    }
                }
            }
            if !best_luid.is_empty() {
                self.luid_filter = best_luid;
                return true;
            }
        }
        // Fallback: adapter with largest Dedicated Usage
        let items = Self::fetch_array(self.c_adapter_ded, &mut self.buf_ded);
        let mut best_val = -1i64;
        let mut best_luid = String::new();
        for it in items {
            let val = unsafe { it.FmtValue.Anonymous.largeValue };
            if val > best_val {
                let name = wide_ptr_to_string(it.szName);
                if let Some(luid) = extract_luid(&name) {
                    best_val = val;
                    best_luid = luid.to_string();
                }
            }
        }
        if !best_luid.is_empty() {
            self.luid_filter = best_luid;
            return true;
        }
        false
    }

    pub fn clear_name_cache(&mut self) {
        self.proc_name_cache.clear();
    }

    pub fn poll(&mut self, target_pid: Option<u32>, compute_top_others: bool) -> PdhSample {
        let mut out = PdhSample::default();
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return out;
            }
        }
        if self.luid_filter.is_empty() {
            return out;
        }

        // 1. Adapter Dedicated Usage
        let ded_items = Self::fetch_array(self.c_adapter_ded, &mut self.buf_ded);
        for it in ded_items {
            let name = wide_ptr_to_string(it.szName);
            if name.contains(&self.luid_filter) {
                let val = unsafe { it.FmtValue.Anonymous.largeValue };
                if val > 0 {
                    out.adapter_ded_mb = ((val as u64) / (1024 * 1024)) as u32;
                }
                break;
            }
        }

        // 2. Process Local Usage
        let mut t_loc: u64 = 0;
        let mut o_loc: u64 = 0;
        if compute_top_others {
            self.other_scratch.clear();
        }
        let loc_items = Self::fetch_array(self.c_local, &mut self.buf_local);
        for it in loc_items {
            let val = unsafe { it.FmtValue.Anonymous.largeValue };
            if val < 512 * 1024 {
                continue;
            }
            let name = wide_ptr_to_string(it.szName);
            if !name.contains(&self.luid_filter) {
                continue;
            }
            if let Some(pid) = extract_pid(&name) {
                let uval = val as u64;
                if Some(pid) == target_pid {
                    t_loc += uval;
                } else {
                    o_loc += uval;
                    if compute_top_others {
                        *self.other_scratch.entry(pid).or_insert(0) += uval;
                    }
                }
            }
        }

        // 3. Process Shared Usage
        let mut t_shd: u64 = 0;
        let mut o_shd: u64 = 0;
        let shd_items = Self::fetch_array(self.c_shared, &mut self.buf_shared);
        for it in shd_items {
            let val = unsafe { it.FmtValue.Anonymous.largeValue };
            if val < 512 * 1024 {
                continue;
            }
            let name = wide_ptr_to_string(it.szName);
            if !name.contains(&self.luid_filter) {
                continue;
            }
            if let Some(pid) = extract_pid(&name) {
                let uval = val as u64;
                if Some(pid) == target_pid {
                    t_shd += uval;
                } else {
                    o_shd += uval;
                }
            }
        }

        out.target_local_mb = (t_loc / (1024 * 1024)) as u32;
        out.target_shared_mb = (t_shd / (1024 * 1024)) as u32;
        out.other_local_mb = (o_loc / (1024 * 1024)) as u32;
        out.other_shared_mb = (o_shd / (1024 * 1024)) as u32;

        if compute_top_others && !self.other_scratch.is_empty() {
            let mut pairs: Vec<(u32, u64)> = self.other_scratch.iter().map(|(&k, &v)| (k, v)).collect();
            pairs.sort_unstable_by(|a, b| b.1.cmp(&a.1));
            let mut parts = Vec::with_capacity(3);
            for (pid, bytes) in pairs.into_iter().take(3) {
                let pname = self
                    .proc_name_cache
                    .entry(pid)
                    .or_insert_with(|| get_process_name_by_pid(pid).unwrap_or_else(|| format!("pid{pid}")));
                parts.push(format!("{}:{}", pname, bytes / (1024 * 1024)));
            }
            out.top_others = Some(parts.join(";"));
        }

        out
    }
}

impl Drop for PdhGpuSensor {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}
