pub mod aggregator;
mod etw;

pub use aggregator::{FpsSessionSummary, FpsSnapshot};

use aggregator::FpsAggregator;
use etw::{probe_etw_access, query_qpc_freq, query_qpc_now, EtwSession};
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
    error_reported: bool,
}

impl FpsSensor {
    pub fn try_start(initial_pid: Option<u32>) -> Result<Self, String> {
        let qpc_freq = query_qpc_freq();
        let session = EtwSession::start(initial_pid)?;
        Ok(Self {
            session,
            aggregator: FpsAggregator::new(qpc_freq),
            target_pid: initial_pid,
            error_reported: false,
        })
    }

    /// Update the active target PID (`None` = system-wide auto-dominant renderer tracking).
    pub fn set_target_pid(&mut self, pid: Option<u32>) {
        if self.target_pid != pid {
            self.target_pid = pid;
            self.session
                .ctx
                .target_pid
                .store(pid.unwrap_or(0), Ordering::Relaxed);
            self.aggregator.reset_continuity();
        }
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
        if !self.is_healthy() {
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
    pub fn session_summary(&self) -> Option<FpsSessionSummary> {
        self.aggregator
            .build_session_summary(self.session.ctx.ring.dropped_count())
    }
}
