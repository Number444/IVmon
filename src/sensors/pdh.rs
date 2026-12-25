use crate::sensors::proc::get_process_name_by_pid;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ptr::null_mut;
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetRawCounterArrayW,
    PdhOpenQueryW, PDH_MORE_DATA, PDH_RAW_COUNTER_ITEM_W,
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
    last_local_count: usize,
    buf_shared: Vec<u8>,
    buf_ded: Vec<u8>,
    pub luid_filter: String,
    luid_filter_wide: Vec<u16>,
    proc_name_cache: HashMap<u32, String>,
    other_scratch: HashMap<u32, u64>,
    pairs_scratch: Vec<(u32, u64)>,
    top_str_scratch: String,
    last_top_str: String,
}

const PID_PREFIX_W: [u16; 4] = [b'p' as u16, b'i' as u16, b'd' as u16, b'_' as u16];

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[inline]
unsafe fn wide_slice_from_ptr<'a>(ptr: *const u16) -> &'a [u16] {
    if ptr.is_null() {
        return &[];
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    std::slice::from_raw_parts(ptr, len)
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    let slice = unsafe { wide_slice_from_ptr(ptr) };
    String::from_utf16_lossy(slice)
}

#[inline]
fn wide_contains(haystack: &[u16], needle: &[u16]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= last_start {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return true;
        }
        i += 1;
    }
    false
}

/// Zero-allocation PID parser for PDH instance names like `pid_12345_luid_0x...`.
/// Returns `(pid, offset_after_underscore)` so LUID can be checked with an O(1) prefix match.
#[inline]
fn wide_extract_pid_and_rest(s: &[u16]) -> Option<(u32, usize)> {
    if s.len() <= 5 || &s[..4] != &PID_PREFIX_W {
        return None;
    }
    let mut val = 0u32;
    let mut any = false;
    for (idx, &c) in s[4..].iter().enumerate() {
        if c == b'_' as u16 {
            return if any { Some((val, 4 + idx + 1)) } else { None };
        }
        if c >= b'0' as u16 && c <= b'9' as u16 {
            val = val.checked_mul(10)?.checked_add((c - b'0' as u16) as u32)?;
            any = true;
        } else {
            return None;
        }
    }
    None
}

#[inline]
fn wide_matches_luid_at(s: &[u16], offset: usize, luid: &[u16]) -> bool {
    offset + luid.len() <= s.len() && &s[offset..offset + luid.len()] == luid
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
            buf_local: vec![0u8; 24 * 1024],
            last_local_count: 0,
            buf_shared: vec![0u8; 24 * 1024],
            buf_ded: vec![0u8; 2 * 1024],
            luid_filter: String::new(),
            luid_filter_wide: Vec::new(),
            proc_name_cache: HashMap::with_capacity(64),
            other_scratch: HashMap::with_capacity(64),
            pairs_scratch: Vec::with_capacity(64),
            top_str_scratch: String::with_capacity(96),
            last_top_str: String::with_capacity(96),
        };
        s.resolve_luid(None);
        Some(s)
    }

    fn set_luid_filter(&mut self, luid: String) {
        self.luid_filter_wide.clear();
        self.luid_filter_wide.extend(luid.encode_utf16());
        self.luid_filter = luid;
    }

    fn collect_raw_array(counter: isize, buf: &mut Vec<u8>) -> usize {
        let mut size = buf.len() as u32;
        let mut count = 0u32;
        let mut status = unsafe {
            PdhGetRawCounterArrayW(
                counter,
                &mut size,
                &mut count,
                buf.as_mut_ptr() as *mut PDH_RAW_COUNTER_ITEM_W,
            )
        };
        if status == PDH_MORE_DATA {
            buf.resize(size as usize + 4096, 0);
            size = buf.len() as u32;
            count = 0;
            status = unsafe {
                PdhGetRawCounterArrayW(
                    counter,
                    &mut size,
                    &mut count,
                    buf.as_mut_ptr() as *mut PDH_RAW_COUNTER_ITEM_W,
                )
            };
        }
        if status != 0 || count == 0 {
            return 0;
        }
        count as usize
    }

    #[inline]
    fn raw_slice(buf: &[u8], count: usize) -> &[PDH_RAW_COUNTER_ITEM_W] {
        if count == 0 || buf.len() < count * std::mem::size_of::<PDH_RAW_COUNTER_ITEM_W>() {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const PDH_RAW_COUNTER_ITEM_W, count) }
    }

    fn fetch_raw_array<'a>(
        counter: isize,
        buf: &'a mut Vec<u8>,
    ) -> &'a [PDH_RAW_COUNTER_ITEM_W] {
        let count = Self::collect_raw_array(counter, buf);
        Self::raw_slice(buf, count)
    }

    fn accumulate_pid_local_vram_mb(items: &[PDH_RAW_COUNTER_ITEM_W], out: &mut HashMap<u32, u32>) {
        for it in items {
            let val = it.RawValue.FirstValue;
            if val < 1024 * 1024 {
                continue;
            }
            let w = unsafe { wide_slice_from_ptr(it.szName) };
            let Some((pid, _)) = wide_extract_pid_and_rest(w) else {
                continue;
            };
            *out.entry(pid).or_insert(0) += (val as u64 >> 20) as u32;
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
            self.last_local_count = Self::collect_raw_array(self.c_local, &mut self.buf_local);
            let items = Self::raw_slice(&self.buf_local, self.last_local_count);
            let mut best_val = 50 * 1024 * 1024i64;
            let mut best_luid = String::new();
            for it in items {
                let val = it.RawValue.FirstValue;
                if val > best_val {
                    let w = unsafe { wide_slice_from_ptr(it.szName) };
                    if wide_extract_pid_and_rest(w).map(|(p, _)| p) == Some(tpid) {
                        let name = String::from_utf16_lossy(w);
                        if let Some(luid) = extract_luid(&name) {
                            best_val = val;
                            best_luid = luid.to_string();
                        }
                    }
                }
            }
            if !best_luid.is_empty() {
                self.set_luid_filter(best_luid);
                return true;
            }
        }
        // Fallback: adapter with largest Dedicated Usage
        let items = Self::fetch_raw_array(self.c_adapter_ded, &mut self.buf_ded);
        let mut best_val = -1i64;
        let mut best_luid = String::new();
        for it in items {
            let val = it.RawValue.FirstValue;
            if val > best_val {
                let name = wide_ptr_to_string(it.szName);
                if let Some(luid) = extract_luid(&name) {
                    best_val = val;
                    best_luid = luid.to_string();
                }
            }
        }
        if !best_luid.is_empty() {
            self.set_luid_filter(best_luid);
            return true;
        }
        false
    }

    pub fn clear_name_cache(&mut self) {
        if self.proc_name_cache.len() > 256 {
            self.proc_name_cache.clear();
        }
    }

    /// Populate `out` directly from the already-collected `buf_local` without re-collecting PDH data.
    pub fn last_pid_local_vram_mb(&self, out: &mut HashMap<u32, u32>) {
        out.clear();
        let items = Self::raw_slice(&self.buf_local, self.last_local_count);
        Self::accumulate_pid_local_vram_mb(items, out);
    }

    /// Snapshot current local VRAM (in MB) across all PIDs on all adapters (used for multi-process selection).
    pub fn snapshot_pid_local_vram_mb(&mut self) -> HashMap<u32, u32> {
        let mut map: HashMap<u32, u32> = HashMap::new();
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return map;
            }
        }
        self.last_local_count = Self::collect_raw_array(self.c_local, &mut self.buf_local);
        let loc_items = Self::raw_slice(&self.buf_local, self.last_local_count);
        Self::accumulate_pid_local_vram_mb(loc_items, &mut map);
        map
    }

    pub fn poll(&mut self, target_pid: Option<u32>, compute_top_others: bool) -> PdhSample {
        let mut out = PdhSample::default();
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return out;
            }
        }
        if self.luid_filter_wide.is_empty() {
            return out;
        }

        // 1. Adapter Dedicated Usage (zero-alloc UTF-16 match)
        let ded_items = Self::fetch_raw_array(self.c_adapter_ded, &mut self.buf_ded);
        for it in ded_items {
            let w = unsafe { wide_slice_from_ptr(it.szName) };
            if wide_contains(w, &self.luid_filter_wide) {
                let val = it.RawValue.FirstValue;
                if val > 0 {
                    out.adapter_ded_mb = ((val as u64) >> 20) as u32;
                }
                break;
            }
        }

        // 2. Process Local Usage (zero-alloc UTF-16 match & PID parse)
        let mut t_loc: u64 = 0;
        let mut o_loc: u64 = 0;
        if compute_top_others {
            self.other_scratch.clear();
        }
        self.last_local_count = Self::collect_raw_array(self.c_local, &mut self.buf_local);
        let loc_items = Self::raw_slice(&self.buf_local, self.last_local_count);
        for it in loc_items {
            let val = it.RawValue.FirstValue;
            if val < 512 * 1024 {
                continue;
            }
            let w = unsafe { wide_slice_from_ptr(it.szName) };
            let Some((pid, rest_off)) = wide_extract_pid_and_rest(w) else {
                continue;
            };
            if !wide_matches_luid_at(w, rest_off, &self.luid_filter_wide) {
                continue;
            }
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

        // 3. Process Shared Usage (zero-alloc PID parse + O(1) LUID prefix match)
        let mut t_shd: u64 = 0;
        let mut o_shd: u64 = 0;
        let shd_items = Self::fetch_raw_array(self.c_shared, &mut self.buf_shared);
        for it in shd_items {
            let val = it.RawValue.FirstValue;
            if val < 512 * 1024 {
                continue;
            }
            let w = unsafe { wide_slice_from_ptr(it.szName) };
            let Some((pid, rest_off)) = wide_extract_pid_and_rest(w) else {
                continue;
            };
            if !wide_matches_luid_at(w, rest_off, &self.luid_filter_wide) {
                continue;
            }
            let uval = val as u64;
            if Some(pid) == target_pid {
                t_shd += uval;
            } else {
                o_shd += uval;
            }
        }

        out.target_local_mb = (t_loc >> 20) as u32;
        out.target_shared_mb = (t_shd >> 20) as u32;
        out.other_local_mb = (o_loc >> 20) as u32;
        out.other_shared_mb = (o_shd >> 20) as u32;

        if compute_top_others && !self.other_scratch.is_empty() {
            if self.proc_name_cache.len() > 256 {
                self.proc_name_cache.clear();
            }
            self.pairs_scratch.clear();
            self.pairs_scratch
                .extend(self.other_scratch.iter().map(|(&k, &v)| (k, v)));
            if self.pairs_scratch.len() > 3 {
                self.pairs_scratch
                    .select_nth_unstable_by(2, |a, b| b.1.cmp(&a.1));
                self.pairs_scratch[..3]
                    .sort_unstable_by(|a, b| b.1.cmp(&a.1));
            } else {
                self.pairs_scratch.sort_unstable_by(|a, b| b.1.cmp(&a.1));
            }

            self.top_str_scratch.clear();
            let take_n = self.pairs_scratch.len().min(3);
            for i in 0..take_n {
                let (pid, bytes) = self.pairs_scratch[i];
                if i > 0 {
                    self.top_str_scratch.push(';');
                }
                let pname = self
                    .proc_name_cache
                    .entry(pid)
                    .or_insert_with(|| get_process_name_by_pid(pid).unwrap_or_else(|| format!("pid{pid}")));
                let _ = write!(self.top_str_scratch, "{}:{}", pname, bytes >> 20);
            }
            if self.top_str_scratch != self.last_top_str {
                self.last_top_str.clear();
                self.last_top_str.push_str(&self.top_str_scratch);
                out.top_others = Some(self.top_str_scratch.clone());
            }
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
