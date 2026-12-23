pub mod capture;
pub mod console;
pub mod manager;
pub mod metrics;
pub mod outcome;
pub mod telemetry;

pub use capture::{
    CaptureRollbackGuard, ReplayRenameFaultHook, ReplayWriteFaultHook,
    build_automatic_capture_paths, derive_companion_telemetry_path, generate_server_run_id,
    reserve_exclusive_file, sanitize_map_name_for_filename, write_replay_atomic,
    write_replay_atomic_with_hook,
};
pub use console::{
    AdminCommandQueue, ConsoleAction, ConsolePipeline, DEFAULT_ADMIN_QUEUE_CAPACITY,
    execute_console_line, validate_access_token_value, validate_invite_delivery_policy,
};
pub use manager::{
    ActiveRoomSummary, AuditSink, CreatedRoom, MAX_FINISHED_HISTORY, RoomCreateSpec, RoomError,
    RoomManager, RoomManagerConfig, RoomTestHooks,
};
pub use metrics::{RoomLifecycleState, RoomMetrics, RoomMetricsSnapshot};
pub use outcome::{
    CaptureErrorDetail, CaptureStage, CaptureStatus, CaptureSummary, FatalStage, FinalWriteStatus,
    GameLoopOutcome, RoomCompletion, RoomOutcome, SinkCaptureSummary, TerminationReason,
    emit_audit_failure_stderr, log_room_outcome, sanitize_error_cause,
};
pub use telemetry::{
    PongOutcome, SessionEpochSummary, SessionTelemetryTracker, SessionTelemetryWriter,
    TelemetryFaultHook,
};
