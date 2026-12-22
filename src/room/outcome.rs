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

/// Combined capture status across replay, session telemetry JSONL, and CSV sinks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSummary {
    pub replay: SinkCaptureSummary,
    pub session_telemetry: SinkCaptureSummary,
    pub csv: SinkCaptureSummary,
    pub last_persisted_checkpoint_tick: Option<u64>,
}

impl Default for CaptureSummary {
    fn default() -> Self {
        Self {
            replay: SinkCaptureSummary::disabled(),
            session_telemetry: SinkCaptureSummary::disabled(),
            csv: SinkCaptureSummary::disabled(),
            last_persisted_checkpoint_tick: None,
        }
    }
}

impl CaptureSummary {
    pub fn has_any_failure(&self) -> bool {
        self.replay.has_any_failure()
            || self.session_telemetry.has_any_failure()
            || self.csv.has_any_failure()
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
        let capture_label = if self.capture.has_any_failure() {
            "FAILED"
        } else {
            "ok"
        };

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

/// Emits the final `RoomOutcome` once to the structured operational log without credentials.
pub fn log_room_outcome(outcome: &RoomOutcome) {
    let line = outcome.format_log_line();
    if outcome.has_error {
        crate::log_error!("RoomOutcome", "{line}");
    } else {
        crate::log_info!("RoomOutcome", "{line}");
    }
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
