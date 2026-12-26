pub mod aggregator;
mod etw;

pub use aggregator::{FpsSessionSummary, FpsSnapshot};

use aggregator::FpsAggregator;
use etw::{probe_etw_access, query_qpc_freq, query_qpc_now, EtwSession, ETW_PID_PAUSED};
use serde::Serialize;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Serialize)]
pub struct FpsCapability {
    pub available: bool,
    pub reason: Option<String>,
    pub providers: Vec<&'static str>,
}

/// Probe whether the current user/session can start a realtime ETW FPS trace.
pub fn probe_capability() -> FpsCapability {
    let providers = vec!["Microsoft-Windows-DXGI", "Microsoft-Windows-D3D9"];
    match probe_etw_access() {
        Ok(()) => FpsCapability {
            available: true,
            reason: None,
            providers,
        },
        Err(reason) => FpsCapability {
            available: false,
            reason: Some(reason),
            providers,
        },
    }
}

/// Decoupled, zero-intrusion ETW FPS sensor.
/// Never blocks or panics the main telemetry loop; cleans up ETW session on Drop.
pub struct FpsSensor {
    session: EtwSession,
    aggregator: FpsAggregator,
    target_pid: Option<u32>,
    paused: bool,
    error_reported: bool,
    dropped_baseline: u64,
}

impl FpsSensor {
    /// Start ETW FPS sensor. Pass `start_paused = true` when waiting for a `--proc` target
    /// so unrelated desktop Presents do not overflow the ring buffer before target launch.
    pub fn try_start(initial_pid: Option<u32>, start_paused: bool) -> Result<Self, String> {
        let qpc_freq = query_qpc_freq();
        let initial_filter = if start_paused && initial_pid.is_none() {
            ETW_PID_PAUSED
        } else {
            initial_pid.unwrap_or(0)
        };
        let session = EtwSession::start(initial_filter)?;
        Ok(Self {
            session,
            aggregator: FpsAggregator::new(qpc_freq),
            target_pid: initial_pid,
            paused: start_paused && initial_pid.is_none(),
            error_reported: false,
            dropped_baseline: 0,
        })
    }

    /// Update the active target PID (`None` = system-wide auto-dominant renderer tracking).
    pub fn set_target_pid(&mut self, pid: Option<u32>) {
        let was_paused = self.paused;
        if self.target_pid != pid || was_paused {
            self.target_pid = pid;
            self.paused = false;
            // Store target_pid BEFORE clearing ring so stale old-PID events cannot enter post-clear
            self.session
                .ctx
                .target_pid
                .store(pid.unwrap_or(0), Ordering::Release);
            self.session.ctx.ring.clear();
            if was_paused {
                self.dropped_baseline = self.session.ctx.ring.dropped_count();
            }
            self.aggregator.reset_continuity();
        }
    }

    /// Pause ETW capture and reset all accumulated session stats (used when ignoring a short probe).
    pub fn pause_and_reset_session(&mut self) {
        self.paused = true;
        self.target_pid = None;
        self.session
            .ctx
            .target_pid
            .store(ETW_PID_PAUSED, Ordering::Release);
        self.session.ctx.ring.clear();
        self.dropped_baseline = self.session.ctx.ring.dropped_count();
        self.aggregator.reset_all();
    }

    /// Returns `Some(err)` once if the background ETW consumer thread failed at runtime.
    pub fn take_runtime_error(&mut self) -> Option<String> {
        if !self.error_reported && self.session.ctx.runtime_failed.load(Ordering::Acquire) {
            self.error_reported = true;
            if let Ok(mut guard) = self.session.ctx.runtime_error.lock() {
                return guard
                    .take()
                    .or_else(|| Some("ETW consumer thread stopped unexpectedly".to_string()));
            }
            return Some("ETW consumer thread stopped unexpectedly".to_string());
        }
        None
    }

    pub fn is_healthy(&self) -> bool {
        !self.session.ctx.runtime_failed.load(Ordering::Acquire)
    }

    /// Drain all Present events buffered since the previous tick and compute this tick's snapshot.
    pub fn poll(&mut self) -> FpsSnapshot {
        if self.paused || !self.is_healthy() {
            return FpsSnapshot::default();
        }
        let target_pid = self.target_pid;
        let agg = &mut self.aggregator;
        self.session.ctx.ring.drain(|ts, pid| {
            agg.push_event(ts, pid, target_pid);
        });
        let now_qpc = query_qpc_now();
        agg.finish_tick(now_qpc)
    }

    /// Build exact session-wide FPS / frametime / 1% Low / hitch summary.
    #[allow(dead_code)]
    pub fn session_summary(&self) -> Option<FpsSessionSummary> {
        let dropped = self
            .session
            .ctx
            .ring
            .dropped_count()
            .saturating_sub(self.dropped_baseline);
        let (events_lost, buffers_lost) = self.session.query_lost_stats();
        self.aggregator.build_session_summary(dropped).map(|mut s| {
            s.etw_events_lost = events_lost;
            s.etw_buffers_lost = buffers_lost;
            s
        })
    }

    /// Stop the ETW session cleanly, drain all trailing buffered events into the aggregator,
    /// populate ETW lost stats, and return the final session summary.
    pub fn finish_and_summarize(mut self) -> Option<FpsSessionSummary> {
        let ctx = self.session.ctx.clone();
        let (events_lost, buffers_lost) = self.session.stop_and_drain();
        if !self.paused && !ctx.runtime_failed.load(Ordering::Acquire) {
            let target_pid = self.target_pid;
            let agg = &mut self.aggregator;
            ctx.ring.drain(|ts, pid| {
                agg.push_event(ts, pid, target_pid);
            });
        }
        let dropped = ctx.ring.dropped_count().saturating_sub(self.dropped_baseline);
        self.aggregator.build_session_summary(dropped).map(|mut s| {
            s.etw_events_lost = events_lost;
            s.etw_buffers_lost = buffers_lost;
            s
        })
    }
}
