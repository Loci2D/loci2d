use crate::world::instance::{SessionEpochEndReason, SessionTelemetryEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

/// Outcome of a single queued Pong send attempt (ADR-0023 §5.2, R4-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PongOutcome {
    Sent,
    Failed,
    Abandoned,
}

/// Optional fault-injection hook for JSONL session telemetry write/flush tests.
#[doc(hidden)]
pub struct TelemetryFaultHook {
    pub fail_on_write: Option<Arc<dyn Fn(usize) -> io::Result<()> + Send + Sync>>,
    pub fail_on_flush: Option<Arc<dyn Fn() -> io::Result<()> + Send + Sync>>,
}

/// One JSONL record written per finalized connection epoch (ADR-0023 §5, R4-05).
/// Never contains `access_token` or `session_token`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEpochSummary {
    pub server_run_id: String,
    pub match_seq: u64,
    pub room_id: u64,
    pub session_id: u64,
    pub session_epoch: u32,
    pub entity_id: u64,
    pub joined_at_utc_ms: u64,
    pub ended_at_utc_ms: u64,
    pub end_reason: SessionEpochEndReason,
    pub movement_intents_received: u64,
    pub stale_movement_dropped: u64,
    pub duplicate_movement_dropped: u64,
    pub pongs_queued: u64,
    pub pongs_sent: u64,
    pub pongs_failed: u64,
    pub pongs_abandoned: u64,
    pub client_reported_rtt_count: u64,
    pub client_reported_rtt_min_us: Option<u32>,
    pub client_reported_rtt_avg_us: Option<f64>,
    pub client_reported_rtt_max_us: Option<u32>,
    pub client_reported_rtt_mean_abs_delta_us: Option<f64>,
}

/// Checked incremental JSONL writer for `.sessions.jsonl` summaries.
pub struct SessionTelemetryWriter {
    writer: BufWriter<File>,
    rows_written: usize,
    write_attempts: usize,
    fault_hook: Option<TelemetryFaultHook>,
}

impl SessionTelemetryWriter {
    pub fn create_exclusive<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
            rows_written: 0,
            write_attempts: 0,
            fault_hook: None,
        })
    }

    #[doc(hidden)]
    pub fn set_fault_hook(&mut self, hook: TelemetryFaultHook) {
        self.fault_hook = Some(hook);
    }

    pub fn write_summary(&mut self, summary: &SessionEpochSummary) -> io::Result<()> {
        let attempt_index = self.write_attempts;
        self.write_attempts += 1;
        if let Some(ref hook) = self.fault_hook
            && let Some(ref fail) = hook.fail_on_write
        {
            fail(attempt_index)?;
        }
        let line = serde_json::to_string(summary)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.rows_written += 1;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(ref hook) = self.fault_hook
            && let Some(ref fail) = hook.fail_on_flush
        {
            fail()?;
        }
        self.writer.flush()
    }

    pub fn rows_written(&self) -> usize {
        self.rows_written
    }

    pub fn write_attempts(&self) -> usize {
        self.write_attempts
    }
}

#[derive(Debug)]
struct EpochAccumulator {
    session_id: u64,
    session_epoch: u32,
    entity_id: u64,
    joined_at_utc_ms: u64,
    logical_close: Option<(u64, SessionEpochEndReason)>,
    movement_intents_received: u64,
    stale_movement_dropped: u64,
    duplicate_movement_dropped: u64,
    pongs_queued: u64,
    pongs_sent: u64,
    pongs_failed: u64,
    pongs_abandoned: u64,
    pending_pongs: u64,
    rtt_count: u64,
    rtt_sum_us: u128,
    rtt_min_us: Option<u32>,
    rtt_max_us: Option<u32>,
    last_rtt_us: Option<u32>,
    rtt_abs_delta_sum_us: u128,
    rtt_delta_count: u64,
}

impl EpochAccumulator {
    fn new(session_id: u64, session_epoch: u32, entity_id: u64, joined_at_utc_ms: u64) -> Self {
        Self {
            session_id,
            session_epoch,
            entity_id,
            joined_at_utc_ms,
            logical_close: None,
            movement_intents_received: 0,
            stale_movement_dropped: 0,
            duplicate_movement_dropped: 0,
            pongs_queued: 0,
            pongs_sent: 0,
            pongs_failed: 0,
            pongs_abandoned: 0,
            pending_pongs: 0,
            rtt_count: 0,
            rtt_sum_us: 0,
            rtt_min_us: None,
            rtt_max_us: None,
            last_rtt_us: None,
            rtt_abs_delta_sum_us: 0,
            rtt_delta_count: 0,
        }
    }

    fn record_rtt(&mut self, rtt_us: u32) {
        if rtt_us == 0 {
            return;
        }
        if let Some(prev) = self.last_rtt_us {
            let delta = prev.abs_diff(rtt_us) as u128;
            self.rtt_abs_delta_sum_us += delta;
            self.rtt_delta_count += 1;
        }
        self.last_rtt_us = Some(rtt_us);
        self.rtt_count += 1;
        self.rtt_sum_us += rtt_us as u128;
        self.rtt_min_us = Some(self.rtt_min_us.map_or(rtt_us, |m| m.min(rtt_us)));
        self.rtt_max_us = Some(self.rtt_max_us.map_or(rtt_us, |m| m.max(rtt_us)));
    }

    fn finalize(self, server_run_id: &str, match_seq: u64, room_id: u64) -> SessionEpochSummary {
        let (ended_at_utc_ms, end_reason) = self
            .logical_close
            .expect("cannot finalize epoch without logical close");
        debug_assert_eq!(
            self.pongs_queued,
            self.pongs_sent + self.pongs_failed + self.pongs_abandoned,
            "Pong accounting mismatch on finalized epoch ({}, {})",
            self.session_id,
            self.session_epoch
        );
        let client_reported_rtt_avg_us =
            (self.rtt_count > 0).then(|| self.rtt_sum_us as f64 / self.rtt_count as f64);
        let client_reported_rtt_mean_abs_delta_us = (self.rtt_delta_count > 0)
            .then(|| self.rtt_abs_delta_sum_us as f64 / self.rtt_delta_count as f64);

        SessionEpochSummary {
            server_run_id: server_run_id.to_string(),
            match_seq,
            room_id,
            session_id: self.session_id,
            session_epoch: self.session_epoch,
            entity_id: self.entity_id,
            joined_at_utc_ms: self.joined_at_utc_ms,
            ended_at_utc_ms,
            end_reason,
            movement_intents_received: self.movement_intents_received,
            stale_movement_dropped: self.stale_movement_dropped,
            duplicate_movement_dropped: self.duplicate_movement_dropped,
            pongs_queued: self.pongs_queued,
            pongs_sent: self.pongs_sent,
            pongs_failed: self.pongs_failed,
            pongs_abandoned: self.pongs_abandoned,
            client_reported_rtt_count: self.rtt_count,
            client_reported_rtt_min_us: self.rtt_min_us,
            client_reported_rtt_avg_us,
            client_reported_rtt_max_us: self.rtt_max_us,
            client_reported_rtt_mean_abs_delta_us,
        }
    }
}

/// Two-stage per-epoch telemetry tracker owned by a single room worker (ADR-0023 §5, R4-05).
pub struct SessionTelemetryTracker {
    server_run_id: String,
    match_seq: u64,
    room_id: u64,
    epochs: BTreeMap<(u64, u32), EpochAccumulator>,
}

impl SessionTelemetryTracker {
    pub fn new(server_run_id: String, match_seq: u64, room_id: u64) -> Self {
        Self {
            server_run_id,
            match_seq,
            room_id,
            epochs: BTreeMap::new(),
        }
    }

    pub fn active_or_pending_count(&self) -> usize {
        self.epochs.len()
    }

    /// Applies one instance telemetry event, returning any epochs finalized immediately
    /// (i.e. closed with zero outstanding pending Pongs).
    pub fn apply_event(&mut self, event: SessionTelemetryEvent) -> Vec<SessionEpochSummary> {
        let mut finalized = Vec::new();
        match event {
            SessionTelemetryEvent::EpochOpened {
                session_id,
                session_epoch,
                entity_id,
                at_utc_ms,
            } => {
                self.epochs.insert(
                    (session_id, session_epoch),
                    EpochAccumulator::new(session_id, session_epoch, entity_id, at_utc_ms),
                );
            }
            SessionTelemetryEvent::EpochClosed {
                session_id,
                session_epoch,
                reason,
                at_utc_ms,
            } => {
                let key = (session_id, session_epoch);
                let ready = if let Some(acc) = self.epochs.get_mut(&key) {
                    if acc.logical_close.is_none() {
                        acc.logical_close = Some((at_utc_ms, reason));
                    }
                    acc.pending_pongs == 0
                } else {
                    false
                };
                if ready && let Some(acc) = self.epochs.remove(&key) {
                    finalized.push(acc.finalize(&self.server_run_id, self.match_seq, self.room_id));
                }
            }
            SessionTelemetryEvent::MovementReceived {
                session_id,
                session_epoch,
            } => {
                if let Some(acc) = self.epochs.get_mut(&(session_id, session_epoch))
                    && acc.logical_close.is_none()
                {
                    acc.movement_intents_received += 1;
                }
            }
            SessionTelemetryEvent::StaleMovementDropped {
                session_id,
                session_epoch,
            } => {
                if let Some(acc) = self.epochs.get_mut(&(session_id, session_epoch))
                    && acc.logical_close.is_none()
                {
                    acc.stale_movement_dropped += 1;
                }
            }
            SessionTelemetryEvent::DuplicateMovementDropped {
                session_id,
                session_epoch,
            } => {
                if let Some(acc) = self.epochs.get_mut(&(session_id, session_epoch))
                    && acc.logical_close.is_none()
                {
                    acc.duplicate_movement_dropped += 1;
                }
            }
            SessionTelemetryEvent::RttReported {
                session_id,
                session_epoch,
                rtt_us,
            } => {
                if let Some(acc) = self.epochs.get_mut(&(session_id, session_epoch))
                    && acc.logical_close.is_none()
                {
                    acc.record_rtt(rtt_us);
                }
            }
            SessionTelemetryEvent::PongQueued {
                session_id,
                session_epoch,
            } => {
                if let Some(acc) = self.epochs.get_mut(&(session_id, session_epoch))
                    && acc.logical_close.is_none()
                {
                    acc.pongs_queued += 1;
                    acc.pending_pongs += 1;
                }
            }
        }
        finalized
    }

    /// Resolves one outstanding Pong send outcome against its originating `(session_id, session_epoch)`.
    /// Returns the finalized summary if the epoch was already logically closed and this was the last Pong.
    pub fn resolve_pong(
        &mut self,
        session_id: u64,
        session_epoch: u32,
        outcome: PongOutcome,
    ) -> Option<SessionEpochSummary> {
        let key = (session_id, session_epoch);
        let ready = {
            let acc = self.epochs.get_mut(&key)?;
            match outcome {
                PongOutcome::Sent => acc.pongs_sent += 1,
                PongOutcome::Failed => acc.pongs_failed += 1,
                PongOutcome::Abandoned => acc.pongs_abandoned += 1,
            }
            if acc.pending_pongs > 0 {
                acc.pending_pongs -= 1;
            }
            acc.logical_close.is_some() && acc.pending_pongs == 0
        };
        if ready {
            self.epochs
                .remove(&key)
                .map(|acc| acc.finalize(&self.server_run_id, self.match_seq, self.room_id))
        } else {
            None
        }
    }

    /// Logically closes all remaining open epochs (including those in grace period) and returns
    /// every epoch that can be finalized immediately (zero pending Pongs).
    pub fn close_all_remaining(
        &mut self,
        reason: SessionEpochEndReason,
        at_utc_ms: u64,
    ) -> Vec<SessionEpochSummary> {
        let keys: Vec<(u64, u32)> = self.epochs.keys().copied().collect();
        let mut finalized = Vec::new();
        for key in keys {
            let ready = if let Some(acc) = self.epochs.get_mut(&key) {
                if acc.logical_close.is_none() {
                    acc.logical_close = Some((at_utc_ms, reason));
                }
                acc.pending_pongs == 0
            } else {
                false
            };
            if ready && let Some(acc) = self.epochs.remove(&key) {
                finalized.push(acc.finalize(&self.server_run_id, self.match_seq, self.room_id));
            }
        }
        finalized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_two_stage_epoch_closure_and_pong_balance() {
        let mut tracker = SessionTelemetryTracker::new("run_1".into(), 1, 2);
        assert!(
            tracker
                .apply_event(SessionTelemetryEvent::EpochOpened {
                    session_id: 10,
                    session_epoch: 100,
                    entity_id: 1,
                    at_utc_ms: 1000,
                })
                .is_empty()
        );
        tracker.apply_event(SessionTelemetryEvent::PongQueued {
            session_id: 10,
            session_epoch: 100,
        });
        tracker.apply_event(SessionTelemetryEvent::PongQueued {
            session_id: 10,
            session_epoch: 100,
        });
        tracker.apply_event(SessionTelemetryEvent::PongQueued {
            session_id: 10,
            session_epoch: 100,
        });

        // Logical close waits for outstanding Pongs.
        assert!(
            tracker
                .apply_event(SessionTelemetryEvent::EpochClosed {
                    session_id: 10,
                    session_epoch: 100,
                    reason: SessionEpochEndReason::Rebind,
                    at_utc_ms: 2000,
                })
                .is_empty()
        );

        // Closed epoch ignores new RTT reports.
        tracker.apply_event(SessionTelemetryEvent::RttReported {
            session_id: 10,
            session_epoch: 100,
            rtt_us: 99_999,
        });

        assert!(tracker.resolve_pong(10, 100, PongOutcome::Sent).is_none());
        assert!(tracker.resolve_pong(10, 100, PongOutcome::Failed).is_none());
        let summary = tracker
            .resolve_pong(10, 100, PongOutcome::Abandoned)
            .expect("must finalize after last pending pong");

        assert_eq!(summary.end_reason, SessionEpochEndReason::Rebind);
        assert_eq!(summary.ended_at_utc_ms, 2000);
        assert_eq!(summary.pongs_queued, 3);
        assert_eq!(summary.pongs_sent, 1);
        assert_eq!(summary.pongs_failed, 1);
        assert_eq!(summary.pongs_abandoned, 1);
        assert_eq!(summary.client_reported_rtt_count, 0);
        assert_eq!(summary.client_reported_rtt_min_us, None);
        assert_eq!(summary.client_reported_rtt_avg_us, None);
        assert_eq!(summary.client_reported_rtt_max_us, None);
        assert_eq!(summary.client_reported_rtt_mean_abs_delta_us, None);
    }

    #[test]
    fn test_rtt_report_statistics() {
        let mut tracker = SessionTelemetryTracker::new("run_1".into(), 1, 1);
        tracker.apply_event(SessionTelemetryEvent::EpochOpened {
            session_id: 1,
            session_epoch: 5,
            entity_id: 1,
            at_utc_ms: 10,
        });
        tracker.apply_event(SessionTelemetryEvent::RttReported {
            session_id: 1,
            session_epoch: 5,
            rtt_us: 0,
        });
        tracker.apply_event(SessionTelemetryEvent::RttReported {
            session_id: 1,
            session_epoch: 5,
            rtt_us: 10_000,
        });
        tracker.apply_event(SessionTelemetryEvent::RttReported {
            session_id: 1,
            session_epoch: 5,
            rtt_us: 10_000, // repeated report counts
        });
        tracker.apply_event(SessionTelemetryEvent::RttReported {
            session_id: 1,
            session_epoch: 5,
            rtt_us: 20_000,
        });

        let mut closed = tracker.close_all_remaining(SessionEpochEndReason::ServerShutdown, 50);
        assert_eq!(closed.len(), 1);
        let s = closed.pop().unwrap();
        assert_eq!(s.client_reported_rtt_count, 3);
        assert_eq!(s.client_reported_rtt_min_us, Some(10_000));
        assert_eq!(s.client_reported_rtt_max_us, Some(20_000));
        assert!((s.client_reported_rtt_avg_us.unwrap() - (40_000.0 / 3.0)).abs() < 1e-6);
        assert!((s.client_reported_rtt_mean_abs_delta_us.unwrap() - 5_000.0).abs() < 1e-6);
    }
}
