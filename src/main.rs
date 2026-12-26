mod cli;
mod sensors;
mod storage;
mod timer;
mod update;

use crate::cli::{
    channel_mask_names, resolve_channel_mask, validate_out_file, validate_time_window, Cli,
    Commands, RecordArgs,
};
use crate::sensors::fps::{probe_capability as probe_fps_capability, FpsSensor};
use crate::sensors::log_tail::LogTailer;
use crate::sensors::nvml::NvmlSensor;
use crate::sensors::pdh::PdhGpuSensor;
use crate::sensors::proc::{
    find_all_pids_by_name, get_logical_cpu_count, get_process_ws_and_creation, get_self_memory_mb,
    get_sys_ram_avail_mb, select_best_candidate, trim_working_set, PidCandidate,
    TargetProcessHandle,
};
use crate::storage::analyze::{
    build_summary, build_summary_streaming, write_compact_csv, write_compact_csv_streaming,
    write_slice_csv_streaming, Tolerances,
};
use crate::storage::diff::{build_diff, format_diff_markdown};
use crate::storage::codec::{
    encode_samples_columnar, inspect_vmon_streaming, EventRecord, Sample, VmonData, VmonMeta,
    VmonWriter, CH_ALL, CH_CPU, CH_FPS, CH_GPU, CH_GPU_EXT, CH_RAM, CH_VRAM_PROC,
};
use crate::timer::HighResTimer;
use crate::update::{UpdateChecker, UpdateNotice};
use clap::Parser;
use serde_json::json;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{BOOL, FILETIME, SYSTEMTIME};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime};

static RUNNING: AtomicBool = AtomicBool::new(true);
static FLUSH_DONE: AtomicBool = AtomicBool::new(true);
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    RUNNING.store(false, Ordering::SeqCst);
    // On console close / logoff / shutdown, Windows terminates as soon as this handler returns,
    // so wait briefly (up to 4s under the 5s Windows hard limit) for the main thread to flush.
    if matches!(
        ctrl_type,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        for _ in 0..400 {
            if FLUSH_DONE.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    1
}

struct CtrlHandlerGuard;
impl Drop for CtrlHandlerGuard {
    fn drop(&mut self) {
        unsafe {
            SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
        }
    }
}

struct FlushDoneGuard;
impl Drop for FlushDoneGuard {
    fn drop(&mut self) {
        FLUSH_DONE.store(true, Ordering::Release);
    }
}

fn now_epoch_ms() -> i64 {
    const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
    let mut ft: FILETIME = unsafe { std::mem::zeroed() };
    unsafe { GetSystemTimeAsFileTime(&mut ft) };
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    ((ticks.saturating_sub(WINDOWS_TO_UNIX_EPOCH_100NS)) / 10_000) as i64
}

fn format_local_now(buf: &mut [u8; 23]) -> &str {
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };
    let y = st.wYear;
    let mo = st.wMonth;
    let d = st.wDay;
    let h = st.wHour;
    let mi = st.wMinute;
    let s = st.wSecond;
    let ms = st.wMilliseconds;
    buf[0] = b'0' + ((y / 1000) % 10) as u8;
    buf[1] = b'0' + ((y / 100) % 10) as u8;
    buf[2] = b'0' + ((y / 10) % 10) as u8;
    buf[3] = b'0' + (y % 10) as u8;
    buf[4] = b'-';
    buf[5] = b'0' + ((mo / 10) % 10) as u8;
    buf[6] = b'0' + (mo % 10) as u8;
    buf[7] = b'-';
    buf[8] = b'0' + ((d / 10) % 10) as u8;
    buf[9] = b'0' + (d % 10) as u8;
    buf[10] = b' ';
    buf[11] = b'0' + ((h / 10) % 10) as u8;
    buf[12] = b'0' + (h % 10) as u8;
    buf[13] = b':';
    buf[14] = b'0' + ((mi / 10) % 10) as u8;
    buf[15] = b'0' + (mi % 10) as u8;
    buf[16] = b':';
    buf[17] = b'0' + ((s / 10) % 10) as u8;
    buf[18] = b'0' + (s % 10) as u8;
    buf[19] = b'.';
    buf[20] = b'0' + ((ms / 100) % 10) as u8;
    buf[21] = b'0' + ((ms / 10) % 10) as u8;
    buf[22] = b'0' + (ms % 10) as u8;
    unsafe { std::str::from_utf8_unchecked(buf) }
}

fn path_to_wide_z(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[inline]
fn stop_file_exists(stop_file_w: Option<&[u16]>) -> bool {
    stop_file_w
        .map(|w| {
            let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
            attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        })
        .unwrap_or(false)
}

/// Sleep until `deadline`, waking within <=200ms if Ctrl+C/signal or `--stop-file` triggers.
fn sleep_interruptible(
    timer: &HighResTimer,
    deadline: Instant,
    stop_file_w: Option<&[u16]>,
) -> bool {
    const SLICE: Duration = Duration::from_millis(200);
    loop {
        if !RUNNING.load(Ordering::SeqCst) || stop_file_exists(stop_file_w) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let target = deadline.min(now + SLICE);
        timer.sleep_until(target);
    }
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {:?}: {e}", parent))?;
        }
    }
    Ok(())
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{}.{}.tmp", std::process::id(), seq));
    PathBuf::from(os)
}

/// Write to a unique sibling temp file and atomically replace `path` so failed/interrupted writes never leave truncated files.
fn write_via_temp<T, F>(path: &Path, f: F) -> Result<T, String>
where
    F: FnOnce(&Path) -> Result<T, String>,
{
    let tmp = temp_sibling_path(path);
    match f(&tmp) {
        Ok(val) => {
            if let Err(e) = std::fs::rename(&tmp, path) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("failed to finalize {:?}: {e}", path));
            }
            Ok(val)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn write_bytes_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    write_via_temp(path, |tmp| {
        let mut f =
            File::create(tmp).map_err(|e| format!("failed to write {:?}: {e}", path))?;
        f.write_all(data)
            .and_then(|_| f.flush())
            .map_err(|e| format!("failed to write {:?}: {e}", path))
    })
}

fn pick_best_pid(cands: &[u32], vram_map: &HashMap<u32, u32>) -> Option<PidCandidate> {
    let mut pid_cands = Vec::with_capacity(cands.len());
    for &pid in cands {
        let (ram_ws_mb, creation_100ns) = get_process_ws_and_creation(pid).unwrap_or((0, 0));
        let local_vram_mb = vram_map.get(&pid).copied().unwrap_or(0);
        pid_cands.push(PidCandidate {
            pid,
            local_vram_mb,
            ram_ws_mb,
            creation_100ns,
        });
    }
    select_best_candidate(&pid_cands)
}

fn format_event_json(event: &str, payload: serde_json::Value) -> String {
    let mut obj = match payload {
        serde_json::Value::Object(m) => m,
        other => {
            let mut m = serde_json::Map::new();
            m.insert("data".to_string(), other);
            m
        }
    };
    let mut ts_buf = [0u8; 23];
    obj.insert("event".to_string(), json!(event));
    obj.insert("ts".to_string(), json!(format_local_now(&mut ts_buf)));
    serde_json::to_string(&serde_json::Value::Object(obj)).unwrap_or_else(|_| {
        format!("{{\"event\":\"{event}\"}}")
    })
}

fn emit_event(json_mode: bool, event: &str, payload: serde_json::Value) {
    if json_mode {
        let line = format_event_json(event, payload);
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        let _ = writeln!(handle, "{line}");
        let _ = handle.flush();
    } else {
        eprintln!("[ivmon] {event}: {payload}");
    }
}

fn with_suffix(prefix: &PathBuf, suffix: &str) -> PathBuf {
    let mut os = prefix.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn attach_update_field(val: &mut serde_json::Value, notice: Option<UpdateNotice>) {
    if let (Some(n), Some(obj)) = (notice, val.as_object_mut()) {
        obj.insert("update_available".to_string(), json!(n));
    }
}

fn resolve_update_notice(
    signal_exit: bool,
    no_update_check: bool,
    checker: &mut UpdateChecker,
) -> Option<UpdateNotice> {
    if signal_exit && !no_update_check {
        UpdateChecker::check_cached_only()
    } else {
        checker.finish(Duration::from_millis(300))
    }
}

fn cmd_capabilities(checker: &mut UpdateChecker) -> Result<(), String> {
    let nvml = NvmlSensor::try_init(0);
    let pdh = PdhGpuSensor::try_init();
    let fps_cap = probe_fps_capability();
    let (ws_mb, pm_mb) = get_self_memory_mb();
    let mut cap = json!({
        "tool": "ivmon",
        "version": env!("CARGO_PKG_VERSION"),
        "logical_cpus": get_logical_cpu_count(),
        "sys_ram_avail_mb": get_sys_ram_avail_mb(),
        "self_mem_ws_mb": (ws_mb * 10.0).round() / 10.0,
        "self_mem_private_mb": (pm_mb * 10.0).round() / 10.0,
        "nvml": {
            "available": nvml.is_some(),
            "gpu_name": nvml.as_ref().map(|n| n.gpu_name.clone()),
            "card_total_mb": nvml.as_ref().map(|n| n.card_total_mb).unwrap_or(0),
        },
        "pdh_gpu": {
            "available": pdh.is_some(),
            "default_luid": pdh.as_ref().map(|p| p.luid_filter.clone()),
        },
        "fps_etw": fps_cap,
        "channels": ["gpu", "gpu_ext", "vram_proc", "ram", "cpu", "fps"],
        "profiles": ["full", "vram", "lite"],
        "log_presets": ["vodka"],
        "hz_range": [0.5, 20.0],
        "default_hz": 10.0,
        "format": "vmon-v1 (columnar delta + zigzag-varint + zstd)"
    });
    attach_update_field(&mut cap, checker.finish(Duration::from_millis(300)));
    let txt = serde_json::to_string_pretty(&cap).map_err(|e| e.to_string())?;
    println!("{txt}");
    Ok(())
}

fn cmd_bench(samples: usize, no_update_check: bool) -> Result<(), String> {
    let samples = samples.clamp(10, 100_000);
    let nvml = NvmlSensor::try_init(0);
    let mut pdh = PdhGpuSensor::try_init();
    let mut self_proc = TargetProcessHandle::open(std::process::id());
    let mut fps_sensor = FpsSensor::try_start(Some(std::process::id()), false).ok();
    trim_working_set();

    let t0 = Instant::now();
    let mut collected = Vec::with_capacity(samples);
    let mut nvml_us = 0u128;
    let mut pdh_us = 0u128;
    let mut proc_us = 0u128;
    let mut fps_us = 0u128;

    for i in 0..samples {
        let mut s = Sample {
            t_ms: (i as u64) * 100,
            dt_ms: if i == 0 { 0 } else { 100 },
            ..Default::default()
        };
        if let Some(n) = &nvml {
            let a = Instant::now();
            let ns = n.poll(true, false);
            nvml_us += a.elapsed().as_micros();
            s.card_used_mb = ns.card_used_mb;
            s.gpu_util_pct = ns.gpu_util_pct.min(u8::MAX as u32) as u8;
            s.mem_util_pct = ns.mem_util_pct.min(u8::MAX as u32) as u8;
            s.temp_c = ns.temp_c.min(u16::MAX as u32) as u16;
            s.power_dw = ns.power_dw.min(u16::MAX as u32) as u16;
            s.gpu_clock_mhz = ns.gpu_clock_mhz.min(u16::MAX as u32) as u16;
            s.throttle_mask = ns.throttle_mask;
            s.pcie_tx_kb = ns.pcie_tx_kb;
            s.pcie_rx_kb = ns.pcie_rx_kb;
        }
        if let Some(p) = &mut pdh {
            let a = Instant::now();
            let ps = p.poll(Some(std::process::id()), i % 10 == 0);
            pdh_us += a.elapsed().as_micros();
            s.adapter_ded_mb = ps.adapter_ded_mb;
            s.target_local_mb = ps.target_local_mb;
            s.target_shared_mb = ps.target_shared_mb;
            s.other_local_mb = ps.other_local_mb;
            s.other_shared_mb = ps.other_shared_mb;
        }
        if let Some(sp) = &mut self_proc {
            let a = Instant::now();
            let pr = sp.poll(true, true, i % 10 == 0);
            proc_us += a.elapsed().as_micros();
            s.sys_ram_avail_mb = pr.sys_ram_avail_mb;
            s.target_ram_ws_mb = pr.target_ram_ws_mb;
            s.target_ram_pm_mb = pr.target_ram_pm_mb;
            s.target_handles = pr.target_handles;
            s.target_cpu_dpct = pr.target_cpu_dpct.min(u16::MAX as u32) as u16;
        }
        if let Some(f) = &mut fps_sensor {
            let a = Instant::now();
            let fs = f.poll();
            fps_us += a.elapsed().as_micros();
            s.fps_dfps = fs.fps_dfps;
            s.frame_ms_avg_d = fs.frame_ms_avg_d;
            s.frame_ms_max_d = fs.frame_ms_max_d;
            s.present_count = fs.present_count.min(u16::MAX as u32) as u16;
        }
        collected.push(s);
    }
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Benchmark real columnar delta+zigzag-varint+zstd encoding with reusable bounded-window Compressor
    let enc_t0 = Instant::now();
    let mut raw_bytes = Vec::with_capacity(samples * 16);
    encode_samples_columnar(&collected, CH_ALL, &mut raw_bytes);
    let compressed_bytes = zstd::bulk::Compressor::new(6)
        .and_then(|mut c| {
            let _ = c.set_parameter(zstd::zstd_safe::CParameter::WindowLog(15));
            c.compress(&raw_bytes)
        })
        .map(|v| v.len())
        .unwrap_or(0);
    let enc_ms = enc_t0.elapsed().as_secs_f64() * 1000.0;

    let (ws_mb, pm_mb) = get_self_memory_mb();
    let avg_ms = total_ms / samples as f64;
    let mut res = json!({
        "samples": samples,
        "avg_total_ms": (avg_ms * 1000.0).round() / 1000.0,
        "avg_nvml_ms": ((nvml_us as f64 / samples as f64 / 1000.0) * 1000.0).round() / 1000.0,
        "avg_pdh_ms": ((pdh_us as f64 / samples as f64 / 1000.0) * 1000.0).round() / 1000.0,
        "avg_proc_ms": ((proc_us as f64 / samples as f64 / 1000.0) * 1000.0).round() / 1000.0,
        "avg_fps_poll_ms": ((fps_us as f64 / samples as f64 / 1000.0) * 1000.0).round() / 1000.0,
        "fps_etw_active": fps_sensor.is_some(),
        "encode_block_ms": (enc_ms * 100.0).round() / 100.0,
        "compressed_bytes": compressed_bytes,
        "bytes_per_sample_est": ((compressed_bytes as f64 / samples as f64) * 100.0).round() / 100.0,
        "self_mem_ws_mb": (ws_mb * 10.0).round() / 10.0,
        "self_mem_private_mb": (pm_mb * 10.0).round() / 10.0,
        "est_10hz_total_cpu_pct": ((avg_ms / 100.0 / get_logical_cpu_count() as f64 * 100.0) * 1000.0).round() / 1000.0
    });
    // Run update check strictly after benchmark metrics are captured so it has 0 impact on measurements
    let mut checker = UpdateChecker::start(no_update_check);
    attach_update_field(&mut res, checker.finish(Duration::from_millis(300)));
    let txt = serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?;
    println!("{txt}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn on_target_bound(
    pid: u32,
    now: Instant,
    rs: Instant,
    meta: &mut VmonMeta,
    event_buf: &mut Vec<EventRecord>,
    pdh: &mut Option<PdhGpuSensor>,
    fps_sensor: &mut Option<FpsSensor>,
    luid_resolved: &mut bool,
    luid_retry_until: &mut Option<Instant>,
) {
    meta.target_pid = Some(pid);
    *luid_resolved = false;
    *luid_retry_until = if pdh.is_some() {
        Some(now + Duration::from_secs(20))
    } else {
        None
    };
    event_buf.push(EventRecord {
        t_ms: now.duration_since(rs).as_millis() as u64,
        kind: "pid".to_string(),
        data: pid.to_string(),
    });
    if let Some(ref mut p) = pdh {
        if p.resolve_luid(Some(pid)) {
            meta.luid = Some(p.luid_filter.clone());
            *luid_resolved = true;
        }
    }
    if let Some(ref mut f) = fps_sensor {
        f.set_target_pid(Some(pid));
    }
}

#[inline]
fn compute_timing(hz: f64, interval_ms: Option<u32>, slow_ms: u32) -> (u32, u64, u32) {
    let (ims, ius): (u32, u64) = if let Some(ms) = interval_ms {
        (ms, (ms as u64) * 1000)
    } else {
        let us = (1_000_000.0 / hz).round() as u64;
        (((us + 500) / 1000) as u32, us)
    };
    (ims, ius, slow_ms.max(ims))
}

#[inline]
fn compute_max_dur(duration_s: u64) -> Option<Duration> {
    if duration_s == 0 {
        None
    } else {
        Some(Duration::from_secs(duration_s))
    }
}

fn cmd_record(args: RecordArgs, no_update_check: bool) -> Result<(), String> {
    args.validate()?;
    let mut channel_mask = resolve_channel_mask(args.profile, &args.channels)?;
    if args.no_fps {
        channel_mask &= !CH_FPS;
    }
    let mut tol = Tolerances::default();
    if let Some(ref spec) = args.tol {
        tol.apply_overrides(spec)?;
    }

    // Validate log regexes & output directory up front before starting hardware/ETW sessions
    let mut log_tailer = if let Some(ref log_path) = args.log {
        let vodka_preset = args
            .log_preset
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("vodka"))
            .unwrap_or(false);
        let mut custom_rules = Vec::new();
        for spec in &args.log_match {
            let (tag, pat) = spec
                .split_once('=')
                .ok_or_else(|| format!("invalid --log-match '{spec}', expected tag=regex"))?;
            custom_rules.push((tag.trim().to_string(), pat.to_string()));
        }
        Some(LogTailer::new(log_path.clone(), vodka_preset, &custom_rules)?)
    } else {
        None
    };

    let vmon_path = with_suffix(&args.out, ".vmon");
    let summary_path = with_suffix(&args.out, ".summary.json");
    let compact_path = with_suffix(&args.out, ".compact.csv");
    if !args.no_vmon || !args.no_summary || !args.no_compact {
        ensure_parent_dir(&vmon_path)?;
    }

    let (interval_ms, interval_us, slow_ms) = compute_timing(args.hz, args.interval_ms, args.slow_ms);
    let interval = Duration::from_micros(interval_us);
    let zstd_level = args.zstd_level;
    let block_samples = args.block_samples;

    // Initialize sensors based on selected channels
    let nvml = if channel_mask & (CH_GPU | CH_GPU_EXT) != 0 {
        let n = NvmlSensor::try_init(args.gpu_index);
        if n.is_none() {
            channel_mask &= !(CH_GPU | CH_GPU_EXT);
        }
        n
    } else {
        None
    };

    let mut pdh = if channel_mask & CH_VRAM_PROC != 0 {
        let p = PdhGpuSensor::try_init();
        if p.is_none() {
            channel_mask &= !CH_VRAM_PROC;
        }
        p
    } else {
        None
    };

    let has_target = args.proc.is_some() || args.pid.is_some();
    let start_fps_paused = args.proc.is_some() && args.pid.is_none();

    // Independent ETW FPS sensor: record by default, explicitly report error & fall back without pausing recording
    let mut fps_sensor = if channel_mask & CH_FPS != 0 {
        match FpsSensor::try_start(args.pid, start_fps_paused) {
            Ok(sensor) => Some(sensor),
            Err(err) => {
                eprintln!("[ivmon] ERROR fps_etw init failed: {err} (falling back without fps channel)");
                emit_event(
                    args.json_events,
                    "fps_error",
                    json!({
                        "stage": "init",
                        "error": err,
                        "fallback": "continuing without fps channel"
                    }),
                );
                channel_mask &= !CH_FPS;
                None
            }
        }
    } else {
        None
    };

    RUNNING.store(true, Ordering::SeqCst);
    FLUSH_DONE.store(false, Ordering::Release);
    unsafe {
        SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
    }
    let _ctrl_guard = CtrlHandlerGuard;
    let _flush_guard = FlushDoneGuard;

    let stop_file_w: Option<Vec<u16>> = args.stop_file.as_deref().map(path_to_wide_z);

    let start_epoch_ms = now_epoch_ms();
    let mut ts_buf = [0u8; 23];
    let start_ts = format_local_now(&mut ts_buf).to_string();
    let ignore_probe_enabled = !args.no_ignore_probe;

    let timer = HighResTimer::new();

    let mut started_payload = json!({
        "target_proc": args.proc,
        "target_pid": args.pid,
        "interval_ms": interval_ms,
        "slow_ms": slow_ms,
        "high_res_timer": timer.is_high_res(),
        "channels": channel_mask_names(channel_mask),
        "vmon": if args.no_vmon { None } else { Some(vmon_path.to_string_lossy()) },
        "duration_s": args.duration
    });
    let cached_update = if no_update_check {
        None
    } else {
        UpdateChecker::check_cached_only()
    };
    attach_update_field(&mut started_payload, cached_update);
    emit_event(args.json_events, "started", started_payload);

    // Evict cold DLL init pages (nvml.dll / pdh.dll) from physical working set once before entering the 10Hz loop
    trim_working_set();
    let session_start = Instant::now();
    let max_dur = compute_max_dur(args.duration);

    let mut target_handle: Option<TargetProcessHandle> = None;
    let mut last_pid: Option<u32> = None;
    let mut seen_target = false;
    let mut exit_since: Option<Instant> = None;
    let mut record_start: Option<Instant> = None;
    let mut luid_resolved_for_target = false;
    let mut luid_retry_until: Option<Instant> = None;
    let mut max_target_local_mb = 0u32;
    let mut last_target_local_mb = 0u32;
    let mut last_target_ram_ws_mb = 0u32;
    let mut total_samples_seen = 0usize;

    let mut meta = VmonMeta {
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        start_epoch_ms,
        start_ts,
        interval_ms,
        slow_ms,
        target_proc: args.proc.clone(),
        target_pid: args.pid,
        gpu_name: nvml.as_ref().map(|n| n.gpu_name.clone()),
        card_total_mb: nvml.as_ref().map(|n| n.card_total_mb).unwrap_or(0),
        luid: pdh.as_ref().map(|p| p.luid_filter.clone()),
        zstd_level,
    };

    let mut writer: Option<VmonWriter> = None;
    let mut vmon_created = false;
    let retain_in_memory = !args.no_vmon || !args.no_summary || !args.no_compact;
    let mut block_buf: Vec<Sample> = Vec::with_capacity(if retain_in_memory {
        block_samples.min(4096)
    } else {
        0
    });
    let mut event_buf: Vec<EventRecord> = Vec::new();
    let mut vram_scratch: HashMap<u32, u32> = HashMap::new();
    let mut trimmed_after_first_flush = false;

    let mut last_top_others = String::new();
    let mut last_handles = 0u32;
    let mut last_flush = Instant::now();
    let mut last_slow: Option<Instant> = None;
    let mut last_promote_check: Option<Instant> = None;
    let mut last_cache_clear = Instant::now();
    let mut prev_t_ms: Option<u64> = None;
    let mut next_tick = Instant::now();
    let mut stop_reason = "completed";

    while RUNNING.load(Ordering::SeqCst) {
        let now = Instant::now();
        if let Some(limit) = max_dur {
            if now.duration_since(session_start) >= limit {
                stop_reason = "timeout";
                break;
            }
        }
        if stop_file_exists(stop_file_w.as_deref()) {
            stop_reason = "stop_file";
            break;
        }

        // Target lifecycle management
        if has_target {
            let alive = target_handle.as_ref().map(|h| h.is_alive()).unwrap_or(false);
            if !alive {
                target_handle = None;
                let found_pid = if let Some(pid) = args.pid {
                    TargetProcessHandle::open(pid).map(|h| {
                        let p = h.pid;
                        target_handle = Some(h);
                        p
                    })
                } else if let Some(ref pname) = args.proc {
                    let cands = find_all_pids_by_name(pname);
                    if cands.is_empty() {
                        None
                    } else if cands.len() == 1 {
                        TargetProcessHandle::open(cands[0]).map(|h| {
                            target_handle = Some(h);
                            cands[0]
                        })
                    } else {
                        let vram_map = pdh
                            .as_mut()
                            .map(|p| p.snapshot_pid_local_vram_mb())
                            .unwrap_or_default();
                        pick_best_pid(&cands, &vram_map).and_then(|cand| {
                            TargetProcessHandle::open(cand.pid).map(|h| {
                                target_handle = Some(h);
                                cand.pid
                            })
                        })
                    }
                } else {
                    None
                };

                if let Some(pid) = found_pid {
                    exit_since = None;
                    let rs = *record_start.get_or_insert(now);
                    if !seen_target {
                        seen_target = true;
                        emit_event(
                            args.json_events,
                            "target_detected",
                            json!({ "pid": pid, "proc": args.proc }),
                        );
                    } else if last_pid != Some(pid) {
                        let old_pid = last_pid;
                        emit_event(
                            args.json_events,
                            "target_rebound",
                            json!({
                                "old_pid": old_pid,
                                "new_pid": pid,
                                "proc": args.proc,
                                "reason": "exited"
                            }),
                        );
                    }
                    last_pid = Some(pid);
                    on_target_bound(
                        pid,
                        now,
                        rs,
                        &mut meta,
                        &mut event_buf,
                        &mut pdh,
                        &mut fps_sensor,
                        &mut luid_resolved_for_target,
                        &mut luid_retry_until,
                    );
                } else {
                    if !seen_target {
                        if args.no_wait {
                            stop_reason = "target_not_found";
                            break;
                        }
                    } else {
                        let since = *exit_since.get_or_insert(now);
                        if now.duration_since(since).as_millis() as u64 >= args.exit_grace_ms {
                            let probe_elapsed_ms = record_start
                                .map(|rs| now.duration_since(rs).as_millis() as u64)
                                .unwrap_or(0);
                            if ignore_probe_enabled
                                && args.pid.is_none()
                                && probe_elapsed_ms < 5000
                                && max_target_local_mb < 100
                            {
                                emit_event(
                                    args.json_events,
                                    "probe_ignored",
                                    json!({
                                        "pid": last_pid,
                                        "samples": total_samples_seen,
                                        "elapsed_ms": probe_elapsed_ms,
                                        "max_local_mb": max_target_local_mb
                                    }),
                                );
                                seen_target = false;
                                exit_since = None;
                                record_start = None;
                                last_pid = None;
                                meta.target_pid = None;
                                luid_resolved_for_target = false;
                                luid_retry_until = None;
                                max_target_local_mb = 0;
                                last_target_local_mb = 0;
                                last_target_ram_ws_mb = 0;
                                total_samples_seen = 0;
                                prev_t_ms = None;
                                last_top_others.clear();
                                last_handles = 0;
                                block_buf.clear();
                                event_buf.clear();
                                writer = None;
                                if vmon_created {
                                    let _ = std::fs::remove_file(&vmon_path);
                                    vmon_created = false;
                                }
                                trimmed_after_first_flush = false;
                                last_promote_check = None;
                                last_flush = now;
                                if let Some(ref mut f) = fps_sensor {
                                    f.pause_and_reset_session();
                                }
                            } else {
                                stop_reason = "target_exited";
                                break;
                            }
                        }
                    }
                    // Sleep 500ms while waiting for target process to avoid snapshot churn
                    let wait_ms = interval_ms.max(500) as u64;
                    let _ = sleep_interruptible(
                        &timer,
                        Instant::now() + Duration::from_millis(wait_ms),
                        stop_file_w.as_deref(),
                    );
                    next_tick = Instant::now();
                    continue;
                }
            }
        }

        // Anchor recording clock at first active sample (eliminates wait-for-target event timestamp shift)
        let rs = *record_start.get_or_insert(now);

        // Lazy-open .vmon writer once we have real target/LUID info
        if !args.no_vmon && writer.is_none() {
            meta.start_epoch_ms = now_epoch_ms();
            let mut ts_buf = [0u8; 23];
            meta.start_ts = format_local_now(&mut ts_buf).to_string();
            writer = Some(
                VmonWriter::create(&vmon_path, channel_mask, &meta, zstd_level)
                    .map_err(|e| format!("failed to create {:?}: {e}", vmon_path))?,
            );
            vmon_created = true;
            last_flush = now;
        }

        let is_slow_tick = last_slow.is_none_or(|t| now.duration_since(t).as_millis() as u32 >= slow_ms);
        if is_slow_tick {
            last_slow = Some(now);
        }

        // Slow-tick: auto-promote from a 0-VRAM stub/wrapper parent to the real same-name GPU child
        // Backoff from slow_ms during the first 60s to 15s thereafter to avoid low-VRAM probe churn.
        let promote_interval_ms = if now.duration_since(rs).as_secs() < 60 {
            slow_ms as u64
        } else {
            15_000
        };
        if is_slow_tick
            && args.pid.is_none()
            && last_target_local_mb < 100
            && last_promote_check
                .is_none_or(|t| now.duration_since(t).as_millis() as u64 >= promote_interval_ms)
        {
            last_promote_check = Some(now);
            if let (Some(ref pname), Some(ref th)) = (&args.proc, &target_handle) {
                let cur_pid = th.pid;
                let cands = find_all_pids_by_name(pname);
                if !cands.is_empty() && !(cands.len() == 1 && cands[0] == cur_pid) {
                    vram_scratch.clear();
                    if let Some(ref p) = pdh {
                        p.last_pid_local_vram_mb(&mut vram_scratch);
                    }
                    if let Some(best) = pick_best_pid(&cands, &vram_scratch) {
                        let vram_promote = best.local_vram_mb >= 100;
                        let ram_promote = best.local_vram_mb >= last_target_local_mb
                            && best.ram_ws_mb >= 256
                            && best.ram_ws_mb >= last_target_ram_ws_mb.saturating_mul(3);
                        if best.pid != cur_pid && (vram_promote || ram_promote) {
                            if let Some(new_handle) = TargetProcessHandle::open(best.pid) {
                                let new_pid = new_handle.pid;
                                target_handle = Some(new_handle);
                                last_pid = Some(new_pid);
                                emit_event(
                                    args.json_events,
                                    "target_rebound",
                                    json!({
                                        "old_pid": cur_pid,
                                        "new_pid": new_pid,
                                        "proc": pname,
                                        "reason": if vram_promote { "vram_promote" } else { "ram_promote" },
                                        "new_local_mb": best.local_vram_mb,
                                        "new_ram_ws_mb": best.ram_ws_mb
                                    }),
                                );
                                on_target_bound(
                                    new_pid,
                                    now,
                                    rs,
                                    &mut meta,
                                    &mut event_buf,
                                    &mut pdh,
                                    &mut fps_sensor,
                                    &mut luid_resolved_for_target,
                                    &mut luid_retry_until,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Slow-tick: retry LUID resolution up to 20s after target bind (heavy DX12 games allocate VRAM 2-10s in)
        if is_slow_tick && has_target && !luid_resolved_for_target {
            if luid_retry_until.map(|u| now <= u).unwrap_or(false) {
                if let (Some(ref mut p), Some(ref th)) = (&mut pdh, &target_handle) {
                    if p.resolve_luid(Some(th.pid)) {
                        meta.luid = Some(p.luid_filter.clone());
                        luid_resolved_for_target = true;
                    }
                }
            }
        }

        if now.duration_since(last_cache_clear).as_secs() >= 30 {
            if let Some(ref mut p) = pdh {
                p.clear_name_cache();
            }
            last_cache_clear = now;
        }

        let t_ms = now.duration_since(rs).as_millis() as u64;
        let dt_ms = match prev_t_ms {
            Some(prev) => t_ms.saturating_sub(prev).min(u32::MAX as u64) as u32,
            None => 0,
        };
        prev_t_ms = Some(t_ms);

        let mut sample = Sample {
            t_ms,
            dt_ms,
            ..Default::default()
        };

        // 1. NVML (PCIE throughput excluded from fast tick as NVML blocks ~40ms/call)
        if let Some(ref n) = nvml {
            let ns = n.poll(channel_mask & CH_GPU_EXT != 0, false);
            sample.card_used_mb = ns.card_used_mb;
            sample.gpu_util_pct = ns.gpu_util_pct.min(u8::MAX as u32) as u8;
            sample.mem_util_pct = ns.mem_util_pct.min(u8::MAX as u32) as u8;
            sample.temp_c = ns.temp_c.min(u16::MAX as u32) as u16;
            sample.power_dw = ns.power_dw.min(u16::MAX as u32) as u16;
            sample.gpu_clock_mhz = ns.gpu_clock_mhz.min(u16::MAX as u32) as u16;
            sample.throttle_mask = ns.throttle_mask;
            sample.pcie_tx_kb = ns.pcie_tx_kb;
            sample.pcie_rx_kb = ns.pcie_rx_kb;
        }

        // 2. PDH GPU VRAM
        if let Some(ref mut p) = pdh {
            let tpid = target_handle.as_ref().map(|h| h.pid);
            let ps = p.poll(tpid, is_slow_tick);
            sample.adapter_ded_mb = ps.adapter_ded_mb;
            sample.target_local_mb = ps.target_local_mb;
            sample.target_shared_mb = ps.target_shared_mb;
            sample.other_local_mb = ps.other_local_mb;
            sample.other_shared_mb = ps.other_shared_mb;
            last_target_local_mb = ps.target_local_mb;
            if ps.target_local_mb > max_target_local_mb {
                max_target_local_mb = ps.target_local_mb;
            }
            if let Some(top) = ps.top_others {
                if top != last_top_others {
                    last_top_others = top.clone();
                    event_buf.push(EventRecord {
                        t_ms,
                        kind: "top_others".to_string(),
                        data: top,
                    });
                }
            }
        }

        // 3. Win32 RAM / CPU / Handles
        if channel_mask & (CH_RAM | CH_CPU) != 0 {
            if let Some(ref mut th) = target_handle {
                let pr = th.poll(
                    channel_mask & CH_RAM != 0,
                    channel_mask & CH_CPU != 0,
                    is_slow_tick,
                );
                sample.sys_ram_avail_mb = pr.sys_ram_avail_mb;
                sample.target_ram_ws_mb = pr.target_ram_ws_mb;
                sample.target_ram_pm_mb = pr.target_ram_pm_mb;
                last_target_ram_ws_mb = pr.target_ram_ws_mb;
                if is_slow_tick {
                    last_handles = pr.target_handles;
                }
                sample.target_handles = last_handles;
                sample.target_cpu_dpct = pr.target_cpu_dpct.min(u16::MAX as u32) as u16;
            } else if channel_mask & CH_RAM != 0 {
                sample.sys_ram_avail_mb = get_sys_ram_avail_mb();
            }
        }

        // 4. Independent ETW FPS sensor (non-blocking ring drain; runtime failure reports & degrades cleanly)
        let mut drop_fps = false;
        if let Some(ref mut f) = fps_sensor {
            if let Some(err) = f.take_runtime_error() {
                eprintln!("[ivmon] ERROR fps_etw runtime failed: {err} (continuing other channels)");
                emit_event(
                    args.json_events,
                    "fps_error",
                    json!({
                        "stage": "runtime",
                        "error": err,
                        "fallback": "continuing other channels without pausing"
                    }),
                );
                event_buf.push(EventRecord {
                    t_ms,
                    kind: "fps_error".to_string(),
                    data: err,
                });
                drop_fps = true;
            } else {
                let fs = f.poll();
                sample.fps_dfps = fs.fps_dfps;
                sample.frame_ms_avg_d = fs.frame_ms_avg_d;
                sample.frame_ms_max_d = fs.frame_ms_max_d;
                sample.present_count = fs.present_count.min(u16::MAX as u32) as u16;
                if fs.frame_ms_max_d >= 1000 {
                    event_buf.push(EventRecord {
                        t_ms,
                        kind: "fps_hitch".to_string(),
                        data: format!("{:.1}ms", fs.frame_ms_max_d as f64 / 10.0),
                    });
                }
            }
        }
        if drop_fps {
            fps_sensor = None;
        }

        // 5. Optional Log Tailer (on slow tick)
        if is_slow_tick {
            if let Some(ref mut tailer) = log_tailer {
                for (tag, line) in tailer.poll() {
                    event_buf.push(EventRecord {
                        t_ms,
                        kind: tag,
                        data: line,
                    });
                }
            }
        }

        total_samples_seen += 1;
        if retain_in_memory {
            block_buf.push(sample);
        } else {
            event_buf.clear();
        }

        // Periodic block flush for crash-safety
        if let Some(ref mut w) = writer {
            if block_buf.len() >= block_samples
                || now.duration_since(last_flush).as_secs() >= args.flush_sec
            {
                w.write_sample_block(&block_buf)
                    .map_err(|e| format!("write block failed: {e}"))?;
                block_buf.clear();
                if !event_buf.is_empty() {
                    w.write_event_block(&event_buf)
                        .map_err(|e| format!("write event block failed: {e}"))?;
                    event_buf.clear();
                }
                if !trimmed_after_first_flush {
                    trim_working_set();
                    trimmed_after_first_flush = true;
                }
                last_flush = now;
            }
        }

        // Drift-free high-res pacing (interruptible every <=200ms for low-Hz Ctrl+C / stop-file)
        next_tick += interval;
        let now_after = Instant::now();
        if now_after > next_tick + interval {
            next_tick = now_after;
        } else if next_tick > now_after {
            let _ = sleep_interruptible(&timer, next_tick, stop_file_w.as_deref());
        }
    }

    if stop_reason == "completed" && !RUNNING.load(Ordering::SeqCst) {
        stop_reason = "signal";
    }

    // Persist exact session-wide FPS histogram summary and stop ETW session cleanly
    if let Some(f) = fps_sensor.take() {
        if let Some(fps_sum) = f.finish_and_summarize() {
            if retain_in_memory {
                if let Ok(json_str) = serde_json::to_string(&fps_sum) {
                    event_buf.push(EventRecord {
                        t_ms: prev_t_ms.unwrap_or(0),
                        kind: "fps_session".to_string(),
                        data: json_str,
                    });
                }
            }
        }
    }

    // Final flush + write block index
    let mut final_flush_err: Option<String> = None;
    if let Some(mut w) = writer.take() {
        if !block_buf.is_empty() {
            if let Err(e) = w.write_sample_block(&block_buf) {
                final_flush_err = Some(format!("final sample block flush failed: {e}"));
            }
            block_buf.clear();
        }
        if !event_buf.is_empty() {
            if let Err(e) = w.write_event_block(&event_buf) {
                if final_flush_err.is_none() {
                    final_flush_err = Some(format!("final event block flush failed: {e}"));
                }
            }
            event_buf.clear();
        }
        if let Err(e) = w.finish() {
            if final_flush_err.is_none() {
                final_flush_err = Some(format!("failed to finalize {:?}: {e}", vmon_path));
            }
        }
    }
    if let Some(err) = final_flush_err {
        return Err(err);
    }

    let (ws_mb, pm_mb) = get_self_memory_mb();
    // Defer network update check until recording completes so WinHTTP/Schannel DLLs never enter the recording working set.
    // On signal exit (Ctrl+C / console close), skip the 300ms network wait and read cache only for instant shutdown.
    let signal_exit = !RUNNING.load(Ordering::SeqCst);
    let mut checker = UpdateChecker::start(no_update_check || signal_exit);

    let has_vmon = vmon_created && !args.no_vmon && vmon_path.exists();
    let need_summary = !args.no_summary && total_samples_seen > 0;
    let need_compact = !args.no_compact && total_samples_seen > 0;
    let need_post = need_summary || need_compact;

    let mut vmon_bytes = 0u64;
    let mut compact_stats = None;
    let mut summary_out = None;
    let update_notice;

    if !need_post {
        if has_vmon {
            vmon_bytes = std::fs::metadata(&vmon_path)
                .map_err(|e| format!("failed to stat {:?}: {e}", vmon_path))?
                .len();
        }
        update_notice = resolve_update_notice(signal_exit, no_update_check, &mut checker);
    } else if has_vmon {
        // Free recording scratch allocations before streaming post-processing
        drop(block_buf);
        drop(event_buf);
        drop(vram_scratch);
        // Streaming compact & summary directly from .vmon without full decompression into RAM
        if need_compact {
            compact_stats = Some(write_via_temp(&compact_path, |tmp| {
                write_compact_csv_streaming(&vmon_path, tmp, &tol, args.debounce)
                    .map_err(|e| e.to_string())
            })?);
        }
        if need_summary {
            let mut rep = build_summary_streaming(&vmon_path, None, None, compact_stats.clone())
                .map_err(|e| e.to_string())?;
            update_notice = resolve_update_notice(signal_exit, no_update_check, &mut checker);
            rep.update_available = update_notice.clone();
            vmon_bytes = rep.vmon_bytes;
            let json_str = serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?;
            write_bytes_atomic(&summary_path, json_str.as_bytes())?;
            summary_out = Some(rep);
        } else {
            vmon_bytes = std::fs::metadata(&vmon_path)
                .map_err(|e| format!("failed to stat {:?}: {e}", vmon_path))?
                .len();
            update_notice = resolve_update_notice(signal_exit, no_update_check, &mut checker);
        }
    } else {
        // --no-vmon in-memory mode
        let vmon_data_opt = if !block_buf.is_empty() {
            Some(VmonData {
                channel_mask,
                meta,
                samples: block_buf,
                events: event_buf,
                sample_blocks: 0,
                event_blocks: 0,
                file_bytes: 0,
            })
        } else {
            None
        };

        update_notice = resolve_update_notice(signal_exit, no_update_check, &mut checker);

        if let Some(ref data) = vmon_data_opt {
            vmon_bytes = data.file_bytes;
            if need_compact && !data.samples.is_empty() {
                compact_stats = Some(write_via_temp(&compact_path, |tmp| {
                    write_compact_csv(data, &tol, args.debounce, tmp)
                })?);
            }
            if need_summary && !data.samples.is_empty() {
                let mut rep = build_summary(data, None, None, compact_stats.clone());
                rep.update_available = update_notice.clone();
                let json_str = serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?;
                write_bytes_atomic(&summary_path, json_str.as_bytes())?;
                summary_out = Some(rep);
            }
        }
    }

    let bytes_per_sample = if let Some(ref s) = summary_out {
        s.bytes_per_sample
    } else if vmon_bytes > 0 && total_samples_seen > 0 {
        (vmon_bytes as f64 / total_samples_seen as f64 * 100.0).round() / 100.0
    } else {
        0.0
    };

    let mut done_payload = json!({
        "reason": stop_reason,
        "samples": total_samples_seen,
        "vmon": if has_vmon { Some(vmon_path.to_string_lossy()) } else { None },
        "vmon_bytes": vmon_bytes,
        "bytes_per_sample": bytes_per_sample,
        "summary": if summary_out.is_some() { Some(summary_path.to_string_lossy()) } else { None },
        "compact": if compact_stats.is_some() { Some(compact_path.to_string_lossy()) } else { None },
        "compact_segments": compact_stats.as_ref().map(|c| c.compact_segments),
        "row_reduction_pct": compact_stats.as_ref().map(|c| c.row_reduction_pct),
        "self_mem_ws_mb": (ws_mb * 10.0).round() / 10.0,
        "self_mem_private_mb": (pm_mb * 10.0).round() / 10.0
    });
    if !args.json_events {
        if let Some(ref n) = update_notice {
            eprintln!("[ivmon] UPDATE AVAILABLE: {}", n.message);
        }
    }
    attach_update_field(&mut done_payload, update_notice);
    emit_event(args.json_events, "done", done_payload);

    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let no_update_check = cli.no_update_check;
    let json_events = matches!(&cli.command, Commands::Record(r) if r.json_events);
    let res: Result<(), String> = match cli.command {
        Commands::Capabilities => {
            let mut checker = UpdateChecker::start(no_update_check);
            cmd_capabilities(&mut checker)
        }
        Commands::Bench { samples } => cmd_bench(samples, no_update_check),
        Commands::Record(args) => cmd_record(args, no_update_check),
        Commands::Summary(args) => (|| -> Result<(), String> {
            validate_time_window(args.from, args.to)?;
            if let Some(ref out) = args.out {
                validate_out_file(out)?;
                ensure_parent_dir(out)?;
            }
            let mut checker = UpdateChecker::start(no_update_check);
            let mut rep = build_summary_streaming(&args.file, args.from, args.to, None)
                .map_err(|e| e.to_string())?;
            rep.update_available = checker.finish(Duration::from_millis(300));
            let txt = serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?;
            if let Some(out) = args.out {
                write_bytes_atomic(&out, txt.as_bytes())
            } else {
                println!("{txt}");
                Ok(())
            }
        })(),
        Commands::Diff {
            a,
            b,
            markdown,
            from_s,
            to_s,
            out,
        } => (|| -> Result<(), String> {
            validate_time_window(from_s, to_s)?;
            if let Some(ref out_path) = out {
                validate_out_file(out_path)?;
                ensure_parent_dir(out_path)?;
            }
            let mut checker = UpdateChecker::start(no_update_check);
            let sum_a = build_summary_streaming(&a, from_s, to_s, None)
                .map_err(|e| format!("failed to read {:?}: {e}", a))?;
            let sum_b = build_summary_streaming(&b, from_s, to_s, None)
                .map_err(|e| format!("failed to read {:?}: {e}", b))?;
            let mut label_a = a
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| a.to_string_lossy().into_owned());
            let mut label_b = b
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| b.to_string_lossy().into_owned());
            if label_a == label_b && a != b {
                label_a = a.to_string_lossy().into_owned();
                label_b = b.to_string_lossy().into_owned();
            }
            let diff = build_diff(&sum_a, &sum_b, &label_a, &label_b);
            let txt = if markdown {
                if let Some(n) = checker.finish(Duration::from_millis(300)) {
                    eprintln!("[ivmon] UPDATE AVAILABLE: {}", n.message);
                }
                format_diff_markdown(&diff)
            } else {
                let mut val = serde_json::to_value(&diff).map_err(|e| e.to_string())?;
                attach_update_field(&mut val, checker.finish(Duration::from_millis(300)));
                serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
            };
            if let Some(out_path) = out {
                write_bytes_atomic(&out_path, txt.as_bytes())
            } else {
                println!("{txt}");
                Ok(())
            }
        })(),
        Commands::Compact(args) => (|| -> Result<(), String> {
            args.validate()?;
            let mut checker = UpdateChecker::start(no_update_check);
            let mut tol = Tolerances::default();
            if let Some(ref spec) = args.tol {
                tol.apply_overrides(spec)?;
            }
            let out = args
                .out
                .unwrap_or_else(|| args.file.with_extension("compact.csv"));
            validate_out_file(&out)?;
            ensure_parent_dir(&out)?;
            let stats = write_via_temp(&out, |tmp| {
                write_compact_csv_streaming(&args.file, tmp, &tol, args.debounce)
                    .map_err(|e| e.to_string())
            })?;
            let mut payload = json!({
                "compact_csv": out.to_string_lossy(),
                "stats": stats
            });
            attach_update_field(&mut payload, checker.finish(Duration::from_millis(300)));
            let txt = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
            println!("{txt}");
            Ok(())
        })(),
        Commands::Slice(args) => (|| -> Result<(), String> {
            validate_time_window(args.from, args.to)?;
            if let Some(ref out_path) = args.out {
                validate_out_file(out_path)?;
                ensure_parent_dir(out_path)?;
            }
            let mut checker = UpdateChecker::start(no_update_check);
            let r = if let Some(out_path) = args.out {
                write_via_temp(&out_path, |tmp| {
                    File::create(tmp)
                        .and_then(|f| {
                            let mut w = BufWriter::with_capacity(64 * 1024, f);
                            let n =
                                write_slice_csv_streaming(&args.file, &mut w, args.from, args.to)?;
                            w.flush()?;
                            Ok(n)
                        })
                        .map_err(|e| e.to_string())
                })
                .map(|n| {
                    eprintln!("[ivmon] exported {n} rows to {}", out_path.display());
                })
            } else {
                let stdout = std::io::stdout();
                let handle = stdout.lock();
                let mut w = BufWriter::with_capacity(64 * 1024, handle);
                write_slice_csv_streaming(&args.file, &mut w, args.from, args.to)
                    .and_then(|_| w.flush())
                    .map_err(|e| e.to_string())
            };
            if let Some(n) = checker.finish(Duration::from_millis(300)) {
                eprintln!("[ivmon] UPDATE AVAILABLE: {}", n.message);
            }
            r
        })(),
        Commands::Inspect { file } => {
            let mut checker = UpdateChecker::start(no_update_check);
            inspect_vmon_streaming(&file)
                .map_err(|e| e.to_string())
                .map(|d| {
                    let bps = if d.sample_count == 0 {
                        0.0
                    } else {
                        (d.file_bytes as f64 / d.sample_count as f64 * 100.0).round() / 100.0
                    };
                    let dur_s = d.duration_ms as f64 / 1000.0;
                    let mut info = json!({
                        "file": file.to_string_lossy(),
                        "file_bytes": d.file_bytes,
                        "samples": d.sample_count,
                        "duration_s": (dur_s * 10.0).round() / 10.0,
                        "bytes_per_sample": bps,
                        "blocks": d.block_count,
                        "events_total": d.event_count,
                        "meta": d.meta
                    });
                    attach_update_field(&mut info, checker.finish(Duration::from_millis(300)));
                    serde_json::to_string_pretty(&info)
                        .map_err(|e| e.to_string())
                        .map(|txt| println!("{txt}"))
                })
                .and_then(|r| r)
        }
    };

    if let Err(e) = res {
        if json_events {
            emit_event(true, "error", json!({ "error": e }));
        }
        eprintln!("[ivmon] ERROR: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_suffix_preserves_dots_in_prefix() {
        let p = PathBuf::from(r"D:\runs\app.v1.2");
        assert_eq!(with_suffix(&p, ".vmon"), PathBuf::from(r"D:\runs\app.v1.2.vmon"));
        assert_eq!(
            with_suffix(&p, ".summary.json"),
            PathBuf::from(r"D:\runs\app.v1.2.summary.json")
        );
    }

    #[test]
    fn format_local_now_produces_fixed_timestamp_format() {
        let mut buf = [0u8; 23];
        let s = format_local_now(&mut buf);
        assert_eq!(s.len(), 23);
        let b = s.as_bytes();
        assert_eq!(b[4], b'-');
        assert_eq!(b[7], b'-');
        assert_eq!(b[10], b' ');
        assert_eq!(b[13], b':');
        assert_eq!(b[16], b':');
        assert_eq!(b[19], b'.');
        assert!(b.iter().enumerate().all(|(i, &c)| {
            matches!(i, 4 | 7 | 10 | 13 | 16 | 19) || c.is_ascii_digit()
        }));
    }

    #[test]
    fn format_event_json_is_single_line_ndjson_with_required_fields() {
        let line = format_event_json("error", json!({ "error": "line1\nline2" }));
        assert!(!line.contains('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["event"], "error");
        assert_eq!(parsed["error"], "line1\nline2");
        assert_eq!(parsed["ts"].as_str().map(str::len), Some(23));
    }

    #[test]
    fn attach_update_field_inserts_only_when_present() {
        let mut obj = json!({ "tool": "ivmon" });
        attach_update_field(&mut obj, None);
        assert!(obj.get("update_available").is_none());

        let notice = UpdateNotice {
            current: "0.3.0".to_string(),
            latest: "0.3.1".to_string(),
            release_url: "https://cnb.cool/Number4444/IVmon/-/releases/tag/v0.3.1".to_string(),
            download_url: "https://cnb.cool/Number4444/IVmon/-/releases/latest/download/ivmon.exe"
                .to_string(),
            message: "New release".to_string(),
        };
        attach_update_field(&mut obj, Some(notice));
        assert_eq!(obj["update_available"]["latest"], "0.3.1");
    }

    #[test]
    fn write_bytes_atomic_and_write_via_temp_are_crash_safe() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("ivmon_atomic_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("summary.json");

        write_bytes_atomic(&target, b"{\"v\":1}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}");

        // Failing closure must preserve previous file and leave zero .tmp files behind
        let err = write_via_temp(&target, |tmp| {
            std::fs::write(tmp, b"partial").unwrap();
            Err::<(), String>("simulated failure".to_string())
        });
        assert!(err.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}");

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_file_exists_ignores_directories_and_detects_files() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("ivmon_stop_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_w = path_to_wide_z(&dir);
        assert!(!stop_file_exists(Some(&dir_w)));

        let sf = dir.join("stop.flag");
        std::fs::write(&sf, b"").unwrap();
        let sf_w = path_to_wide_z(&sf);
        assert!(stop_file_exists(Some(&sf_w)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_timing_and_duration_cover_20hz_and_unlimited_mode() {
        assert_eq!(compute_timing(20.0, None, 1000), (50, 50_000, 1000));
        assert_eq!(compute_timing(10.0, None, 1000), (100, 100_000, 1000));
        assert_eq!(compute_timing(0.5, None, 1000), (2000, 2_000_000, 2000));
        assert_eq!(compute_timing(15.0, None, 500), (67, 66_667, 500));
        assert_eq!(compute_timing(10.0, Some(50), 25), (50, 50_000, 50));

        assert_eq!(compute_max_dur(0), None);
        assert_eq!(compute_max_dur(3600), Some(Duration::from_secs(3600)));
    }
}
