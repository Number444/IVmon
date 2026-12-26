use crate::sensors::fps::FpsSessionSummary;
use crate::sensors::nvml::decode_throttle_reasons;
use crate::storage::codec::{
    EventRecord, NextBlockHeader, Sample, VmonData, VmonStreamReader, CH_CPU, CH_FPS, CH_GPU,
    CH_GPU_EXT, CH_RAM, CH_VRAM_PROC,
};
use crate::update::UpdateNotice;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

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

pub type CompactTol = Tolerances;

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
            if !val.is_finite() {
                return Err(format!("non-finite number in '{part}'"));
            }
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

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HitchSpike {
    pub t_s: f64,
    pub frame_ms_max: f64,
    pub gpu_util_pct: u8,
    pub card_used_mb: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HitchCluster {
    pub start_s: f64,
    pub end_s: f64,
    pub duration_s: f64,
    pub ticks: usize,
    pub peak_ms: f64,
    pub avg_fps: f64,
    pub gpu_util_min: u8,
    pub gpu_util_max: u8,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HitchSummary {
    pub hitch_ticks_50ms: usize,
    pub hitch_ticks_100ms: usize,
    pub cluster_count: usize,
    pub top_clusters: Vec<HitchCluster>,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top_hitches: Vec<HitchSpike>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hitch_summary: Option<HitchSummary>,
    pub metrics: BTreeMap<String, MetricStats>,
    pub throttle_pct: BTreeMap<String, f64>,
    pub session_drift: BTreeMap<String, f64>,
    pub event_counts: BTreeMap<String, usize>,
    pub compact: Option<CompactStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_available: Option<UpdateNotice>,
}

#[inline]
fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn compute_stats_in_place(vals: &mut Vec<f64>) -> Option<MetricStats> {
    let n = vals.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        let v = round1(vals[0]);
        return Some(MetricStats {
            min: v,
            p10: v,
            med: v,
            avg: v,
            p90: v,
            max: v,
        });
    }
    if n == 2 {
        let (lo, hi) = if vals[0] <= vals[1] {
            (vals[0], vals[1])
        } else {
            (vals[1], vals[0])
        };
        let avg = round1((lo + hi) * 0.5);
        return Some(MetricStats {
            min: round1(lo),
            p10: round1(lo),
            med: avg,
            avg,
            p90: round1(lo),
            max: round1(hi),
        });
    }

    let mut min_v = vals[0];
    let mut max_v = vals[0];
    let mut sum = 0.0f64;
    for &v in vals.iter() {
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
        sum += v;
    }

    let idx_10 = (((n - 1) as f64 * 0.10).floor() as usize).min(n - 1);
    let idx_med_hi = n / 2;
    let idx_90 = (((n - 1) as f64 * 0.90).floor() as usize).min(n - 1);

    let (left, med_hi_ref, right) = vals.select_nth_unstable_by(idx_med_hi, f64::total_cmp);
    let med_hi = *med_hi_ref;

    let (_, p10_ref, left_hi) = left.select_nth_unstable_by(idx_10, f64::total_cmp);
    let p10_v = *p10_ref;

    let med_v = if n % 2 == 1 {
        med_hi
    } else {
        let idx_med_lo = idx_med_hi - 1;
        let med_lo = if idx_med_lo == idx_10 {
            p10_v
        } else {
            left_hi.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        };
        (med_lo + med_hi) * 0.5
    };

    let p90_v = if idx_90 == idx_med_hi {
        med_hi
    } else {
        *right
            .select_nth_unstable_by(idx_90 - idx_med_hi - 1, f64::total_cmp)
            .1
    };

    Some(MetricStats {
        min: round1(min_v),
        p10: round1(p10_v),
        med: round1(med_v),
        avg: round1(sum / n as f64),
        p90: round1(p90_v),
        max: round1(max_v),
    })
}

fn compute_stats_u32_in_place(vals: &mut Vec<u32>, div10: bool) -> Option<MetricStats> {
    let n = vals.len();
    if n == 0 {
        return None;
    }
    let scale = |v: u32| if div10 { v as f64 / 10.0 } else { v as f64 };
    if n == 1 {
        let v = round1(scale(vals[0]));
        return Some(MetricStats {
            min: v,
            p10: v,
            med: v,
            avg: v,
            p90: v,
            max: v,
        });
    }
    if n == 2 {
        let (lo_raw, hi_raw) = if vals[0] <= vals[1] {
            (vals[0], vals[1])
        } else {
            (vals[1], vals[0])
        };
        let lo = scale(lo_raw);
        let hi = scale(hi_raw);
        let avg = round1((lo + hi) * 0.5);
        return Some(MetricStats {
            min: round1(lo),
            p10: round1(lo),
            med: avg,
            avg,
            p90: round1(lo),
            max: round1(hi),
        });
    }

    let mut min_raw = vals[0];
    let mut max_raw = vals[0];
    let mut sum = 0.0f64;
    for &v in vals.iter() {
        if v < min_raw {
            min_raw = v;
        }
        if v > max_raw {
            max_raw = v;
        }
        sum += scale(v);
    }

    let idx_10 = (((n - 1) as f64 * 0.10).floor() as usize).min(n - 1);
    let idx_med_hi = n / 2;
    let idx_90 = (((n - 1) as f64 * 0.90).floor() as usize).min(n - 1);

    let (left, med_hi_ref, right) = vals.select_nth_unstable(idx_med_hi);
    let med_hi = *med_hi_ref;

    let (_, p10_ref, left_hi) = left.select_nth_unstable(idx_10);
    let p10_raw = *p10_ref;

    let med_v = if n % 2 == 1 {
        scale(med_hi)
    } else {
        let idx_med_lo = idx_med_hi - 1;
        let med_lo = if idx_med_lo == idx_10 {
            p10_raw
        } else {
            left_hi.iter().copied().max().unwrap_or(0)
        };
        (scale(med_lo) + scale(med_hi)) * 0.5
    };

    let p90_raw = if idx_90 == idx_med_hi {
        med_hi
    } else {
        *right.select_nth_unstable(idx_90 - idx_med_hi - 1).1
    };

    Some(MetricStats {
        min: round1(scale(min_raw)),
        p10: round1(scale(p10_raw)),
        med: round1(med_v),
        avg: round1(sum / n as f64),
        p90: round1(scale(p90_raw)),
        max: round1(scale(max_raw)),
    })
}

fn compute_stats_i32_in_place(vals: &mut Vec<i32>) -> Option<MetricStats> {
    let n = vals.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        let v = round1(vals[0] as f64);
        return Some(MetricStats {
            min: v,
            p10: v,
            med: v,
            avg: v,
            p90: v,
            max: v,
        });
    }
    if n == 2 {
        let (lo_raw, hi_raw) = if vals[0] <= vals[1] {
            (vals[0], vals[1])
        } else {
            (vals[1], vals[0])
        };
        let lo = lo_raw as f64;
        let hi = hi_raw as f64;
        let avg = round1((lo + hi) * 0.5);
        return Some(MetricStats {
            min: round1(lo),
            p10: round1(lo),
            med: avg,
            avg,
            p90: round1(lo),
            max: round1(hi),
        });
    }

    let mut min_raw = vals[0];
    let mut max_raw = vals[0];
    let mut sum = 0i64;
    for &v in vals.iter() {
        if v < min_raw {
            min_raw = v;
        }
        if v > max_raw {
            max_raw = v;
        }
        sum += v as i64;
    }

    let idx_10 = (((n - 1) as f64 * 0.10).floor() as usize).min(n - 1);
    let idx_med_hi = n / 2;
    let idx_90 = (((n - 1) as f64 * 0.90).floor() as usize).min(n - 1);

    let (left, med_hi_ref, right) = vals.select_nth_unstable(idx_med_hi);
    let med_hi = *med_hi_ref;

    let (_, p10_ref, left_hi) = left.select_nth_unstable(idx_10);
    let p10_raw = *p10_ref;

    let med_v = if n % 2 == 1 {
        med_hi as f64
    } else {
        let idx_med_lo = idx_med_hi - 1;
        let med_lo = if idx_med_lo == idx_10 {
            p10_raw
        } else {
            left_hi.iter().copied().max().unwrap_or(i32::MIN)
        };
        (med_lo as f64 + med_hi as f64) * 0.5
    };

    let p90_raw = if idx_90 == idx_med_hi {
        med_hi
    } else {
        *right.select_nth_unstable(idx_90 - idx_med_hi - 1).1
    };

    Some(MetricStats {
        min: round1(min_raw as f64),
        p10: round1(p10_raw as f64),
        med: round1(med_v),
        avg: round1(sum as f64 / n as f64),
        p90: round1(p90_raw as f64),
        max: round1(max_raw as f64),
    })
}

const TOP_HITCHES_MAX: usize = 10;
const TOP_CLUSTERS_MAX: usize = 5;
const HITCH_MIN_MS_D: u32 = 500;

struct HitchTracker {
    items: Vec<(u64, u32, u8, u32)>,
}

impl HitchTracker {
    fn new() -> Self {
        Self {
            items: Vec::with_capacity(TOP_HITCHES_MAX),
        }
    }

    #[inline]
    fn cmp_entry(a: &(u64, u32, u8, u32), b: &(u64, u32, u8, u32)) -> std::cmp::Ordering {
        b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
    }

    #[inline]
    fn push(&mut self, s: &Sample) {
        if s.frame_ms_max_d < HITCH_MIN_MS_D {
            return;
        }
        let cand = (s.t_ms, s.frame_ms_max_d, s.gpu_util_pct, s.card_used_mb);
        if self.items.len() < TOP_HITCHES_MAX {
            self.items.push(cand);
            if self.items.len() == TOP_HITCHES_MAX {
                self.items.sort_unstable_by(Self::cmp_entry);
            }
            return;
        }
        let worst = &self.items[TOP_HITCHES_MAX - 1];
        if Self::cmp_entry(&cand, worst) == std::cmp::Ordering::Less {
            self.items[TOP_HITCHES_MAX - 1] = cand;
            self.items.sort_unstable_by(Self::cmp_entry);
        }
    }

    fn finish(mut self) -> Vec<HitchSpike> {
        if self.items.len() < TOP_HITCHES_MAX {
            self.items.sort_unstable_by(Self::cmp_entry);
        }
        self.items
            .into_iter()
            .map(|(t_ms, frame_ms_max_d, gpu_util_pct, card_used_mb)| HitchSpike {
                t_s: t_ms as f64 / 1000.0,
                frame_ms_max: round1(frame_ms_max_d as f64 / 10.0),
                gpu_util_pct,
                card_used_mb,
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct ClusterRaw {
    start_t_ms: u64,
    end_t_ms: u64,
    ticks: usize,
    peak_ms_d: u32,
    fps_sum: u64,
    fps_count: usize,
    gpu_util_min: u8,
    gpu_util_max: u8,
}

struct HitchClusterTracker {
    cluster_gap_ms: u64,
    has_gpu: bool,
    hitch_ticks_50ms: usize,
    hitch_ticks_100ms: usize,
    cluster_count: usize,
    active: Option<ClusterRaw>,
    top: Vec<ClusterRaw>,
}

impl HitchClusterTracker {
    fn new(interval_ms: u32, has_gpu: bool) -> Self {
        Self {
            cluster_gap_ms: (interval_ms as u64).saturating_mul(2).max(500),
            has_gpu,
            hitch_ticks_50ms: 0,
            hitch_ticks_100ms: 0,
            cluster_count: 0,
            active: None,
            top: Vec::with_capacity(TOP_CLUSTERS_MAX),
        }
    }

    #[inline]
    fn cmp_cluster(a: &ClusterRaw, b: &ClusterRaw) -> std::cmp::Ordering {
        b.peak_ms_d
            .cmp(&a.peak_ms_d)
            .then_with(|| b.ticks.cmp(&a.ticks))
            .then_with(|| a.start_t_ms.cmp(&b.start_t_ms))
    }

    fn flush_cluster(&mut self, c: ClusterRaw) {
        self.cluster_count += 1;
        if self.top.len() < TOP_CLUSTERS_MAX {
            self.top.push(c);
            if self.top.len() == TOP_CLUSTERS_MAX {
                self.top.sort_unstable_by(Self::cmp_cluster);
            }
            return;
        }
        let worst = &self.top[TOP_CLUSTERS_MAX - 1];
        if Self::cmp_cluster(&c, worst) == std::cmp::Ordering::Less {
            self.top[TOP_CLUSTERS_MAX - 1] = c;
            self.top.sort_unstable_by(Self::cmp_cluster);
        }
    }

    #[inline]
    fn push(&mut self, s: &Sample) {
        if s.frame_ms_max_d < HITCH_MIN_MS_D {
            return;
        }
        self.hitch_ticks_50ms += 1;
        if s.frame_ms_max_d >= 1000 {
            self.hitch_ticks_100ms += 1;
        }
        if let Some(mut cur) = self.active.take() {
            if s.t_ms.saturating_sub(cur.end_t_ms) <= self.cluster_gap_ms {
                cur.end_t_ms = s.t_ms;
                cur.ticks += 1;
                if s.frame_ms_max_d > cur.peak_ms_d {
                    cur.peak_ms_d = s.frame_ms_max_d;
                }
                if s.fps_dfps > 0 {
                    cur.fps_sum += s.fps_dfps as u64;
                    cur.fps_count += 1;
                }
                if self.has_gpu {
                    cur.gpu_util_min = cur.gpu_util_min.min(s.gpu_util_pct);
                    cur.gpu_util_max = cur.gpu_util_max.max(s.gpu_util_pct);
                }
                self.active = Some(cur);
                return;
            }
            self.flush_cluster(cur);
        }
        let (gpu_min, gpu_max) = if self.has_gpu {
            (s.gpu_util_pct, s.gpu_util_pct)
        } else {
            (0, 0)
        };
        self.active = Some(ClusterRaw {
            start_t_ms: s.t_ms,
            end_t_ms: s.t_ms,
            ticks: 1,
            peak_ms_d: s.frame_ms_max_d,
            fps_sum: if s.fps_dfps > 0 { s.fps_dfps as u64 } else { 0 },
            fps_count: usize::from(s.fps_dfps > 0),
            gpu_util_min: gpu_min,
            gpu_util_max: gpu_max,
        });
    }

    fn finish(mut self) -> Option<HitchSummary> {
        if let Some(cur) = self.active.take() {
            self.flush_cluster(cur);
        }
        if self.cluster_count == 0 {
            return None;
        }
        if self.top.len() < TOP_CLUSTERS_MAX {
            self.top.sort_unstable_by(Self::cmp_cluster);
        }
        let top_clusters = self
            .top
            .into_iter()
            .map(|c| HitchCluster {
                start_s: c.start_t_ms as f64 / 1000.0,
                end_s: c.end_t_ms as f64 / 1000.0,
                duration_s: round1((c.end_t_ms.saturating_sub(c.start_t_ms)) as f64 / 1000.0),
                ticks: c.ticks,
                peak_ms: round1(c.peak_ms_d as f64 / 10.0),
                avg_fps: if c.fps_count > 0 {
                    round1((c.fps_sum as f64 / c.fps_count as f64) / 10.0)
                } else {
                    0.0
                },
                gpu_util_min: c.gpu_util_min,
                gpu_util_max: c.gpu_util_max,
            })
            .collect();
        Some(HitchSummary {
            hitch_ticks_50ms: self.hitch_ticks_50ms,
            hitch_ticks_100ms: self.hitch_ticks_100ms,
            cluster_count: self.cluster_count,
            top_clusters,
        })
    }
}

struct BoundedHist {
    counts: Vec<u32>,
    overflow: Vec<u32>,
    total: usize,
}

impl BoundedHist {
    fn new(cap: usize) -> Self {
        Self {
            counts: vec![0u32; cap],
            overflow: Vec::new(),
            total: 0,
        }
    }

    fn clear(&mut self) {
        self.counts.fill(0);
        self.overflow.clear();
        self.total = 0;
    }

    #[inline]
    fn push(&mut self, v: u32) {
        let idx = v as usize;
        if idx < self.counts.len() {
            self.counts[idx] = self.counts[idx].saturating_add(1);
        } else {
            self.overflow.push(v);
        }
        self.total += 1;
    }

    fn write_range(&mut self, dst: &mut Vec<u8>, div10: bool, digits: usize) -> std::io::Result<()> {
        let n = self.total;
        if n == 0 {
            return Ok(());
        }
        if !self.overflow.is_empty() {
            self.overflow.sort_unstable();
        }
        let hist_total = n - self.overflow.len();
        let want_lo = if n % 2 == 1 { n / 2 } else { n / 2 - 1 };
        let want_hi = n / 2;

        let mut cum = 0usize;
        let mut min_raw = 0u32;
        let mut max_raw = 0u32;
        let mut v_lo = 0u32;
        let mut v_hi = 0u32;
        let mut got_min = false;
        let mut got_lo = false;
        let mut got_hi = false;

        for (i, &c) in self.counts.iter().enumerate() {
            if c == 0 {
                continue;
            }
            cum += c as usize;
            let iv = i as u32;
            if !got_min {
                min_raw = iv;
                got_min = true;
            }
            max_raw = iv;
            if !got_lo && cum > want_lo {
                v_lo = iv;
                got_lo = true;
            }
            if !got_hi && cum > want_hi {
                v_hi = iv;
                got_hi = true;
            }
        }

        for (off, &iv) in self.overflow.iter().enumerate() {
            let rank = hist_total + off;
            if !got_min {
                min_raw = iv;
                got_min = true;
            }
            max_raw = iv;
            if !got_lo && rank >= want_lo {
                v_lo = iv;
                got_lo = true;
            }
            if !got_hi && rank >= want_hi {
                v_hi = iv;
                got_hi = true;
            }
        }

        if digits == 0 && !div10 {
            let md_raw = if n % 2 == 1 {
                v_hi as u64
            } else {
                (v_lo as u64 + v_hi as u64 + 1) / 2
            };
            write_u64_range_fast(dst, min_raw as u64, md_raw, max_raw as u64);
            return Ok(());
        }

        let scale = |v: u32| if div10 { v as f64 / 10.0 } else { v as f64 };
        let mn = scale(min_raw);
        let mx = scale(max_raw);
        let md = if n % 2 == 1 {
            scale(v_hi)
        } else {
            (scale(v_lo) + scale(v_hi)) * 0.5
        };
        write_range_stats(dst, mn, md, mx, digits)
    }

    fn into_stats(mut self, div10: bool) -> Option<MetricStats> {
        let n = self.total;
        if n == 0 {
            return None;
        }
        if !self.overflow.is_empty() {
            self.overflow.sort_unstable();
        }
        let hist_total = n - self.overflow.len();

        let val_at_rank = |rank: usize| -> u32 {
            if rank >= hist_total {
                return self.overflow[rank - hist_total];
            }
            let mut cum = 0usize;
            for (i, &c) in self.counts.iter().enumerate() {
                if c == 0 {
                    continue;
                }
                cum += c as usize;
                if rank < cum {
                    return i as u32;
                }
            }
            0
        };

        let scale = |v: u32| if div10 { v as f64 / 10.0 } else { v as f64 };

        if n == 1 {
            let v = round1(scale(val_at_rank(0)));
            return Some(MetricStats {
                min: v,
                p10: v,
                med: v,
                avg: v,
                p90: v,
                max: v,
            });
        }

        if n == 2 {
            let lo = scale(val_at_rank(0));
            let hi = scale(val_at_rank(1));
            let avg = round1((lo + hi) * 0.5);
            return Some(MetricStats {
                min: round1(lo),
                p10: round1(lo),
                med: avg,
                avg,
                p90: round1(lo),
                max: round1(hi),
            });
        }

        let idx_10 = (((n - 1) as f64 * 0.10).floor() as usize).min(n - 1);
        let idx_med_hi = n / 2;
        let idx_med_lo = idx_med_hi - 1;
        let idx_90 = (((n - 1) as f64 * 0.90).floor() as usize).min(n - 1);

        let mut sum = 0.0f64;
        let mut cum = 0usize;
        let mut min_raw = 0u32;
        let mut max_raw = 0u32;
        let mut p10_raw = 0u32;
        let mut med_lo_raw = 0u32;
        let mut med_hi_raw = 0u32;
        let mut p90_raw = 0u32;
        let mut got_min = false;

        for (i, &c) in self.counts.iter().enumerate() {
            if c == 0 {
                continue;
            }
            let prev = cum;
            cum += c as usize;
            let iv = i as u32;
            if !got_min {
                min_raw = iv;
                got_min = true;
            }
            max_raw = iv;
            if prev <= idx_10 && idx_10 < cum {
                p10_raw = iv;
            }
            if prev <= idx_med_lo && idx_med_lo < cum {
                med_lo_raw = iv;
            }
            if prev <= idx_med_hi && idx_med_hi < cum {
                med_hi_raw = iv;
            }
            if prev <= idx_90 && idx_90 < cum {
                p90_raw = iv;
            }
            sum += scale(iv) * (c as f64);
        }

        for (off, &iv) in self.overflow.iter().enumerate() {
            let rank = hist_total + off;
            if !got_min {
                min_raw = iv;
                got_min = true;
            }
            max_raw = iv;
            if rank == idx_10 {
                p10_raw = iv;
            }
            if rank == idx_med_lo {
                med_lo_raw = iv;
            }
            if rank == idx_med_hi {
                med_hi_raw = iv;
            }
            if rank == idx_90 {
                p90_raw = iv;
            }
            sum += scale(iv);
        }

        let med_v = if n % 2 == 1 {
            scale(med_hi_raw)
        } else {
            (scale(med_lo_raw) + scale(med_hi_raw)) * 0.5
        };

        Some(MetricStats {
            min: round1(scale(min_raw)),
            p10: round1(scale(p10_raw)),
            med: round1(med_v),
            avg: round1(sum / n as f64),
            p90: round1(scale(p90_raw)),
            max: round1(scale(max_raw)),
        })
    }
}

const WIN_EPOCH_OFFSET_100NS: i128 = 116_444_736_000_000_000;

#[inline]
fn write_2digits(dst: &mut [u8], v: u16) {
    dst[0] = b'0' + ((v / 10) % 10) as u8;
    dst[1] = b'0' + (v % 10) as u8;
}

#[inline]
fn write_4digits(dst: &mut [u8], v: u16) {
    dst[0] = b'0' + ((v / 1000) % 10) as u8;
    dst[1] = b'0' + ((v / 100) % 10) as u8;
    dst[2] = b'0' + ((v / 10) % 10) as u8;
    dst[3] = b'0' + (v % 10) as u8;
}

/// Per-second cached local timestamp formatter backed by Win32 `FileTimeToSystemTime`
/// and `SystemTimeToTzSpecificLocalTime`.
pub struct EpochMsFormatter {
    cached_sec: Option<i64>,
    cached_ok: bool,
    prefix: [u8; 19],
}

impl Default for EpochMsFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl EpochMsFormatter {
    pub fn new() -> Self {
        Self {
            cached_sec: None,
            cached_ok: false,
            prefix: [b' '; 19],
        }
    }

    #[inline]
    fn ensure_sec(&mut self, secs: i64) -> bool {
        if self.cached_sec == Some(secs) {
            return self.cached_ok;
        }
        self.cached_sec = Some(secs);
        let ft_ticks = (secs as i128) * 10_000_000 + WIN_EPOCH_OFFSET_100NS;
        if ft_ticks < 0 || ft_ticks > u64::MAX as i128 {
            self.cached_ok = false;
            return false;
        }
        let ft_u64 = ft_ticks as u64;
        let ft = FILETIME {
            dwLowDateTime: ft_u64 as u32,
            dwHighDateTime: (ft_u64 >> 32) as u32,
        };
        let mut utc_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let mut local_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            FileTimeToSystemTime(&ft, &mut utc_st) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut local_st) != 0
        };
        if !ok || local_st.wYear > 9999 {
            self.cached_ok = false;
            return false;
        }
        write_4digits(&mut self.prefix[0..4], local_st.wYear);
        self.prefix[4] = b'-';
        write_2digits(&mut self.prefix[5..7], local_st.wMonth);
        self.prefix[7] = b'-';
        write_2digits(&mut self.prefix[8..10], local_st.wDay);
        self.prefix[10] = b' ';
        write_2digits(&mut self.prefix[11..13], local_st.wHour);
        self.prefix[13] = b':';
        write_2digits(&mut self.prefix[14..16], local_st.wMinute);
        self.prefix[16] = b':';
        write_2digits(&mut self.prefix[17..19], local_st.wSecond);
        self.cached_ok = true;
        true
    }

    pub fn write_to<W: Write + ?Sized>(&mut self, w: &mut W, epoch_ms: i64) -> std::io::Result<()> {
        let secs = epoch_ms.div_euclid(1000);
        let ms = epoch_ms.rem_euclid(1000) as u32;
        if self.ensure_sec(secs) {
            let mut buf = [0u8; 23];
            buf[..19].copy_from_slice(&self.prefix);
            buf[19] = b'.';
            buf[20] = b'0' + (ms / 100) as u8;
            buf[21] = b'0' + ((ms / 10) % 10) as u8;
            buf[22] = b'0' + (ms % 10) as u8;
            w.write_all(&buf)
        } else {
            write!(w, "{epoch_ms}")
        }
    }

    pub fn format_string(&mut self, epoch_ms: i64) -> String {
        let secs = epoch_ms.div_euclid(1000);
        let ms = epoch_ms.rem_euclid(1000) as u32;
        if self.ensure_sec(secs) {
            let mut buf = [0u8; 23];
            buf[..19].copy_from_slice(&self.prefix);
            buf[19] = b'.';
            buf[20] = b'0' + (ms / 100) as u8;
            buf[21] = b'0' + ((ms / 10) % 10) as u8;
            buf[22] = b'0' + (ms % 10) as u8;
            String::from_utf8(buf.to_vec()).unwrap_or_else(|_| format!("{epoch_ms}"))
        } else {
            format!("{epoch_ms}")
        }
    }
}

pub fn format_epoch_ms(epoch_ms: i64) -> String {
    EpochMsFormatter::new().format_string(epoch_ms)
}

pub fn filter_window<'a>(
    samples: &'a [Sample],
    from_s: Option<f64>,
    to_s: Option<f64>,
) -> &'a [Sample] {
    let min_ms = from_s.map(|s| (s * 1000.0) as u64).unwrap_or(0);
    let max_ms = to_s.map(|s| (s * 1000.0) as u64).unwrap_or(u64::MAX);
    let start = samples.partition_point(|s| s.t_ms < min_ms);
    let end = start + samples[start..].partition_point(|s| s.t_ms <= max_ms);
    &samples[start..end]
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
                let avg_ms = if fps_avg > 0.01 { round1(1000.0 / fps_avg) } else { 0.0 };
                let (p95, p99, max_ms) = if fts.is_empty() {
                    (0.0, 0.0, 0.0)
                } else {
                    let max_v = fts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    let idx_95 = (((fts.len() - 1) as f64 * 0.95).floor() as usize).min(fts.len() - 1);
                    let idx_99 = (((fts.len() - 1) as f64 * 0.99).floor() as usize).min(fts.len() - 1);
                    let (_, p95_ref, right) = fts.select_nth_unstable_by(idx_95, f64::total_cmp);
                    let p95_raw = *p95_ref;
                    let p99_raw = if idx_99 == idx_95 {
                        p95_raw
                    } else {
                        *right
                            .select_nth_unstable_by(idx_99 - idx_95 - 1, f64::total_cmp)
                            .1
                    };
                    (round1(p95_raw), round1(p99_raw), round1(max_v))
                };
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
                    etw_events_lost: 0,
                    etw_buffers_lost: 0,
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
        for s in win {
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
        let (first, last) = if m & CH_VRAM_PROC != 0 {
            if let (Some(i), Some(j)) = (
                win.iter().position(|s| s.target_local_mb >= 50),
                win.iter().rposition(|s| s.target_local_mb >= 50),
            ) {
                if i < j {
                    (&win[i], &win[j])
                } else {
                    (&win[0], &win[n - 1])
                }
            } else {
                (&win[0], &win[n - 1])
            }
        } else {
            (&win[0], &win[n - 1])
        };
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

    let mut hitch_tracker = HitchTracker::new();
    let mut cluster_tracker = HitchClusterTracker::new(data.meta.interval_ms, m & CH_GPU != 0);
    if m & CH_FPS != 0 {
        for s in win {
            hitch_tracker.push(s);
            cluster_tracker.push(s);
        }
    }
    let top_hitches = hitch_tracker.finish();
    let hitch_summary = cluster_tracker.finish();

    SummaryReport {
        tool_version: data.meta.tool_version.clone(),
        start_ts: format_epoch_ms(
            data.meta
                .start_epoch_ms
                .saturating_add(first_t.min(i64::MAX as u64) as i64),
        ),
        end_ts: format_epoch_ms(
            data.meta
                .start_epoch_ms
                .saturating_add(last_t.min(i64::MAX as u64) as i64),
        ),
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
        top_hitches,
        hitch_summary,
        metrics,
        throttle_pct,
        session_drift,
        event_counts,
        compact: compact_stats,
        update_available: None,
    }
}

const MAX_PREALLOC_SAMPLES: usize = 262_144;

pub fn build_summary_streaming(
    vmon_path: &Path,
    from_s: Option<f64>,
    to_s: Option<f64>,
    compact_stats: Option<CompactStats>,
) -> std::io::Result<SummaryReport> {
    let mut reader = VmonStreamReader::open(vmon_path)?;
    let m = reader.channel_mask();
    let file_bytes = reader.file_bytes();
    let meta = reader.meta().clone();

    let min_ms = from_s.map(|s| (s * 1000.0) as u64).unwrap_or(0);
    let max_ms = to_s.map(|s| (s * 1000.0) as u64).unwrap_or(u64::MAX);
    let full_window = from_s.is_none() && to_s.is_none();

    let (has_index, mut total_file_samples) = match reader.block_index() {
        Some(idx) => (
            true,
            idx.iter()
                .fold(0usize, |acc, e| acc.saturating_add(e.count as usize)),
        ),
        None => (false, 0usize),
    };
    if has_index && min_ms > 0 {
        let _ = reader.seek_to_time_ms(min_ms)?;
    }

    let has_gpu = m & CH_GPU != 0;
    let has_gpu_ext = m & CH_GPU_EXT != 0;
    let has_vram_proc = m & CH_VRAM_PROC != 0;
    let has_ram = m & CH_RAM != 0;
    let has_cpu = m & CH_CPU != 0;
    let has_fps = m & CH_FPS != 0;

    // O(1) fixed frequency arrays for bounded channels
    let mut h_gpu_util = has_gpu.then(|| BoundedHist::new(256));
    let mut h_mem_util = has_gpu.then(|| BoundedHist::new(256));
    let mut h_temp_c = has_gpu.then(|| BoundedHist::new(256));
    let mut h_power_dw = has_gpu.then(|| BoundedHist::new(16384));
    let mut h_gpu_clock = has_gpu.then(|| BoundedHist::new(4096));
    let mut h_target_cpu = has_cpu.then(|| BoundedHist::new(2048));

    let est_cap = match reader.block_index() {
        Some(idx) => {
            if full_window {
                total_file_samples.min(MAX_PREALLOC_SAMPLES)
            } else {
                idx.iter()
                    .filter(|e| (e.end_t_ms as u64) >= min_ms && (e.start_t_ms as u64) <= max_ms)
                    .fold(0usize, |acc, e| acc.saturating_add(e.count as usize))
                    .min(MAX_PREALLOC_SAMPLES)
            }
        }
        None => 0,
    };

    // Compact Vec<u32> per active unbounded channel (4B/sample vs 88B Sample)
    let mut v_card_used: Vec<u32> = Vec::with_capacity(if has_gpu { est_cap } else { 0 });
    let mut v_pcie_tx: Vec<u32> = Vec::with_capacity(if has_gpu_ext { est_cap } else { 0 });
    let mut v_pcie_rx: Vec<u32> = Vec::with_capacity(if has_gpu_ext { est_cap } else { 0 });
    let mut v_adapter_ded: Vec<u32> = Vec::with_capacity(if has_vram_proc { est_cap } else { 0 });
    let mut v_target_local: Vec<u32> = Vec::with_capacity(if has_vram_proc { est_cap } else { 0 });
    let mut v_target_shared: Vec<u32> = Vec::with_capacity(if has_vram_proc { est_cap } else { 0 });
    let mut v_other_local: Vec<u32> = Vec::with_capacity(if has_vram_proc { est_cap } else { 0 });
    let mut v_other_shared: Vec<u32> = Vec::with_capacity(if has_vram_proc { est_cap } else { 0 });
    let mut v_sys_ram_avail: Vec<u32> = Vec::with_capacity(if has_ram { est_cap } else { 0 });
    let mut v_target_ram_ws: Vec<u32> = Vec::with_capacity(if has_ram { est_cap } else { 0 });
    let mut v_target_ram_pm: Vec<u32> = Vec::with_capacity(if has_ram { est_cap } else { 0 });
    let mut v_fps_dfps: Vec<u32> = Vec::with_capacity(if has_fps { est_cap } else { 0 });
    let mut v_frame_ms_avg: Vec<u32> = Vec::with_capacity(if has_fps { est_cap } else { 0 });
    let mut v_frame_ms_max: Vec<u32> = Vec::with_capacity(if has_fps { est_cap } else { 0 });

    let mut n = 0usize;
    let mut win_first: Option<Sample> = None;
    let mut win_last: Option<Sample> = None;
    let mut first_active_vram: Option<(usize, Sample)> = None;
    let mut last_active_vram: Option<(usize, Sample)> = None;

    let mut throttle_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut event_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut last_fps_session_json: Option<String> = None;
    let mut total_frames = 0u64;
    let mut hitches_50ms = 0u64;
    let mut hitches_100ms = 0u64;
    let mut hitch_tracker = HitchTracker::new();
    let mut cluster_tracker = HitchClusterTracker::new(meta.interval_ms, has_gpu);

    let mut samples_buf: Vec<Sample> = Vec::with_capacity(256);
    let mut events_buf: Vec<EventRecord> = Vec::with_capacity(64);
    let mut past_max = min_ms > max_ms;

    while let Some(hdr) = reader.next_block_header()? {
        match hdr {
            NextBlockHeader::Sample { payload_len } => {
                if past_max || reader.cur_t_ms() > max_ms {
                    past_max = true;
                    if has_index {
                        break;
                    }
                    if !reader.read_payload(payload_len)? {
                        break;
                    }
                    let (skipped_n, ok) = reader.skip_sample_block_dt_only()?;
                    if !ok {
                        break;
                    }
                    total_file_samples += skipped_n;
                    continue;
                }
                if !reader.read_payload(payload_len)? {
                    break;
                }
                let ok = if has_index {
                    reader.decode_sample_block_if_reaches(min_ms, &mut samples_buf)?
                } else if min_ms > 0 {
                    let (blk_n, dec) =
                        reader.decode_sample_block_if_reaches_counted(min_ms, &mut samples_buf)?;
                    if dec {
                        total_file_samples += blk_n;
                    }
                    dec
                } else {
                    samples_buf.clear();
                    let dec = reader.decode_sample_block_into(&mut samples_buf)?;
                    if dec {
                        total_file_samples += samples_buf.len();
                    }
                    dec
                };
                if !ok {
                    break;
                }
                if samples_buf.is_empty() {
                    continue;
                }
                let blk_first = samples_buf[0].t_ms;
                let blk_last = samples_buf[samples_buf.len() - 1].t_ms;
                let blk: &[Sample] = if blk_first >= min_ms && blk_last <= max_ms {
                    &samples_buf
                } else {
                    let start = if blk_first < min_ms {
                        samples_buf.partition_point(|s| s.t_ms < min_ms)
                    } else {
                        0
                    };
                    let end = if blk_last > max_ms {
                        past_max = true;
                        start + samples_buf[start..].partition_point(|s| s.t_ms <= max_ms)
                    } else {
                        samples_buf.len()
                    };
                    &samples_buf[start..end]
                };
                if blk.is_empty() {
                    continue;
                }

                if win_first.is_none() {
                    win_first = Some(blk[0]);
                }
                win_last = Some(blk[blk.len() - 1]);
                let base_n = n;
                n += blk.len();

                if has_gpu {
                    v_card_used.reserve(blk.len());
                    if let (Some(hu), Some(hm), Some(ht), Some(hp), Some(hc)) = (
                        h_gpu_util.as_mut(),
                        h_mem_util.as_mut(),
                        h_temp_c.as_mut(),
                        h_power_dw.as_mut(),
                        h_gpu_clock.as_mut(),
                    ) {
                        for s in blk {
                            v_card_used.push(s.card_used_mb);
                            hu.push(s.gpu_util_pct as u32);
                            hm.push(s.mem_util_pct as u32);
                            ht.push(s.temp_c as u32);
                            hp.push(s.power_dw as u32);
                            hc.push(s.gpu_clock_mhz as u32);
                        }
                    }
                }
                if has_gpu_ext {
                    v_pcie_tx.reserve(blk.len());
                    v_pcie_rx.reserve(blk.len());
                    for s in blk {
                        v_pcie_tx.push(s.pcie_tx_kb);
                        v_pcie_rx.push(s.pcie_rx_kb);
                        if s.throttle_mask != 0 {
                            for r in decode_throttle_reasons(s.throttle_mask) {
                                *throttle_counts.entry(r).or_insert(0) += 1;
                            }
                        }
                    }
                }
                if has_vram_proc {
                    v_adapter_ded.reserve(blk.len());
                    v_target_local.reserve(blk.len());
                    v_target_shared.reserve(blk.len());
                    v_other_local.reserve(blk.len());
                    v_other_shared.reserve(blk.len());
                    for (idx, s) in blk.iter().enumerate() {
                        if s.target_local_mb >= 50 {
                            if first_active_vram.is_none() {
                                first_active_vram = Some((base_n + idx, *s));
                            }
                            last_active_vram = Some((base_n + idx, *s));
                        }
                        v_adapter_ded.push(s.adapter_ded_mb);
                        v_target_local.push(s.target_local_mb);
                        v_target_shared.push(s.target_shared_mb);
                        v_other_local.push(s.other_local_mb);
                        v_other_shared.push(s.other_shared_mb);
                    }
                }
                if has_ram {
                    v_sys_ram_avail.reserve(blk.len());
                    v_target_ram_ws.reserve(blk.len());
                    v_target_ram_pm.reserve(blk.len());
                    for s in blk {
                        v_sys_ram_avail.push(s.sys_ram_avail_mb);
                        v_target_ram_ws.push(s.target_ram_ws_mb);
                        v_target_ram_pm.push(s.target_ram_pm_mb);
                    }
                }
                if has_cpu {
                    if let Some(hcpu) = h_target_cpu.as_mut() {
                        for s in blk {
                            hcpu.push(s.target_cpu_dpct as u32);
                        }
                    }
                }
                if has_fps {
                    v_fps_dfps.reserve(blk.len());
                    v_frame_ms_avg.reserve(blk.len());
                    v_frame_ms_max.reserve(blk.len());
                    for s in blk {
                        if s.fps_dfps > 0 {
                            v_fps_dfps.push(s.fps_dfps);
                        }
                        if s.frame_ms_avg_d > 0 {
                            v_frame_ms_avg.push(s.frame_ms_avg_d);
                        }
                        if s.frame_ms_max_d > 0 {
                            v_frame_ms_max.push(s.frame_ms_max_d);
                        }
                        total_frames += s.present_count as u64;
                        if s.frame_ms_max_d >= 500 {
                            hitches_50ms += 1;
                        }
                        if s.frame_ms_max_d >= 1000 {
                            hitches_100ms += 1;
                        }
                        hitch_tracker.push(s);
                        cluster_tracker.push(s);
                    }
                }
            }
            NextBlockHeader::Event { payload_len } => {
                if !reader.read_payload(payload_len)? {
                    break;
                }
                events_buf.clear();
                if !reader.decode_event_block_into(&mut events_buf)? {
                    break;
                }
                for ev in events_buf.drain(..) {
                    if has_fps && full_window && ev.kind == "fps_session" {
                        last_fps_session_json = Some(ev.data.clone());
                    }
                    if ev.t_ms >= min_ms && ev.t_ms <= max_ms {
                        if let Some(cnt) = event_counts.get_mut(&ev.kind) {
                            *cnt += 1;
                        } else {
                            event_counts.insert(ev.kind, 1);
                        }
                    }
                }
            }
            NextBlockHeader::Other { payload_len, .. } => {
                reader.skip_payload(payload_len)?;
            }
        }
    }

    let first_t = win_first.map(|s| s.t_ms).unwrap_or(0);
    let last_t = win_last.map(|s| s.t_ms).unwrap_or(0);
    let dur_s = ((last_t.saturating_sub(first_t)) as f64 / 1000.0).max(0.0);
    let actual_hz = if dur_s > 0.05 && n > 1 {
        round1((n - 1) as f64 / dur_s)
    } else {
        0.0
    };

    let mut metrics = BTreeMap::new();

    // Free standalone channel vectors before allocating `gap_vals` to minimize peak RSS.
    if has_gpu_ext {
        if let Some(st) = compute_stats_u32_in_place(&mut v_pcie_tx, false) {
            metrics.insert("pcie_tx_kb".to_string(), st);
        }
        drop(v_pcie_tx);
        if let Some(st) = compute_stats_u32_in_place(&mut v_pcie_rx, false) {
            metrics.insert("pcie_rx_kb".to_string(), st);
        }
        drop(v_pcie_rx);
    }
    if has_vram_proc {
        if let Some(st) = compute_stats_u32_in_place(&mut v_adapter_ded, false) {
            metrics.insert("adapter_ded_mb".to_string(), st);
        }
        drop(v_adapter_ded);
        if let Some(st) = compute_stats_u32_in_place(&mut v_target_shared, false) {
            metrics.insert("target_shared_mb".to_string(), st);
        }
        drop(v_target_shared);
        if let Some(st) = compute_stats_u32_in_place(&mut v_other_shared, false) {
            metrics.insert("other_shared_mb".to_string(), st);
        }
        drop(v_other_shared);
    }
    if has_ram {
        if let Some(st) = compute_stats_u32_in_place(&mut v_sys_ram_avail, false) {
            metrics.insert("sys_ram_avail_mb".to_string(), st);
        }
        drop(v_sys_ram_avail);
        if let Some(st) = compute_stats_u32_in_place(&mut v_target_ram_ws, false) {
            metrics.insert("target_ram_ws_mb".to_string(), st);
        }
        drop(v_target_ram_ws);
        if let Some(st) = compute_stats_u32_in_place(&mut v_target_ram_pm, false) {
            metrics.insert("target_ram_pm_mb".to_string(), st);
        }
        drop(v_target_ram_pm);
    }
    if has_fps {
        if let Some(st) = compute_stats_u32_in_place(&mut v_fps_dfps, true) {
            metrics.insert("fps".to_string(), st);
        }
        drop(v_fps_dfps);
        if let Some(st) = compute_stats_u32_in_place(&mut v_frame_ms_avg, true) {
            metrics.insert("frame_ms_avg".to_string(), st);
        }
        drop(v_frame_ms_avg);
    }

    if has_vram_proc && has_gpu {
        let mut gap_vals: Vec<i32> = v_card_used
            .iter()
            .zip(v_target_local.iter())
            .zip(v_other_local.iter())
            .map(|((&c, &tl), &ol)| {
                (c as i64 - tl as i64 - ol as i64)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            })
            .collect();
        if let Some(st) = compute_stats_i32_in_place(&mut gap_vals) {
            metrics.insert("hidden_gap_mb".to_string(), st);
        }
    }

    if has_gpu {
        if let Some(st) = compute_stats_u32_in_place(&mut v_card_used, false) {
            metrics.insert("card_used_mb".to_string(), st);
        }
        drop(v_card_used);
        if let Some(st) = h_gpu_util.take().and_then(|h| h.into_stats(false)) {
            metrics.insert("gpu_util_pct".to_string(), st);
        }
        if let Some(st) = h_mem_util.take().and_then(|h| h.into_stats(false)) {
            metrics.insert("mem_util_pct".to_string(), st);
        }
        if let Some(st) = h_temp_c.take().and_then(|h| h.into_stats(false)) {
            metrics.insert("temp_c".to_string(), st);
        }
        if let Some(st) = h_power_dw.take().and_then(|h| h.into_stats(true)) {
            metrics.insert("power_w".to_string(), st);
        }
        if let Some(st) = h_gpu_clock.take().and_then(|h| h.into_stats(false)) {
            metrics.insert("gpu_clock_mhz".to_string(), st);
        }
    }
    if has_vram_proc {
        if let Some(st) = compute_stats_u32_in_place(&mut v_target_local, false) {
            metrics.insert("target_local_mb".to_string(), st);
        }
        drop(v_target_local);
        if let Some(st) = compute_stats_u32_in_place(&mut v_other_local, false) {
            metrics.insert("other_local_mb".to_string(), st);
        }
        drop(v_other_local);
    }
    if has_cpu {
        if let Some(st) = h_target_cpu.take().and_then(|h| h.into_stats(true)) {
            metrics.insert("target_cpu_pct".to_string(), st);
        }
    }
    if has_fps {
        if let Some(st) = compute_stats_u32_in_place(&mut v_frame_ms_max, true) {
            metrics.insert("frame_ms_max".to_string(), st);
        }
    }

    let fps_summary = if has_fps {
        if full_window {
            last_fps_session_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<FpsSessionSummary>(json).ok())
        } else if total_frames > 0 && dur_s > 0.05 {
            let fps_avg = round1(total_frames as f64 / dur_s);
            let avg_ms = if fps_avg > 0.01 {
                round1(1000.0 / fps_avg)
            } else {
                0.0
            };
            let (p95, p99, max_ms) = if v_frame_ms_max.is_empty() {
                (0.0, 0.0, 0.0)
            } else {
                let len = v_frame_ms_max.len();
                let idx_95 = (((len - 1) as f64 * 0.95).floor() as usize).min(len - 1);
                let idx_99 = (((len - 1) as f64 * 0.99).floor() as usize).min(len - 1);
                let (_, p95_ref, right) = v_frame_ms_max.select_nth_unstable(idx_95);
                let p95_u32 = *p95_ref;
                let max_u32 = right.iter().copied().max().unwrap_or(p95_u32).max(p95_u32);
                let p95_raw = p95_u32 as f64 / 10.0;
                let p99_raw = if idx_99 == idx_95 {
                    p95_raw
                } else {
                    *right.select_nth_unstable(idx_99 - idx_95 - 1).1 as f64 / 10.0
                };
                (round1(p95_raw), round1(p99_raw), round1(max_u32 as f64 / 10.0))
            };
            Some(FpsSessionSummary {
                total_frames,
                fps_avg,
                fps_p10: metrics.get("fps").map(|s| s.p10).unwrap_or(0.0),
                fps_med: metrics.get("fps").map(|s| s.med).unwrap_or(0.0),
                fps_1pct_low: if p99 > 0.01 { round1(1000.0 / p99) } else { 0.0 },
                fps_0_1pct_low: if max_ms > 0.01 {
                    round1(1000.0 / max_ms)
                } else {
                    0.0
                },
                frametime_ms_avg: avg_ms,
                frametime_ms_p95: p95,
                frametime_ms_p99: p99,
                frametime_ms_max: max_ms,
                hitches_50ms,
                hitches_100ms,
                dropped_ring_events: 0,
                etw_events_lost: 0,
                etw_buffers_lost: 0,
            })
        } else {
            None
        }
    } else {
        None
    };

    let mut throttle_pct = BTreeMap::new();
    if has_gpu_ext && n > 0 {
        for (k, c) in throttle_counts {
            throttle_pct.insert(k.to_string(), round1((c as f64 / n as f64) * 100.0));
        }
    }

    let mut session_drift = BTreeMap::new();
    if n >= 2 {
        if let (Some(wf), Some(wl)) = (win_first, win_last) {
            let (first, last) = if has_vram_proc {
                if let (Some((i, s_i)), Some((j, s_j))) = (first_active_vram, last_active_vram) {
                    if i < j {
                        (s_i, s_j)
                    } else {
                        (wf, wl)
                    }
                } else {
                    (wf, wl)
                }
            } else {
                (wf, wl)
            };
            if has_vram_proc {
                session_drift.insert(
                    "target_local_mb".to_string(),
                    (last.target_local_mb as f64) - (first.target_local_mb as f64),
                );
                session_drift.insert(
                    "target_shared_mb".to_string(),
                    (last.target_shared_mb as f64) - (first.target_shared_mb as f64),
                );
            }
            if has_ram {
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
    }

    let bytes_per_sample = if total_file_samples == 0 {
        0.0
    } else {
        (file_bytes as f64 / total_file_samples as f64 * 100.0).round() / 100.0
    };

    Ok(SummaryReport {
        tool_version: meta.tool_version,
        start_ts: format_epoch_ms(
            meta.start_epoch_ms
                .saturating_add(first_t.min(i64::MAX as u64) as i64),
        ),
        end_ts: format_epoch_ms(
            meta.start_epoch_ms
                .saturating_add(last_t.min(i64::MAX as u64) as i64),
        ),
        duration_s: round1(dur_s),
        interval_ms: meta.interval_ms,
        actual_hz,
        target_proc: meta.target_proc,
        gpu_name: meta.gpu_name,
        card_total_mb: meta.card_total_mb,
        samples: n,
        vmon_bytes: file_bytes,
        bytes_per_sample,
        fps: fps_summary,
        top_hitches: hitch_tracker.finish(),
        hitch_summary: cluster_tracker.finish(),
        metrics,
        throttle_pct,
        session_drift,
        event_counts,
        compact: compact_stats,
        update_available: None,
    })
}

struct IntTols {
    vram_mb: Option<u32>,
    shared_mb: Option<u32>,
    other_mb: Option<u32>,
    card_mb: Option<u32>,
    gpu_pct: Option<u32>,
    ram_mb: Option<u32>,
    sysfree_mb: Option<u32>,
    cpu_pct: f64,
    fps: f64,
}

impl IntTols {
    #[inline]
    fn floor_limit(v: f64) -> Option<u32> {
        if v.is_nan() || v >= u32::MAX as f64 {
            Some(u32::MAX)
        } else if v < 0.0 {
            None
        } else {
            Some(v.floor() as u32)
        }
    }

    fn from_tolerances(t: &Tolerances) -> Self {
        Self {
            vram_mb: Self::floor_limit(t.vram_mb),
            shared_mb: Self::floor_limit(t.shared_mb),
            other_mb: Self::floor_limit(t.other_mb),
            card_mb: Self::floor_limit(t.card_mb),
            gpu_pct: Self::floor_limit(t.gpu_pct),
            ram_mb: Self::floor_limit(t.ram_mb),
            sysfree_mb: Self::floor_limit(t.sysfree_mb),
            cpu_pct: t.cpu_pct,
            fps: t.fps,
        }
    }
}

#[inline]
fn exceeds_u32_tol(a: u32, b: u32, limit: Option<u32>) -> bool {
    match limit {
        Some(lim) => a.abs_diff(b) > lim,
        None => true,
    }
}

#[inline]
fn has_deviation(anchor: &Sample, cur: &Sample, mask: u32, tol: &IntTols) -> bool {
    if mask & CH_VRAM_PROC != 0
        && (exceeds_u32_tol(cur.target_local_mb, anchor.target_local_mb, tol.vram_mb)
            || exceeds_u32_tol(cur.target_shared_mb, anchor.target_shared_mb, tol.shared_mb)
            || exceeds_u32_tol(cur.other_local_mb, anchor.other_local_mb, tol.other_mb))
    {
        return true;
    }
    if mask & CH_GPU != 0
        && (exceeds_u32_tol(cur.card_used_mb, anchor.card_used_mb, tol.card_mb)
            || exceeds_u32_tol(cur.gpu_util_pct as u32, anchor.gpu_util_pct as u32, tol.gpu_pct))
    {
        return true;
    }
    if mask & CH_RAM != 0
        && (exceeds_u32_tol(cur.target_ram_ws_mb, anchor.target_ram_ws_mb, tol.ram_mb)
            || exceeds_u32_tol(cur.sys_ram_avail_mb, anchor.sys_ram_avail_mb, tol.sysfree_mb))
    {
        return true;
    }
    if mask & CH_CPU != 0
        && ((cur.target_cpu_dpct as f64 / 10.0) - (anchor.target_cpu_dpct as f64 / 10.0)).abs()
            > tol.cpu_pct
    {
        return true;
    }
    if mask & CH_FPS != 0
        && (anchor.fps_dfps > 0 || cur.fps_dfps > 0)
        && ((cur.fps_dfps as f64 / 10.0) - (anchor.fps_dfps as f64 / 10.0)).abs() > tol.fps
    {
        return true;
    }
    false
}

fn format_deviation_reasons(
    anchor: &Sample,
    cur: &Sample,
    mask: u32,
    tol: &Tolerances,
    out: &mut String,
) {
    out.clear();
    let mut chk = |lbl: &str, a: f64, c: f64, t: f64, unit: &str| {
        let d = c - a;
        if d.abs() > t {
            if !out.is_empty() {
                out.push(';');
            }
            let sign = if d > 0.0 { "+" } else { "" };
            let _ = write!(out, "{lbl}{sign}{d:.0}{unit}");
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
}

const DEC_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline]
fn push_u64(buf: &mut Vec<u8>, mut v: u64) {
    if v < 10 {
        buf.push(b'0' + v as u8);
        return;
    }
    if v < 100 {
        let idx = (v as usize) * 2;
        buf.extend_from_slice(&DEC_PAIRS[idx..idx + 2]);
        return;
    }
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    while v >= 100 {
        let rem = (v % 100) as usize;
        v /= 100;
        i -= 2;
        let idx = rem * 2;
        tmp[i] = DEC_PAIRS[idx];
        tmp[i + 1] = DEC_PAIRS[idx + 1];
    }
    if v < 10 {
        i -= 1;
        tmp[i] = b'0' + v as u8;
    } else {
        let idx = (v as usize) * 2;
        i -= 2;
        tmp[i] = DEC_PAIRS[idx];
        tmp[i + 1] = DEC_PAIRS[idx + 1];
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn push_i64(buf: &mut Vec<u8>, v: i64) {
    if v < 0 {
        buf.push(b'-');
        push_u64(buf, v.wrapping_neg() as u64);
    } else {
        push_u64(buf, v as u64);
    }
}

#[inline]
fn push_dec1_u32(buf: &mut Vec<u8>, v: u32) {
    push_u64(buf, (v / 10) as u64);
    buf.push(b'.');
    buf.push(b'0' + (v % 10) as u8);
}

#[inline]
fn write_dec1_range_fast(dst: &mut Vec<u8>, mn: u32, md: u32, mx: u32) {
    push_dec1_u32(dst, md);
    if mn != mx {
        dst.extend_from_slice(b" (");
        push_dec1_u32(dst, mn);
        dst.push(b'~');
        push_dec1_u32(dst, mx);
        dst.push(b')');
    }
}

#[inline]
fn push_hex_u32(buf: &mut Vec<u8>, mut v: u32) {
    buf.extend_from_slice(b"0x");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut tmp = [0u8; 8];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = HEX[(v & 0xF) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn push_csv_escaped_quoted(buf: &mut Vec<u8>, s: &str) {
    buf.push(b'"');
    for &b in s.as_bytes() {
        buf.push(if b == b'"' { b'\'' } else { b });
    }
    buf.push(b'"');
}

#[inline]
fn write_u64_range_fast(dst: &mut Vec<u8>, mn: u64, md: u64, mx: u64) {
    push_u64(dst, md);
    if mn != mx {
        dst.extend_from_slice(b" (");
        push_u64(dst, mn);
        dst.push(b'~');
        push_u64(dst, mx);
        dst.push(b')');
    }
}

#[inline]
fn write_range_stats<W: Write + ?Sized>(
    w: &mut W,
    mn: f64,
    md: f64,
    mx: f64,
    digits: usize,
) -> std::io::Result<()> {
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

fn write_u32_slice_range(
    dst: &mut Vec<u8>,
    vals: &mut [u32],
    div10: bool,
    digits: usize,
    nonzero_default: bool,
) -> std::io::Result<()> {
    let n = vals.len();
    if n == 0 {
        if nonzero_default {
            dst.extend_from_slice(if digits == 0 { b"0" } else { b"0.0" });
        }
        return Ok(());
    }
    if digits == 0 && !div10 {
        let (mn, md, mx) = if n == 1 {
            let v = vals[0] as u64;
            (v, v, v)
        } else if n == 2 {
            let (lo, hi) = if vals[0] <= vals[1] {
                (vals[0] as u64, vals[1] as u64)
            } else {
                (vals[1] as u64, vals[0] as u64)
            };
            (lo, (lo + hi + 1) / 2, hi)
        } else {
            let mut min_raw = vals[0];
            let mut max_raw = vals[0];
            for &v in vals.iter() {
                if v < min_raw {
                    min_raw = v;
                }
                if v > max_raw {
                    max_raw = v;
                }
            }
            let mid = n / 2;
            let (left, hi_ref, _) = vals.select_nth_unstable(mid);
            let hi = *hi_ref as u64;
            let md = if n % 2 == 1 {
                hi
            } else {
                let lo = left.iter().copied().max().unwrap_or(0) as u64;
                (lo + hi + 1) / 2
            };
            (min_raw as u64, md, max_raw as u64)
        };
        write_u64_range_fast(dst, mn, md, mx);
        return Ok(());
    }
    if div10 && digits == 1 {
        if n == 1 {
            push_dec1_u32(dst, vals[0]);
            return Ok(());
        }
        let (min_raw, lo_raw, hi_raw, max_raw, is_odd) = if n == 2 {
            let (lo, hi) = if vals[0] <= vals[1] {
                (vals[0], vals[1])
            } else {
                (vals[1], vals[0])
            };
            (lo, lo, hi, hi, false)
        } else {
            let mut min_raw = vals[0];
            let mut max_raw = vals[0];
            for &v in vals.iter() {
                if v < min_raw {
                    min_raw = v;
                }
                if v > max_raw {
                    max_raw = v;
                }
            }
            let mid = n / 2;
            let (left, hi_ref, _) = vals.select_nth_unstable(mid);
            let hi = *hi_ref;
            if n % 2 == 1 {
                (min_raw, hi, hi, max_raw, true)
            } else {
                let lo = left.iter().copied().max().unwrap_or(0);
                (min_raw, lo, hi, max_raw, false)
            }
        };
        if is_odd {
            write_dec1_range_fast(dst, min_raw, hi_raw, max_raw);
            return Ok(());
        }
        let sum = lo_raw as u64 + hi_raw as u64;
        if sum % 2 == 0 {
            write_dec1_range_fast(dst, min_raw, (sum / 2) as u32, max_raw);
            return Ok(());
        }
        let mn = min_raw as f64 / 10.0;
        let mx = max_raw as f64 / 10.0;
        let md = (lo_raw as f64 / 10.0 + hi_raw as f64 / 10.0) * 0.5;
        return write_range_stats(dst, mn, md, mx, 1);
    }
    let scale = |v: u32| if div10 { v as f64 / 10.0 } else { v as f64 };
    let (mn, md, mx) = if n == 1 {
        let v = scale(vals[0]);
        (v, v, v)
    } else if n == 2 {
        let (lo, hi) = if vals[0] <= vals[1] {
            (scale(vals[0]), scale(vals[1]))
        } else {
            (scale(vals[1]), scale(vals[0]))
        };
        (lo, (lo + hi) * 0.5, hi)
    } else {
        let mut min_raw = vals[0];
        let mut max_raw = vals[0];
        for &v in vals.iter() {
            if v < min_raw {
                min_raw = v;
            }
            if v > max_raw {
                max_raw = v;
            }
        }
        let mid = n / 2;
        let (left, hi_ref, _) = vals.select_nth_unstable(mid);
        let hi = scale(*hi_ref);
        let md = if n % 2 == 1 {
            hi
        } else {
            let lo = scale(left.iter().copied().max().unwrap_or(0));
            (lo + hi) * 0.5
        };
        (scale(min_raw), md, scale(max_raw))
    };
    write_range_stats(dst, mn, md, mx, digits)
}

fn write_compact_samples_cols<T: std::borrow::Borrow<Sample>>(
    dst: &mut Vec<u8>,
    samples: &[T],
    scratch: &mut Vec<u32>,
    vdrift: i64,
    has_fps: bool,
) -> std::io::Result<()> {
    if samples.len() == 1 {
        let s = samples[0].borrow();
        push_u64(dst, s.card_used_mb as u64);
        dst.push(b',');
        push_u64(dst, s.adapter_ded_mb as u64);
        dst.push(b',');
        push_u64(dst, s.target_local_mb as u64);
        dst.push(b',');
        push_u64(dst, s.target_shared_mb as u64);
        dst.push(b',');
        push_u64(dst, s.other_local_mb as u64);
        dst.push(b',');
        push_u64(dst, s.gpu_util_pct as u64);
        dst.push(b',');
        push_u64(dst, s.temp_c as u64);
        dst.push(b',');
        push_dec1_u32(dst, s.power_dw as u32);
        dst.push(b',');
        push_u64(dst, s.gpu_clock_mhz as u64);
        dst.push(b',');
        push_u64(dst, s.target_ram_ws_mb as u64);
        dst.push(b',');
        push_u64(dst, s.sys_ram_avail_mb as u64);
        dst.push(b',');
        push_dec1_u32(dst, s.target_cpu_dpct as u32);
        dst.push(b',');
        push_i64(dst, vdrift);
        if has_fps {
            dst.push(b',');
            push_dec1_u32(dst, s.fps_dfps);
            dst.push(b',');
            push_dec1_u32(dst, s.frame_ms_max_d);
        }
        return Ok(());
    }
    if samples.len() == 2 {
        let a = samples[0].borrow();
        let b = samples[1].borrow();
        #[inline]
        fn pair_u64(dst: &mut Vec<u8>, x: u32, y: u32) {
            let (lo, hi) = if x <= y {
                (x as u64, y as u64)
            } else {
                (y as u64, x as u64)
            };
            write_u64_range_fast(dst, lo, (lo + hi + 1) / 2, hi);
        }
        #[inline]
        fn pair_dec1(dst: &mut Vec<u8>, x: u32, y: u32) -> std::io::Result<()> {
            let (lo, hi) = if x <= y { (x, y) } else { (y, x) };
            let sum = lo as u64 + hi as u64;
            if sum % 2 == 0 {
                write_dec1_range_fast(dst, lo, (sum / 2) as u32, hi);
                Ok(())
            } else {
                write_range_stats(
                    dst,
                    lo as f64 / 10.0,
                    (lo as f64 / 10.0 + hi as f64 / 10.0) * 0.5,
                    hi as f64 / 10.0,
                    1,
                )
            }
        }
        pair_u64(dst, a.card_used_mb, b.card_used_mb);
        dst.push(b',');
        pair_u64(dst, a.adapter_ded_mb, b.adapter_ded_mb);
        dst.push(b',');
        pair_u64(dst, a.target_local_mb, b.target_local_mb);
        dst.push(b',');
        pair_u64(dst, a.target_shared_mb, b.target_shared_mb);
        dst.push(b',');
        pair_u64(dst, a.other_local_mb, b.other_local_mb);
        dst.push(b',');
        pair_u64(dst, a.gpu_util_pct as u32, b.gpu_util_pct as u32);
        dst.push(b',');
        pair_u64(dst, a.temp_c as u32, b.temp_c as u32);
        dst.push(b',');
        pair_dec1(dst, a.power_dw as u32, b.power_dw as u32)?;
        dst.push(b',');
        pair_u64(dst, a.gpu_clock_mhz as u32, b.gpu_clock_mhz as u32);
        dst.push(b',');
        pair_u64(dst, a.target_ram_ws_mb, b.target_ram_ws_mb);
        dst.push(b',');
        pair_u64(dst, a.sys_ram_avail_mb, b.sys_ram_avail_mb);
        dst.push(b',');
        pair_dec1(dst, a.target_cpu_dpct as u32, b.target_cpu_dpct as u32)?;
        dst.push(b',');
        push_i64(dst, vdrift);
        if has_fps {
            dst.push(b',');
            pair_dec1(dst, a.fps_dfps, b.fps_dfps)?;
            dst.push(b',');
            match (a.frame_ms_max_d > 0, b.frame_ms_max_d > 0) {
                (false, false) => dst.extend_from_slice(b"0.0"),
                (true, false) => push_dec1_u32(dst, a.frame_ms_max_d),
                (false, true) => push_dec1_u32(dst, b.frame_ms_max_d),
                (true, true) => pair_dec1(dst, a.frame_ms_max_d, b.frame_ms_max_d)?,
            }
        }
        return Ok(());
    }

    if scratch.capacity() < samples.len() {
        scratch.reserve(samples.len() - scratch.capacity());
    }
    macro_rules! col {
        ($getter:expr, $div10:expr, $digits:expr, $nz:expr) => {
            scratch.clear();
            scratch.extend(samples.iter().map(|s| $getter(s.borrow())));
            write_u32_slice_range(dst, scratch, $div10, $digits, $nz)?;
        };
    }

    col!(|x: &Sample| x.card_used_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.adapter_ded_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.target_local_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.target_shared_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.other_local_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.gpu_util_pct as u32, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.temp_c as u32, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.power_dw as u32, true, 1, false);
    dst.push(b',');
    col!(|x: &Sample| x.gpu_clock_mhz as u32, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.target_ram_ws_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.sys_ram_avail_mb, false, 0, false);
    dst.push(b',');
    col!(|x: &Sample| x.target_cpu_dpct as u32, true, 1, false);
    dst.push(b',');
    push_i64(dst, vdrift);
    if has_fps {
        dst.push(b',');
        col!(|x: &Sample| x.fps_dfps, true, 1, false);
        dst.push(b',');
        scratch.clear();
        scratch.extend(
            samples
                .iter()
                .map(|s| s.borrow().frame_ms_max_d)
                .filter(|&v| v > 0),
        );
        write_u32_slice_range(dst, scratch, true, 1, true)?;
    }
    Ok(())
}

#[cfg(test)]
fn finish_fmt_range<W: Write + ?Sized>(
    w: &mut W,
    scratch: &mut Vec<f64>,
    digits: usize,
) -> std::io::Result<()> {
    let n = scratch.len();
    if n == 0 {
        return Ok(());
    }
    let (mn, md, mx) = if n == 1 {
        let v = scratch[0];
        (v, v, v)
    } else if n == 2 {
        let (mn, mx) = if scratch[0] <= scratch[1] {
            (scratch[0], scratch[1])
        } else {
            (scratch[1], scratch[0])
        };
        (mn, (mn + mx) * 0.5, mx)
    } else {
        let mut mn = scratch[0];
        let mut mx = scratch[0];
        for &v in scratch.iter() {
            if v < mn {
                mn = v;
            }
            if v > mx {
                mx = v;
            }
        }
        let mid = n / 2;
        let (left, hi_ref, _) = scratch.select_nth_unstable_by(mid, f64::total_cmp);
        let hi = *hi_ref;
        let md = if n % 2 == 1 {
            hi
        } else {
            let lo = left.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (lo + hi) * 0.5
        };
        (mn, md, mx)
    };
    write_range_stats(w, mn, md, mx, digits)
}

#[cfg(test)]
fn write_fmt_range_nonzero<W: Write + ?Sized, F: Fn(&Sample) -> f64>(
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
    finish_fmt_range(w, scratch, digits)
}

const SEG_INLINE_LIMIT: usize = 4096;

struct CompactFreqAcc {
    card_used_mb: Vec<u32>,
    adapter_ded_mb: Vec<u32>,
    target_local_mb: Vec<u32>,
    target_shared_mb: Vec<u32>,
    other_local_mb: Vec<u32>,
    gpu_util_pct: BoundedHist,
    temp_c: BoundedHist,
    power_dw: BoundedHist,
    gpu_clock_mhz: BoundedHist,
    target_ram_ws_mb: Vec<u32>,
    sys_ram_avail_mb: Vec<u32>,
    target_cpu_dpct: BoundedHist,
    fps_dfps: Vec<u32>,
    frame_ms_max_d: Vec<u32>,
}

impl CompactFreqAcc {
    fn new() -> Self {
        Self {
            card_used_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            adapter_ded_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            target_local_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            target_shared_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            other_local_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            gpu_util_pct: BoundedHist::new(256),
            temp_c: BoundedHist::new(256),
            power_dw: BoundedHist::new(16384),
            gpu_clock_mhz: BoundedHist::new(4096),
            target_ram_ws_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            sys_ram_avail_mb: Vec::with_capacity(SEG_INLINE_LIMIT),
            target_cpu_dpct: BoundedHist::new(2048),
            fps_dfps: Vec::with_capacity(SEG_INLINE_LIMIT),
            frame_ms_max_d: Vec::with_capacity(SEG_INLINE_LIMIT),
        }
    }

    fn clear(&mut self) {
        self.card_used_mb.clear();
        self.adapter_ded_mb.clear();
        self.target_local_mb.clear();
        self.target_shared_mb.clear();
        self.other_local_mb.clear();
        self.gpu_util_pct.clear();
        self.temp_c.clear();
        self.power_dw.clear();
        self.gpu_clock_mhz.clear();
        self.target_ram_ws_mb.clear();
        self.sys_ram_avail_mb.clear();
        self.target_cpu_dpct.clear();
        self.fps_dfps.clear();
        self.frame_ms_max_d.clear();
    }

    #[inline]
    fn push(&mut self, s: &Sample, has_fps: bool) {
        self.card_used_mb.push(s.card_used_mb);
        self.adapter_ded_mb.push(s.adapter_ded_mb);
        self.target_local_mb.push(s.target_local_mb);
        self.target_shared_mb.push(s.target_shared_mb);
        self.other_local_mb.push(s.other_local_mb);
        self.gpu_util_pct.push(s.gpu_util_pct as u32);
        self.temp_c.push(s.temp_c as u32);
        self.power_dw.push(s.power_dw as u32);
        self.gpu_clock_mhz.push(s.gpu_clock_mhz as u32);
        self.target_ram_ws_mb.push(s.target_ram_ws_mb);
        self.sys_ram_avail_mb.push(s.sys_ram_avail_mb);
        self.target_cpu_dpct.push(s.target_cpu_dpct as u32);
        if has_fps {
            self.fps_dfps.push(s.fps_dfps);
            if s.frame_ms_max_d > 0 {
                self.frame_ms_max_d.push(s.frame_ms_max_d);
            }
        }
    }

    fn write_all_cols(
        &mut self,
        dst: &mut Vec<u8>,
        vdrift: i64,
        has_fps: bool,
    ) -> std::io::Result<()> {
        write_u32_slice_range(dst, &mut self.card_used_mb, false, 0, false)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.adapter_ded_mb, false, 0, false)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.target_local_mb, false, 0, false)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.target_shared_mb, false, 0, false)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.other_local_mb, false, 0, false)?;
        dst.push(b',');
        self.gpu_util_pct.write_range(dst, false, 0)?;
        dst.push(b',');
        self.temp_c.write_range(dst, false, 0)?;
        dst.push(b',');
        self.power_dw.write_range(dst, true, 1)?;
        dst.push(b',');
        self.gpu_clock_mhz.write_range(dst, false, 0)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.target_ram_ws_mb, false, 0, false)?;
        dst.push(b',');
        write_u32_slice_range(dst, &mut self.sys_ram_avail_mb, false, 0, false)?;
        dst.push(b',');
        self.target_cpu_dpct.write_range(dst, true, 1)?;
        dst.push(b',');
        push_i64(dst, vdrift);
        if has_fps {
            dst.push(b',');
            write_u32_slice_range(dst, &mut self.fps_dfps, true, 1, false)?;
            dst.push(b',');
            write_u32_slice_range(dst, &mut self.frame_ms_max_d, true, 1, true)?;
        }
        Ok(())
    }
}

struct StreamingSegment {
    first: Option<Sample>,
    last: Option<Sample>,
    count: usize,
    samples: Vec<Sample>,
    overflow: Option<Box<CompactFreqAcc>>,
    in_overflow: bool,
}

impl StreamingSegment {
    fn new() -> Self {
        Self {
            first: None,
            last: None,
            count: 0,
            samples: Vec::with_capacity(256),
            overflow: None,
            in_overflow: false,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn clear(&mut self) {
        self.first = None;
        self.last = None;
        self.count = 0;
        self.samples.clear();
        if let Some(ref mut acc) = self.overflow {
            acc.clear();
        }
        self.in_overflow = false;
    }

    fn push(&mut self, s: Sample, has_fps: bool) {
        if self.count == 0 {
            self.first = Some(s);
        }
        self.last = Some(s);
        self.count += 1;

        if !self.in_overflow {
            if self.samples.len() < SEG_INLINE_LIMIT {
                self.samples.push(s);
                return;
            }
            let acc = self
                .overflow
                .get_or_insert_with(|| Box::new(CompactFreqAcc::new()));
            acc.clear();
            for prev in self.samples.drain(..) {
                acc.push(&prev, has_fps);
            }
            acc.push(&s, has_fps);
            self.in_overflow = true;
        } else if let Some(ref mut acc) = self.overflow {
            acc.push(&s, has_fps);
        }
    }
}

fn write_compact_header<W: Write + ?Sized>(w: &mut W, has_fps: bool) -> std::io::Result<()> {
    if has_fps {
        writeln!(
            w,
            "kind,start_s,end_s,duration_s,samples,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,gpu_util_pct,temp_c,power_w,gpu_clock_mhz,target_ram_ws_mb,sys_ram_avail_mb,target_cpu_pct,vram_drift_mb,fps,frame_ms_max,top_others,trigger_reason"
        )
    } else {
        writeln!(
            w,
            "kind,start_s,end_s,duration_s,samples,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,gpu_util_pct,temp_c,power_w,gpu_clock_mhz,target_ram_ws_mb,sys_ram_avail_mb,target_cpu_pct,vram_drift_mb,top_others,trigger_reason"
        )
    }
}

#[inline]
fn write_compact_row_prefix(
    dst: &mut Vec<u8>,
    kind: &str,
    first_t_ms: u64,
    last_t_ms: u64,
    interval_ms: u32,
    n: usize,
) -> std::io::Result<()> {
    let raw_dur_ms = last_t_ms.saturating_sub(first_t_ms);
    let min_dur_ms = interval_ms as u64;
    let dur_ms = raw_dur_ms.max(min_dur_ms);
    if first_t_ms % 100 == 0
        && last_t_ms % 100 == 0
        && dur_ms % 100 == 0
        && first_t_ms / 100 <= u32::MAX as u64
        && last_t_ms / 100 <= u32::MAX as u64
        && dur_ms / 100 <= u32::MAX as u64
    {
        dst.extend_from_slice(kind.as_bytes());
        dst.push(b',');
        push_dec1_u32(dst, (first_t_ms / 100) as u32);
        dst.push(b',');
        push_dec1_u32(dst, (last_t_ms / 100) as u32);
        dst.push(b',');
        push_dec1_u32(dst, (dur_ms / 100) as u32);
        dst.push(b',');
        push_u64(dst, n as u64);
        dst.push(b',');
        return Ok(());
    }
    let dur = (raw_dur_ms as f64 / 1000.0).max(min_dur_ms as f64 / 1000.0);
    write!(
        dst,
        "{},{:.1},{:.1},{:.1},{},",
        kind,
        first_t_ms as f64 / 1000.0,
        last_t_ms as f64 / 1000.0,
        dur,
        n
    )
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
    write_compact_header(&mut w, has_fps).map_err(|e| e.to_string())?;

    let samples = &data.samples;
    if samples.is_empty() {
        w.flush().map_err(|e| e.to_string())?;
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
    let int_tol = IntTols::from_tolerances(tol);
    let mut seg: Vec<&Sample> = Vec::new();
    let mut anchor = &samples[0];
    let mut pending_reason = "start".to_string();
    let mut next_reason = String::with_capacity(64);
    let mut streak = 0usize;

    let mut compact_segments = 0usize;
    let mut steady_segments = 0usize;
    let mut steady_samples = 0usize;
    let mut ev_cursor = 0usize;
    let mut cur_top_others = "";
    let mut scratch: Vec<u32> = Vec::with_capacity(256);
    let mut out_buf: Vec<u8> = Vec::with_capacity(32 * 1024 + 512);

    let mut emit = |s: &[&Sample], reason: &str| -> Result<(), String> {
        if s.is_empty() {
            return Ok(());
        }
        let n = s.len();
        let first = s[0];
        let last = s[n - 1];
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

        let mut write_row = || -> std::io::Result<()> {
            out_buf.reserve(512);
            write_compact_row_prefix(
                &mut out_buf,
                kind,
                first.t_ms,
                last.t_ms,
                data.meta.interval_ms,
                n,
            )?;
            write_compact_samples_cols(&mut out_buf, s, &mut scratch, vdrift, has_fps)?;
            out_buf.push(b',');
            push_csv_escaped_quoted(&mut out_buf, cur_top_others);
            out_buf.push(b',');
            push_csv_escaped_quoted(&mut out_buf, reason);
            out_buf.push(b'\n');
            if out_buf.len() >= 32 * 1024 {
                w.write_all(&out_buf)?;
                out_buf.clear();
            }
            Ok(())
        };
        write_row().map_err(|e| e.to_string())
    };

    for cur in samples {
        if seg.is_empty() {
            seg.push(cur);
            anchor = cur;
            continue;
        }
        if !has_deviation(anchor, cur, data.channel_mask, &int_tol) {
            streak = 0;
            seg.push(cur);
        } else {
            streak += 1;
            if streak >= debounce {
                emit(&seg, &pending_reason)?;
                seg.clear();
                seg.push(cur);
                format_deviation_reasons(anchor, cur, data.channel_mask, tol, &mut next_reason);
                std::mem::swap(&mut pending_reason, &mut next_reason);
                anchor = cur;
                streak = 0;
            } else {
                seg.push(cur);
            }
        }
    }
    if !seg.is_empty() {
        emit(&seg, &pending_reason)?;
    }
    if !out_buf.is_empty() {
        w.write_all(&out_buf).map_err(|e| e.to_string())?;
        out_buf.clear();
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

fn load_next_compact_batch(
    reader: &mut VmonStreamReader,
    cur_samples: &mut Vec<Sample>,
    next_samples: &mut Vec<Sample>,
    pending_events: &mut VecDeque<EventRecord>,
    eof: &mut bool,
) -> std::io::Result<bool> {
    std::mem::swap(cur_samples, next_samples);
    next_samples.clear();

    while cur_samples.is_empty() && !*eof {
        match reader.next_block_header()? {
            None => {
                *eof = true;
            }
            Some(NextBlockHeader::Sample { payload_len }) => {
                if !reader.read_payload(payload_len)?
                    || !reader.decode_sample_block_into(cur_samples)?
                {
                    *eof = true;
                    break;
                }
            }
            Some(NextBlockHeader::Event { payload_len }) => {
                if !reader.read_payload(payload_len)?
                    || !reader.decode_event_block_into(pending_events)?
                {
                    *eof = true;
                    break;
                }
            }
            Some(NextBlockHeader::Other { payload_len, .. }) => {
                reader.skip_payload(payload_len)?;
            }
        }
    }

    if cur_samples.is_empty() {
        return Ok(false);
    }

    // Look ahead and consume trailing TAG_EVENT_BLOCKs up to the next TAG_SAMPLE_BLOCK (or EOF)
    // so `top_others` attached to the current sample window never lags by a block.
    while !*eof {
        match reader.next_block_header()? {
            None => {
                *eof = true;
            }
            Some(NextBlockHeader::Sample { payload_len }) => {
                if !reader.read_payload(payload_len)?
                    || !reader.decode_sample_block_into(next_samples)?
                {
                    *eof = true;
                    break;
                }
                if !next_samples.is_empty() {
                    break;
                }
            }
            Some(NextBlockHeader::Event { payload_len }) => {
                if !reader.read_payload(payload_len)?
                    || !reader.decode_event_block_into(pending_events)?
                {
                    *eof = true;
                    break;
                }
            }
            Some(NextBlockHeader::Other { payload_len, .. }) => {
                reader.skip_payload(payload_len)?;
            }
        }
    }

    Ok(true)
}

pub fn write_compact_csv_streaming(
    vmon_path: &Path,
    out_path: &Path,
    tol: &CompactTol,
    debounce: usize,
) -> std::io::Result<CompactStats> {
    let mut reader = VmonStreamReader::open(vmon_path)?;
    let channel_mask = reader.channel_mask();
    let interval_ms = reader.meta().interval_ms;
    let has_fps = channel_mask & CH_FPS != 0;

    let file = File::create(out_path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    write_compact_header(&mut w, has_fps)?;

    let min_steady = ((2000 / interval_ms.max(1)) as usize).max(5);
    let debounce = debounce.max(1);
    let int_tol = IntTols::from_tolerances(tol);

    let mut seg = StreamingSegment::new();
    let mut anchor = Sample::default();
    let mut pending_reason = String::from("start");
    let mut next_reason = String::with_capacity(64);
    let mut streak = 0usize;

    let mut raw_n = 0usize;
    let mut compact_segments = 0usize;
    let mut steady_segments = 0usize;
    let mut steady_samples = 0usize;

    let mut cur_samples: Vec<Sample> = Vec::with_capacity(256);
    let mut next_samples: Vec<Sample> = Vec::with_capacity(256);
    let mut pending_events: VecDeque<EventRecord> = VecDeque::new();
    let mut cur_top_others = String::new();
    let mut scratch: Vec<u32> = Vec::with_capacity(256);
    let mut out_buf: Vec<u8> = Vec::with_capacity(32 * 1024 + 512);
    let mut eof = false;

    let mut emit = |seg: &mut StreamingSegment,
                    pending_events: &mut VecDeque<EventRecord>,
                    reason: &str|
     -> std::io::Result<()> {
        let (Some(first), Some(last)) = (seg.first, seg.last) else {
            return Ok(());
        };
        let n = seg.count;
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

        while pending_events.front().is_some_and(|ev| ev.t_ms <= last.t_ms) {
            if let Some(ev) = pending_events.pop_front() {
                if ev.kind == "top_others" {
                    cur_top_others = ev.data;
                }
            }
        }

        let vdrift = (last.target_local_mb as i64) - (first.target_local_mb as i64);

        out_buf.reserve(512);
        write_compact_row_prefix(
            &mut out_buf,
            kind,
            first.t_ms,
            last.t_ms,
            interval_ms,
            n,
        )?;

        if !seg.in_overflow {
            write_compact_samples_cols(&mut out_buf, &seg.samples, &mut scratch, vdrift, has_fps)?;
        } else if let Some(ref mut acc) = seg.overflow {
            acc.write_all_cols(&mut out_buf, vdrift, has_fps)?;
        }

        out_buf.push(b',');
        push_csv_escaped_quoted(&mut out_buf, &cur_top_others);
        out_buf.push(b',');
        push_csv_escaped_quoted(&mut out_buf, reason);
        out_buf.push(b'\n');
        if out_buf.len() >= 32 * 1024 {
            w.write_all(&out_buf)?;
            out_buf.clear();
        }
        seg.clear();
        Ok(())
    };

    while load_next_compact_batch(
        &mut reader,
        &mut cur_samples,
        &mut next_samples,
        &mut pending_events,
        &mut eof,
    )? {
        for &cur in &cur_samples {
            raw_n += 1;
            if seg.is_empty() {
                seg.push(cur, has_fps);
                anchor = cur;
                continue;
            }
            if !has_deviation(&anchor, &cur, channel_mask, &int_tol) {
                streak = 0;
                seg.push(cur, has_fps);
            } else {
                streak += 1;
                if streak >= debounce {
                    emit(&mut seg, &mut pending_events, &pending_reason)?;
                    seg.push(cur, has_fps);
                    format_deviation_reasons(&anchor, &cur, channel_mask, tol, &mut next_reason);
                    std::mem::swap(&mut pending_reason, &mut next_reason);
                    anchor = cur;
                    streak = 0;
                } else {
                    seg.push(cur, has_fps);
                }
            }
        }
    }

    if !seg.is_empty() {
        emit(&mut seg, &mut pending_events, &pending_reason)?;
    }
    if !out_buf.is_empty() {
        w.write_all(&out_buf)?;
        out_buf.clear();
    }
    w.flush()?;

    if raw_n == 0 {
        return Ok(CompactStats {
            raw_samples: 0,
            compact_segments: 0,
            steady_segments: 0,
            steady_samples_pct: 0.0,
            row_reduction_pct: 0.0,
        });
    }

    Ok(CompactStats {
        raw_samples: raw_n,
        compact_segments,
        steady_segments,
        steady_samples_pct: round1((steady_samples as f64 / raw_n as f64) * 100.0),
        row_reduction_pct: round1((1.0 - compact_segments as f64 / raw_n as f64) * 100.0),
    })
}

fn write_slice_header<W: Write + ?Sized>(out: &mut W, has_fps: bool) -> std::io::Result<()> {
    if has_fps {
        writeln!(
            out,
            "timestamp,t_ms,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,other_shared_mb,gpu_util_pct,mem_util_pct,temp_c,power_w,gpu_clock_mhz,throttle_mask,pcie_tx_kb,pcie_rx_kb,sys_ram_avail_mb,target_ram_ws_mb,target_ram_pm_mb,target_handles,target_cpu_pct,fps,frame_ms_avg,frame_ms_max,presents"
        )
    } else {
        writeln!(
            out,
            "timestamp,t_ms,card_used_mb,adapter_ded_mb,target_local_mb,target_shared_mb,other_local_mb,other_shared_mb,gpu_util_pct,mem_util_pct,temp_c,power_w,gpu_clock_mhz,throttle_mask,pcie_tx_kb,pcie_rx_kb,sys_ram_avail_mb,target_ram_ws_mb,target_ram_pm_mb,target_handles,target_cpu_pct"
        )
    }
}

#[inline]
fn append_slice_row(
    chunk_buf: &mut Vec<u8>,
    ts_fmt: &mut EpochMsFormatter,
    start_epoch_ms: i64,
    s: &Sample,
    has_fps: bool,
) -> std::io::Result<()> {
    chunk_buf.reserve(320);
    ts_fmt.write_to(
        chunk_buf,
        start_epoch_ms.saturating_add(s.t_ms.min(i64::MAX as u64) as i64),
    )?;
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.t_ms);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.card_used_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.adapter_ded_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.target_local_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.target_shared_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.other_local_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.other_shared_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.gpu_util_pct as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.mem_util_pct as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.temp_c as u64);
    chunk_buf.push(b',');
    push_dec1_u32(chunk_buf, s.power_dw as u32);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.gpu_clock_mhz as u64);
    chunk_buf.push(b',');
    push_hex_u32(chunk_buf, s.throttle_mask);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.pcie_tx_kb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.pcie_rx_kb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.sys_ram_avail_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.target_ram_ws_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.target_ram_pm_mb as u64);
    chunk_buf.push(b',');
    push_u64(chunk_buf, s.target_handles as u64);
    chunk_buf.push(b',');
    push_dec1_u32(chunk_buf, s.target_cpu_dpct as u32);
    if has_fps {
        chunk_buf.push(b',');
        push_dec1_u32(chunk_buf, s.fps_dfps);
        chunk_buf.push(b',');
        push_dec1_u32(chunk_buf, s.frame_ms_avg_d);
        chunk_buf.push(b',');
        push_dec1_u32(chunk_buf, s.frame_ms_max_d);
        chunk_buf.push(b',');
        push_u64(chunk_buf, s.present_count as u64);
    }
    chunk_buf.push(b'\n');
    Ok(())
}

#[allow(dead_code)]
pub fn write_slice_csv<W: Write>(
    data: &VmonData,
    from_s: Option<f64>,
    to_s: Option<f64>,
    mut out: W,
) -> Result<usize, String> {
    let win = filter_window(&data.samples, from_s, to_s);
    let has_fps = data.channel_mask & CH_FPS != 0;
    write_slice_header(&mut out, has_fps).map_err(|e| e.to_string())?;

    let mut ts_fmt = EpochMsFormatter::new();
    let mut chunk_buf = Vec::with_capacity(32 * 1024 + 512);
    for s in win {
        append_slice_row(&mut chunk_buf, &mut ts_fmt, data.meta.start_epoch_ms, s, has_fps)
            .map_err(|e| e.to_string())?;
        if chunk_buf.len() >= 32 * 1024 {
            out.write_all(&chunk_buf).map_err(|e| e.to_string())?;
            chunk_buf.clear();
        }
    }
    if !chunk_buf.is_empty() {
        out.write_all(&chunk_buf).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(win.len())
}

pub fn write_slice_csv_streaming(
    vmon_path: &Path,
    out: &mut dyn Write,
    from_s: Option<f64>,
    to_s: Option<f64>,
) -> std::io::Result<usize> {
    let mut reader = VmonStreamReader::open(vmon_path)?;
    let has_fps = reader.channel_mask() & CH_FPS != 0;
    let start_epoch_ms = reader.meta().start_epoch_ms;
    write_slice_header(out, has_fps)?;

    let min_ms = from_s.map(|s| (s * 1000.0) as u64).unwrap_or(0);
    let max_ms = to_s.map(|s| (s * 1000.0) as u64).unwrap_or(u64::MAX);

    if min_ms > max_ms {
        out.flush()?;
        return Ok(0);
    }

    if min_ms > 0 {
        let _ = reader.seek_to_time_ms(min_ms)?;
    }

    let mut ts_fmt = EpochMsFormatter::new();
    let mut chunk_buf = Vec::with_capacity(32 * 1024 + 512);
    let mut samples_buf: Vec<Sample> = Vec::with_capacity(256);
    let mut rows = 0usize;

    'blocks: while let Some(hdr) = reader.next_block_header()? {
        match hdr {
            NextBlockHeader::Sample { payload_len } => {
                if reader.cur_t_ms() > max_ms {
                    break;
                }
                if !reader.read_payload(payload_len)? {
                    break;
                }
                if !reader.decode_sample_block_if_reaches(min_ms, &mut samples_buf)? {
                    break;
                }
                for s in &samples_buf {
                    if s.t_ms < min_ms {
                        continue;
                    }
                    if s.t_ms > max_ms {
                        break 'blocks;
                    }
                    append_slice_row(&mut chunk_buf, &mut ts_fmt, start_epoch_ms, s, has_fps)?;
                    if chunk_buf.len() >= 32 * 1024 {
                        out.write_all(&chunk_buf)?;
                        chunk_buf.clear();
                    }
                    rows += 1;
                }
            }
            NextBlockHeader::Event { payload_len }
            | NextBlockHeader::Other { payload_len, .. } => {
                reader.skip_payload(payload_len)?;
            }
        }
    }

    if !chunk_buf.is_empty() {
        out.write_all(&chunk_buf)?;
    }
    out.flush()?;
    Ok(rows)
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

    #[test]
    fn epoch_formatter_handles_cache_and_bounds() {
        let mut fmt = EpochMsFormatter::new();
        let s1 = fmt.format_string(1_700_000_000_123);
        let s2 = fmt.format_string(1_700_000_000_987);
        assert_eq!(&s1[..19], &s2[..19]);
        assert!(s1.ends_with(".123"));
        assert!(s2.ends_with(".987"));
        // Pre-1601 falls back cleanly without underflow/panic
        let pre = fmt.format_string(i64::MIN / 2);
        assert!(!pre.is_empty());
    }

    #[test]
    fn streaming_slice_and_compact_match_in_memory() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter};
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.2.1".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(99),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let p = dir.join(format!("ivmon_test_stream_analyze_{}.vmon", std::process::id()));
        let b1: Vec<Sample> = (1..=6)
            .map(|i| Sample {
                t_ms: i * 100,
                dt_ms: 100,
                card_used_mb: 3000,
                target_local_mb: 2500,
                ..Default::default()
            })
            .collect();
        let b2: Vec<Sample> = (7..=12)
            .map(|i| Sample {
                t_ms: i * 100,
                dt_ms: 100,
                card_used_mb: 3500,
                target_local_mb: 3000,
                ..Default::default()
            })
            .collect();
        {
            let mut w = VmonWriter::create(&p, CH_GPU | CH_VRAM_PROC, &meta, 3).unwrap();
            w.write_sample_block(&b1).unwrap();
            w.write_event_block(&[EventRecord {
                t_ms: 600,
                kind: "top_others".to_string(),
                data: "dwm:80MB".to_string(),
            }])
            .unwrap();
            w.write_sample_block(&b2).unwrap();
            w.finish().unwrap();
        }

        let data = read_vmon(&p).unwrap();

        let mut mem_slice = Vec::new();
        let n_mem = write_slice_csv(&data, Some(0.4), Some(0.9), &mut mem_slice).unwrap();
        let mut str_slice = Vec::new();
        let n_str =
            write_slice_csv_streaming(&p, &mut str_slice, Some(0.4), Some(0.9)).unwrap();
        assert_eq!(n_mem, n_str);
        assert_eq!(mem_slice, str_slice);

        let tol = Tolerances::default();
        let c_mem_path = dir.join(format!("ivmon_test_compact_mem_{}.csv", std::process::id()));
        let c_str_path = dir.join(format!("ivmon_test_compact_str_{}.csv", std::process::id()));
        let st_mem = write_compact_csv(&data, &tol, 1, &c_mem_path).unwrap();
        let st_str = write_compact_csv_streaming(&p, &c_str_path, &tol, 1).unwrap();
        assert_eq!(st_mem.raw_samples, st_str.raw_samples);
        assert_eq!(st_mem.compact_segments, st_str.compact_segments);
        assert_eq!(
            std::fs::read(&c_mem_path).unwrap(),
            std::fs::read(&c_str_path).unwrap()
        );

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&c_mem_path);
        let _ = std::fs::remove_file(&c_str_path);
    }

    #[test]
    fn streaming_summary_matches_in_memory_multiblock() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_ALL};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.2.1".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(1234),
            gpu_name: Some("RTX 4090".to_string()),
            card_total_mb: 24576,
            luid: None,
            zstd_level: 3,
        };

        let p = dir.join(format!("ivmon_test_stream_summary_{}.vmon", std::process::id()));
        let make_sample = |i: u64| -> Sample {
            let hitch = match i {
                5 => 750,
                14 => 1420,
                22 => 610,
                _ => 167,
            };
            Sample {
                t_ms: i * 100,
                dt_ms: 100,
                card_used_mb: 4000 + (i as u32 * 50),
                throttle_mask: if i % 4 == 0 { 0x04 } else { 0 },
                pcie_tx_kb: 1200 + (i as u32 * 15),
                pcie_rx_kb: 800 + (i as u32 * 10),
                adapter_ded_mb: 3900 + (i as u32 * 45),
                target_local_mb: if i < 2 { 20 } else { 3000 + (i as u32 * 40) },
                target_shared_mb: 200 + (i as u32 * 3),
                other_local_mb: 500 + (i as u32 * 2),
                other_shared_mb: 100 + (i as u32),
                sys_ram_avail_mb: 16000 - (i as u32 * 20),
                target_ram_ws_mb: 4096 + (i as u32 * 12),
                target_ram_pm_mb: 5120 + (i as u32 * 15),
                target_handles: 900 + (i as u32 * 5),
                fps_dfps: if hitch >= 500 { 220 } else { 600 + (i as u32 * 2) },
                frame_ms_avg_d: 166 + (i as u32 % 5),
                frame_ms_max_d: hitch,
                temp_c: 55 + (i as u16 % 15),
                power_dw: 2200 + (i as u16 * 25),
                gpu_clock_mhz: 2500 + (i as u16 * 10),
                target_cpu_dpct: 350 + (i as u16 * 8),
                present_count: 6,
                gpu_util_pct: 70 + (i as u8 % 25),
                mem_util_pct: 40 + (i as u8 % 20),
            }
        };

        let b1: Vec<Sample> = (1..=10).map(make_sample).collect();
        let b2: Vec<Sample> = (11..=20).map(make_sample).collect();
        let b3: Vec<Sample> = (21..=30).map(make_sample).collect();

        let fps_session = FpsSessionSummary {
            total_frames: 180,
            fps_avg: 60.0,
            fps_p10: 45.0,
            fps_med: 60.0,
            fps_1pct_low: 25.0,
            fps_0_1pct_low: 7.0,
            frametime_ms_avg: 16.7,
            frametime_ms_p95: 35.0,
            frametime_ms_p99: 40.0,
            frametime_ms_max: 142.0,
            hitches_50ms: 3,
            hitches_100ms: 1,
            dropped_ring_events: 0,
            etw_events_lost: 0,
            etw_buffers_lost: 0,
        };

        {
            let mut w = VmonWriter::create(&p, CH_ALL, &meta, 3).unwrap();
            w.write_sample_block(&b1).unwrap();
            w.write_event_block(&[EventRecord {
                t_ms: 500,
                kind: "top_others".to_string(),
                data: "dwm:50MB".to_string(),
            }])
            .unwrap();
            w.write_sample_block(&b2).unwrap();
            w.write_event_block(&[EventRecord {
                t_ms: 1400,
                kind: "fps_hitch".to_string(),
                data: "142.0ms".to_string(),
            }])
            .unwrap();
            w.write_sample_block(&b3).unwrap();
            w.write_event_block(&[EventRecord {
                t_ms: 3000,
                kind: "fps_session".to_string(),
                data: serde_json::to_string(&fps_session).unwrap(),
            }])
            .unwrap();
            w.finish().unwrap();
        }

        let data = read_vmon(&p).unwrap();

        let assert_reports_eq = |a: &SummaryReport, b: &SummaryReport| {
            assert_eq!(a.tool_version, b.tool_version);
            assert_eq!(a.start_ts, b.start_ts);
            assert_eq!(a.end_ts, b.end_ts);
            assert_eq!(a.duration_s, b.duration_s);
            assert_eq!(a.interval_ms, b.interval_ms);
            assert_eq!(a.actual_hz, b.actual_hz);
            assert_eq!(a.target_proc, b.target_proc);
            assert_eq!(a.gpu_name, b.gpu_name);
            assert_eq!(a.card_total_mb, b.card_total_mb);
            assert_eq!(a.samples, b.samples);
            assert_eq!(a.vmon_bytes, b.vmon_bytes);
            assert_eq!(a.bytes_per_sample, b.bytes_per_sample);
            assert_eq!(a.fps, b.fps);
            assert_eq!(a.top_hitches, b.top_hitches);
            assert_eq!(a.hitch_summary, b.hitch_summary);
            assert_eq!(a.metrics.len(), b.metrics.len());
            for (k, va) in &a.metrics {
                let vb = b.metrics.get(k).unwrap_or_else(|| panic!("missing metric {k}"));
                assert_eq!(va.min, vb.min, "min mismatch for {k}");
                assert_eq!(va.p10, vb.p10, "p10 mismatch for {k}");
                assert_eq!(va.med, vb.med, "med mismatch for {k}");
                assert_eq!(va.avg, vb.avg, "avg mismatch for {k}");
                assert_eq!(va.p90, vb.p90, "p90 mismatch for {k}");
                assert_eq!(va.max, vb.max, "max mismatch for {k}");
            }
            assert_eq!(a.throttle_pct, b.throttle_pct);
            assert_eq!(a.session_drift, b.session_drift);
            assert_eq!(a.event_counts, b.event_counts);
        };

        // 1. Full window comparison
        let rep_mem = build_summary(&data, None, None, None);
        let rep_str = build_summary_streaming(&p, None, None, None).unwrap();
        assert_reports_eq(&rep_mem, &rep_str);
        assert_eq!(rep_str.top_hitches.len(), 3);
        assert_eq!(rep_str.top_hitches[0].t_s, 1.4);
        assert_eq!(rep_str.top_hitches[0].frame_ms_max, 142.0);
        assert_eq!(rep_str.top_hitches[1].t_s, 0.5);
        assert_eq!(rep_str.top_hitches[2].t_s, 2.2);

        // 2. Sliced window comparison across block boundaries
        let win_mem = build_summary(&data, Some(0.5), Some(2.2), None);
        let win_str = build_summary_streaming(&p, Some(0.5), Some(2.2), None).unwrap();
        assert_reports_eq(&win_mem, &win_str);
        assert_eq!(win_str.samples, 18);

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn streaming_compact_overflow_matches_in_memory() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_ALL};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.2.1".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(99),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let p = dir.join(format!("ivmon_test_compact_overflow_{}.vmon", std::process::id()));
        let samples: Vec<Sample> = (1..=4205)
            .map(|i| Sample {
                t_ms: i * 100,
                dt_ms: 100,
                card_used_mb: 3500 + (i as u32 % 15),
                adapter_ded_mb: 3400 + (i as u32 % 10),
                target_local_mb: 2500 + (i as u32 % 12),
                target_shared_mb: 200 + (i as u32 % 5),
                other_local_mb: 400 + (i as u32 % 7),
                gpu_util_pct: 80 + (i as u8 % 5),
                temp_c: 65 + (i as u16 % 4),
                power_dw: 2500 + (i as u16 % 30),
                gpu_clock_mhz: 2400 + (i as u16 % 20),
                target_ram_ws_mb: 4000 + (i as u32 % 8),
                sys_ram_avail_mb: 12000 + (i as u32 % 9),
                target_cpu_dpct: 300 + (i as u16 % 20),
                fps_dfps: 600 + (i as u32 % 10),
                frame_ms_max_d: if i % 2 == 0 { 170 + (i as u32 % 5) } else { 0 },
                ..Default::default()
            })
            .collect();

        {
            let mut w = VmonWriter::create(&p, CH_ALL, &meta, 3).unwrap();
            for chunk in samples.chunks(512) {
                w.write_sample_block(chunk).unwrap();
            }
            w.finish().unwrap();
        }

        let data = read_vmon(&p).unwrap();
        let tol = Tolerances::default();
        let c_mem_path = dir.join(format!("ivmon_test_overflow_mem_{}.csv", std::process::id()));
        let c_str_path = dir.join(format!("ivmon_test_overflow_str_{}.csv", std::process::id()));
        let st_mem = write_compact_csv(&data, &tol, 1, &c_mem_path).unwrap();
        let st_str = write_compact_csv_streaming(&p, &c_str_path, &tol, 1).unwrap();
        assert_eq!(st_mem.raw_samples, 4205);
        assert_eq!(st_mem.raw_samples, st_str.raw_samples);
        assert_eq!(st_mem.compact_segments, st_str.compact_segments);
        assert_eq!(
            std::fs::read(&c_mem_path).unwrap(),
            std::fs::read(&c_str_path).unwrap()
        );

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&c_mem_path);
        let _ = std::fs::remove_file(&c_str_path);
    }

    #[test]
    fn empty_recording_streaming_summary_compact_and_slice() {
        use crate::storage::codec::{VmonMeta, VmonWriter, CH_ALL};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(1),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let p = dir.join(format!("ivmon_empty_analyze_{}.vmon", std::process::id()));
        {
            let w = VmonWriter::create(&p, CH_ALL, &meta, 3).unwrap();
            w.finish().unwrap();
        }
        let rep = build_summary_streaming(&p, None, None, None).unwrap();
        assert_eq!(rep.samples, 0);
        assert_eq!(rep.duration_s, 0.0);
        assert_eq!(rep.actual_hz, 0.0);
        assert_eq!(rep.bytes_per_sample, 0.0);
        assert!(rep.metrics.is_empty());
        assert!(rep.top_hitches.is_empty());
        assert!(rep.hitch_summary.is_none());

        let compact_p = dir.join(format!("ivmon_empty_compact_{}.csv", std::process::id()));
        let cst = write_compact_csv_streaming(&p, &compact_p, &Tolerances::default(), 1).unwrap();
        assert_eq!(cst.raw_samples, 0);
        assert_eq!(cst.compact_segments, 0);

        let mut slice_out = Vec::new();
        let rows = write_slice_csv_streaming(&p, &mut slice_out, None, None).unwrap();
        assert_eq!(rows, 0);

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&compact_p);
    }

    #[test]
    fn hitch_clusters_group_bursts_and_match_in_memory() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_FPS, CH_GPU};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(77),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let p = dir.join(format!("ivmon_hitch_clusters_{}.vmon", std::process::id()));
        let samples: Vec<Sample> = (1..=65)
            .map(|i| {
                // Burst 1: t=1.0s..1.2s (3 consecutive ticks, GPU 95..98%)
                // Burst 2: t=3.0s and t=3.4s (gap 400ms <= 500ms, CPU stall GPU 12..15%)
                // Isolated: t=6.0s (1 tick)
                let (ft, fps, gpu) = match i {
                    10 => (650, 420, 95),
                    11 => (1250, 200, 98),
                    12 => (700, 380, 96),
                    30 => (900, 300, 15),
                    34 => (1800, 140, 12),
                    60 => (550, 500, 80),
                    _ => (167, 600, 75),
                };
                Sample {
                    t_ms: i * 100,
                    dt_ms: 100,
                    card_used_mb: 4000,
                    gpu_util_pct: gpu,
                    fps_dfps: fps,
                    frame_ms_max_d: ft,
                    present_count: 6,
                    ..Default::default()
                }
            })
            .collect();

        {
            let mut w = VmonWriter::create(&p, CH_GPU | CH_FPS, &meta, 3).unwrap();
            for chunk in samples.chunks(20) {
                w.write_sample_block(chunk).unwrap();
            }
            w.finish().unwrap();
        }

        let data = read_vmon(&p).unwrap();
        let mem = build_summary(&data, None, None, None);
        let str_rep = build_summary_streaming(&p, None, None, None).unwrap();
        assert_eq!(mem.hitch_summary, str_rep.hitch_summary);

        let hs = str_rep.hitch_summary.expect("hitch_summary should be Some");
        assert_eq!(hs.hitch_ticks_50ms, 6);
        assert_eq!(hs.hitch_ticks_100ms, 2);
        assert_eq!(hs.cluster_count, 3);
        assert_eq!(hs.top_clusters.len(), 3);
        // Top cluster by peak_ms is Burst 2 (180.0ms)
        assert_eq!(hs.top_clusters[0].peak_ms, 180.0);
        assert_eq!(hs.top_clusters[0].ticks, 2);
        assert_eq!(hs.top_clusters[0].start_s, 3.0);
        assert_eq!(hs.top_clusters[0].end_s, 3.4);
        assert_eq!(hs.top_clusters[0].duration_s, 0.4);
        assert_eq!(hs.top_clusters[0].avg_fps, 22.0);
        assert_eq!(hs.top_clusters[0].gpu_util_min, 12);
        assert_eq!(hs.top_clusters[0].gpu_util_max, 15);
        // Second cluster is Burst 1 (125.0ms)
        assert_eq!(hs.top_clusters[1].peak_ms, 125.0);
        assert_eq!(hs.top_clusters[1].ticks, 3);

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn windowed_summary_without_index_and_inverted_window() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_GPU};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(10),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let p = dir.join(format!("ivmon_unindexed_win_{}.vmon", std::process::id()));
        let make_blk = |start: u64, end: u64| -> Vec<Sample> {
            (start..=end)
                .map(|i| Sample {
                    t_ms: i * 100,
                    dt_ms: 100,
                    card_used_mb: 2000 + i as u32 * 10,
                    ..Default::default()
                })
                .collect()
        };
        {
            let mut w = VmonWriter::create(&p, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&make_blk(1, 5)).unwrap();
            w.write_sample_block(&make_blk(6, 10)).unwrap();
            w.write_sample_block(&make_blk(11, 15)).unwrap();
            w.finish().unwrap();
        }
        // Strip trailing VIDX index (4 + 3*20 + 12 + 5 = 81 bytes) to force unindexed scan
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes[..bytes.len() - 81]).unwrap();

        let data = read_vmon(&p).unwrap();
        let mem = build_summary(&data, Some(0.7), Some(1.2), None);
        let str_rep = build_summary_streaming(&p, Some(0.7), Some(1.2), None).unwrap();
        assert_eq!(str_rep.samples, 6);
        assert_eq!(mem.bytes_per_sample, str_rep.bytes_per_sample);
        assert_eq!(mem.metrics["card_used_mb"].med, str_rep.metrics["card_used_mb"].med);

        // Inverted window from_s > to_s yields 0 samples cleanly
        let inv = build_summary_streaming(&p, Some(1.2), Some(0.4), None).unwrap();
        assert_eq!(inv.samples, 0);
        let mut slice_out = Vec::new();
        assert_eq!(
            write_slice_csv_streaming(&p, &mut slice_out, Some(1.2), Some(0.4)).unwrap(),
            0
        );

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn fast_integer_and_dec1_csv_formatting_matches_exact() {
        let mut buf = Vec::new();
        for v in [0u64, 1, 9, 10, 42, 99, 100, 105, 999, 1000, 12345, 9876543210] {
            buf.clear();
            push_u64(&mut buf, v);
            assert_eq!(std::str::from_utf8(&buf).unwrap(), v.to_string());
        }

        // Verify div10 odd, even-exact, and even-half-tenth rounding match reference write_range_stats
        for vals in [
            vec![100u32],
            vec![100, 102],
            vec![100, 101],
            vec![201, 204],
            vec![150, 151, 155],
            vec![150, 151, 152, 153],
        ] {
            let mut a = vals.clone();
            let mut fast_buf = Vec::new();
            write_u32_slice_range(&mut fast_buf, &mut a, true, 1, false).unwrap();

            let mut sorted = vals.clone();
            sorted.sort_unstable();
            let n = sorted.len();
            let mn = sorted[0] as f64 / 10.0;
            let mx = sorted[n - 1] as f64 / 10.0;
            let md = if n % 2 == 1 {
                sorted[n / 2] as f64 / 10.0
            } else {
                (sorted[n / 2 - 1] as f64 / 10.0 + sorted[n / 2] as f64 / 10.0) * 0.5
            };
            let mut ref_buf = Vec::new();
            write_range_stats(&mut ref_buf, mn, md, mx, 1).unwrap();
            assert_eq!(fast_buf, ref_buf, "mismatch for {:?}", vals);
        }
    }

    #[test]
    fn edge_cases_one_sample_all_zero_and_nofps_produce_valid_json_and_csv() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_CPU, CH_GPU, CH_RAM};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game.exe".to_string()),
            target_pid: Some(12),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };

        // 1. 1-sample all-zero --no-fps recording
        let p_one = dir.join(format!("ivmon_one_zero_{}.vmon", std::process::id()));
        {
            let mut w = VmonWriter::create(&p_one, CH_GPU | CH_RAM | CH_CPU, &meta, 3).unwrap();
            w.write_sample_block(&[Sample::default()]).unwrap();
            w.finish().unwrap();
        }
        let d_one = read_vmon(&p_one).unwrap();
        let rep_mem = build_summary(&d_one, None, None, None);
        let rep_str = build_summary_streaming(&p_one, None, None, None).unwrap();
        assert_eq!(rep_str.samples, 1);
        assert_eq!(rep_str.duration_s, 0.0);
        assert_eq!(rep_str.actual_hz, 0.0);
        assert!(rep_str.fps.is_none());
        assert!(rep_str.hitch_summary.is_none());
        assert_eq!(rep_mem.metrics["card_used_mb"].med, rep_str.metrics["card_used_mb"].med);

        let json_one = serde_json::to_string_pretty(&rep_str).unwrap();
        assert!(!json_one.contains("NaN") && !json_one.contains("-0.0"));

        let c_mem = dir.join(format!("ivmon_one_mem_{}.csv", std::process::id()));
        let c_str = dir.join(format!("ivmon_one_str_{}.csv", std::process::id()));
        let st_mem = write_compact_csv(&d_one, &Tolerances::default(), 1, &c_mem).unwrap();
        let st_str = write_compact_csv_streaming(&p_one, &c_str, &Tolerances::default(), 1).unwrap();
        assert_eq!(st_mem.raw_samples, 1);
        assert_eq!(st_str.raw_samples, 1);
        assert_eq!(std::fs::read(&c_mem).unwrap(), std::fs::read(&c_str).unwrap());

        let mut sl_out = Vec::new();
        assert_eq!(write_slice_csv_streaming(&p_one, &mut sl_out, None, None).unwrap(), 1);

        // 2. Multi-sample all-zero --no-fps recording
        let p_zeros = dir.join(format!("ivmon_all_zeros_{}.vmon", std::process::id()));
        {
            let mut w = VmonWriter::create(&p_zeros, CH_GPU | CH_RAM | CH_CPU, &meta, 3).unwrap();
            let zeros = vec![Sample { dt_ms: 100, ..Default::default() }; 10];
            w.write_sample_block(&zeros).unwrap();
            w.finish().unwrap();
        }
        let rep_zeros = build_summary_streaming(&p_zeros, None, None, None).unwrap();
        assert_eq!(rep_zeros.samples, 10);
        assert_eq!(rep_zeros.metrics["card_used_mb"].avg, 0.0);
        assert_eq!(rep_zeros.metrics["target_cpu_pct"].max, 0.0);
        let json_zeros = serde_json::to_string_pretty(&rep_zeros).unwrap();
        assert!(!json_zeros.contains("NaN") && !json_zeros.contains("-0.0"));
        let val_zeros: serde_json::Value = serde_json::from_str(&json_zeros).unwrap();
        for (_k, stat) in val_zeros["metrics"].as_object().unwrap() {
            for field in ["min", "p10", "med", "avg", "p90", "max"] {
                assert!(stat[field].is_f64(), "metric field {field} must be finite f64");
            }
        }

        let _ = std::fs::remove_file(&p_one);
        let _ = std::fs::remove_file(&p_zeros);
        let _ = std::fs::remove_file(&c_mem);
        let _ = std::fs::remove_file(&c_str);
    }

    #[test]
    fn multiblock_streaming_compact_matches_in_memory_byte_for_byte() {
        use crate::storage::codec::{read_vmon, VmonMeta, VmonWriter, CH_ALL, CH_CPU, CH_GPU, CH_RAM, CH_VRAM_PROC};

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: format_epoch_ms(1_700_000_000_000),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game.exe".to_string()),
            target_pid: Some(555),
            gpu_name: Some("RTX 4080".to_string()),
            card_total_mb: 16384,
            luid: None,
            zstd_level: 3,
        };

        let mut tol = Tolerances::default();
        tol.apply_overrides("vram=48.5,gpu=8.0,fps=4.5").unwrap();

        // Build multi-block trace with 1-sample, 2-sample, brief (3-sample), steady (>5 sample),
        // and cross-block debounce transitions + interleaved top_others event blocks.
        let mut samples = Vec::new();
        for i in 1..=120u64 {
            let (card, vram, gpu, fps, ft) = match i {
                1..=10 => (4000, 3000, 60, 600, if i % 2 == 0 { 167 } else { 0 }), // steady
                11 => (4500, 3500, 90, 450, 222),                                 // 1-sample event (with debounce=1)
                12..=13 => (4200, 3200, 72, 550, 182),                            // 2-sample event
                14..=16 => (4700, 3700, 95, 380, 263),                            // 3-sample brief
                17..=40 => (3900 + (i as u32 % 4), 2900, 55, 620, 161),           // steady across block boundary
                41..=43 => (4300, 3300, 88, 490, 204),                            // brief
                _ => (3950, 2950, 58, 610, if i % 3 == 0 { 165 } else { 0 }),      // long steady
            };
            samples.push(Sample {
                t_ms: i * 100,
                dt_ms: 100,
                card_used_mb: card,
                adapter_ded_mb: card - 100,
                target_local_mb: vram,
                target_shared_mb: 256,
                other_local_mb: 400,
                gpu_util_pct: gpu,
                temp_c: 64,
                power_dw: 2150 + (i as u16 % 3),
                gpu_clock_mhz: 2550,
                target_ram_ws_mb: 4096,
                sys_ram_avail_mb: 16384,
                target_cpu_dpct: 280 + (i as u16 % 4),
                fps_dfps: fps,
                frame_ms_max_d: ft,
                ..Default::default()
            });
        }

        for (tag, mask, debounce) in [
            ("all_d1", CH_ALL, 1usize),
            ("all_d2", CH_ALL, 2usize),
            ("nofps_d2", CH_GPU | CH_VRAM_PROC | CH_RAM | CH_CPU, 2usize),
        ] {
            let p = dir.join(format!("ivmon_mb_cmp_{}_{tag}.vmon", std::process::id()));
            {
                let mut w = VmonWriter::create(&p, mask, &meta, 3).unwrap();
                for (bi, chunk) in samples.chunks(18).enumerate() {
                    w.write_sample_block(chunk).unwrap();
                    w.write_event_block(&[EventRecord {
                        t_ms: chunk.last().unwrap().t_ms,
                        kind: "top_others".to_string(),
                        data: format!("dwm:{}MB|chrome:{}MB", 50 + bi, 120 + bi),
                    }])
                    .unwrap();
                }
                w.finish().unwrap();
            }

            let data = read_vmon(&p).unwrap();
            let c_mem = dir.join(format!("ivmon_mb_mem_{}_{tag}.csv", std::process::id()));
            let c_str = dir.join(format!("ivmon_mb_str_{}_{tag}.csv", std::process::id()));
            let st_mem = write_compact_csv(&data, &tol, debounce, &c_mem).unwrap();
            let st_str = write_compact_csv_streaming(&p, &c_str, &tol, debounce).unwrap();
            assert_eq!(st_mem.raw_samples, st_str.raw_samples);
            assert_eq!(st_mem.compact_segments, st_str.compact_segments);
            assert_eq!(st_mem.steady_segments, st_str.steady_segments);
            assert_eq!(
                std::fs::read(&c_mem).unwrap(),
                std::fs::read(&c_str).unwrap(),
                "byte mismatch for {tag}"
            );

            let _ = std::fs::remove_file(&p);
            let _ = std::fs::remove_file(&c_mem);
            let _ = std::fs::remove_file(&c_str);
        }
    }
}
