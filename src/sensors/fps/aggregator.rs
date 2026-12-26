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
    #[serde(default)]
    pub etw_events_lost: u32,
    #[serde(default)]
    pub etw_buffers_lost: u32,
}

// Fixed-size multi-resolution histogram: 1601 * 4 bytes = ~6.4 KB, zero heap allocation.
//   [0..250)    : 0.0 .. 5.0 ms     at 0.02 ms step
//   [250..700)  : 5.0 .. 50.0 ms    at 0.1 ms step
//   [700..1150) : 50.0 .. 500.0 ms  at 1.0 ms step
//   [1150..1600): 500.0 .. 5000.0 ms at 10.0 ms step
//   [1600]      : >= 5000.0 ms overflow
const HIST_BUCKETS: usize = 1601;

#[inline]
fn ms_to_bucket(ms: f64) -> usize {
    if !ms.is_finite() {
        return if ms.is_sign_positive() && ms.is_infinite() {
            HIST_BUCKETS - 1
        } else {
            0
        };
    }
    if ms < 0.0 {
        0
    } else if ms < 5.0 {
        ((ms * 50.0).floor() as usize).min(249)
    } else if ms < 50.0 {
        (250 + ((ms - 5.0) * 10.0).floor() as usize).min(699)
    } else if ms < 500.0 {
        (700 + (ms - 50.0).floor() as usize).min(1149)
    } else if ms < 5000.0 {
        (1150 + ((ms - 500.0) / 10.0).floor() as usize).min(1599)
    } else {
        1600
    }
}

#[inline]
fn bucket_to_ms(idx: usize) -> f64 {
    if idx < 250 {
        (idx as f64 + 0.5) * 0.02
    } else if idx < 700 {
        5.0 + ((idx - 250) as f64 + 0.5) * 0.1
    } else if idx < 1150 {
        50.0 + (idx - 700) as f64 + 0.5
    } else if idx < 1600 {
        500.0 + ((idx - 1150) as f64 + 0.5) * 10.0
    } else {
        5000.0
    }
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

#[inline]
fn ms_to_fps(ms: f64) -> f64 {
    if ms > 0.001 {
        round1(1000.0 / ms)
    } else {
        0.0
    }
}

/// Pure-Rust frametime aggregator with 1s sliding window + fixed 6.4 KB histogram.
pub struct FpsAggregator {
    qpc_freq: u64,
    ms_per_qpc_tick: f64,
    min_dup_dt_qpc: u64,
    max_gap_qpc: u64,
    last_qpc: Option<u64>,
    /// Sliding 1-second window of `(qpc_timestamp, dt_qpc)`.
    window: VecDeque<(u64, u64)>,
    window_dt_sum_qpc: u64,
    /// Per-tick accumulators reset on every `finish_tick`.
    tick_presents: u32,
    tick_max_dt_qpc: u64,
    /// Session-wide histogram & counters.
    hist: Box<[u32; HIST_BUCKETS]>,
    total_deltas: u64,
    total_frames: u64,
    sum_dt_qpc: u128,
    max_dt_qpc: u64,
    hitches_50ms: u64,
    hitches_100ms: u64,
    /// System-wide auto-PID tracking (used only when target_pid == 0).
    auto_active_pid: u32,
    auto_pid_counts: [(u32, u32); 32],
    auto_pid_len: usize,
    auto_last_eval_qpc: u64,
}

impl FpsAggregator {
    pub fn new(qpc_freq: u64) -> Self {
        let freq = qpc_freq.max(1);
        Self {
            qpc_freq: freq,
            ms_per_qpc_tick: 1000.0 / (freq as f64),
            // Coalesce duplicate/thunk/MPO Present events arriving within < 0.2 ms (> 5000 FPS)
            min_dup_dt_qpc: freq / 5000,
            max_gap_qpc: freq.saturating_mul(10),
            last_qpc: None,
            window: VecDeque::with_capacity(2048),
            window_dt_sum_qpc: 0,
            tick_presents: 0,
            tick_max_dt_qpc: 0,
            hist: Box::new([0u32; HIST_BUCKETS]),
            total_deltas: 0,
            total_frames: 0,
            sum_dt_qpc: 0,
            max_dt_qpc: 0,
            hitches_50ms: 0,
            hitches_100ms: 0,
            auto_active_pid: 0,
            auto_pid_counts: [(0, 0); 32],
            auto_pid_len: 0,
            auto_last_eval_qpc: 0,
        }
    }

    /// Reset continuity when target PID changes so inter-process gap is not counted as a hitch.
    pub fn reset_continuity(&mut self) {
        self.last_qpc = None;
        self.window.clear();
        self.window_dt_sum_qpc = 0;
        self.tick_presents = 0;
        self.tick_max_dt_qpc = 0;
    }

    /// Full reset of session histogram & counters (used when discarding a short-lived probe).
    pub fn reset_all(&mut self) {
        self.reset_continuity();
        self.hist.fill(0);
        self.total_deltas = 0;
        self.total_frames = 0;
        self.sum_dt_qpc = 0;
        self.max_dt_qpc = 0;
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

        if let Some(prev) = self.last_qpc {
            if qpc_ts >= prev {
                let dt_qpc = qpc_ts - prev;
                if dt_qpc == 0 || dt_qpc < self.min_dup_dt_qpc {
                    // Duplicate / same-frame MPO or D3D9-over-DXGI thunk Present: ignore completely
                    return;
                }
                // Ignore absurd gaps > 10s (e.g. minimized/alt-tabbed/suspended process)
                if dt_qpc <= self.max_gap_qpc {
                    if dt_qpc > self.tick_max_dt_qpc {
                        self.tick_max_dt_qpc = dt_qpc;
                    }
                    if dt_qpc > self.max_dt_qpc {
                        self.max_dt_qpc = dt_qpc;
                    }
                    self.sum_dt_qpc = self.sum_dt_qpc.saturating_add(dt_qpc as u128);
                    self.total_deltas = self.total_deltas.saturating_add(1);

                    let dt_ms = (dt_qpc as f64) * self.ms_per_qpc_tick;
                    let b = ms_to_bucket(dt_ms);
                    self.hist[b] = self.hist[b].saturating_add(1);
                    if dt_ms >= 50.0 {
                        self.hitches_50ms = self.hitches_50ms.saturating_add(1);
                    }
                    if dt_ms >= 100.0 {
                        self.hitches_100ms = self.hitches_100ms.saturating_add(1);
                    }

                    self.window.push_back((qpc_ts, dt_qpc));
                    self.window_dt_sum_qpc = self.window_dt_sum_qpc.saturating_add(dt_qpc);
                }
            }
        }
        self.total_frames = self.total_frames.saturating_add(1);
        self.tick_presents = self.tick_presents.saturating_add(1);
        self.last_qpc = Some(self.last_qpc.map_or(qpc_ts, |p| p.max(qpc_ts)));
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
        if !found {
            if self.auto_pid_len < self.auto_pid_counts.len() {
                self.auto_pid_counts[self.auto_pid_len] = (pid, 1);
                self.auto_pid_len += 1;
            } else {
                let mut min_idx = 0;
                let mut min_cnt = self.auto_pid_counts[0].1;
                for i in 1..self.auto_pid_len {
                    if self.auto_pid_counts[i].1 < min_cnt {
                        min_cnt = self.auto_pid_counts[i].1;
                        min_idx = i;
                    }
                }
                self.auto_pid_counts[min_idx] = (pid, 1);
            }
        }

        // Re-evaluate dominant renderer every 1 second with hysteresis
        if qpc_ts.saturating_sub(self.auto_last_eval_qpc) >= self.qpc_freq {
            let mut best_pid = self.auto_active_pid;
            let mut best_cnt = 0u32;
            let mut cur_cnt = 0u32;
            for i in 0..self.auto_pid_len {
                let (p, c) = self.auto_pid_counts[i];
                if p == self.auto_active_pid {
                    cur_cnt = c;
                }
                if c > best_cnt {
                    best_cnt = c;
                    best_pid = p;
                }
            }
            if best_pid != 0
                && best_pid != self.auto_active_pid
                && best_cnt >= 10
                && (cur_cnt == 0 || best_cnt.saturating_mul(4) > cur_cnt.saturating_mul(5))
            {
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
                self.window_dt_sum_qpc = 0;
            } else {
                let cutoff = latest_ts.saturating_sub(self.qpc_freq);
                while let Some(&(ts, dt_qpc)) = self.window.front() {
                    if ts < cutoff {
                        self.window.pop_front();
                        self.window_dt_sum_qpc = self.window_dt_sum_qpc.saturating_sub(dt_qpc);
                    } else {
                        break;
                    }
                }
            }
        }

        let (fps_dfps, frame_ms_avg_d) = if !self.window.is_empty() && self.window_dt_sum_qpc > 0 {
            let avg_ms = ((self.window_dt_sum_qpc as f64) * self.ms_per_qpc_tick)
                / (self.window.len() as f64);
            if avg_ms > 0.01 {
                let fps = 1000.0 / avg_ms;
                (
                    (fps * 10.0).round().clamp(0.0, u32::MAX as f64) as u32,
                    (avg_ms * 10.0).round().clamp(0.0, u32::MAX as f64) as u32,
                )
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };

        let tick_max_dt_ms = (self.tick_max_dt_qpc as f64) * self.ms_per_qpc_tick;
        let snap = FpsSnapshot {
            fps_dfps,
            frame_ms_avg_d,
            frame_ms_max_d: (tick_max_dt_ms * 10.0)
                .round()
                .clamp(0.0, u32::MAX as f64) as u32,
            present_count: self.tick_presents,
        };

        self.tick_presents = 0;
        self.tick_max_dt_qpc = 0;
        snap
    }

    fn percentile_ms(&self, q: f64) -> f64 {
        if self.total_deltas == 0 {
            return 0.0;
        }
        let max_dt_ms = (self.max_dt_qpc as f64) * self.ms_per_qpc_tick;
        let target = (((self.total_deltas as f64) * q).ceil().max(1.0) as u64).min(self.total_deltas);
        if target == self.total_deltas {
            return max_dt_ms;
        }
        let mut acc = 0u64;
        for (i, &cnt) in self.hist.iter().enumerate() {
            acc += cnt as u64;
            if acc >= target {
                return bucket_to_ms(i).min(max_dt_ms);
            }
        }
        max_dt_ms
    }

    /// Build exact session-wide summary (returns None if no frame deltas were recorded).
    pub fn build_session_summary(&self, dropped_ring_events: u64) -> Option<FpsSessionSummary> {
        if self.total_deltas == 0 {
            return None;
        }
        let avg_ms =
            ((self.sum_dt_qpc as f64) * self.ms_per_qpc_tick) / (self.total_deltas as f64);
        let max_dt_ms = (self.max_dt_qpc as f64) * self.ms_per_qpc_tick;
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
            frametime_ms_max: round1(max_dt_ms),
            hitches_50ms: self.hitches_50ms,
            hitches_100ms: self.hitches_100ms,
            dropped_ring_events,
            etw_events_lost: 0,
            etw_buffers_lost: 0,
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

    #[test]
    fn high_fps_1000fps_accuracy() {
        let freq = 10_000_000u64; // 10 MHz QPC
        let mut agg = FpsAggregator::new(freq);
        let frame_step = freq / 1000; // 1.0 ms
        let mut qpc = freq;
        for _ in 0..1000 {
            agg.push_event(qpc, 42, Some(42));
            qpc += frame_step;
        }
        let snap = agg.finish_tick(qpc);
        assert!(
            (snap.fps_dfps as i32 - 10_000).abs() <= 20,
            "expected ~10000 dfps, got {}",
            snap.fps_dfps
        );
        let sum = agg.build_session_summary(0).unwrap();
        assert!(
            (sum.fps_avg - 1000.0).abs() <= 0.5,
            "expected fps_avg ~1000.0, got {}",
            sum.fps_avg
        );
        assert!(
            (sum.fps_med - 1000.0).abs() <= 10.0,
            "expected fps_med within 1% of 1000, got {}",
            sum.fps_med
        );
        assert!(
            (sum.fps_1pct_low - 1000.0).abs() <= 10.0,
            "expected fps_1pct_low within 1% of 1000, got {}",
            sum.fps_1pct_low
        );
    }

    #[test]
    fn auto_pid_20_plus_pids_and_hysteresis() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let mut qpc = freq;

        // Initial 1s window: PID 100 is dominant (60 frames)
        for i in 0..60 {
            agg.push_event(qpc + i * (freq / 60), 100, None);
        }
        qpc += freq + 1000;
        // Trigger 1s evaluation
        agg.push_event(qpc, 100, None);
        assert_eq!(agg.auto_active_pid, 100);

        // Next 1s window: 25 background PIDs (200..224) + PID 100 (60) + PID 300 (65).
        // 65 * 4 = 260 <= 60 * 5 = 300 -> hysteresis must hold PID 100.
        for p in 200..225 {
            agg.push_event(qpc + 100, p, None);
            agg.push_event(qpc + 200, p, None);
        }
        for i in 0..60 {
            agg.push_event(qpc + 1000 + i * (freq / 65), 100, None);
        }
        for i in 0..65 {
            agg.push_event(qpc + 1500 + i * (freq / 65), 300, None);
        }
        qpc += freq + 10_000;
        agg.push_event(qpc, 100, None);
        assert_eq!(
            agg.auto_active_pid, 100,
            "hysteresis should keep PID 100 when challenger is < 1.25x"
        );

        // Next 1s window: 36 background PIDs (exceeding 32 slots -> min-count replacement)
        // + PID 100 (30) + PID 500 (120 frames: >= 10 and 120*4 > 30*5) -> must switch to 500.
        for p in 400..436 {
            agg.push_event(qpc + (p as u64 - 400) * 100 + 10, p, None);
        }
        for i in 0..30 {
            agg.push_event(qpc + 5000 + i * (freq / 120), 100, None);
        }
        for i in 0..120 {
            agg.push_event(qpc + 5500 + i * (freq / 120), 500, None);
        }
        qpc += freq + 20_000;
        agg.push_event(qpc, 500, None);
        assert_eq!(agg.auto_active_pid, 500);
    }

    #[test]
    fn monotonic_qpc_ignores_out_of_order_timestamps() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let step = freq / 60; // 16.6667 ms
        let t0 = freq;
        agg.push_event(t0, 7, Some(7));
        agg.push_event(t0 + step, 7, Some(7));
        // Out-of-order earlier timestamp must be ignored and not pull `last_qpc` backward
        agg.push_event(t0 + step / 2, 7, Some(7));
        agg.push_event(t0 + step * 2, 7, Some(7));

        let sum = agg.build_session_summary(0).unwrap();
        assert_eq!(sum.total_frames, 4);
        assert!(
            sum.frametime_ms_max <= 17.0,
            "expected monotonic max <= 17.0 ms, got {}",
            sum.frametime_ms_max
        );
        assert!((sum.fps_avg - 60.0).abs() <= 0.5);
    }

    #[test]
    fn reset_continuity_and_reset_all_clear_gaps_cleanly() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let step = freq / 60;
        let mut qpc = freq;
        for _ in 0..30 {
            agg.push_event(qpc, 100, Some(100));
            qpc += step;
        }
        // Rebind to new PID after a 2-second gap: reset_continuity must prevent a 2s hitch
        agg.reset_continuity();
        qpc += freq * 2;
        for _ in 0..30 {
            agg.push_event(qpc, 200, Some(200));
            qpc += step;
        }
        let sum = agg.build_session_summary(0).unwrap();
        assert_eq!(sum.hitches_100ms, 0);
        assert!(sum.frametime_ms_max <= 17.0);

        agg.reset_all();
        assert!(agg.build_session_summary(0).is_none());
        let snap = agg.finish_tick(qpc);
        assert_eq!(snap, FpsSnapshot::default());
    }

    #[test]
    fn duplicate_and_sub_200us_presents_are_deduplicated() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let step = freq / 60; // 16.6667 ms
        let dup_offset = freq / 20_000; // 50 us (< 200 us threshold)
        let mut qpc = freq;
        for _ in 0..60 {
            agg.push_event(qpc, 55, Some(55));
            // Same-timestamp duplicate and 50 us DXGI/D3D9/MPO double-fire
            agg.push_event(qpc, 55, Some(55));
            agg.push_event(qpc + dup_offset, 55, Some(55));
            qpc += step;
        }
        let snap = agg.finish_tick(qpc);
        assert_eq!(snap.present_count, 60);
        assert!(
            (snap.fps_dfps as i32 - 600).abs() <= 5,
            "expected ~600 dfps after dedup, got {}",
            snap.fps_dfps
        );
        let sum = agg.build_session_summary(0).unwrap();
        assert_eq!(sum.total_frames, 60);
        assert!((sum.fps_avg - 60.0).abs() <= 0.5);
    }

    #[test]
    fn huge_qpc_jump_over_10s_and_overflow_bucket_handled_safely() {
        let freq = 10_000_000u64;
        let mut agg = FpsAggregator::new(freq);
        let step = freq / 60;
        let mut qpc = freq;
        for _ in 0..30 {
            agg.push_event(qpc, 88, Some(88));
            qpc += step;
        }
        // >10s jump (e.g. minimized/sleep): must not record hitch or distort window
        qpc += freq * 15;
        agg.push_event(qpc, 88, Some(88));
        // 6.0s hitch (<10s max_gap_qpc): enters overflow bucket [1600]
        qpc += freq * 6;
        agg.push_event(qpc, 88, Some(88));

        let sum = agg.build_session_summary(0).unwrap();
        assert_eq!(sum.hitches_100ms, 1);
        assert!(sum.frametime_ms_max >= 6000.0);

        // Bucket edge safety including NaN / Inf / negative
        assert_eq!(ms_to_bucket(-5.0), 0);
        assert_eq!(ms_to_bucket(f64::NAN), 0);
        assert_eq!(ms_to_bucket(f64::INFINITY), HIST_BUCKETS - 1);
        assert_eq!(ms_to_bucket(5000.0), HIST_BUCKETS - 1);
    }

    #[test]
    fn tiny_frame_counts_1_to_5_preserve_exact_low_percentiles_and_monotonicity() {
        let freq = 10_000_000u64;
        // 2 frames -> 1 delta (5.01 ms): p50 == p95 == p99 == p999 == max == avg, never > max
        let mut agg1 = FpsAggregator::new(freq);
        agg1.push_event(freq, 10, Some(10));
        agg1.push_event(freq + 50_100, 10, Some(10)); // 5.01 ms
        let s1 = agg1.build_session_summary(0).unwrap();
        assert_eq!(s1.frametime_ms_avg, 5.0);
        assert_eq!(s1.frametime_ms_max, 5.0);
        assert_eq!(s1.frametime_ms_p95, 5.0);
        assert_eq!(s1.frametime_ms_p99, 5.0);
        assert_eq!(s1.fps_1pct_low, s1.fps_0_1pct_low);
        assert_eq!(s1.fps_med, s1.fps_avg);

        // 6 frames -> 5 deltas [10ms, 10ms, 10ms, 10ms, 120ms]: p95/p99/p999 select exact 120ms max
        let mut agg5 = FpsAggregator::new(freq);
        let mut qpc = freq;
        agg5.push_event(qpc, 10, Some(10));
        for _ in 0..4 {
            qpc += freq / 100; // 10 ms
            agg5.push_event(qpc, 10, Some(10));
        }
        qpc += (freq / 1000) * 120; // 120 ms
        agg5.push_event(qpc, 10, Some(10));
        let s5 = agg5.build_session_summary(0).unwrap();
        assert_eq!(s5.total_frames, 6);
        assert_eq!(s5.frametime_ms_max, 120.0);
        assert_eq!(s5.frametime_ms_p95, 120.0);
        assert_eq!(s5.frametime_ms_p99, 120.0);
        assert_eq!(s5.fps_1pct_low, s5.fps_0_1pct_low);
        assert!(s5.fps_1pct_low <= s5.fps_avg && s5.fps_avg <= s5.fps_med);
    }
}
