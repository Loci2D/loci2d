use serde::{Deserialize, Serialize};
use std::fmt;

/// Execution stage where a fatal room error occurred (ADR-0023 §4.4, R4-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FatalStage {
    ApplyIntent,
    TimeoutSweep,
    SimulationTick,
    WorkerPanic,
}

impl FatalStage {
    pub fn as_str(self) -> &'static str {
        match self {
            FatalStage::ApplyIntent => "apply_intent",
            FatalStage::TimeoutSweep => "timeout_sweep",
            FatalStage::SimulationTick => "simulation_tick",
            FatalStage::WorkerPanic => "worker_panic",
        }
    }
}

impl fmt::Display for FatalStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reason a room worker terminated (ADR-0023 §4.4, R4-01).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminationReason {
    MatchEnded { winner_data: String },
    OperatorDestroy,
    ServerShutdown,
    Stopped,
    FatalError {
        stage: FatalStage,
        failed_tick: Option<u64>,
        cause: String,
    },
}

impl TerminationReason {
    pub fn is_fatal(&self) -> bool {
        matches!(self, TerminationReason::FatalError { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            TerminationReason::MatchEnded { .. } => "match_ended",
            TerminationReason::OperatorDestroy => "operator_destroy",
            TerminationReason::ServerShutdown => "server_shutdown",
            TerminationReason::Stopped => "stopped",
            TerminationReason::FatalError { .. } => "fatal_error",
        }
    }
}

/// Stage where a capture output failure occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStage {
    Preparation,
    Autosave,
    IncrementalWrite,
    FinalWrite,
    FinalFlush,
}

impl CaptureStage {
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureStage::Preparation => "preparation",
            CaptureStage::Autosave => "autosave",
            CaptureStage::IncrementalWrite => "incremental_write",
            CaptureStage::FinalWrite => "final_write",
            CaptureStage::FinalFlush => "final_flush",
        }
    }
}

impl fmt::Display for CaptureStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// First latched failure recorded for a capture sink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureErrorDetail {
    pub stage: CaptureStage,
    pub tick: Option<u64>,
    pub cause: String,
}

/// Final write/flush status of a single capture output (independent from earlier failures).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalWriteStatus {
    Disabled,
    Unavailable,
    Succeeded,
    Failed,
}

impl FinalWriteStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FinalWriteStatus::Disabled => "disabled",
            FinalWriteStatus::Unavailable => "unavailable",
            FinalWriteStatus::Succeeded => "succeeded",
            FinalWriteStatus::Failed => "failed",
        }
    }
}

impl fmt::Display for FinalWriteStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-sink capture health summary retaining the first error, total count, and final write result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkCaptureSummary {
    pub enabled: bool,
    pub path: Option<String>,
    pub first_error: Option<CaptureErrorDetail>,
    pub failure_count: usize,
    pub final_write: FinalWriteStatus,
}

impl SinkCaptureSummary {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            path: None,
            first_error: None,
            failure_count: 0,
            final_write: FinalWriteStatus::Disabled,
        }
    }

    pub fn enabled(path: impl Into<String>) -> Self {
        Self {
            enabled: true,
            path: Some(path.into()),
            first_error: None,
            failure_count: 0,
            final_write: FinalWriteStatus::Unavailable,
        }
    }

    /// Records a failure on this sink, latching the first cause and incrementing `failure_count`.
    pub fn record_failure(&mut self, stage: CaptureStage, tick: Option<u64>, cause: impl AsRef<str>) {
        self.failure_count += 1;
        if self.first_error.is_none() {
            self.first_error = Some(CaptureErrorDetail {
                stage,
                tick,
                cause: sanitize_error_cause(cause.as_ref()),
            });
        }
    }

    pub fn has_any_failure(&self) -> bool {
        self.failure_count > 0 || self.final_write == FinalWriteStatus::Failed
    }
}

/// Centralized aggregate capture health status (R-09 Option B).
///
/// Exact precedence:
/// 1. `Failed` (`capture=FAILED`) — any known failure in any sink (even if later recovered).
/// 2. `Unavailable` (`capture=unavailable`) — destination config or required final status unknown.
/// 3. `Disabled` (`capture=disabled`) — config known and no sink enabled.
/// 4. `Ok` (`capture=ok`) — at least one sink enabled, zero known failures, required info known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureStatus {
    Failed,
    Unavailable,
    Disabled,
    Ok,
}

impl CaptureStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureStatus::Failed => "FAILED",
            CaptureStatus::Unavailable => "unavailable",
            CaptureStatus::Disabled => "disabled",
            CaptureStatus::Ok => "ok",
        }
    }

    pub fn from_active(
        lifecycle_state: crate::room::metrics::RoomLifecycleState,
        capture_configured: bool,
        any_sink_enabled: bool,
        capture_failed: bool,
    ) -> Self {
        if capture_failed {
            CaptureStatus::Failed
        } else if !capture_configured
            || lifecycle_state == crate::room::metrics::RoomLifecycleState::Starting
        {
            CaptureStatus::Unavailable
        } else if !any_sink_enabled {
            CaptureStatus::Disabled
        } else {
            CaptureStatus::Ok
        }
    }
}

impl fmt::Display for CaptureStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Combined capture status across replay, session telemetry JSONL, and CSV sinks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSummary {
    pub replay: SinkCaptureSummary,
    pub session_telemetry: SinkCaptureSummary,
    pub csv: SinkCaptureSummary,
    pub last_persisted_checkpoint_tick: Option<u64>,
    #[serde(default)]
    pub known_failure_without_detail: bool,
}

impl Default for CaptureSummary {
    fn default() -> Self {
        Self {
            replay: SinkCaptureSummary::disabled(),
            session_telemetry: SinkCaptureSummary::disabled(),
            csv: SinkCaptureSummary::disabled(),
            last_persisted_checkpoint_tick: None,
            known_failure_without_detail: false,
        }
    }
}

impl CaptureSummary {
    pub fn has_any_failure(&self) -> bool {
        self.known_failure_without_detail
            || self.replay.has_any_failure()
            || self.session_telemetry.has_any_failure()
            || self.csv.has_any_failure()
    }

    pub fn any_enabled(&self) -> bool {
        self.replay.enabled || self.session_telemetry.enabled || self.csv.enabled
    }

    pub fn has_unavailable_enabled_sink(&self) -> bool {
        (self.replay.enabled && self.replay.final_write == FinalWriteStatus::Unavailable)
            || (self.session_telemetry.enabled
                && self.session_telemetry.final_write == FinalWriteStatus::Unavailable)
            || (self.csv.enabled && self.csv.final_write == FinalWriteStatus::Unavailable)
    }

    /// Derives the finalized aggregate [`CaptureStatus`] using the R-09 precedence order.
    pub fn aggregate_status(&self) -> CaptureStatus {
        if self.has_any_failure() {
            CaptureStatus::Failed
        } else if self.has_unavailable_enabled_sink() {
            CaptureStatus::Unavailable
        } else if !self.any_enabled() {
            CaptureStatus::Disabled
        } else {
            CaptureStatus::Ok
        }
    }
}

/// Structured result returned by `GameLoop::start` (ADR-0023 §4.4, R4-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameLoopOutcome {
    pub reason: TerminationReason,
    pub ticks_executed: u64,
    pub final_tick: Option<u64>,
    pub no_verifiable_ticks: bool,
    pub capture: CaptureSummary,
    pub has_error: bool,
}

impl GameLoopOutcome {
    pub fn new(reason: TerminationReason, ticks_executed: u64, capture: CaptureSummary) -> Self {
        let final_tick = ticks_executed.checked_sub(1);
        let no_verifiable_ticks = ticks_executed == 0;
        let has_error = reason.is_fatal() || capture.has_any_failure();
        Self {
            reason,
            ticks_executed,
            final_tick,
            no_verifiable_ticks,
            capture,
            has_error,
        }
    }
}

/// Post-flush worker completion sent to the dedicated reaper thread.
#[derive(Debug, Clone)]
pub struct RoomCompletion {
    pub room_id: u64,
    pub match_seq: u64,
    pub outcome: GameLoopOutcome,
}

/// Retained metadata summary for each published match generation (ADR-0023 §§4.4–4.5).
/// Never holds credentials or tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomOutcome {
    pub server_run_id: String,
    pub match_seq: u64,
    pub room_id: u64,
    pub map_name: String,
    pub started_at_utc_ms: u64,
    pub finished_at_utc_ms: u64,
    pub reason: TerminationReason,
    pub ticks_executed: Option<u64>,
    pub final_tick: Option<u64>,
    pub no_verifiable_ticks: Option<bool>,
    pub capture: CaptureSummary,
    pub has_error: bool,
}

impl RoomOutcome {
    pub fn capture_status(&self) -> CaptureStatus {
        self.capture.aggregate_status()
    }

    pub fn format_log_line(&self) -> String {
        let ticks_executed = self
            .ticks_executed
            .map_or_else(|| "unknown".to_string(), |v| v.to_string());
        let final_tick = self
            .final_tick
            .map_or_else(|| "none".to_string(), |v| v.to_string());
        let no_verifiable = self
            .no_verifiable_ticks
            .map_or_else(|| "unknown".to_string(), |v| v.to_string());
        let last_cp = self
            .capture
            .last_persisted_checkpoint_tick
            .map_or_else(|| "none".to_string(), |v| v.to_string());
        let capture_label = self.capture_status().as_str();

        let mut parts = vec![
            format!("server_run_id={}", self.server_run_id),
            format!("match_seq={}", self.match_seq),
            format!("room_id={}", self.room_id),
            format!("map={}", sanitize_error_cause(&self.map_name)),
            format!("reason={}", self.reason.label()),
            format!("ticks_executed={ticks_executed}"),
            format!("final_tick={final_tick}"),
            format!("no_verifiable_ticks={no_verifiable}"),
            format!("last_persisted_checkpoint_tick={last_cp}"),
            format!("replay_final_write={}", self.capture.replay.final_write),
            format!("replay_failures={}", self.capture.replay.failure_count),
            format!(
                "telemetry_final_write={}",
                self.capture.session_telemetry.final_write
            ),
            format!(
                "telemetry_failures={}",
                self.capture.session_telemetry.failure_count
            ),
            format!("csv_final_write={}", self.capture.csv.final_write),
            format!("csv_failures={}", self.capture.csv.failure_count),
            format!("capture={capture_label}"),
            format!("started_at_utc_ms={}", self.started_at_utc_ms),
            format!("finished_at_utc_ms={}", self.finished_at_utc_ms),
        ];

        if let TerminationReason::FatalError {
            stage,
            failed_tick,
            cause,
        } = &self.reason
        {
            parts.push(format!("fatal_stage={stage}"));
            parts.push(format!(
                "fatal_tick={}",
                failed_tick.map_or_else(|| "unknown".to_string(), |t| t.to_string())
            ));
            parts.push(format!("fatal_cause=\"{}\"", sanitize_error_cause(cause)));
        }

        if let Some(ref p) = self.capture.replay.path {
            parts.push(format!("replay_path=\"{}\"", sanitize_error_cause(p)));
        }
        if let Some(ref err) = self.capture.replay.first_error {
            parts.push(format!(
                "replay_first_error=\"{}:{}:{}\"",
                err.stage,
                err.tick.map_or_else(|| "na".to_string(), |t| t.to_string()),
                err.cause
            ));
        }
        if let Some(ref p) = self.capture.session_telemetry.path {
            parts.push(format!("telemetry_path=\"{}\"", sanitize_error_cause(p)));
        }
        if let Some(ref err) = self.capture.session_telemetry.first_error {
            parts.push(format!(
                "telemetry_first_error=\"{}:{}:{}\"",
                err.stage,
                err.tick.map_or_else(|| "na".to_string(), |t| t.to_string()),
                err.cause
            ));
        }
        if let Some(ref p) = self.capture.csv.path {
            parts.push(format!("csv_path=\"{}\"", sanitize_error_cause(p)));
        }
        if let Some(ref err) = self.capture.csv.first_error {
            parts.push(format!(
                "csv_first_error=\"{}:{}:{}\"",
                err.stage,
                err.tick.map_or_else(|| "na".to_string(), |t| t.to_string()),
                err.cause
            ));
        }

        parts.join(" ")
    }
}

/// Emits the final `RoomOutcome` once through the dedicated audit path (R-08 Option B):
/// - Console emission respects the active log level (`INFO` healthy, `ERROR` with error).
/// - Configured `--log-file` always receives the line and flushes regardless of log level (`off` included).
pub fn log_room_outcome(outcome: &RoomOutcome) -> Result<(), String> {
    let line = outcome.format_log_line();
    let console_level = if outcome.has_error {
        crate::logging::LogLevel::Error
    } else {
        crate::logging::LogLevel::Info
    };
    crate::logging::emit_audit(console_level, "RoomOutcome", &line)
}

/// Emits a sanitized audit-persistence failure directly to `stderr` without going through
/// the logger (works even at `LogLevel::Off`, avoids recursion, never prints secrets).
pub fn emit_audit_failure_stderr(outcome: &RoomOutcome, cause: &str) {
    let safe_cause = sanitize_error_cause(cause);
    let _ = std::io::Write::write_fmt(
        &mut std::io::stderr(),
        format_args!(
            "[AuditError] server_run_id={} match_seq={} room_id={} cause=\"{}\"\n",
            outcome.server_run_id, outcome.match_seq, outcome.room_id, safe_cause
        ),
    );
}

/// Strips control characters, newlines, and quotes so operational log lines stay single-line and safe.
pub fn sanitize_error_cause(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    for ch in raw.chars() {
        if out.len() >= 256 {
            out.push_str("...");
            break;
        }
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            '"' => out.push('\''),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

pub(crate) fn now_utc_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::metrics::RoomLifecycleState;

    #[test]
    fn test_r09_capture_status_precedence_active_and_final() {
        // Active precedence: FAILED > unavailable > disabled > ok.
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Starting, false, false, false),
            CaptureStatus::Unavailable
        );
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Starting, false, false, true),
            CaptureStatus::Failed
        );
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Running, true, false, false),
            CaptureStatus::Disabled
        );
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Running, true, true, false),
            CaptureStatus::Ok
        );
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Stopping, true, true, false),
            CaptureStatus::Ok
        );
        assert_eq!(
            CaptureStatus::from_active(RoomLifecycleState::Running, true, true, true),
            CaptureStatus::Failed
        );

        // Final precedence across all three sinks + panic unknown flag.
        let disabled = CaptureSummary::default();
        assert_eq!(disabled.aggregate_status(), CaptureStatus::Disabled);

        let csv_ok = CaptureSummary {
            csv: SinkCaptureSummary {
                final_write: FinalWriteStatus::Succeeded,
                ..SinkCaptureSummary::enabled("only.csv")
            },
            ..Default::default()
        };
        assert_eq!(csv_ok.aggregate_status(), CaptureStatus::Ok);

        let mut csv_failed = csv_ok.clone();
        csv_failed
            .csv
            .record_failure(CaptureStage::IncrementalWrite, Some(1), "csv err");
        assert_eq!(csv_failed.aggregate_status(), CaptureStatus::Failed);

        let panic_unavailable = CaptureSummary {
            replay: SinkCaptureSummary::enabled("r.loci"),
            ..Default::default()
        };
        assert_eq!(panic_unavailable.aggregate_status(), CaptureStatus::Unavailable);

        let panic_known_fail = CaptureSummary {
            known_failure_without_detail: true,
            ..panic_unavailable.clone()
        };
        assert_eq!(panic_known_fail.aggregate_status(), CaptureStatus::Failed);

        let replay_ok_tel_fail = CaptureSummary {
            replay: SinkCaptureSummary {
                final_write: FinalWriteStatus::Succeeded,
                ..SinkCaptureSummary::enabled("r.loci")
            },
            session_telemetry: SinkCaptureSummary {
                final_write: FinalWriteStatus::Failed,
                ..SinkCaptureSummary::enabled("r.sessions.jsonl")
            },
            ..Default::default()
        };
        assert_eq!(replay_ok_tel_fail.aggregate_status(), CaptureStatus::Failed);

        let out = RoomOutcome {
            server_run_id: "run".into(),
            match_seq: 1,
            room_id: 1,
            map_name: "m".into(),
            started_at_utc_ms: 0,
            finished_at_utc_ms: 0,
            reason: TerminationReason::OperatorDestroy,
            ticks_executed: Some(1),
            final_tick: Some(0),
            no_verifiable_ticks: Some(false),
            capture: disabled,
            has_error: false,
        };
        assert!(out.format_log_line().contains("capture=disabled"));
    }
}
