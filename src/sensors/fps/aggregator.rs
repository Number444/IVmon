use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Per-tick (10 Hz) lightweight snapshot — Copy, zero heap allocations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FpsSnapshot {
    /// Smoothed 1-second sliding-window FPS in 0.1 FPS units (e.g. 600 = 60.0 FPS).
    pub fps_dfps: u32,
    /// Smoothed 1-second sliding-window average frame time in 0.1 ms units (e.g. 167 = 16.7 ms).
    pub frame_ms_avg_d: u32,
    /// Worst single frame time observed during this tick in 0.1 ms units.
    pub frame_ms_max_d: u32,
    /// Exact number of frames presented during this tick.
    pub present_count: u32,
}

/// Session-wide exact frametime summary derived from the fixed-memory histogram.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct FpsSessionSummary {
    pub total_frames: u64,
    pub fps_avg: f64,
    pub fps_p10: f64,
    pub fps_med: f64,
    pub fps_1pct_low: f64,
    pub fps_0_1pct_low: f64,
    pub frametime_ms_avg: f64,
    pub frametime_ms_p95: f64,
    pub frametime_ms_p99: f64,
    pub frametime_ms_max: f64,
    pub hitches_50ms: u64,
    pub hitches_100ms: u64,
    pub dropped_ring_events: u64,
}

// Fixed-size multi-resolution histogram: 1401 * 4 bytes = ~5.6 KB, zero heap allocation.
//   [0..500)    : 0.0 .. 50.0 ms   at 0.1 ms step
//   [500..950)  : 50.0 .. 500.0 ms at 1.0 ms step
//   [950..1400) : 500.0 .. 5000.0 ms at 10.0 ms step
//   [1400]      : >= 5000.0 ms overflow
const HIST_BUCKETS: usize = 1401;

#[inline]
fn ms_to_bucket(ms: f64) -> usize {
    if ms < 0.0 {
        0
    } else if ms < 50.0 {
        ((ms * 10.0).floor() as usize).min(499)
    } else if ms < 500.0 {
        (500 + (ms - 50.0).floor() as usize).min(949)
    } else if ms < 5000.0 {
        (950 + ((ms - 500.0) / 10.0).floor() as usize).min(1399)
    } else {
        1400
    }
}

#[inline]
fn bucket_to_ms(idx: usize) -> f64 {
    if idx < 500 {
        (idx as f64 + 0.5) * 0.1
    } else if idx < 950 {
        50.0 + (idx - 500) as f64 + 0.5
    } else if idx < 1400 {
        500.0 + ((idx - 950) as f64 + 0.5) * 10.0
    } else {
        5000.0
    }
}

#[inline]
fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[inline]
fn ms_to_fps(ms: f64) -> f64 {
    if ms > 0.001 {
        round1(1000.0 / ms)
    } else {
        0.0
    }
}

/// Pure-Rust frametime aggregator with 1s sliding window + fixed 5.6 KB histogram.
pub struct FpsAggregator {
    qpc_freq: u64,
    last_qpc: Option<u64>,
    /// Sliding 1-second window of `(qpc_timestamp, dt_ms)`.
    window: VecDeque<(u64, f64)>,
    window_dt_sum_ms: f64,
    /// Per-tick accumulators reset on every `finish_tick`.
    tick_presents: u32,
    tick_max_dt_ms: f64,
    /// Session-wide histogram & counters.
    hist: Box<[u32; HIST_BUCKETS]>,
    total_deltas: u64,
    total_frames: u64,
    sum_dt_ms: f64,
    max_dt_ms: f64,
    hitches_50ms: u64,
    hitches_100ms: u64,
    /// System-wide auto-PID tracking (used only when target_pid == 0).
    auto_active_pid: u32,
    auto_pid_counts: [(u32, u32); 16],
    auto_pid_len: usize,
    auto_last_eval_qpc: u64,
}

impl FpsAggregator {
    pub fn new(qpc_freq: u64) -> Self {
        Self {
            qpc_freq: qpc_freq.max(1),
            last_qpc: None,
            window: VecDeque::with_capacity(512),
            window_dt_sum_ms: 0.0,
            tick_presents: 0,
            tick_max_dt_ms: 0.0,
            hist: Box::new([0u32; HIST_BUCKETS]),
            total_deltas: 0,
            total_frames: 0,
            sum_dt_ms: 0.0,
            max_dt_ms: 0.0,
            hitches_50ms: 0,
            hitches_100ms: 0,
            auto_active_pid: 0,
            auto_pid_counts: [(0, 0); 16],
            auto_pid_len: 0,
            auto_last_eval_qpc: 0,
        }
    }

    /// Reset continuity when target PID changes so inter-process gap is not counted as a hitch.
    pub fn reset_continuity(&mut self) {
        self.last_qpc = None;
        self.window.clear();
        self.window_dt_sum_ms = 0.0;
        self.tick_presents = 0;
        self.tick_max_dt_ms = 0.0;
    }

    /// Full reset of session histogram & counters (used when discarding a short-lived probe).
    pub fn reset_all(&mut self) {
        self.reset_continuity();
        self.hist.fill(0);
        self.total_deltas = 0;
        self.total_frames = 0;
        self.sum_dt_ms = 0.0;
        self.max_dt_ms = 0.0;
        self.hitches_50ms = 0;
        self.hitches_100ms = 0;
        self.auto_active_pid = 0;
        self.auto_pid_len = 0;
        self.auto_last_eval_qpc = 0;
    }

    /// Feed a single Present event `(qpc_ts, pid)` when `target_pid` is `Some(pid)` (exact filter)
    /// or `None` (system-wide mode: auto-tracks the dominant presenting PID).
    pub fn push_event(&mut self, qpc_ts: u64, pid: u32, target_pid: Option<u32>) {
        if let Some(tpid) = target_pid {
            if pid != tpid {
                return;
            }
        } else {
            // System-wide mode: accumulate small fixed-table PID counts and switch every 1s
            self.record_auto_pid(pid, qpc_ts);
            if self.auto_active_pid == 0 {
                self.auto_active_pid = pid;
            }
            if pid != self.auto_active_pid {
                return;
            }
        }

        self.total_frames += 1;
        self.tick_presents = self.tick_presents.saturating_add(1);

        if let Some(prev) = self.last_qpc {
            if qpc_ts > prev {
                let dt_ms = ((qpc_ts - prev) as f64) * 1000.0 / (self.qpc_freq as f64);
                // Ignore absurd gaps > 10s (e.g. minimized/alt-tabbed/suspended process)
                if dt_ms <= 10_000.0 {
                    if dt_ms > self.tick_max_dt_ms {
                        self.tick_max_dt_ms = dt_ms;
                    }
                    if dt_ms > self.max_dt_ms {
                        self.max_dt_ms = dt_ms;
                    }
                    self.sum_dt_ms += dt_ms;
                    self.total_deltas += 1;

                    let b = ms_to_bucket(dt_ms);
                    self.hist[b] = self.hist[b].saturating_add(1);
                    if dt_ms >= 50.0 {
                        self.hitches_50ms += 1;
                    }
                    if dt_ms >= 100.0 {
                        self.hitches_100ms += 1;
                    }

                    self.window.push_back((qpc_ts, dt_ms));
                    self.window_dt_sum_ms += dt_ms;
                }
            }
        }
        self.last_qpc = Some(qpc_ts);
    }

    fn record_auto_pid(&mut self, pid: u32, qpc_ts: u64) {
        if self.auto_last_eval_qpc == 0 {
            self.auto_last_eval_qpc = qpc_ts;
        }
        let mut found = false;
        for i in 0..self.auto_pid_len {
            if self.auto_pid_counts[i].0 == pid {
                self.auto_pid_counts[i].1 = self.auto_pid_counts[i].1.saturating_add(1);
                found = true;
                break;
            }
        }
        if !found && self.auto_pid_len < self.auto_pid_counts.len() {
            self.auto_pid_counts[self.auto_pid_len] = (pid, 1);
            self.auto_pid_len += 1;
        }

        // Re-evaluate dominant renderer every 1 second
        if qpc_ts.saturating_sub(self.auto_last_eval_qpc) >= self.qpc_freq {
            let mut best_pid = self.auto_active_pid;
            let mut best_cnt = 0u32;
            for i in 0..self.auto_pid_len {
                if self.auto_pid_counts[i].1 > best_cnt {
                    best_cnt = self.auto_pid_counts[i].1;
                    best_pid = self.auto_pid_counts[i].0;
                }
            }
            if best_pid != 0 && best_pid != self.auto_active_pid {
                self.auto_active_pid = best_pid;
                self.reset_continuity();
            }
            self.auto_pid_len = 0;
            self.auto_last_eval_qpc = qpc_ts;
        }
    }

    /// Close the current 10 Hz tick window and return its snapshot.
    pub fn finish_tick(&mut self, now_qpc: u64) -> FpsSnapshot {
        // Anchor the 1s sliding window to the latest received frame timestamp so
        // Windows ETW's 1s FlushTimer batching does not prematurely evict active frames.
        // Drop to 0 FPS if no frames have arrived for > 4.0 seconds.
        if let Some(&(latest_ts, _)) = self.window.back() {
            let idle_cutoff = self.qpc_freq.saturating_mul(4); // 4.0s
            if now_qpc.saturating_sub(latest_ts) > idle_cutoff {
                self.window.clear();
                self.window_dt_sum_ms = 0.0;
            } else {
                let cutoff = latest_ts.saturating_sub(self.qpc_freq);
                while let Some(&(ts, dt)) = self.window.front() {
                    if ts < cutoff {
                        self.window.pop_front();
                        self.window_dt_sum_ms = (self.window_dt_sum_ms - dt).max(0.0);
                    } else {
                        break;
                    }
                }
            }
        }

        let (fps_dfps, frame_ms_avg_d) = if !self.window.is_empty() && self.window_dt_sum_ms > 0.01 {
            let avg_ms = self.window_dt_sum_ms / (self.window.len() as f64);
            let fps = 1000.0 / avg_ms;
            (
                (fps * 10.0).round().clamp(0.0, u32::MAX as f64) as u32,
                (avg_ms * 10.0).round().clamp(0.0, u32::MAX as f64) as u32,
            )
        } else {
            (0, 0)
        };

        let snap = FpsSnapshot {
            fps_dfps,
            frame_ms_avg_d,
            frame_ms_max_d: (self.tick_max_dt_ms * 10.0)
                .round()
                .clamp(0.0, u32::MAX as f64) as u32,
            present_count: self.tick_presents,
        };

        self.tick_presents = 0;
        self.tick_max_dt_ms = 0.0;
        snap
    }

    fn percentile_ms(&self, q: f64) -> f64 {
        if self.total_deltas == 0 {
            return 0.0;
        }
        let target = ((self.total_deltas as f64) * q).ceil().max(1.0) as u64;
        let mut acc = 0u64;
        for (i, &cnt) in self.hist.iter().enumerate() {
            acc += cnt as u64;
            if acc >= target {
                return bucket_to_ms(i);
            }
        }
        self.max_dt_ms
    }

    /// Build exact session-wide summary (returns None if no frame deltas were recorded).
    pub fn build_session_summary(&self, dropped_ring_events: u64) -> Option<FpsSessionSummary> {
        if self.total_deltas == 0 {
            return None;
        }
        let avg_ms = self.sum_dt_ms / (self.total_deltas as f64);
        let p50_ms = self.percentile_ms(0.50);
        let p90_ms = self.percentile_ms(0.90);
        let p95_ms = self.percentile_ms(0.95);
        let p99_ms = self.percentile_ms(0.99);
        let p999_ms = self.percentile_ms(0.999);

        Some(FpsSessionSummary {
            total_frames: self.total_frames,
            fps_avg: ms_to_fps(avg_ms),
            fps_p10: ms_to_fps(p90_ms),
            fps_med: ms_to_fps(p50_ms),
            fps_1pct_low: ms_to_fps(p99_ms),
            fps_0_1pct_low: ms_to_fps(p999_ms),
            frametime_ms_avg: round1(avg_ms),
            frametime_ms_p95: round1(p95_ms),
            frametime_ms_p99: round1(p99_ms),
            frametime_ms_max: round1(self.max_dt_ms),
            hitches_50ms: self.hitches_50ms,
            hitches_100ms: self.hitches_100ms,
            dropped_ring_events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_60fps_and_hitch_detection() {
        let freq = 10_000_000u64; // 10 MHz QPC
        let mut agg = FpsAggregator::new(freq);
        let frame_step = freq / 60; // 16.6667 ms
        let mut qpc = freq; // start at 1s

        // 200 steady 60 FPS frames
        for i in 0..200 {
            agg.push_event(qpc, 1234, Some(1234));
            if i % 6 == 5 {
                let snap = agg.finish_tick(qpc);
                if i >= 12 {
                    assert!(
                        (snap.fps_dfps as i32 - 600).abs() <= 5,
                        "expected ~600 dfps, got {}",
                        snap.fps_dfps
                    );
                }
            }
            qpc += frame_step;
        }

        // Inject one 120 ms hitch
        qpc += (freq / 1000) * 120;
        agg.push_event(qpc, 1234, Some(1234));
        let hitch_snap = agg.finish_tick(qpc);
        assert!(hitch_snap.frame_ms_max_d >= 1200);

        let sum = agg.build_session_summary(0).unwrap();
        assert_eq!(sum.hitches_100ms, 1);
        assert_eq!(sum.hitches_50ms, 1);
        assert!((sum.fps_med - 60.0).abs() <= 0.5);
        assert!(sum.frametime_ms_max >= 120.0);
    }

    #[test]
    fn pid_filtering_and_empty_window() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        // Unrelated PID should be ignored
        for i in 0..30 {
            agg.push_event(freq + i * (freq / 60), 9999, Some(1234));
        }
        let snap = agg.finish_tick(freq + freq / 2);
        assert_eq!(snap.present_count, 0);
        assert_eq!(snap.fps_dfps, 0);
        assert!(agg.build_session_summary(0).is_none());
    }

    #[test]
    fn idle_cutoff_holds_at_3s_and_zeroes_after_4s() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let step = freq / 60;
        let mut qpc = freq;
        for _ in 0..60 {
            agg.push_event(qpc, 77, Some(77));
            qpc += step;
        }
        let last_ts = qpc - step;
        // 3.0s gap (within 4.0s cutoff) should still hold valid FPS
        let hold = agg.finish_tick(last_ts + freq * 3);
        assert!(hold.fps_dfps > 500, "expected held fps at 3.0s, got {}", hold.fps_dfps);
        // 4.5s gap (past 4.0s cutoff) should cleanly zero out
        let zero = agg.finish_tick(last_ts + (freq * 9) / 2);
        assert_eq!(zero.fps_dfps, 0);
    }
}
