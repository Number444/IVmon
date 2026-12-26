use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_NO_SYSTEM_RESOURCES, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    CONTROLTRACE_HANDLE, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_EVENT_ID,
    EVENT_FILTER_TYPE_EVENT_ID, EVENT_RECORD, EVENT_TRACE_CONTROL_QUERY, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_RAW_TIMESTAMP,
    PROCESS_TRACE_MODE_REAL_TIME, TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

// Microsoft-Windows-DXGI: {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
const GUID_DXGI: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const DXGI_EVENT_PRESENT_START: u16 = 42;
const DXGI_EVENT_PRESENT_MPO_START: u16 = 55;

// Microsoft-Windows-D3D9: {783ACA0A-790E-4D7F-8451-AA850511C6B9}
const GUID_D3D9: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
const D3D9_EVENT_PRESENT_START: u16 = 1;

const INVALID_PROCESSTRACE_HANDLE_VAL: u64 = u64::MAX;

/// Sentinel PID meaning "waiting for --proc target; drop all ETW events before touching ring".
pub const ETW_PID_PAUSED: u32 = u32::MAX;

/// Power-of-2 lock-free SPSC ring buffer (~64 KB fixed memory, 0 heap allocs on hot path).
const RING_CAP: usize = 4096;
const RING_MASK: usize = RING_CAP - 1;

#[repr(align(64))]
struct CachePadded<T>(T);

#[repr(C, align(16))]
struct RingSlot {
    qpc: AtomicU64,
    pid: AtomicU32,
}

impl RingSlot {
    const fn new() -> Self {
        Self {
            qpc: AtomicU64::new(0),
            pid: AtomicU32::new(0),
        }
    }
}

pub struct SpscFrameRing {
    slots: [RingSlot; RING_CAP],
    head: CachePadded<AtomicUsize>,        // written only by ETW producer thread
    cached_tail: CachePadded<AtomicUsize>, // producer-side cached consumer tail
    tail: CachePadded<AtomicUsize>,        // written only by main consumer thread
    dropped: CachePadded<AtomicU64>,       // written only by ETW producer thread
}

impl SpscFrameRing {
    pub fn new() -> Box<Self> {
        // Heap-allocate once at startup so we never keep large arrays on stack frames
        let slots = std::array::from_fn(|_| RingSlot::new());
        Box::new(Self {
            slots,
            head: CachePadded(AtomicUsize::new(0)),
            cached_tail: CachePadded(AtomicUsize::new(0)),
            tail: CachePadded(AtomicUsize::new(0)),
            dropped: CachePadded(AtomicU64::new(0)),
        })
    }

    #[inline]
    pub fn push(&self, ts_qpc: u64, proc_id: u32) {
        let head = self.head.0.load(Ordering::Relaxed);
        let mut tail = self.cached_tail.0.load(Ordering::Relaxed);
        if head.wrapping_sub(tail) >= RING_CAP {
            tail = self.tail.0.load(Ordering::Acquire);
            self.cached_tail.0.store(tail, Ordering::Relaxed);
            if head.wrapping_sub(tail) >= RING_CAP {
                let d = self.dropped.0.load(Ordering::Relaxed);
                self.dropped.0.store(d.wrapping_add(1), Ordering::Relaxed);
                return;
            }
        }
        let slot = &self.slots[head & RING_MASK];
        slot.qpc.store(ts_qpc, Ordering::Relaxed);
        slot.pid.store(proc_id, Ordering::Relaxed);
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
    }

    /// Drain all currently available `(qpc, pid)` pairs into `cb`.
    #[inline]
    pub fn drain<F: FnMut(u64, u32)>(&self, mut cb: F) {
        let mut tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        while tail != head {
            let slot = &self.slots[tail & RING_MASK];
            let ts = slot.qpc.load(Ordering::Relaxed);
            let pid = slot.pid.load(Ordering::Relaxed);
            cb(ts, pid);
            tail = tail.wrapping_add(1);
        }
        self.tail.0.store(tail, Ordering::Release);
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped.0.load(Ordering::Relaxed)
    }

    /// Discard any buffered entries without writing to producer-owned `dropped` counter.
    pub fn clear(&self) {
        let head = self.head.0.load(Ordering::Acquire);
        self.tail.0.store(head, Ordering::Release);
    }
}

pub struct EtwSharedContext {
    pub target_pid: AtomicU32, // 0 = system-wide (accept all PIDs)
    pub stopping: AtomicBool,
    pub runtime_failed: AtomicBool,
    pub runtime_error: Mutex<Option<String>>,
    pub ring: Box<SpscFrameRing>,
}

impl EtwSharedContext {
    pub fn new(initial_pid: u32) -> Arc<Self> {
        Arc::new(Self {
            target_pid: AtomicU32::new(initial_pid),
            stopping: AtomicBool::new(false),
            runtime_failed: AtomicBool::new(false),
            runtime_error: Mutex::new(None),
            ring: SpscFrameRing::new(),
        })
    }
}

#[inline]
fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// Hot-path ETW callback: 0 heap allocations, 0 locks.
unsafe extern "system" fn etw_event_record_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = &*record;
    if rec.UserContext.is_null() {
        return;
    }
    let ctx = &*(rec.UserContext as *const EtwSharedContext);
    if ctx.stopping.load(Ordering::Relaxed) {
        return;
    }

    // Fast PID filter first (~2 ns for non-target processes; ignore invalid/kernel 0 and u32::MAX)
    let pid = rec.EventHeader.ProcessId;
    if pid == 0 || pid == ETW_PID_PAUSED {
        return;
    }
    let tpid = ctx.target_pid.load(Ordering::Acquire);
    if tpid != 0 && pid != tpid {
        return;
    }

    let prov = &rec.EventHeader.ProviderId;
    let is_present = match rec.EventHeader.EventDescriptor.Id {
        DXGI_EVENT_PRESENT_START | DXGI_EVENT_PRESENT_MPO_START => guid_eq(prov, &GUID_DXGI),
        D3D9_EVENT_PRESENT_START => guid_eq(prov, &GUID_D3D9),
        _ => false,
    };

    if is_present {
        let ts = rec.EventHeader.TimeStamp as u64;
        ctx.ring.push(ts, pid);
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Build an 8-byte-aligned `EVENT_TRACE_PROPERTIES` buffer with trailing space for the session name.
fn build_trace_properties(name_wide_len: usize) -> Vec<u64> {
    let props_size = size_of::<EVENT_TRACE_PROPERTIES>();
    let name_bytes = name_wide_len * size_of::<u16>();
    let total_bytes = ((props_size + name_bytes + 64) + 7) & !7;
    let mut buf = vec![0u64; total_bytes / 8];
    unsafe {
        let props = &mut *(buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES);
        props.Wnode.BufferSize = total_bytes as u32;
        props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        props.Wnode.ClientContext = 1; // QPC clock resolution
        props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        // Buffer tuning: 32 KB * 2..32 buffers = 64 KB idle, up to 1 MB max kernel footprint on burst
        props.BufferSize = 32; // 32 KB per buffer
        props.MinimumBuffers = 2;
        props.MaximumBuffers = 32;
        props.FlushTimer = 1; // 1s max flush latency
        props.LoggerNameOffset = props_size as u32;
    }
    buf
}

/// Enable a provider with kernel-side Event ID filtering (falls back to unfiltered if OS rejects filter).
unsafe fn enable_provider_filtered(
    session_handle: CONTROLTRACE_HANDLE,
    provider_guid: &GUID,
    event_ids: &[u16],
) -> u32 {
    // Layout of EVENT_FILTER_EVENT_ID with N u16 IDs:
    //   FilterIn: u8 (1), Reserved: u8 (0), Count: u16 (N), Events: [u16; N]
    // Use an 8-byte-aligned stack buffer for up to 14 event IDs (0 heap allocs).
    let filter_bytes_len = 4 + event_ids.len() * 2;
    let mut stack_words = [0u64; 4];
    let mut heap_words: Vec<u64> = Vec::new();
    let filter_bytes: &mut [u8] = if filter_bytes_len <= stack_words.len() * 8
        && size_of::<EVENT_FILTER_EVENT_ID>() <= stack_words.len() * 8
    {
        std::slice::from_raw_parts_mut(stack_words.as_mut_ptr() as *mut u8, stack_words.len() * 8)
    } else {
        let total_bytes = filter_bytes_len.max(size_of::<EVENT_FILTER_EVENT_ID>());
        heap_words.resize((total_bytes + 7) / 8, 0);
        std::slice::from_raw_parts_mut(heap_words.as_mut_ptr() as *mut u8, heap_words.len() * 8)
    };
    filter_bytes[0] = 1; // FilterIn = TRUE (allow only listed IDs)
    filter_bytes[1] = 0;
    let cnt_bytes = (event_ids.len() as u16).to_le_bytes();
    filter_bytes[2] = cnt_bytes[0];
    filter_bytes[3] = cnt_bytes[1];
    for (i, &id) in event_ids.iter().enumerate() {
        let b = id.to_le_bytes();
        filter_bytes[4 + i * 2] = b[0];
        filter_bytes[4 + i * 2 + 1] = b[1];
    }

    let mut desc = EVENT_FILTER_DESCRIPTOR {
        Ptr: filter_bytes.as_ptr() as u64,
        Size: filter_bytes_len as u32,
        Type: EVENT_FILTER_TYPE_EVENT_ID,
    };

    let mut params: ENABLE_TRACE_PARAMETERS = zeroed();
    params.Version = ENABLE_TRACE_PARAMETERS_VERSION_2;
    params.EnableFilterDesc = &mut desc;
    params.FilterDescCount = 1;

    let rc = EnableTraceEx2(
        session_handle,
        provider_guid,
        EVENT_CONTROL_CODE_ENABLE_PROVIDER,
        TRACE_LEVEL_INFORMATION as u8,
        0xFFFFFFFFFFFFFFFF,
        0,
        0,
        &params,
    );
    if rc == ERROR_SUCCESS {
        return rc;
    }

    // Fallback: enable without kernel Event-ID filter (callback still filters IDs)
    EnableTraceEx2(
        session_handle,
        provider_guid,
        EVENT_CONTROL_CODE_ENABLE_PROVIDER,
        TRACE_LEVEL_INFORMATION as u8,
        0xFFFFFFFFFFFFFFFF,
        0,
        0,
        std::ptr::null(),
    )
}

pub fn format_etw_error(code: u32) -> String {
    match code {
        ERROR_ACCESS_DENIED => {
            "ETW access denied (ERROR_ACCESS_DENIED=5): run as Administrator or add current user to 'Performance Log Users' (net localgroup \"Performance Log Users\" %USERNAME% /add) and re-login".to_string()
        }
        ERROR_NO_SYSTEM_RESOURCES => {
            "ETW session limit reached (ERROR_NO_SYSTEM_RESOURCES=1450): close unused trace sessions".to_string()
        }
        other => format!("ETW Win32 error code {other}"),
    }
}

pub fn query_qpc_freq() -> u64 {
    let mut f = 0i64;
    unsafe {
        QueryPerformanceFrequency(&mut f);
    }
    (f as u64).max(1)
}

pub fn query_qpc_now() -> u64 {
    let mut c = 0i64;
    unsafe {
        QueryPerformanceCounter(&mut c);
    }
    c as u64
}

/// RAII guard ensuring an opened ETW kernel trace session is stopped on any early error path.
struct TraceSessionGuard {
    control_handle: CONTROLTRACE_HANDLE,
    name_wide: Vec<u16>,
    armed: bool,
}

impl TraceSessionGuard {
    fn new(control_handle: CONTROLTRACE_HANDLE, name_wide: Vec<u16>) -> Self {
        Self {
            control_handle,
            name_wide,
            armed: true,
        }
    }

    fn disarm_into_name(mut self) -> Vec<u16> {
        self.armed = false;
        std::mem::take(&mut self.name_wide)
    }
}

impl Drop for TraceSessionGuard {
    fn drop(&mut self) {
        if self.armed && self.control_handle.Value != 0 {
            let mut stop_buf = build_trace_properties(self.name_wide.len());
            unsafe {
                let _ = ControlTraceW(
                    self.control_handle,
                    self.name_wide.as_ptr(),
                    stop_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
        }
    }
}

/// Fast, residue-free ETW capability probe for `ivmon capabilities`.
pub fn probe_etw_access() -> Result<(), String> {
    let name = format!("IVmon-FPS-Probe-{}", std::process::id());
    let wide = to_wide_null(&name);
    let mut props_buf = build_trace_properties(wide.len());
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };

    unsafe {
        // Pre-stop any stale probe with same PID
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE { Value: 0 },
            wide.as_ptr(),
            props_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
            EVENT_TRACE_CONTROL_STOP,
        );
        props_buf = build_trace_properties(wide.len());
        let rc = StartTraceW(
            &mut handle,
            wide.as_ptr(),
            props_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
        );
        if rc != ERROR_SUCCESS {
            return Err(format_etw_error(rc));
        }
        let _guard = TraceSessionGuard::new(handle, wide);
    }
    Ok(())
}

pub struct EtwSession {
    session_name_wide: Vec<u16>,
    control_handle: CONTROLTRACE_HANDLE,
    trace_handle: PROCESSTRACE_HANDLE,
    pub ctx: Arc<EtwSharedContext>,
    thread: Option<JoinHandle<()>>,
    stopped: bool,
}

impl EtwSession {
    pub fn start(initial_pid: u32) -> Result<Self, String> {
        let name = format!("IVmon-FPS-ETW-{}", std::process::id());
        let wide = to_wide_null(&name);
        let mut props_buf = build_trace_properties(wide.len());
        let mut control_handle = CONTROLTRACE_HANDLE { Value: 0 };

        unsafe {
            let mut rc = StartTraceW(
                &mut control_handle,
                wide.as_ptr(),
                props_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
            );
            if rc == ERROR_ALREADY_EXISTS {
                // Clean up stale session with same name and retry once
                let mut stop_buf = build_trace_properties(wide.len());
                let _ = ControlTraceW(
                    CONTROLTRACE_HANDLE { Value: 0 },
                    wide.as_ptr(),
                    stop_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                    EVENT_TRACE_CONTROL_STOP,
                );
                props_buf = build_trace_properties(wide.len());
                rc = StartTraceW(
                    &mut control_handle,
                    wide.as_ptr(),
                    props_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                );
            }
            if rc != ERROR_SUCCESS {
                return Err(format_etw_error(rc));
            }
            let wide_ptr = wide.as_ptr() as *mut u16;
            let session_guard = TraceSessionGuard::new(control_handle, wide);

            // Enable DXGI (Present + MPO Present) and D3D9 (Present) with kernel Event-ID filtering
            let rc_dxgi = enable_provider_filtered(
                control_handle,
                &GUID_DXGI,
                &[DXGI_EVENT_PRESENT_START, DXGI_EVENT_PRESENT_MPO_START],
            );
            let rc_d3d9 =
                enable_provider_filtered(control_handle, &GUID_D3D9, &[D3D9_EVENT_PRESENT_START]);

            if rc_dxgi != ERROR_SUCCESS && rc_d3d9 != ERROR_SUCCESS {
                return Err(format!(
                    "failed to enable DXGI ({}) and D3D9 ({}) ETW providers",
                    format_etw_error(rc_dxgi),
                    format_etw_error(rc_d3d9)
                ));
            }

            let ctx = EtwSharedContext::new(initial_pid);
            // Keep a raw pointer to Arc-managed EtwSharedContext (owned by both EtwSession and thread)
            let ctx_ptr = Arc::as_ptr(&ctx) as *mut c_void;

            let mut logfile: EVENT_TRACE_LOGFILEW = zeroed();
            logfile.LoggerName = wide_ptr;
            logfile.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME
                | PROCESS_TRACE_MODE_EVENT_RECORD
                | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
            logfile.Anonymous2.EventRecordCallback = Some(etw_event_record_callback);
            logfile.Context = ctx_ptr;

            let trace_handle = OpenTraceW(&mut logfile);
            if trace_handle.Value == INVALID_PROCESSTRACE_HANDLE_VAL {
                return Err("OpenTraceW failed for realtime ETW FPS session".to_string());
            }

            let thread_ctx = ctx.clone();
            let th_handle_val = trace_handle.Value;
            let thread = thread::Builder::new()
                .name("ivmon-etw-fps".to_string())
                .spawn(move || {
                    let h = PROCESSTRACE_HANDLE {
                        Value: th_handle_val,
                    };
                    let rc = ProcessTrace(&h, 1, std::ptr::null(), std::ptr::null());
                    if rc != ERROR_SUCCESS && !thread_ctx.stopping.load(Ordering::Acquire) {
                        if let Ok(mut guard) = thread_ctx.runtime_error.lock() {
                            *guard = Some(format!(
                                "ETW ProcessTrace exited unexpectedly: {}",
                                format_etw_error(rc)
                            ));
                        }
                        thread_ctx.runtime_failed.store(true, Ordering::Release);
                    }
                })
                .map_err(|e| {
                    let _ = CloseTrace(trace_handle);
                    format!("failed to spawn ETW consumer thread: {e}")
                })?;

            let wide = session_guard.disarm_into_name();
            Ok(Self {
                session_name_wide: wide,
                control_handle,
                trace_handle,
                ctx,
                thread: Some(thread),
                stopped: false,
            })
        }
    }

    /// Query kernel ETW session lost-event and lost-buffer counters.
    #[allow(dead_code)]
    pub fn query_lost_stats(&self) -> (u32, u32) {
        if self.stopped {
            return (0, 0);
        }
        let mut buf = build_trace_properties(self.session_name_wide.len());
        unsafe {
            let props_ptr = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            let rc = ControlTraceW(
                self.control_handle,
                self.session_name_wide.as_ptr(),
                props_ptr,
                EVENT_TRACE_CONTROL_QUERY,
            );
            if rc == ERROR_SUCCESS {
                let props = &*props_ptr;
                return (props.EventsLost, props.RealTimeBuffersLost);
            }
        }
        (0, 0)
    }

    /// Stop the kernel session before setting `stopping`, allowing trailing flushed events
    /// to enter the ring, then join the consumer thread and return `(EventsLost, RealTimeBuffersLost)`.
    pub fn stop_and_drain(mut self) -> (u32, u32) {
        let mut lost = (0u32, 0u32);
        if !self.stopped {
            self.stopped = true;
            let stop_ok = unsafe {
                let mut stop_buf = build_trace_properties(self.session_name_wide.len());
                let stop_ptr = stop_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
                let rc = ControlTraceW(
                    self.control_handle,
                    self.session_name_wide.as_ptr(),
                    stop_ptr,
                    EVENT_TRACE_CONTROL_STOP,
                );
                if rc == ERROR_SUCCESS {
                    let props = &*stop_ptr;
                    lost = (props.EventsLost, props.RealTimeBuffersLost);
                    true
                } else {
                    false
                }
            };
            if stop_ok {
                if let Some(th) = self.thread.take() {
                    let _ = th.join();
                }
                self.ctx.stopping.store(true, Ordering::Release);
                unsafe {
                    let _ = CloseTrace(self.trace_handle);
                }
            } else {
                // ControlTraceW failed: unblock ProcessTrace immediately via CloseTrace before join
                self.ctx.stopping.store(true, Ordering::Release);
                unsafe {
                    let _ = CloseTrace(self.trace_handle);
                }
                if let Some(th) = self.thread.take() {
                    let _ = th.join();
                }
            }
        }
        lost
    }
}

impl Drop for EtwSession {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.ctx.stopping.store(true, Ordering::Release);
        unsafe {
            let mut stop_buf = build_trace_properties(self.session_name_wide.len());
            let _ = ControlTraceW(
                self.control_handle,
                self.session_name_wide.as_ptr(),
                stop_buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                EVENT_TRACE_CONTROL_STOP,
            );
            let _ = CloseTrace(self.trace_handle);
        }
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_clear_discards_without_modifying_dropped() {
        let ring = SpscFrameRing::new();
        for i in 0..(RING_CAP + 50) {
            ring.push(i as u64, 42);
        }
        assert_eq!(ring.dropped_count(), 50);
        ring.clear();
        assert_eq!(ring.dropped_count(), 50);
        let mut drained = 0usize;
        ring.drain(|_, _| drained += 1);
        assert_eq!(drained, 0);
    }

    #[test]
    fn ring_wraparound_preserves_order_and_data() {
        let ring = SpscFrameRing::new();
        let mut next_push = 1u64;
        let mut next_expected = 1u64;
        // Exercise multiple full wrap-arounds of the 4096-slot ring
        for round in 0..10u64 {
            let batch = 1500;
            for _ in 0..batch {
                ring.push(next_push * 100, (next_push as u32) ^ 0x55);
                next_push += 1;
            }
            ring.drain(|ts, pid| {
                assert_eq!(ts, next_expected * 100, "round {round}");
                assert_eq!(pid, (next_expected as u32) ^ 0x55, "round {round}");
                next_expected += 1;
            });
        }
        assert_eq!(next_expected, next_push);
        assert_eq!(ring.dropped_count(), 0);
    }

    #[test]
    fn trace_properties_buffer_is_aligned_and_sized() {
        let buf = build_trace_properties(32);
        let ptr = buf.as_ptr() as usize;
        assert_eq!(ptr % std::mem::align_of::<EVENT_TRACE_PROPERTIES>(), 0);
        let props = unsafe { &*(buf.as_ptr() as *const EVENT_TRACE_PROPERTIES) };
        assert_eq!(props.Wnode.BufferSize as usize, buf.len() * 8);
        assert_eq!(props.MaximumBuffers, 32);
    }

    #[test]
    fn trace_session_guard_disarm_and_zero_handle_are_safe() {
        let wide = to_wide_null("IVmon-Test-Guard");
        let g1 = TraceSessionGuard::new(CONTROLTRACE_HANDLE { Value: 0 }, wide.clone());
        assert_eq!(g1.disarm_into_name(), wide);
        let g2 = TraceSessionGuard::new(CONTROLTRACE_HANDLE { Value: 0 }, wide);
        drop(g2);
    }
}
