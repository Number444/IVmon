use crate::sensors::fps::FpsSessionSummary;
use crate::sensors::nvml::decode_throttle_reasons;
use crate::storage::codec::{
    Sample, VmonData, CH_CPU, CH_FPS, CH_GPU, CH_GPU_EXT, CH_RAM, CH_VRAM_PROC,
};
use crate::update::UpdateNotice;
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tolerances {
    pub vram_mb: f64,
    pub shared_mb: f64,
    pub card_mb: f64,
    pub gpu_pct: f64,
    pub ram_mb: f64,
    pub sysfree_mb: f64,
    pub other_mb: f64,
    pub cpu_pct: f64,
    pub fps: f64,
}

impl Default for Tolerances {
    fn default() -> Self {
        Self {
            vram_mb: 48.0,
            shared_mb: 48.0,
            card_mb: 64.0,
            gpu_pct: 10.0,
            ram_mb: 256.0,
            sysfree_mb: 256.0,
            other_mb: 256.0,
            cpu_pct: 12.0,
            fps: 6.0,
        }
    }
}

impl Tolerances {
    pub fn apply_overrides(&mut self, spec: &str) -> Result<(), String> {
        for part in spec.split(',').filter(|s| !s.trim().is_empty()) {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("invalid tolerance '{part}', expected key=value"))?;
            let val: f64 = v
                .trim()
                .parse()
                .map_err(|_| format!("invalid number in '{part}'"))?;
            match k.trim().to_ascii_lowercase().as_str() {
                "vram" | "target_local" => self.vram_mb = val,
                "shared" | "target_shared" => self.shared_mb = val,
                "card" | "card_used" => self.card_mb = val,
                "gpu" | "gpu_util" => self.gpu_pct = val,
                "ram" | "ws" => self.ram_mb = val,
                "sysfree" | "sys_ram" => self.sysfree_mb = val,
                "other" | "other_local" => self.other_mb = val,
                "cpu" => self.cpu_pct = val,
                "fps" => self.fps = val,
                other => return Err(format!("unknown tolerance key '{other}'")),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricStats {
    pub min: f64,
    pub p10: f64,
    pub med: f64,
    pub avg: f64,
    pub p90: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompactStats {
    pub raw_samples: usize,
    pub compact_segments: usize,
    pub steady_segments: usize,
    pub steady_samples_pct: f64,
    pub row_reduction_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SummaryReport {
    pub tool_version: String,
    pub start_ts: String,
    pub end_ts: String,
    pub duration_s: f64,
    pub interval_ms: u32,
    pub actual_hz: f64,
    pub target_proc: Option<String>,
    pub gpu_name: Option<String>,
    pub card_total_mb: u32,
    pub samples: usize,
    pub vmon_bytes: u64,
    pub bytes_per_sample: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<FpsSessionSummary>,
    pub metrics: BTreeMap<String, MetricStats>,
    pub throttle_pct: BTreeMap<String, f64>,
    pub session_drift: BTreeMap<String, f64>,
    pub event_counts: BTreeMap<String, usize>,
    pub compact: Option<CompactStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_available: Option<UpdateNotice>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn compute_stats_in_place(vals: &mut Vec<f64>) -> Option<MetricStats> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = vals.len();
    let sum: f64 = vals.iter().sum();
    let p = |q: f64| -> f64 {
        let idx = ((n - 1) as f64 * q).floor() as usize;
        vals[idx.min(n - 1)]
    };
    let med = if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) * 0.5
    };
    Some(MetricStats {
        min: round1(vals[0]),
        p10: round1(p(0.10)),
        med: round1(med),
        avg: round1(sum / n as f64),
        p90: round1(p(0.90)),
        max: round1(vals[n - 1]),
    })
}

pub fn format_epoch_ms(epoch_ms: i64) -> String {
    let secs = epoch_ms.div_euclid(1000);
    let ms = epoch_ms.rem_euclid(1000) as u32;
    if let Some(dt) = Local.timestamp_opt(secs, ms * 1_000_000).single() {
        dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
    } else {
        format!("{epoch_ms}")
    }
}

pub fn filter_window<'a>(
    samples: &'a [Sample],
    from_s: Option<f64>,
    to_s: Option<f64>,
) -> Vec<&'a Sample> {
    let min_ms = from_s.map(|s| (s * 1000.0) as u64).unwrap_or(0);
    let max_ms = to_s.map(|s| (s * 1000.0) as u64).unwrap_or(u64::MAX);
    samples
        .iter()
        .filter(|s| s.t_ms >= min_ms && s.t_ms <= max_ms)
        .collect()
}

pub fn build_summary(
    data: &VmonData,
    from_s: Option<f64>,
    to_s: Option<f64>,
    compact_stats: Option<CompactStats>,
) -> SummaryReport {
    let win = filter_window(&data.samples, from_s, to_s);
    let n = win.len();
    let first_t = win.first().map(|s| s.t_ms).unwrap_or(0);
    let last_t = win.last().map(|s| s.t_ms).unwrap_or(0);
    let dur_s = ((last_t.saturating_sub(first_t)) as f64 / 1000.0).max(0.0);
    let actual_hz = if dur_s > 0.05 && n > 1 {
        round1((n - 1) as f64 / dur_s)
    } else {
        0.0
    };

    let m = data.channel_mask;
    let mut metrics = BTreeMap::new();
    let mut vals_scratch: Vec<f64> = Vec::with_capacity(n);

    macro_rules! add_stat {
        ($name:expr, $closure:expr) => {
            vals_scratch.clear();
            vals_scratch.extend(win.iter().map($closure));
            if let Some(st) = compute_stats_in_place(&mut vals_scratch) {
                metrics.insert($name.to_string(), st);
            }
        };
    }

    if m & CH_GPU != 0 {
        add_stat!("card_used_mb", |s| s.card_used_mb as f64);
        add_stat!("gpu_util_pct", |s| s.gpu_util_pct as f64);
        add_stat!("mem_util_pct", |s| s.mem_util_pct as f64);
        add_stat!("temp_c", |s| s.temp_c as f64);
        add_stat!("power_w", |s| s.power_dw as f64 / 10.0);
        add_stat!("gpu_clock_mhz", |s| s.gpu_clock_mhz as f64);
    }
    if m & CH_GPU_EXT != 0 {
        add_stat!("pcie_tx_kb", |s| s.pcie_tx_kb as f64);
        add_stat!("pcie_rx_kb", |s| s.pcie_rx_kb as f64);
    }
    if m & CH_VRAM_PROC != 0 {
        add_stat!("adapter_ded_mb", |s| s.adapter_ded_mb as f64);
        add_stat!("target_local_mb", |s| s.target_local_mb as f64);
        add_stat!("target_shared_mb", |s| s.target_shared_mb as f64);
        add_stat!("other_local_mb", |s| s.other_local_mb as f64);
        add_stat!("other_shared_mb", |s| s.other_shared_mb as f64);
        if m & CH_GPU != 0 {
            add_stat!("hidden_gap_mb", |s| {
                s.card_used_mb as f64 - s.target_local_mb as f64 - s.other_local_mb as f64
            });
        }
    }
    if m & CH_RAM != 0 {
        add_stat!("sys_ram_avail_mb", |s| s.sys_ram_avail_mb as f64);
        add_stat!("target_ram_ws_mb", |s| s.target_ram_ws_mb as f64);
        add_stat!("target_ram_pm_mb", |s| s.target_ram_pm_mb as f64);
    }
    if m & CH_CPU != 0 {
        add_stat!("target_cpu_pct", |s| s.target_cpu_dpct as f64 / 10.0);
    }
    if m & CH_FPS != 0 {
        vals_scratch.clear();
        vals_scratch.extend(
            win.iter()
                .filter(|s| s.fps_dfps > 0)
                .map(|s| s.fps_dfps as f64 / 10.0),
        );
        if let Some(st) = compute_stats_in_place(&mut vals_scratch) {
            metrics.insert("fps".to_string(), st);
        }
        vals_scratch.clear();
        vals_scratch.extend(
            win.iter()
                .filter(|s| s.frame_ms_avg_d > 0)
                .map(|s| s.frame_ms_avg_d as f64 / 10.0),
        );
        if let Some(st) = compute_stats_in_place(&mut vals_scratch) {
            metrics.insert("frame_ms_avg".to_string(), st);
        }
        vals_scratch.clear();
        vals_scratch.extend(
            win.iter()
                .filter(|s| s.frame_ms_max_d > 0)
                .map(|s| s.frame_ms_max_d as f64 / 10.0),
        );
        if let Some(st) = compute_stats_in_place(&mut vals_scratch) {
            metrics.insert("frame_ms_max".to_string(), st);
        }
    }

    // Recover exact session-wide FpsSessionSummary from fps_session event when full window
    let fps_summary = if m & CH_FPS != 0 {
        let full_window = from_s.is_none() && to_s.is_none();
        if full_window {
            data.events
                .iter()
                .rev()
                .find(|ev| ev.kind == "fps_session")
                .and_then(|ev| serde_json::from_str::<FpsSessionSummary>(&ev.data).ok())
        } else {
            // Windowed offline summary: approximate from present_count & per-tick max frametime
            let total_frames: u64 = win.iter().map(|s| s.present_count as u64).sum();
            if total_frames > 0 && dur_s > 0.05 {
                let fps_avg = round1(total_frames as f64 / dur_s);
                let mut fts: Vec<f64> = win
                    .iter()
                    .filter(|s| s.frame_ms_max_d > 0)
                    .map(|s| s.frame_ms_max_d as f64 / 10.0)
                    .collect();
                fts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let p = |q: f64| -> f64 {
                    if fts.is_empty() {
                        0.0
                    } else {
                        let idx = ((fts.len() - 1) as f64 * q).floor() as usize;
                        fts[idx.min(fts.len() - 1)]
                    }
                };
                let avg_ms = if fps_avg > 0.01 { round1(1000.0 / fps_avg) } else { 0.0 };
                let p95 = round1(p(0.95));
                let p99 = round1(p(0.99));
                let max_ms = round1(*fts.last().unwrap_or(&0.0));
                Some(FpsSessionSummary {
                    total_frames,
                    fps_avg,
                    fps_p10: metrics.get("fps").map(|s| s.p10).unwrap_or(0.0),
                    fps_med: metrics.get("fps").map(|s| s.med).unwrap_or(0.0),
                    fps_1pct_low: if p99 > 0.01 { round1(1000.0 / p99) } else { 0.0 },
                    fps_0_1pct_low: if max_ms > 0.01 { round1(1000.0 / max_ms) } else { 0.0 },
                    frametime_ms_avg: avg_ms,
                    frametime_ms_p95: p95,
                    frametime_ms_p99: p99,
                    frametime_ms_max: max_ms,
                    hitches_50ms: win.iter().filter(|s| s.frame_ms_max_d >= 500).count() as u64,
                    hitches_100ms: win.iter().filter(|s| s.frame_ms_max_d >= 1000).count() as u64,
                    dropped_ring_events: 0,
                })
            } else {
                None
            }
        }
    } else {
        None
    };

    let mut throttle_pct = BTreeMap::new();
    if m & CH_GPU_EXT != 0 && n > 0 {
        let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        for s in &win {
            for r in decode_throttle_reasons(s.throttle_mask) {
                *counts.entry(r).or_insert(0) += 1;
            }
        }
        for (k, c) in counts {
            throttle_pct.insert(k.to_string(), round1((c as f64 / n as f64) * 100.0));
        }
    }

    let mut session_drift = BTreeMap::new();
    if n >= 2 {
        let active: Vec<&&Sample> = if m & CH_VRAM_PROC != 0 {
            let a: Vec<_> = win.iter().filter(|s| s.target_local_mb >= 50).collect();
            if a.len() >= 2 { a } else { win.iter().collect() }
        } else {
            win.iter().collect()
        };
        let first = active.first().unwrap();
        let last = active.last().unwrap();
        if m & CH_VRAM_PROC != 0 {
            session_drift.insert(
                "target_local_mb".to_string(),
                (last.target_local_mb as f64) - (first.target_local_mb as f64),
            );
            session_drift.insert(
                "target_shared_mb".to_string(),
                (last.target_shared_mb as f64) - (first.target_shared_mb as f64),
            );
        }
        if m & CH_RAM != 0 {
            session_drift.insert(
                "target_ram_ws_mb".to_string(),
                (last.target_ram_ws_mb as f64) - (first.target_ram_ws_mb as f64),
            );
            session_drift.insert(
                "target_handles".to_string(),
                (last.target_handles as f64) - (first.target_handles as f64),
            );
        }
    }

    let mut event_counts = BTreeMap::new();
    let min_ms = from_s.map(|s| (s * 1000.0) as u64).unwrap_or(0);
    let max_ms = to_s.map(|s| (s * 1000.0) as u64).unwrap_or(u64::MAX);
    for ev in &data.events {
        if ev.t_ms >= min_ms && ev.t_ms <= max_ms {
            *event_counts.entry(ev.kind.clone()).or_insert(0) += 1;
        }
    }

    let bytes_per_sample = if data.samples.is_empty() {
        0.0
    } else {
        (data.file_bytes as f64 / data.samples.len() as f64 * 100.0).round() / 100.0
    };

    SummaryReport {
        tool_version: data.meta.tool_version.clone(),
        start_ts: format_epoch_ms(data.meta.start_epoch_ms + first_t as i64),
        end_ts: format_epoch_ms(data.meta.start_epoch_ms + last_t as i64),
        duration_s: round1(dur_s),
        interval_ms: data.meta.interval_ms,
        actual_hz,
        target_proc: data.meta.target_proc.clone(),
        gpu_name: data.meta.gpu_name.clone(),
        card_total_mb: data.meta.card_total_mb,
        samples: n,
        vmon_bytes: data.file_bytes,
        bytes_per_sample,
        fps: fps_summary,
        metrics,
        throttle_pct,
        session_drift,
        event_counts,
        compact: compact_stats,
        update_available: None,
    }
}

fn check_deviation(anchor: &Sample, cur: &Sample, mask: u32, tol: &Tolerances) -> Vec<String> {
    let mut r = Vec::new();
    let mut chk = |lbl: &str, a: f64, c: f64, t: f64, unit: &str| {
        let d = c - a;
        if d.abs() > t {
            let sign = if d > 0.0 { "+" } else { "" };
            r.push(format!("{lbl}{sign}{:.0}{unit}", d));
        }
    };
    if mask & CH_VRAM_PROC != 0 {
        chk("vram", anchor.target_local_mb as f64, cur.target_local_mb as f64, tol.vram_mb, "MB");
        chk("shared", anchor.target_shared_mb as f64, cur.target_shared_mb as f64, tol.shared_mb, "MB");
        chk("other", anchor.other_local_mb as f64, cur.other_local_mb as f64, tol.other_mb, "MB");
    }
    if mask & CH_GPU != 0 {
        chk("card", anchor.card_used_mb as f64, cur.card_used_mb as f64, tol.card_mb, "MB");
        chk("gpu", anchor.gpu_util_pct as f64, cur.gpu_util_pct as f64, tol.gpu_pct, "%");
    }
    if mask & CH_RAM != 0 {
        chk("ram", anchor.target_ram_ws_mb as f64, cur.target_ram_ws_mb as f64, tol.ram_mb, "MB");
        chk("sysfree", anchor.sys_ram_avail_mb as f64, cur.sys_ram_avail_mb as f64, tol.sysfree_mb, "MB");
    }
    if mask & CH_CPU != 0 {
        chk("cpu", anchor.target_cpu_dpct as f64 / 10.0, cur.target_cpu_dpct as f64 / 10.0, tol.cpu_pct, "%");
    }
    if mask & CH_FPS != 0 && (anchor.fps_dfps > 0 || cur.fps_dfps > 0) {
        chk("fps", anchor.fps_dfps as f64 / 10.0, cur.fps_dfps as f64 / 10.0, tol.fps, "fps");
    }
    r
}

fn write_fmt_range<W: Write, F: Fn(&Sample) -> f64>(
    w: &mut W,
    samples: &[&Sample],
    scratch: &mut Vec<f64>,
    getter: F,
    digits: usize,
) -> std::io::Result<()> {
    scratch.clear();
    scratch.extend(samples.iter().map(|s| getter(s)));
    if scratch.is_empty() {
        return Ok(());
    }
    scratch.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = scratch.len();
    let mn = scratch[0];
    let mx = scratch[n - 1];
    let md = if n % 2 == 1 {
        scratch[n / 2]
    } else {
        (scratch[n / 2 - 1] + scratch[n / 2]) * 0.5
    };
    if digits == 0 {
        let rmn = mn.round() as i64;
        let rmx = mx.round() as i64;
        let rmd = md.round() as i64;
        if rmn == rmx {
            write!(w, "{rmd}")
        } else {
            write!(w, "{rmd} ({rmn}~{rmx})")
        }
    } else {
        let rmn = (mn * 10.0).round() as i64;
        let rmx = (mx * 10.0).round() as i64;
        if rmn == rmx {
            write!(w, "{md:.1}")
        } else {
            write!(w, "{md:.1} ({mn:.1}~{mx:.1})")
        }
    }
}

fn write_fmt_range_nonzero<W: Write, F: Fn(&Sample) -> f64>(
    w: &mut W,
    samples: &[&Sample],
    scratch: &mut Vec<f64>,
    getter: F,
    digits: usize,
) -> std::io::Result<()> {
    scratch.clear();
    scratch.extend(samples.iter().map(|s| getter(s)).filter(|&v| v > 0.0));
    if scratch.is_empty() {
        return if digits == 0 {
            w.write_all(b"0")
        } else {
            w.write_all(b"0.0")
        };
    }
    scratch.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = scratch.len();
    let mn = scratch[0];
    let mx = scratch[n - 1];
    let md = if n % 2 == 1 {
        scratch[n / 2]
    } else {
        (scratch[n / 2 - 1] + scratch[n / 2]) * 0.5
    };
    if digits == 0 {
        let rmn = mn.round() as i64;
        let rmx = mx.round() as i64;
        let rmd = md.round() as i64;
        if rmn == rmx {
            write!(w, "{rmd}")
        } else {
            write!(w, "{rmd} ({rmn}~{rmx})")
        }
    } else {
        let rmn = (mn * 10.0).round() as i64;
        let rmx = (mx * 10.0).round() as i64;
        if rmn == rmx {
            write!(w, "{md:.1}")
        } else {
            write!(w, "{md:.1} ({mn:.1}~{mx:.1})")
        }
    }
}

pub fn write_compact_csv(
    data: &VmonData,
    tol: &Tolerances,
    debounce: usize,
    out_path: &Path,
) -> Result<CompactStats, String> {
    let file = File::create(out_path).map_err(|e| format!("create compact csv failed: {e}"))?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    let has_fps = data.channel_mask & CH_FPS != 0;
    if has_fps {
        writeln!(
            w,
            "kind,start_s,end_s,duration_s,samples,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,gpu_util_pct,temp_c,power_w,gpu_clock_mhz,target_ram_ws_mb,sys_ram_avail_mb,target_cpu_pct,vram_drift_mb,fps,frame_ms_max,top_others,trigger_reason"
        )
        .map_err(|e| e.to_string())?;
    } else {
        writeln!(
            w,
            "kind,start_s,end_s,duration_s,samples,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,gpu_util_pct,temp_c,power_w,gpu_clock_mhz,target_ram_ws_mb,sys_ram_avail_mb,target_cpu_pct,vram_drift_mb,top_others,trigger_reason"
        )
        .map_err(|e| e.to_string())?;
    }

    let samples = &data.samples;
    if samples.is_empty() {
        return Ok(CompactStats {
            raw_samples: 0,
            compact_segments: 0,
            steady_segments: 0,
            steady_samples_pct: 0.0,
            row_reduction_pct: 0.0,
        });
    }

    let min_steady = ((2000 / data.meta.interval_ms.max(1)) as usize).max(5);
    let debounce = debounce.max(1);
    let mut seg: Vec<&Sample> = Vec::new();
    let mut anchor = &samples[0];
    let mut pending_reason = "start".to_string();
    let mut streak = 0usize;

    let mut compact_segments = 0usize;
    let mut steady_segments = 0usize;
    let mut steady_samples = 0usize;
    let mut ev_cursor = 0usize;
    let mut cur_top_others = "";
    let mut scratch: Vec<f64> = Vec::with_capacity(256);

    let mut emit = |s: &[&Sample], reason: &str| -> Result<(), String> {
        if s.is_empty() {
            return Ok(());
        }
        let n = s.len();
        let first = s[0];
        let last = s[n - 1];
        let dur = ((last.t_ms.saturating_sub(first.t_ms)) as f64 / 1000.0)
            .max(data.meta.interval_ms as f64 / 1000.0);
        let kind = if n >= min_steady {
            steady_segments += 1;
            steady_samples += n;
            "steady"
        } else if n >= 3 {
            "brief"
        } else {
            "event"
        };
        compact_segments += 1;

        while ev_cursor < data.events.len() && data.events[ev_cursor].t_ms <= last.t_ms {
            if data.events[ev_cursor].kind == "top_others" {
                cur_top_others = data.events[ev_cursor].data.as_str();
            }
            ev_cursor += 1;
        }

        let vdrift = (last.target_local_mb as i64) - (first.target_local_mb as i64);
        let top = cur_top_others.replace('"', "'");
        let rclean = reason.replace('"', "'");

        let mut write_row = || -> std::io::Result<()> {
            write!(
                w,
                "{},{:.1},{:.1},{:.1},{},",
                kind,
                first.t_ms as f64 / 1000.0,
                last.t_ms as f64 / 1000.0,
                dur,
                n
            )?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.card_used_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.adapter_ded_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.target_local_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.target_shared_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.other_local_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.gpu_util_pct as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.temp_c as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.power_dw as f64 / 10.0, 1)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.gpu_clock_mhz as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.target_ram_ws_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.sys_ram_avail_mb as f64, 0)?;
            w.write_all(b",")?;
            write_fmt_range(&mut w, s, &mut scratch, |x| x.target_cpu_dpct as f64 / 10.0, 1)?;
            write!(w, ",{}", vdrift)?;
            if has_fps {
                w.write_all(b",")?;
                write_fmt_range(&mut w, s, &mut scratch, |x| x.fps_dfps as f64 / 10.0, 1)?;
                w.write_all(b",")?;
                write_fmt_range_nonzero(&mut w, s, &mut scratch, |x| x.frame_ms_max_d as f64 / 10.0, 1)?;
            }
            writeln!(w, ",\"{}\",\"{}\"", top, rclean)
        };
        write_row().map_err(|e| e.to_string())
    };

    for cur in samples {
        if seg.is_empty() {
            seg.push(cur);
            anchor = cur;
            continue;
        }
        let reasons = check_deviation(anchor, cur, data.channel_mask, tol);
        if reasons.is_empty() {
            streak = 0;
            seg.push(cur);
        } else {
            streak += 1;
            if streak >= debounce {
                emit(&seg, &pending_reason)?;
                seg.clear();
                seg.push(cur);
                anchor = cur;
                pending_reason = reasons.join(";");
                streak = 0;
            } else {
                seg.push(cur);
            }
        }
    }
    if !seg.is_empty() {
        emit(&seg, &pending_reason)?;
    }
    w.flush().map_err(|e| e.to_string())?;

    let raw_n = samples.len();
    Ok(CompactStats {
        raw_samples: raw_n,
        compact_segments,
        steady_segments,
        steady_samples_pct: round1((steady_samples as f64 / raw_n as f64) * 100.0),
        row_reduction_pct: round1((1.0 - compact_segments as f64 / raw_n as f64) * 100.0),
    })
}

pub fn write_slice_csv<W: Write>(
    data: &VmonData,
    from_s: Option<f64>,
    to_s: Option<f64>,
    mut out: W,
) -> Result<usize, String> {
    let win = filter_window(&data.samples, from_s, to_s);
    let has_fps = data.channel_mask & CH_FPS != 0;
    if has_fps {
        writeln!(
            out,
            "timestamp,t_ms,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,other_shared_mb,gpu_util_pct,mem_util_pct,temp_c,power_w,gpu_clock_mhz,throttle_mask,pcie_tx_kb,pcie_rx_kb,sys_ram_avail_mb,target_ram_ws_mb,target_ram_pm_mb,target_handles,target_cpu_pct,fps,frame_ms_avg,frame_ms_max,presents"
        )
        .map_err(|e| e.to_string())?;
    } else {
        writeln!(
            out,
            "timestamp,t_ms,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,other_shared_mb,gpu_util_pct,mem_util_pct,temp_c,power_w,gpu_clock_mhz,throttle_mask,pcie_tx_kb,pcie_rx_kb,sys_ram_avail_mb,target_ram_ws_mb,target_ram_pm_mb,target_handles,target_cpu_pct"
        )
        .map_err(|e| e.to_string())?;
    }

    for s in &win {
        let ts = format_epoch_ms(data.meta.start_epoch_ms + s.t_ms as i64);
        if has_fps {
            writeln!(
                out,
                "{},{},{},{},{},{},{},{},{},{},{},{:.1},{},0x{:x},{},{},{},{},{},{},{:.1},{:.1},{:.1},{:.1},{}",
                ts,
                s.t_ms,
                s.card_used_mb,
                s.adapter_ded_mb,
                s.target_local_mb,
                s.target_shared_mb,
                s.other_local_mb,
                s.other_shared_mb,
                s.gpu_util_pct,
                s.mem_util_pct,
                s.temp_c,
                s.power_dw as f64 / 10.0,
                s.gpu_clock_mhz,
                s.throttle_mask,
                s.pcie_tx_kb,
                s.pcie_rx_kb,
                s.sys_ram_avail_mb,
                s.target_ram_ws_mb,
                s.target_ram_pm_mb,
                s.target_handles,
                s.target_cpu_dpct as f64 / 10.0,
                s.fps_dfps as f64 / 10.0,
                s.frame_ms_avg_d as f64 / 10.0,
                s.frame_ms_max_d as f64 / 10.0,
                s.present_count
            )
            .map_err(|e| e.to_string())?;
        } else {
            writeln!(
                out,
                "{},{},{},{},{},{},{},{},{},{},{},{:.1},{},0x{:x},{},{},{},{},{},{},{:.1}",
                ts,
                s.t_ms,
                s.card_used_mb,
                s.adapter_ded_mb,
                s.target_local_mb,
                s.target_shared_mb,
                s.other_local_mb,
                s.other_shared_mb,
                s.gpu_util_pct,
                s.mem_util_pct,
                s.temp_c,
                s.power_dw as f64 / 10.0,
                s.gpu_clock_mhz,
                s.throttle_mask,
                s.pcie_tx_kb,
                s.pcie_rx_kb,
                s.sys_ram_avail_mb,
                s.target_ram_ws_mb,
                s.target_ram_pm_mb,
                s.target_handles,
                s.target_cpu_dpct as f64 / 10.0
            )
            .map_err(|e| e.to_string())?;
        }
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(win.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_range_nonzero_skips_empty_etw_ticks() {
        let mut samples_owned = Vec::new();
        for i in 0..10 {
            samples_owned.push(Sample {
                frame_ms_max_d: if i == 9 { 425 } else { 0 },
                ..Default::default()
            });
        }
        let refs: Vec<&Sample> = samples_owned.iter().collect();
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        write_fmt_range_nonzero(&mut buf, &refs, &mut scratch, |s| s.frame_ms_max_d as f64 / 10.0, 1).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "42.5");
    }
}
