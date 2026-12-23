use crate::game_loop::tick::{
    DEFAULT_MAX_PACKETS_PER_TICK, GameLoop, PongSender, STOP_OPERATOR_DESTROY,
    STOP_SERVER_SHUTDOWN, TickObserver,
};
use crate::network::edge::{
    DEFAULT_ROOM_QUEUE_CAPACITY, EdgeMetrics, EdgeMetricsSnapshot, IpRateLimiter, MAX_ROOM_QUEUE_CAPACITY,
    PROVISIONAL_MAX_TRACKED_IPS, PROVISIONAL_RATE_LIMIT_BURST, PROVISIONAL_RATE_LIMIT_PPS,
    RoomRoute, RoutingTable, run_demux_server,
};
use crate::network::server::InboundClientPacket;
use crate::replay::csv::CsvFaultHook;
use crate::replay::{CsvTelemetryWriter, ReplayRecorder};
use crate::room::capture::{
    CaptureRollbackGuard, ReplayRenameFaultHook, ReplayWriteFaultHook,
    build_automatic_capture_paths, derive_companion_telemetry_path, generate_server_run_id,
    reserve_exclusive_file,
};
use crate::room::metrics::{RoomLifecycleState, RoomMetrics, RoomMetricsSnapshot};
use crate::room::outcome::{
    CaptureSummary, FatalStage, FinalWriteStatus, GameLoopOutcome, RoomCompletion, RoomOutcome,
    SinkCaptureSummary, TerminationReason, emit_audit_failure_stderr, log_room_outcome,
    now_utc_ms,
};
use crate::room::telemetry::{
    SessionTelemetryTracker, SessionTelemetryWriter, TelemetryFaultHook,
};
use crate::world::instance::{Instance, NetworkDiagnostics, NetworkDiagnosticsSnapshot};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bounded metadata-only history ring for finished matches (ADR-0023 §4.1, §4.4).
pub const MAX_FINISHED_HISTORY: usize = 64;

const REAPER_POLL_INTERVAL_MS: u64 = 10;

/// Configuration for [`RoomManager`] (all positive bounds validated upfront).
#[derive(Debug, Clone)]
pub struct RoomManagerConfig {
    pub max_rooms: usize,
    pub default_max_players: usize,
    pub room_queue_capacity: usize,
    pub max_packets_per_tick: usize,
    pub default_tick_rate: u32,
    pub client_timeout_secs: u64,
    pub grace_period_secs: u64,
    pub checkpoint_interval: u64,
    pub replays_dir: Option<PathBuf>,
    pub multi_room: bool,
    pub playtest: bool,
    pub scripts_dir: String,
    pub script_path: Option<String>,
    pub rate_limit_pps: u32,
    pub rate_limit_burst: u32,
    pub max_tracked_ips: usize,
}

impl Default for RoomManagerConfig {
    fn default() -> Self {
        Self {
            max_rooms: 16,
            default_max_players: 16,
            room_queue_capacity: DEFAULT_ROOM_QUEUE_CAPACITY,
            max_packets_per_tick: DEFAULT_MAX_PACKETS_PER_TICK,
            default_tick_rate: 30,
            client_timeout_secs: 10,
            grace_period_secs: crate::config::DEFAULT_SESSION_GRACE_PERIOD_SECS,
            checkpoint_interval: crate::replay::DEFAULT_CHECKPOINT_INTERVAL_TICKS,
            replays_dir: None,
            multi_room: false,
            playtest: false,
            scripts_dir: "scripts".to_string(),
            script_path: None,
            rate_limit_pps: PROVISIONAL_RATE_LIMIT_PPS,
            rate_limit_burst: PROVISIONAL_RATE_LIMIT_BURST,
            max_tracked_ips: PROVISIONAL_MAX_TRACKED_IPS,
        }
    }
}

impl RoomManagerConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_rooms == 0 {
            return Err("max_rooms must be at least 1".to_string());
        }
        if self.default_max_players == 0 {
            return Err("max_players must be at least 1".to_string());
        }
        if !(1..=MAX_ROOM_QUEUE_CAPACITY).contains(&self.room_queue_capacity) {
            return Err(format!("room_queue_capacity must be in 1..={MAX_ROOM_QUEUE_CAPACITY}"));
        }
        if self.max_packets_per_tick == 0 {
            return Err("max_packets_per_tick must be at least 1".to_string());
        }
        if self.default_tick_rate == 0 {
            return Err("tick_rate must be at least 1 Hz".to_string());
        }
        if self.rate_limit_pps == 0 {
            return Err("rate_limit_pps must be at least 1".to_string());
        }
        if self.rate_limit_burst == 0 {
            return Err("rate_limit_burst must be at least 1".to_string());
        }
        if self.max_tracked_ips == 0 {
            return Err("max_tracked_ips must be at least 1".to_string());
        }
        if self.playtest && self.replays_dir.is_none() {
            return Err("--playtest requires a capture directory (--replays-dir)".to_string());
        }
        Ok(())
    }
}

pub type RoomAfterTickHashCallback = Arc<dyn Fn(u64, u64, [u8; 32]) + Send + Sync>;
pub type RoomBeforeTickCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;
pub type RoomStepClockFactory =
    Arc<dyn Fn(u64, u64) -> Box<dyn FnMut() -> Instant + Send> + Send + Sync>;

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaperStage {
    BeforeSpawn,
    Spawned,
    Joined,
    Consolidating,
    HistoryInserted,
    BeforeAudit,
    AuditResolved,
    WaiterNotified,
}

type ReaperStageHook = Arc<dyn Fn(u64, u64, ReaperStage) + Send + Sync>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpawnPreparation {
    Reserved,
    PreparingInvite,
    PreparingChannels,
    BeforeSend,
    Submitted,
}

#[cfg(test)]
pub(crate) type SpawnPreparationHook =
    Arc<dyn Fn(u64, u64, SpawnPreparation) -> Result<(), RoomError> + Send + Sync>;

/// Optional deterministic hooks for integration tests (zero overhead in production).
#[doc(hidden)]
#[derive(Default, Clone)]
pub struct RoomTestHooks {
    pub before_init_ack: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    pub after_init_ack: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    pub panic_before_publish: bool,
    pub panic_after_publish: bool,
    pub fail_spawn: bool,
    pub before_final_flush: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    pub replay_fault_hook: Option<ReplayWriteFaultHook>,
    pub replay_rename_fault_hook: Option<ReplayRenameFaultHook>,
    pub after_tick_hash: Option<RoomAfterTickHashCallback>,
    pub tick_observer: Option<TickObserver>,
    pub before_tick: Option<RoomBeforeTickCallback>,
    pub step_clock_factory: Option<RoomStepClockFactory>,
    pub telemetry_fault_hook_factory: Option<Arc<dyn Fn() -> TelemetryFaultHook + Send + Sync>>,
    pub csv_fault_hook_factory: Option<Arc<dyn Fn() -> CsvFaultHook + Send + Sync>>,
    pub pong_sender: Option<Arc<dyn PongSender>>,
    pub join_counter: Option<Arc<AtomicUsize>>,
    pub reaper_stage: Option<ReaperStageHook>,
    pub lose_spawn_ack: bool,
    pub invite_generation_count: Option<Arc<AtomicUsize>>,
    #[cfg(test)]
    pub(crate) spawn_preparation: Option<SpawnPreparationHook>,
}

/// Request specification for creating one room generation.
#[derive(Clone)]
pub struct RoomCreateSpec {
    pub explicit_room_id: Option<u64>,
    pub map_name: String,
    pub script_path: Option<String>,
    pub tick_rate: Option<u32>,
    pub seed: u64,
    pub max_players: Option<usize>,
    pub access_token: Option<String>,
    pub generate_access_token: bool,
    pub record_path: Option<PathBuf>,
    pub no_record: bool,
    pub csv_path: Option<PathBuf>,
    pub set_default: bool,
    #[doc(hidden)]
    pub test_hooks: Option<RoomTestHooks>,
}

impl Default for RoomCreateSpec {
    fn default() -> Self {
        Self {
            explicit_room_id: None,
            map_name: "default_arena".to_string(),
            script_path: None,
            tick_rate: None,
            seed: 42,
            max_players: None,
            access_token: None,
            generate_access_token: false,
            record_path: None,
            no_record: false,
            csv_path: None,
            set_default: false,
            test_hooks: None,
        }
    }
}

/// Errors returned by [`RoomManager`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomError {
    ShuttingDown,
    ReaperUnavailable,
    SingleRoomModeLimit,
    MaxRoomsReached { max_rooms: usize },
    RoomIdInUse { room_id: u64 },
    InvalidConfig(String),
    PlaytestPolicyViolation(String),
    SpawnFailed(String),
    InitFailed(String),
    Cancelled,
    NotFound(u64),
    RoomNotRunning(u64),
}

impl fmt::Display for RoomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RoomError::ShuttingDown => write!(f, "Server is shutting down; room admission closed"),
            RoomError::ReaperUnavailable => {
                write!(f, "Room reaper is unavailable due to an internal failure")
            }
            RoomError::SingleRoomModeLimit => write!(
                f,
                "Dynamic room creation is disabled in single-room mode; restart with --multi-room to host multiple rooms"
            ),
            RoomError::MaxRoomsReached { max_rooms } => {
                write!(f, "Maximum room limit reached (max_rooms={max_rooms})")
            }
            RoomError::RoomIdInUse { room_id } => {
                write!(f, "Room ID {room_id} is already in use")
            }
            RoomError::InvalidConfig(msg) => write!(f, "Invalid room configuration: {msg}"),
            RoomError::PlaytestPolicyViolation(msg) => write!(f, "Playtest policy violation: {msg}"),
            RoomError::SpawnFailed(msg) => write!(f, "Failed to spawn room worker: {msg}"),
            RoomError::InitFailed(msg) => write!(f, "Room initialization failed: {msg}"),
            RoomError::Cancelled => write!(f, "Room creation cancelled during shutdown"),
            RoomError::NotFound(id) => write!(f, "Room {id} not found"),
            RoomError::RoomNotRunning(id) => write!(f, "Room {id} is not running"),
        }
    }
}

impl std::error::Error for RoomError {}

/// Metadata returned when a room generation is successfully published.
#[derive(Debug, Clone)]
pub struct CreatedRoom {
    pub room_id: u64,
    pub match_seq: u64,
    pub map_name: String,
    pub tick_rate: u32,
    pub max_players: usize,
    pub is_default: bool,
    pub has_access_token: bool,
    /// Returned exclusively so the private TTY console can display it once (never logged).
    pub generated_invite_token: Option<String>,
    pub replay_path: Option<String>,
    pub telemetry_path: Option<String>,
    pub csv_path: Option<String>,
}

/// Active room summary for `rooms` / `metrics` console commands (never exposes tokens).
#[derive(Debug, Clone)]
pub struct ActiveRoomSummary {
    pub room_id: u64,
    pub match_seq: u64,
    pub is_default: bool,
    pub map_name: String,
    pub tick_rate: u32,
    pub max_players: usize,
    pub has_access_token: bool,
    pub capture_configured: bool,
    pub recording_enabled: bool,
    pub telemetry_enabled: bool,
    pub csv_enabled: bool,
    pub replay_path: Option<String>,
    pub telemetry_path: Option<String>,
    pub csv_path: Option<String>,
    pub metrics: RoomMetricsSnapshot,
    pub network_diagnostics: NetworkDiagnosticsSnapshot,
}

impl ActiveRoomSummary {
    pub fn any_capture_enabled(&self) -> bool {
        self.recording_enabled || self.telemetry_enabled || self.csv_enabled
    }

    pub fn capture_status(&self) -> crate::room::outcome::CaptureStatus {
        crate::room::outcome::CaptureStatus::from_active(
            self.metrics.lifecycle_state,
            self.capture_configured,
            self.any_capture_enabled(),
            self.metrics.capture_failed,
        )
    }
}

#[derive(Debug)]
enum StartGateDecision {
    Run,
    Cancel,
}

#[derive(Debug)]
enum InitAck {
    Ok,
    Cancelled,
    Err(String),
}

enum ReaperMsg {
    Spawn(Box<SpawnRequest>),
    WorkerStopping {
        room_id: u64,
        match_seq: u64,
    },
    WorkerCompleted(Box<RoomCompletion>),
    Shutdown,
    #[doc(hidden)]
    PanicForTest,
}

struct RoomEntry {
    room_id: u64,
    match_seq: u64,
    map_name: String,
    tick_rate: u32,
    max_players: usize,
    has_access_token: bool,
    capture_configured: bool,
    recording_enabled: bool,
    replay_path: Option<String>,
    telemetry_path: Option<String>,
    csv_path: Option<String>,
    started_at_utc_ms: u64,
    published: bool,
    state: RoomLifecycleState,
    running: Arc<AtomicBool>,
    stop_reason: Arc<AtomicU8>,
    metrics: Arc<RoomMetrics>,
    network_diagnostics: Arc<NetworkDiagnostics>,
    start_gate_tx: Option<Sender<StartGateDecision>>,
    waiters: Vec<Sender<Option<RoomOutcome>>>,
}

impl RoomEntry {
    fn stop(&mut self, stop_code: u8) {
        if matches!(
            self.state,
            RoomLifecycleState::Starting | RoomLifecycleState::Running
        ) {
            self.state = RoomLifecycleState::Stopping;
            self.metrics
                .set_lifecycle_state(RoomLifecycleState::Stopping);
            if let Some(gate) = self.start_gate_tx.take() {
                let _ = gate.send(StartGateDecision::Cancel);
            }
            if stop_code != 0 {
                let _ = self.stop_reason.compare_exchange(
                    0,
                    stop_code,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            self.running.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GlobalStopObservation {
    generation: Generation,
    previous_state: RoomLifecycleState,
    admission_open: bool,
    route_count: usize,
    default_generation: Option<Generation>,
    emergency: bool,
}

#[cfg(test)]
struct GlobalStopTrace {
    observations: Vec<GlobalStopObservation>,
    overflowed: bool,
}

struct ManagerState {
    admission_open: bool,
    single_room_published: bool,
    shutdown_in_progress: bool,
    shutdown_completed: bool,
    next_room_id: u64,
    next_match_seq: u64,
    in_flight_spawns: usize,
    active_rooms: BTreeMap<u64, RoomEntry>,
    finished_history: VecDeque<RoomOutcome>,
    #[cfg(test)]
    global_stop_trace: Option<GlobalStopTrace>,
}

/// Optional custom sink for persisting `RoomOutcome` audit records in tests (R-08).
#[doc(hidden)]
pub type AuditSink = Arc<dyn Fn(&RoomOutcome) -> Result<(), String> + Send + Sync>;

struct SharedManager {
    config: RoomManagerConfig,
    server_run_id: String,
    socket: Arc<UdpSocket>,
    routing_table: Arc<RwLock<RoutingTable>>,
    edge_metrics: Arc<EdgeMetrics>,
    has_capture_or_fatal_error: Arc<AtomicBool>,
    has_audit_error: Arc<AtomicBool>,
    reaper_failed: Arc<AtomicBool>,
    audit_sink: AuditSink,
    default_test_hooks: Option<RoomTestHooks>,
    state: Mutex<ManagerState>,
    state_cv: Condvar,
    reaper_tx: Sender<ReaperMsg>,
}

enum PendingSpawnState {
    Reserved,
    Submitted,
    Accounted,
    Published,
}

/// Counts one in-flight spawn until its authorization decision. Until publication,
/// an abandoned creator must also cancel any start gate still held by the manager.
struct PendingSpawn<'a> {
    shared: &'a SharedManager,
    key: Generation,
    state: PendingSpawnState,
}

impl PendingSpawn<'_> {
    fn settle_count(&mut self, state: &mut ManagerState) {
        state.in_flight_spawns -= 1;
        self.state = PendingSpawnState::Accounted;
        self.shared.state_cv.notify_all();
    }
}

impl Drop for PendingSpawn<'_> {
    fn drop(&mut self) {
        if matches!(self.state, PendingSpawnState::Published) {
            return;
        }
        let (room_id, match_seq) = self.key;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.active_rooms.get_mut(&room_id)
            && entry.match_seq == match_seq
            && !entry.published
        {
            if matches!(self.state, PendingSpawnState::Reserved) {
                state.active_rooms.remove(&room_id);
            } else {
                // An unpublished generation has no route. Only its reaper can
                // remove the entry after the request has been submitted.
                entry.stop(STOP_SERVER_SHUTDOWN);
            }
        }
        if matches!(self.state, PendingSpawnState::Reserved | PendingSpawnState::Submitted) {
            self.settle_count(&mut state);
        } else {
            self.shared.state_cv.notify_all();
        }
    }
}

impl SharedManager {
    fn latch_global_error(&self) {
        self.has_capture_or_fatal_error
            .store(true, Ordering::Release);
    }

    /// Close admission and withdraw every route before signaling any worker.
    /// The state lock serializes this with publication and initialization authorization.
    fn stop_all(&self, reaper_failed: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.admission_open = false;
        self.routing_table
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear_all();
        #[cfg(test)]
        let ManagerState {
            admission_open,
            active_rooms,
            global_stop_trace,
            ..
        } = &mut *st;
        #[cfg(not(test))]
        let active_rooms = &mut st.active_rooms;
        for entry in active_rooms.values_mut() {
            // Keep this sample attached to the stop call. The route read guard
            // ends before the call, with the administrative lock still held.
            #[cfg(test)]
            if let Some(trace) = global_stop_trace
                && matches!(
                    entry.state,
                    RoomLifecycleState::Starting | RoomLifecycleState::Running
                )
            {
                if trace.observations.len() < trace.observations.capacity() {
                    let routes = self.routing_table.read().unwrap_or_else(|e| e.into_inner());
                    trace.observations.push(GlobalStopObservation {
                        generation: (entry.room_id, entry.match_seq),
                        previous_state: entry.state,
                        admission_open: *admission_open,
                        route_count: routes.route_count(),
                        default_generation: routes.default_generation(),
                        emergency: reaper_failed,
                    });
                } else {
                    trace.overflowed = true;
                }
            }
            entry.stop(STOP_SERVER_SHUTDOWN);
        }
        if reaper_failed {
            self.reaper_failed.store(true, Ordering::Release);
        }
        self.state_cv.notify_all();
    }

    fn latch_audit_error(&self) {
        self.has_audit_error.store(true, Ordering::Release);
    }

    /// Synchronously transitions `(room_id, match_seq)` to `Stopping` and withdraws its route
    /// and matching alias under the strict global lock hierarchy `state -> routing_table` (R-06).
    ///
    /// Guarantees that for EVERY concurrent caller, the route and matching alias for this
    /// generation are already absent when this method returns. Stale/mismatched generations are
    /// ignored without touching newer rooms or transferred aliases.
    fn transition_stopping(&self, room_id: u64, match_seq: u64, stop_code: u8) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = st.active_rooms.get_mut(&room_id) else {
            return;
        };
        if entry.match_seq != match_seq {
            return;
        }
        // Always ensure route & matching alias are withdrawn before releasing `state` lock,
        // even if another caller entered `Stopping` first (R-06).
        {
            let mut rt = self.routing_table.write().unwrap_or_else(|e| e.into_inner());
            rt.remove_route_if_match(room_id, match_seq);
        }
        entry.stop(stop_code);
        self.state_cv.notify_all();
    }

    fn wait_for_retirement(&self, room_id: u64, match_seq: u64) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        drop(
            self.state_cv
                .wait_while(st, |st| {
                    st.active_rooms
                        .get(&room_id)
                        .is_some_and(|entry| entry.match_seq == match_seq)
                })
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    fn consolidate_outcome(
        &self,
        entry: &RoomEntry,
        completion: Option<&RoomCompletion>,
        worker_panicked: bool,
    ) -> RoomOutcome {
        let (room_id, match_seq) = (entry.room_id, entry.match_seq);
        let finished_at_utc_ms = now_utc_ms();
        match completion {
            Some(comp) => {
                let o = &comp.outcome;
                RoomOutcome {
                    server_run_id: self.server_run_id.clone(),
                    match_seq,
                    room_id,
                    map_name: entry.map_name.clone(),
                    started_at_utc_ms: entry.started_at_utc_ms,
                    finished_at_utc_ms,
                    reason: if worker_panicked && !o.reason.is_fatal() {
                        worker_failure(true)
                    } else {
                        o.reason.clone()
                    },
                    ticks_executed: Some(o.ticks_executed),
                    final_tick: o.final_tick,
                    no_verifiable_ticks: Some(o.no_verifiable_ticks),
                    capture: o.capture.clone(),
                    has_error: o.has_error || worker_panicked,
                }
            }
            _ => {
                // Worker panicked after publication without delivering a valid completion.
                let known_capture_failed = entry.metrics.capture_failed.load(Ordering::Acquire);
                let mut capture = CaptureSummary {
                    replay: entry
                        .replay_path
                        .as_ref()
                        .map_or_else(SinkCaptureSummary::disabled, SinkCaptureSummary::enabled),
                    session_telemetry: entry
                        .telemetry_path
                        .as_ref()
                        .map_or_else(SinkCaptureSummary::disabled, SinkCaptureSummary::enabled),
                    csv: entry
                        .csv_path
                        .as_ref()
                        .map_or_else(SinkCaptureSummary::disabled, SinkCaptureSummary::enabled),
                    last_persisted_checkpoint_tick: None,
                    known_failure_without_detail: known_capture_failed,
                };
                if capture.replay.enabled {
                    capture.replay.final_write = FinalWriteStatus::Unavailable;
                }
                if capture.session_telemetry.enabled {
                    capture.session_telemetry.final_write = FinalWriteStatus::Unavailable;
                }
                if capture.csv.enabled {
                    capture.csv.final_write = FinalWriteStatus::Unavailable;
                }
                RoomOutcome {
                    server_run_id: self.server_run_id.clone(),
                    match_seq,
                    room_id,
                    map_name: entry.map_name.clone(),
                    started_at_utc_ms: entry.started_at_utc_ms,
                    finished_at_utc_ms,
                    reason: worker_failure(worker_panicked),
                    ticks_executed: None,
                    final_tick: None,
                    no_verifiable_ticks: None,
                    capture,
                    has_error: true,
                }
            }
        }

    }
}

fn worker_failure(panicked: bool) -> TerminationReason {
    let cause = if panicked {
        "room worker thread panicked unexpectedly"
    } else {
        "room worker exited without a usable completion"
    };
    TerminationReason::FatalError {
        stage: FatalStage::WorkerPanic,
        failed_tick: None,
        cause: cause.to_string(),
    }
}

type Generation = (u64, u64);
type WorkerTask = Box<dyn FnOnce() + Send>;

struct SpawnRequest {
    key: Generation,
    task: WorkerTask,
    hooks: RoomTestHooks,
    ack: Sender<Result<(), RoomError>>,
}

/// A generation remains registered from before spawn through its last notification.
enum WorkerJoin {
    NotSpawned,
    Pending(JoinHandle<()>),
    Joining,
    Joined,
    Panicked,
}

#[derive(PartialEq, Eq)]
enum AuditProgress {
    Pending,
    InProgress,
    Succeeded,
    Failed,
    Uncertain,
}

struct TrackedWorker {
    join: WorkerJoin,
    hooks: RoomTestHooks,
    completion: Option<RoomCompletion>,
    outcome: Option<RoomOutcome>,
    in_history: bool,
    audit: AuditProgress,
    waiters: Vec<Sender<Option<RoomOutcome>>>,
}

impl TrackedWorker {
    fn observe(&self, key: Generation, stage: ReaperStage, normal: bool) {
        if normal && let Some(hook) = &self.hooks.reaper_stage {
            hook(key.0, key.1, stage);
        }
    }

    fn finalize(&mut self, shared: &SharedManager, key: Generation, normal: bool) {
        let (room_id, match_seq) = key;
        shared.transition_stopping(room_id, match_seq, 0);
        if self.outcome.is_none() {
            self.observe(key, ReaperStage::Consolidating, normal);
            let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st.active_rooms.get(&room_id)
                && entry.match_seq == match_seq
                && entry.published
            {
                // A real completion certifies its own fields, even if the reaper later fails.
                self.outcome = Some(shared.consolidate_outcome(
                    entry,
                    self.completion.as_ref(),
                    matches!(self.join, WorkerJoin::Panicked),
                ));
            }
        }
        if let Some(outcome) = &self.outcome {
            if outcome.has_error {
                shared.latch_global_error();
            }
            if !self.in_history {
                {
                    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st
                        .finished_history
                        .iter()
                        .any(|o| (o.room_id, o.match_seq) == key)
                    {
                        st.finished_history.push_back(outcome.clone());
                    }
                    if st.finished_history.len() > MAX_FINISHED_HISTORY {
                        st.finished_history.pop_front();
                    }
                }
                self.observe(key, ReaperStage::HistoryInserted, normal);
                self.in_history = true;
            }
            match self.audit {
                AuditProgress::Pending => {
                    self.observe(key, ReaperStage::BeforeAudit, normal);
                    self.audit = AuditProgress::InProgress;
                    match (shared.audit_sink)(outcome) {
                        Ok(()) => self.audit = AuditProgress::Succeeded,
                        Err(cause) => {
                            self.audit = AuditProgress::Failed;
                            shared.latch_audit_error();
                            emit_audit_failure_stderr(outcome, &cause);
                        }
                    }
                    self.observe(key, ReaperStage::AuditResolved, normal);
                }
                AuditProgress::InProgress => {
                    self.audit = AuditProgress::Uncertain;
                    shared.latch_audit_error();
                    emit_audit_failure_stderr(
                        outcome,
                        "audit interrupted before persistence was confirmed",
                    );
                }
                AuditProgress::Succeeded | AuditProgress::Failed | AuditProgress::Uncertain => {}
            }
        }

        loop {
            if let Some(waiter) = self.waiters.last() {
                let _ = waiter.send(self.outcome.clone());
                self.waiters.pop();
                self.observe(key, ReaperStage::WaiterNotified, normal);
                continue;
            }
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = st
                .active_rooms
                .get_mut(&room_id)
                .filter(|e| e.match_seq == match_seq)
            else {
                break;
            };
            if entry.waiters.is_empty() {
                entry
                    .metrics
                    .set_lifecycle_state(RoomLifecycleState::Finished);
                st.active_rooms.remove(&room_id);
                shared.state_cv.notify_all();
                break;
            }
            self.waiters = std::mem::take(&mut entry.waiters);
        }
    }
}

#[derive(Default)]
struct ReaperState {
    workers: BTreeMap<Generation, TrackedWorker>,
    shutting_down: bool,
}

impl ReaperState {
    fn spawn(&mut self, shared: &SharedManager, req: SpawnRequest, normal: bool) {
        let SpawnRequest {
            key,
            task,
            hooks,
            ack,
        } = req;
        self.workers.insert(
            key,
            TrackedWorker {
                join: WorkerJoin::NotSpawned,
                hooks,
                completion: None,
                outcome: None,
                in_history: false,
                audit: AuditProgress::Pending,
                waiters: Vec::new(),
            },
        );
        let worker = self.workers.get_mut(&key).expect("registered spawn");
        worker.observe(key, ReaperStage::BeforeSpawn, normal);
        let allowed = {
            let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.admission_open
                && st.active_rooms.get(&key.0).is_some_and(|entry| {
                    entry.match_seq == key.1 && entry.state == RoomLifecycleState::Starting
                })
        };
        let result = if !normal {
            Err(RoomError::ReaperUnavailable)
        } else if !allowed {
            Err(RoomError::Cancelled)
        } else if worker.hooks.fail_spawn {
            Err(RoomError::SpawnFailed("injected spawn failure".to_string()))
        } else {
            match thread::Builder::new()
                .name(format!("loci-room-{}-gen-{}", key.0, key.1))
                .spawn(task)
            {
                Ok(handle) => {
                    worker.join = WorkerJoin::Pending(handle);
                    worker.observe(key, ReaperStage::Spawned, normal);
                    Ok(())
                }
                Err(e) => Err(RoomError::SpawnFailed(e.to_string())),
            }
        };
        if !worker.hooks.lose_spawn_ack {
            let _ = ack.send(result);
        }
    }

    fn apply_msg(&mut self, shared: &SharedManager, msg: ReaperMsg, normal: bool) {
        match msg {
            ReaperMsg::Spawn(req) => self.spawn(shared, *req, normal),
            ReaperMsg::WorkerStopping { room_id, match_seq } => {
                if self.workers.contains_key(&(room_id, match_seq)) {
                    shared.transition_stopping(room_id, match_seq, 0);
                }
            }
            ReaperMsg::WorkerCompleted(comp) => {
                if let Some(worker) = self.workers.get_mut(&(comp.room_id, comp.match_seq))
                    && worker.completion.is_none()
                {
                    worker.completion = Some(*comp);
                }
            }
            ReaperMsg::Shutdown => self.shutting_down = true,
            ReaperMsg::PanicForTest if normal => panic!("injected reaper panic"),
            ReaperMsg::PanicForTest => {}
        }
    }

    fn collect_finished(&mut self, shared: &SharedManager, rx: &Receiver<ReaperMsg>, normal: bool) {
        let ready: Vec<_> = self
            .workers
            .iter()
            .filter_map(|(&key, worker)| match &worker.join {
                WorkerJoin::Pending(handle) if !handle.is_finished() => None,
                _ => Some(key),
            })
            .collect();

        for key in ready {
            let worker = self.workers.get_mut(&key).expect("registered worker");
            if matches!(worker.join, WorkerJoin::Pending(_)) {
                let WorkerJoin::Pending(handle) =
                    std::mem::replace(&mut worker.join, WorkerJoin::Joining)
                else {
                    unreachable!()
                };
                let result = handle.join();
                worker.join = if result.is_ok() {
                    WorkerJoin::Joined
                } else {
                    WorkerJoin::Panicked
                };
                if let Some(counter) = &worker.hooks.join_counter {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                // Panic payloads can have a destructor that unwinds on this thread.
                drop(result);
                worker.observe(key, ReaperStage::Joined, normal);
            }
            // A worker sends completion before exit. Drain it even when resuming after
            // unwinding at the join boundary.
            while let Ok(msg) = rx.try_recv() {
                self.apply_msg(shared, msg, normal);
            }
            self.workers
                .get_mut(&key)
                .expect("registered finalization")
                .finalize(shared, key, normal);
            self.workers.remove(&key);
        }
    }

    fn run(&mut self, shared: &SharedManager, rx: &Receiver<ReaperMsg>, normal: bool) {
        while !(self.shutting_down && self.workers.is_empty()) {
            match rx.recv_timeout(Duration::from_millis(REAPER_POLL_INTERVAL_MS)) {
                Ok(msg) => self.apply_msg(shared, msg, normal),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => self.shutting_down = true,
            }
            self.collect_finished(shared, rx, normal);
        }
    }
}

fn run_reaper_thread(shared: Arc<SharedManager>, rx: Receiver<ReaperMsg>) {
    let mut state = ReaperState::default();
    // AssertUnwindSafe: the registry, consumed join state, outcome and notification batch
    // outlive the normal loop. History insertion is idempotent by generation. An in-progress
    // audit is uncertain and never retried. Callbacks, joins and I/O run outside manager locks.
    let normal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.run(&shared, &rx, true);
    }));
    if let Err(payload) = normal {
        shared.stop_all(true);
        state.run(&shared, &rx, false);
        drop(payload);
    }
}

/// Multi-room coordinator managing generation-isolated rooms, shared-port routing,
/// bounded queues, per-room capture, and a dedicated reaper thread (ADR-0023 §4.1, R4-03).
pub struct RoomManager {
    shared: Arc<SharedManager>,
    demux_running: Arc<AtomicBool>,
    demux_handle: Mutex<Option<JoinHandle<()>>>,
    reaper_handle: Mutex<Option<JoinHandle<()>>>,
    shutdown_requested: AtomicBool,
}

impl RoomManager {
    pub fn start(socket: Arc<UdpSocket>, config: RoomManagerConfig) -> Result<Self, String> {
        Self::start_with_audit_sink(socket, config, Arc::new(log_room_outcome))
    }

    #[doc(hidden)]
    pub fn start_with_audit_sink(
        socket: Arc<UdpSocket>,
        config: RoomManagerConfig,
        audit_sink: AuditSink,
    ) -> Result<Self, String> {
        Self::start_with_hooks(socket, config, audit_sink, None)
    }

    #[doc(hidden)]
    pub fn start_with_hooks(
        socket: Arc<UdpSocket>,
        mut config: RoomManagerConfig,
        audit_sink: AuditSink,
        default_test_hooks: Option<RoomTestHooks>,
    ) -> Result<Self, String> {
        if config.playtest {
            config.multi_room = true;
        }
        config.validate()?;
        let rate_limiter = IpRateLimiter::new(
            config.rate_limit_pps,
            config.rate_limit_burst,
            config.max_tracked_ips,
        )?;
        let routing_table = Arc::new(RwLock::new(RoutingTable::new()));
        let edge_metrics = Arc::new(EdgeMetrics::new());
        let (reaper_tx, reaper_rx) = mpsc::channel();

        let shared = Arc::new(SharedManager {
            config,
            server_run_id: generate_server_run_id(),
            socket: Arc::clone(&socket),
            routing_table: Arc::clone(&routing_table),
            edge_metrics: Arc::clone(&edge_metrics),
            has_capture_or_fatal_error: Arc::new(AtomicBool::new(false)),
            has_audit_error: Arc::new(AtomicBool::new(false)),
            reaper_failed: Arc::new(AtomicBool::new(false)),
            audit_sink,
            default_test_hooks,
            state: Mutex::new(ManagerState {
                admission_open: true,
                single_room_published: false,
                shutdown_in_progress: false,
                shutdown_completed: false,
                next_room_id: 1,
                next_match_seq: 1,
                in_flight_spawns: 0,
                active_rooms: BTreeMap::new(),
                finished_history: VecDeque::with_capacity(MAX_FINISHED_HISTORY),
                #[cfg(test)]
                global_stop_trace: None,
            }),
            state_cv: Condvar::new(),
            reaper_tx,
        });

        let reaper_handle = {
            let s = Arc::clone(&shared);
            thread::Builder::new()
                .name("loci-reaper".to_string())
                .spawn(move || run_reaper_thread(s, reaper_rx))
                .map_err(|e| format!("Failed to spawn reaper thread: {e}"))?
        };

        let demux_running = Arc::new(AtomicBool::new(true));
        let demux_spawn = {
            let sock = Arc::clone(&socket);
            let rt = Arc::clone(&routing_table);
            let em = Arc::clone(&edge_metrics);
            let run = Arc::clone(&demux_running);
            thread::Builder::new()
                .name("loci-demux".to_string())
                .spawn(move || run_demux_server(sock, rt, em, rate_limiter, run))
        };
        let demux_handle = match demux_spawn {
            Ok(handle) => handle,
            Err(error) => {
                let _ = shared.reaper_tx.send(ReaperMsg::Shutdown);
                let _ = reaper_handle.join();
                return Err(format!("Failed to spawn demux thread: {error}"));
            }
        };

        Ok(Self {
            shared,
            demux_running,
            demux_handle: Mutex::new(Some(demux_handle)),
            reaper_handle: Mutex::new(Some(reaper_handle)),
            shutdown_requested: AtomicBool::new(false),
        })
    }

    pub fn server_run_id(&self) -> &str {
        &self.shared.server_run_id
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.shared.socket.local_addr()
    }

    pub fn has_capture_or_fatal_error(&self) -> bool {
        self.shared.has_capture_or_fatal_error.load(Ordering::Acquire)
    }

    /// Returns whether persisting any configured `RoomOutcome` audit line failed (R-08).
    /// Kept distinct from capture failures and match termination reasons.
    pub fn has_audit_error(&self) -> bool {
        self.shared.has_audit_error.load(Ordering::Acquire)
    }

    /// Returns whether the process must exit with code `1` on shutdown.
    pub fn should_exit_nonzero(&self) -> bool {
        self.has_capture_or_fatal_error() || self.has_audit_error() || self.is_reaper_failed()
    }

    pub fn edge_metrics_snapshot(&self) -> EdgeMetricsSnapshot {
        self.shared.edge_metrics.snapshot()
    }

    pub fn config(&self) -> &RoomManagerConfig {
        &self.shared.config
    }

    /// Creates and publishes a new room generation using the R4-03 two-phase first-tick gate.
    pub fn create_room(&self, spec: RoomCreateSpec) -> Result<CreatedRoom, RoomError> {
        let cfg = &self.shared.config;

        let tick_rate = spec.tick_rate.unwrap_or(cfg.default_tick_rate);
        if tick_rate == 0 {
            return Err(RoomError::InvalidConfig(
                "tick_rate must be at least 1 Hz".to_string(),
            ));
        }
        let max_players = spec.max_players.unwrap_or(cfg.default_max_players);
        if max_players == 0 {
            return Err(RoomError::InvalidConfig(
                "max_players must be at least 1".to_string(),
            ));
        }
        if spec.explicit_room_id == Some(0) {
            return Err(RoomError::InvalidConfig(
                "room_id must be non-zero (0 is reserved for the default alias)".to_string(),
            ));
        }
        if spec.no_record && spec.record_path.is_some() {
            return Err(RoomError::InvalidConfig(
                "Cannot combine --no-record with --record".to_string(),
            ));
        }
        if cfg.playtest && spec.no_record {
            return Err(RoomError::PlaytestPolicyViolation(
                "--no-record is forbidden in --playtest mode".to_string(),
            ));
        }
        if spec.access_token.is_some() && spec.generate_access_token {
            return Err(RoomError::InvalidConfig(
                "Cannot specify both --access-token and --generate-access-token".to_string(),
            ));
        }

        let explicit_token = match spec.access_token.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(RoomError::InvalidConfig(
                        "access_token must not be empty or whitespace-only".to_string(),
                    ));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let generate_invite =
            explicit_token.is_none() && (spec.generate_access_token || cfg.playtest);
        let has_access_token = explicit_token.is_some() || generate_invite;
        let test_hooks = spec
            .test_hooks
            .clone()
            .or_else(|| self.shared.default_test_hooks.clone())
            .unwrap_or_default();

        let map_name = if spec.map_name.trim().is_empty() {
            "default_arena".to_string()
        } else {
            spec.map_name.trim().to_string()
        };

        // Declare the guard before taking state so it always drops after the lock.
        let mut pending;
        // Reserve slot, non-zero room_id, and monotonic match_seq in Starting state.
        let (room_id, match_seq, metrics, net_diag, running, stop_reason, start_gate_tx, start_gate_rx, rollback_wait_rx) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.shared.reaper_failed.load(Ordering::Acquire) {
                return Err(RoomError::ReaperUnavailable);
            }
            if !st.admission_open {
                return Err(RoomError::ShuttingDown);
            }
            if !cfg.multi_room && (st.single_room_published || !st.active_rooms.is_empty()) {
                return Err(RoomError::SingleRoomModeLimit);
            }
            if st.active_rooms.len() >= cfg.max_rooms {
                return Err(RoomError::MaxRoomsReached {
                    max_rooms: cfg.max_rooms,
                });
            }
            let room_id = match spec.explicit_room_id {
                Some(explicit) => {
                    if st.active_rooms.contains_key(&explicit) {
                        return Err(RoomError::RoomIdInUse { room_id: explicit });
                    }
                    explicit
                }
                None => {
                    let mut candidate = st.next_room_id.max(1);
                    while st.active_rooms.contains_key(&candidate) {
                        candidate = candidate.saturating_add(1);
                    }
                    st.next_room_id = candidate.saturating_add(1);
                    candidate
                }
            };
            let match_seq = st.next_match_seq;
            st.next_match_seq = st.next_match_seq.saturating_add(1);

            let metrics = Arc::new(RoomMetrics::new());
            let net_diag = Arc::new(NetworkDiagnostics::default());
            let running = Arc::new(AtomicBool::new(true));
            let stop_reason = Arc::new(AtomicU8::new(0));
            let (start_gate_tx, start_gate_rx) = mpsc::channel();
            let (rollback_wait_tx, rollback_wait_rx) = mpsc::channel();

            st.active_rooms.insert(
                room_id,
                RoomEntry {
                    room_id,
                    match_seq,
                    map_name: map_name.clone(),
                    tick_rate,
                    max_players,
                    has_access_token,
                    capture_configured: false,
                    recording_enabled: false,
                    replay_path: None,
                    telemetry_path: None,
                    csv_path: None,
                    started_at_utc_ms: now_utc_ms(),
                    published: false,
                    state: RoomLifecycleState::Starting,
                    running: Arc::clone(&running),
                    stop_reason: Arc::clone(&stop_reason),
                    metrics: Arc::clone(&metrics),
                    network_diagnostics: Arc::clone(&net_diag),
                    start_gate_tx: Some(start_gate_tx.clone()),
                    waiters: vec![rollback_wait_tx],
                },
            );
            pending = PendingSpawn {
                shared: &self.shared,
                key: (room_id, match_seq),
                state: PendingSpawnState::Reserved,
            };
            st.in_flight_spawns += 1;
            (
                room_id,
                match_seq,
                metrics,
                net_diag,
                running,
                stop_reason,
                start_gate_tx,
                start_gate_rx,
                rollback_wait_rx,
            )
        };

        #[cfg(test)]
        let observe_preparation = |stage| {
            test_hooks.spawn_preparation.as_ref().map_or(Ok(()), |hook| {
                hook(room_id, match_seq, stage)
            })
        };
        #[cfg(test)]
        observe_preparation(SpawnPreparation::Reserved)?;
        #[cfg(test)]
        observe_preparation(SpawnPreparation::PreparingInvite)?;
        let generated_invite_token = generate_invite.then(|| {
            if let Some(counter) = &test_hooks.invite_generation_count {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            Instance::generate_random_access_token()
        });
        let access_token = explicit_token.or_else(|| generated_invite_token.clone());

        #[cfg(test)]
        observe_preparation(SpawnPreparation::PreparingChannels)?;
        let (intent_tx, intent_rx) = mpsc::sync_channel(cfg.room_queue_capacity);
        let (init_release_tx, init_release_rx) = mpsc::channel::<()>();
        let (init_ack_tx, init_ack_rx) = mpsc::channel::<(InitAck, Option<String>, Option<String>, Option<String>)>();

        let task: WorkerTask = Box::new({
            let shared_worker = Arc::clone(&self.shared);
            let cfg_worker = cfg.clone();
            let map_worker = map_name.clone();
            let script_path_worker = spec.script_path.clone();
            let record_path_worker = spec.record_path.clone();
            let csv_path_worker = spec.csv_path.clone();
            let access_token_worker = access_token.clone();
            let metrics_worker = Arc::clone(&metrics);
            let net_diag_worker = Arc::clone(&net_diag);
            let running_worker = Arc::clone(&running);
            let stop_reason_worker = Arc::clone(&stop_reason);
            let hooks_worker = test_hooks.clone();
            let no_record = spec.no_record;
            let seed = spec.seed;

            move || {
                // Wait until reaper owns this worker's JoinHandle before running initialization.
                if init_release_rx.recv().is_err() {
                    return;
                }
                // R-02: If shutdown was already requested before init began, cancel cleanly
                // without reserving files or executing Lua.
                if !running_worker.load(Ordering::Acquire) {
                    let _ = init_ack_tx.send((InitAck::Cancelled, None, None, None));
                    return;
                }

                let mut rollback = CaptureRollbackGuard::new();
                let mut instance =
                    Instance::new(room_id, tick_rate, cfg_worker.client_timeout_secs, seed);
                instance.set_grace_period_secs(cfg_worker.grace_period_secs);
                instance.set_network_diagnostics_handle(net_diag_worker);
                instance.logging_enabled = true;
                if let Err(e) = instance.set_max_players(Some(max_players)) {
                    let _ = init_ack_tx.send((InitAck::Err(e), None, None, None));
                    return;
                }
                if let Some(ref tok) = access_token_worker {
                    instance = match instance.try_with_access_token(tok.clone()) {
                        Ok(i) => i,
                        Err(e) => {
                            let _ = init_ack_tx.send((InitAck::Err(e), None, None, None));
                            return;
                        }
                    };
                }

                // Prepare ONE script bundle for both Lua execution and replay header.
                let explicit_script = script_path_worker
                    .as_ref()
                    .or(cfg_worker.script_path.as_ref());
                let resolved_script_path = explicit_script.cloned().unwrap_or_else(|| {
                    format!("{}/{}/main.lua", cfg_worker.scripts_dir, map_worker)
                });
                let script_exists = std::path::Path::new(&resolved_script_path).exists();
                let (script_hash, script_payload) = if explicit_script.is_some() || script_exists {
                    let payload =
                        match Instance::prepare_script_payload_from_file(&resolved_script_path) {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = init_ack_tx.send((
                                    InitAck::Err(format!(
                                        "Failed to prepare script '{}': {e}",
                                        resolved_script_path
                                    )),
                                    None,
                                    None,
                                    None,
                                ));
                                return;
                            }
                        };
                    if let Err(e) = instance.load_script(&payload) {
                        let _ = init_ack_tx.send((
                            InitAck::Err(format!(
                                "Failed to load script '{}': {e}",
                                resolved_script_path
                            )),
                            None,
                            None,
                            None,
                        ));
                        return;
                    }
                    (
                        instance.script_hash.clone(),
                        instance.script_payload.clone(),
                    )
                } else {
                    (String::new(), String::new())
                };

                // Reserve capture outputs exclusively before publication.
                let mut game_loop = GameLoop::new(tick_rate)
                    .with_max_packets_per_tick(cfg_worker.max_packets_per_tick)
                    .with_metrics(Arc::clone(&metrics_worker))
                    .with_running_handle(Arc::clone(&running_worker))
                    .with_stop_reason_handle(stop_reason_worker)
                    .with_capture_error_callback({
                        let flag = Arc::clone(&shared_worker.has_capture_or_fatal_error);
                        Arc::new(move || flag.store(true, Ordering::Release))
                    })
                    .with_on_stopping_callback({
                        let shared_stop = Arc::clone(&shared_worker);
                        Box::new(move || {
                            // R-06: Synchronously transition to Stopping and withdraw route/alias
                            // BEFORE terminal CSV write, periodic autosave, or final flush.
                            shared_stop.transition_stopping(room_id, match_seq, 0);
                        })
                    });

                if let Some(ref cb) = hooks_worker.before_final_flush {
                    let cb_clone = Arc::clone(cb);
                    game_loop = game_loop.with_before_final_flush_callback(Arc::new(move || {
                        cb_clone(room_id, match_seq);
                    }));
                }
                if let Some(ref hook) = hooks_worker.replay_fault_hook {
                    game_loop = game_loop.with_replay_fault_hook(Arc::clone(hook));
                }
                if let Some(ref hook) = hooks_worker.replay_rename_fault_hook {
                    game_loop = game_loop.with_replay_rename_fault_hook(Arc::clone(hook));
                }
                if let Some(observer) = &hooks_worker.tick_observer {
                    game_loop = game_loop.with_tick_observer(Arc::clone(observer));
                }
                if let Some(ref cb) = hooks_worker.after_tick_hash {
                    let cb_clone = Arc::clone(cb);
                    game_loop =
                        game_loop.with_after_tick_hash_callback(Arc::new(move |tick, hash| {
                            cb_clone(room_id, tick, hash)
                        }));
                }
                if let Some(ref cb) = hooks_worker.before_tick {
                    let cb_clone = Arc::clone(cb);
                    game_loop = game_loop.with_before_tick_callback(Arc::new(move |tick| {
                        cb_clone(room_id, tick);
                    }));
                }
                if let Some(ref sender) = hooks_worker.pong_sender {
                    game_loop = game_loop.with_pong_sender(Arc::clone(sender));
                }

                let (replay_path_str, tel_path_str) = if no_record {
                    (None, None)
                } else if let Some(ref explicit_replay) = record_path_worker {
                    let tel_path = derive_companion_telemetry_path(explicit_replay);
                    if let Err(e) = reserve_exclusive_file(explicit_replay) {
                        let _ = init_ack_tx.send((
                            InitAck::Err(format!(
                                "Failed to reserve replay path '{}': {e}",
                                explicit_replay.display()
                            )),
                            None,
                            None,
                            None,
                        ));
                        return;
                    }
                    rollback.track(explicit_replay.clone());
                    let mut tel_writer = match SessionTelemetryWriter::create_exclusive(&tel_path) {
                        Ok(w) => w,
                        Err(e) => {
                            let _ = init_ack_tx.send((
                                InitAck::Err(format!(
                                    "Failed to reserve telemetry path '{}': {e}",
                                    tel_path.display()
                                )),
                                None,
                                None,
                                None,
                            ));
                            return;
                        }
                    };
                    rollback.track(tel_path.clone());
                    if let Some(ref factory) = hooks_worker.telemetry_fault_hook_factory {
                        tel_writer.set_fault_hook(factory());
                    }
                    let r_str = explicit_replay.display().to_string();
                    let t_str = tel_path.display().to_string();
                    let recorder = ReplayRecorder::new(
                        room_id,
                        tick_rate,
                        seed,
                        map_worker.clone(),
                        cfg_worker.checkpoint_interval,
                        script_hash.clone(),
                        script_payload.clone(),
                    );
                    game_loop.attach_managed_replay(recorder, r_str.clone());
                    let tracker = SessionTelemetryTracker::new(
                        shared_worker.server_run_id.clone(),
                        match_seq,
                        room_id,
                    );
                    game_loop.attach_session_telemetry(tracker, tel_writer, t_str.clone());
                    (Some(r_str), Some(t_str))
                } else if let Some(ref replays_dir) = cfg_worker.replays_dir {
                    let (replay_path, tel_path) = build_automatic_capture_paths(
                        replays_dir,
                        &shared_worker.server_run_id,
                        match_seq,
                        room_id,
                        &map_worker,
                        seed,
                    );
                    if let Err(e) = reserve_exclusive_file(&replay_path) {
                        let _ = init_ack_tx.send((
                            InitAck::Err(format!(
                                "Failed to reserve replay path '{}': {e}",
                                replay_path.display()
                            )),
                            None,
                            None,
                            None,
                        ));
                        return;
                    }
                    rollback.track(replay_path.clone());
                    let mut tel_writer = match SessionTelemetryWriter::create_exclusive(&tel_path) {
                        Ok(w) => w,
                        Err(e) => {
                            let _ = init_ack_tx.send((
                                InitAck::Err(format!(
                                    "Failed to reserve telemetry path '{}': {e}",
                                    tel_path.display()
                                )),
                                None,
                                None,
                                None,
                            ));
                            return;
                        }
                    };
                    rollback.track(tel_path.clone());
                    if let Some(ref factory) = hooks_worker.telemetry_fault_hook_factory {
                        tel_writer.set_fault_hook(factory());
                    }
                    let r_str = replay_path.display().to_string();
                    let t_str = tel_path.display().to_string();
                    let recorder = ReplayRecorder::new(
                        room_id,
                        tick_rate,
                        seed,
                        map_worker.clone(),
                        cfg_worker.checkpoint_interval,
                        script_hash.clone(),
                        script_payload.clone(),
                    );
                    game_loop.attach_managed_replay(recorder, r_str.clone());
                    let tracker = SessionTelemetryTracker::new(
                        shared_worker.server_run_id.clone(),
                        match_seq,
                        room_id,
                    );
                    game_loop.attach_session_telemetry(tracker, tel_writer, t_str.clone());
                    (Some(r_str), Some(t_str))
                } else {
                    (None, None)
                };

                let csv_path_str = if let Some(ref csv_path) = csv_path_worker {
                    let mut writer = match CsvTelemetryWriter::create_exclusive(csv_path) {
                        Ok(w) => w,
                        Err(e) => {
                            let _ = init_ack_tx.send((
                                InitAck::Err(format!(
                                    "Failed to reserve CSV path '{}': {e}",
                                    csv_path.display()
                                )),
                                None,
                                None,
                                None,
                            ));
                            return;
                        }
                    };
                    rollback.track(csv_path.clone());
                    if let Some(ref factory) = hooks_worker.csv_fault_hook_factory {
                        writer.set_fault_hook(factory());
                    }
                    let c_str = csv_path.display().to_string();
                    game_loop.attach_reserved_csv(writer, c_str.clone());
                    Some(c_str)
                } else {
                    None
                };

                if hooks_worker.panic_before_publish {
                    panic!("injected panic before publish");
                }

                if let Some(ref cb) = hooks_worker.before_init_ack {
                    cb(room_id, match_seq);
                }

                // Signal InitAck::Ok and wait at the first-tick gate.
                if init_ack_tx
                    .send((InitAck::Ok, replay_path_str, tel_path_str, csv_path_str))
                    .is_err()
                {
                    return;
                }

                match start_gate_rx.recv() {
                    Ok(StartGateDecision::Run) => {
                        rollback.disarm();
                    }
                    _ => {
                        // Cancelled before publication: exit without ticking or sending RoomCompletion.
                        return;
                    }
                }

                if hooks_worker.panic_after_publish {
                    panic!("injected panic after publish");
                }

                let outcome = if let Some(ref factory) = hooks_worker.step_clock_factory {
                    let clock = factory(room_id, match_seq);
                    game_loop.start_with_outcome_and_clock(
                        instance,
                        intent_rx,
                        Arc::clone(&shared_worker.socket),
                        clock,
                    )
                } else {
                    game_loop.start_with_outcome(
                        instance,
                        intent_rx,
                        Arc::clone(&shared_worker.socket),
                    )
                };
                let _ = shared_worker
                    .reaper_tx
                    .send(ReaperMsg::WorkerCompleted(Box::new(RoomCompletion {
                        room_id,
                        match_seq,
                        outcome,
                    })));
            }
        });

        let (ack, ack_rx) = mpsc::channel();
        #[cfg(test)]
        observe_preparation(SpawnPreparation::BeforeSend)?;
        if self.shared.reaper_tx.send(ReaperMsg::Spawn(Box::new(SpawnRequest {
            key: pending.key,
            task,
            hooks: test_hooks.clone(),
            ack,
        }))).is_err() {
            return Err(RoomError::ReaperUnavailable);
        }
        pending.state = PendingSpawnState::Submitted;
        #[cfg(test)]
        observe_preparation(SpawnPreparation::Submitted)?;
        let spawn_result = ack_rx.recv().unwrap_or(Err(RoomError::ReaperUnavailable));
        let wait_for_rollback = || {
            if rollback_wait_rx.recv().is_ok() {
                self.shared.wait_for_retirement(room_id, match_seq);
            }
        };
        let authorized = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let result = spawn_result.and_then(|()| {
                if self.shared.reaper_failed.load(Ordering::Acquire) {
                    return Err(RoomError::ReaperUnavailable);
                }
                if !st.admission_open {
                    return Err(RoomError::Cancelled);
                }
                init_release_tx.send(()).map_err(|_| {
                    RoomError::InitFailed(
                        "room worker exited before initialization release".to_string(),
                    )
                })
            });
            if result.is_ok() {
                pending.settle_count(&mut st);
            }
            result
        };
        if let Err(error) = authorized {
            drop(init_release_tx);
            drop(pending);
            wait_for_rollback();
            return Err(error);
        }

        let (ack, replay_path, telemetry_path, csv_path) = match init_ack_rx.recv() {
            Ok(res) => res,
            Err(_) => {
                // Worker exited/panicked before sending InitAck. Wait for reaper rollback.
                wait_for_rollback();
                return Err(RoomError::InitFailed(
                    "room worker exited before initialization completed".to_string(),
                ));
            }
        };

        match ack {
            InitAck::Ok => {}
            InitAck::Cancelled => {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                wait_for_rollback();
                return Err(RoomError::Cancelled);
            }
            InitAck::Err(err_msg) => {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                wait_for_rollback();
                return Err(RoomError::InitFailed(err_msg));
            }
        }

        // Optional barrier hook after InitAck::Ok before publication (P1.5a race tests).
        if let Some(ref cb) = test_hooks.after_init_ack {
            cb(room_id, match_seq);
        }

        // Serialize publication strictly with global shutdown and reaper failure (R4-03 / R3-01).
        let publish_ok = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.admission_open || self.shared.reaper_failed.load(Ordering::Acquire) {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                false
            } else if let Some(entry) = st.active_rooms.get_mut(&room_id)
                && entry.match_seq == match_seq
                && entry.state == RoomLifecycleState::Starting
            {
                entry.published = true;
                pending.state = PendingSpawnState::Published;
                entry.capture_configured = true;
                entry.recording_enabled = replay_path.is_some();
                entry.replay_path = replay_path.clone();
                entry.telemetry_path = telemetry_path.clone();
                entry.csv_path = csv_path.clone();
                entry.state = RoomLifecycleState::Running;
                entry.metrics.set_lifecycle_state(RoomLifecycleState::Running);
                // Remove initial rollback waiter so it isn't held for the whole match.
                entry.waiters.clear();
                entry.start_gate_tx.take();
                if !cfg.multi_room {
                    st.single_room_published = true;
                }

                // Insert route & optional alias under ONE O(1) routing write lock.
                {
                    let mut rt = self
                        .shared
                        .routing_table
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    rt.insert_route(
                        RoomRoute {
                            room_id,
                            match_seq,
                            tx: intent_tx,
                            metrics: Arc::clone(&metrics),
                        },
                        spec.set_default,
                    );
                }

                // Release first tick ONLY after route & Running state are published.
                let _ = start_gate_tx.send(StartGateDecision::Run);
                true
            } else {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                false
            }
        };

        if !publish_ok {
            wait_for_rollback();
            return Err(RoomError::Cancelled);
        }

        Ok(CreatedRoom {
            room_id,
            match_seq,
            map_name,
            tick_rate,
            max_players,
            is_default: spec.set_default,
            has_access_token,
            generated_invite_token,
            replay_path,
            telemetry_path,
            csv_path,
        })
    }

    /// Destroys the current generation bound to `room_id`, waiting until final I/O and join complete.
    pub fn destroy_room(&self, room_id: u64) -> Result<RoomOutcome, RoomError> {
        let (match_seq, wait_rx) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = st.active_rooms.get_mut(&room_id) else {
                return Err(RoomError::NotFound(room_id));
            };
            if !entry.published {
                return Err(RoomError::RoomNotRunning(room_id));
            }
            let (tx, rx) = mpsc::channel();
            entry.waiters.push(tx);
            (entry.match_seq, rx)
        };

        self.shared
            .transition_stopping(room_id, match_seq, STOP_OPERATOR_DESTROY);

        match wait_rx.recv() {
            Ok(Some(outcome)) => {
                self.shared.wait_for_retirement(room_id, match_seq);
                Ok(outcome)
            }
            _ if self.shared.reaper_failed.load(Ordering::Acquire) => {
                Err(RoomError::ReaperUnavailable)
            }
            _ => Err(RoomError::NotFound(room_id)),
        }
    }

    pub fn set_default_room(&self, room_id: u64) -> Result<(), RoomError> {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = st.active_rooms.get(&room_id) else {
            return Err(RoomError::NotFound(room_id));
        };
        if entry.state != RoomLifecycleState::Running {
            return Err(RoomError::RoomNotRunning(room_id));
        }
        if self.shared.config.playtest && !entry.has_access_token {
            return Err(RoomError::PlaytestPolicyViolation(format!(
                "Room {room_id} has no access_token configured"
            )));
        }
        let match_seq = entry.match_seq;
        let mut rt = self
            .shared
            .routing_table
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if rt.set_default_if_match(room_id, match_seq) {
            Ok(())
        } else {
            Err(RoomError::RoomNotRunning(room_id))
        }
    }

    pub fn clear_default_room(&self) {
        let mut rt = self
            .shared
            .routing_table
            .write()
            .unwrap_or_else(|e| e.into_inner());
        rt.clear_default();
    }

    pub fn default_room_id(&self) -> Option<u64> {
        self.shared
            .routing_table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .default_room_id()
    }

    pub fn list_rooms(&self) -> Vec<ActiveRoomSummary> {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let default_gen = self
            .shared
            .routing_table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .default_generation();
        st.active_rooms
            .values()
            .map(|e| ActiveRoomSummary {
                room_id: e.room_id,
                match_seq: e.match_seq,
                is_default: default_gen == Some((e.room_id, e.match_seq)),
                map_name: e.map_name.clone(),
                tick_rate: e.tick_rate,
                max_players: e.max_players,
                has_access_token: e.has_access_token,
                capture_configured: e.capture_configured,
                recording_enabled: e.recording_enabled,
                telemetry_enabled: e.telemetry_path.is_some(),
                csv_enabled: e.csv_path.is_some(),
                replay_path: e.replay_path.clone(),
                telemetry_path: e.telemetry_path.clone(),
                csv_path: e.csv_path.clone(),
                metrics: e.metrics.snapshot(),
                network_diagnostics: e.network_diagnostics.snapshot(),
            })
            .collect()
    }

    pub fn room_summary(&self, room_id: u64) -> Option<ActiveRoomSummary> {
        self.list_rooms().into_iter().find(|r| r.room_id == room_id)
    }

    pub fn finished_history(&self) -> Vec<RoomOutcome> {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.finished_history.iter().cloned().collect()
    }

    /// Blocks until either `shutdown_flag` becomes true or the specified room generation finishes.
    /// Used in single-room mode so `MatchState::Ended` exits cleanly even when `stdin` is blocked.
    pub fn wait_until_shutdown_or_room_finished(
        &self,
        room_id: u64,
        match_seq: u64,
        shutdown_flag: &AtomicBool,
    ) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !shutdown_flag.load(Ordering::Acquire)
            && st.admission_open
            && !self.shared.reaper_failed.load(Ordering::Acquire)
        {
            let still_active = st
                .active_rooms
                .get(&room_id)
                .is_some_and(|e| e.match_seq == match_seq);
            if !still_active {
                break;
            }
            let (guard, _) = self
                .shared
                .state_cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    /// Blocks until `shutdown_flag` becomes true (multi-room coordinator wait).
    pub fn wait_until_shutdown(&self, shutdown_flag: &AtomicBool) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !shutdown_flag.load(Ordering::Acquire)
            && st.admission_open
            && !self.shared.reaper_failed.load(Ordering::Acquire)
        {
            let (guard, _) = self
                .shared
                .state_cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    /// Wakes the coordinator after an external stop signal (`SIGINT` or console `stop`).
    pub fn notify_shutdown_signal(&self) {
        self.shared.state_cv.notify_all();
    }

    /// Confirms completed cancellation of a specific unpublished generation.
    #[doc(hidden)]
    pub fn is_start_cancelled_for_test(&self, room_id: u64, match_seq: u64) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let routing = self
            .shared
            .routing_table
            .read()
            .unwrap_or_else(|e| e.into_inner());
        !state.admission_open
            && state.active_rooms.get(&room_id).is_some_and(|entry| {
                entry.match_seq == match_seq
                    && !entry.published
                    && entry.state == RoomLifecycleState::Stopping
                    && entry.start_gate_tx.is_none()
                    && !entry.running.load(Ordering::Acquire)
            })
            && routing.resolve_route(room_id).is_none()
            && routing.resolve_route(0).is_none()
    }

    /// Returns whether a global shutdown request has been issued.
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    /// Returns whether `room_id` currently has an active route in the shared routing table.
    #[doc(hidden)]
    pub fn is_routed(&self, room_id: u64) -> bool {
        self.shared
            .routing_table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .resolve_route(room_id)
            .is_some()
    }

    /// Directly enqueues a pre-built inbound packet onto a routed room's bounded channel.
    #[doc(hidden)]
    pub fn send_inbound_for_test(
        &self,
        room_id: u64,
        packet: InboundClientPacket,
    ) -> Result<(), String> {
        let tx = {
            let rt = self
                .shared
                .routing_table
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let route = rt
                .resolve_route(room_id)
                .ok_or_else(|| format!("room {room_id} is not routed"))?;
            route.tx.clone()
        };
        tx.try_send(packet)
            .map_err(|e| format!("try_send failed for room {room_id}: {e}"))
    }

    /// Non-blocking, idempotent global shutdown initiation (R-02 Option B, ADR-0023 §4.1).
    ///
    /// Under the same lock hierarchy as publication (`state -> routing_table`):
    /// 1. Closes admissions permanently.
    /// 2. Withdraws ALL routes and clears the default alias BEFORE signalling workers.
    /// 3. Transitions every `Starting | Running` room to `Stopping`, cancels pending
    ///    start gates, sets `STOP_SERVER_SHUTDOWN`, and clears `running`.
    ///
    /// Never waits for I/O, `InitAck`, command results, or thread joins.
    pub fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.shared.stop_all(false);
        self.demux_running.store(false, Ordering::Release);
    }

    /// Idempotent shutdown completion (R-02 Option B).
    ///
    /// Calls `request_shutdown()`, then waits outside locks for in-flight spawns to register,
    /// joins the demux thread, and joins the dedicated reaper (which owns all worker joins).
    /// Concurrent callers wait until completion finishes rather than returning early.
    pub fn finish_shutdown(&self) {
        self.request_shutdown();

        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown_completed {
                return;
            }
            if st.shutdown_in_progress {
                while !st.shutdown_completed {
                    let (guard, _) = self
                        .shared
                        .state_cv
                        .wait_timeout(st, Duration::from_millis(20))
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                }
                return;
            }
            st.shutdown_in_progress = true;
        }

        // Wait for in-flight spawn requests to be resolved by the reaper.
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.in_flight_spawns > 0 {
                let (guard, _) = self
                    .shared
                    .state_cv
                    .wait_timeout(st, Duration::from_millis(20))
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
            }
        }

        // Stop & join demux thread outside locks.
        self.demux_running.store(false, Ordering::Release);
        if let Some(handle) = self
            .demux_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }

        // Tell reaper to finish collecting every worker and join reaper outside locks.
        let _ = self.shared.reaper_tx.send(ReaperMsg::Shutdown);
        if let Some(handle) = self
            .reaper_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            && handle.join().is_err()
        {
            self.shared.stop_all(true);
        }

        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown_completed = true;
            self.shared.state_cv.notify_all();
        }
    }

    /// Executes idempotent global route-first shutdown (R4-03 §4.1, R-02 Option B).
    pub fn shutdown_all(&self) {
        self.request_shutdown();
        self.finish_shutdown();
    }

    /// Returns whether the dedicated reaper thread terminated unexpectedly (R2-03).
    pub fn is_reaper_failed(&self) -> bool {
        self.shared.reaper_failed.load(Ordering::Acquire)
    }

    /// Triggers an unexpected reaper panic for R2-03 regression testing.
    #[doc(hidden)]
    pub fn inject_reaper_panic_for_test(&self) {
        let _ = self.shared.reaper_tx.send(ReaperMsg::PanicForTest);
    }

    /// Injects a delayed stale generation notice into the reaper (for R4-03 P1.5b testing).
    #[doc(hidden)]
    pub fn inject_stale_reaper_notice_for_test(&self, room_id: u64, stale_match_seq: u64) {
        let _ = self.shared.reaper_tx.send(ReaperMsg::WorkerStopping {
            room_id,
            match_seq: stale_match_seq,
        });
        let _ = self
            .shared
            .reaper_tx
            .send(ReaperMsg::WorkerCompleted(Box::new(RoomCompletion {
                room_id,
                match_seq: stale_match_seq,
                outcome: GameLoopOutcome::new(
                    TerminationReason::OperatorDestroy,
                    0,
                    CaptureSummary::default(),
                ),
            })));
    }

    /// Records a synthetic finished outcome to exercise history-ring eviction (test helper).
    #[doc(hidden)]
    pub fn push_synthetic_outcome_for_test(&self, outcome: RoomOutcome) {
        if outcome.has_error {
            self.shared.latch_global_error();
        }
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.finished_history.len() >= MAX_FINISHED_HISTORY {
            st.finished_history.pop_front();
        }
        st.finished_history.push_back(outcome);
    }
}

impl Drop for RoomManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_manager_rejects_zero_rate_and_recycles_id_safely() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let cfg = RoomManagerConfig {
            multi_room: true,
            max_rooms: 2,
            ..Default::default()
        };
        let mgr = RoomManager::start(sock, cfg).unwrap();

        // Zero tick rate rejected upfront without occupying slot or latching global error.
        let err = mgr
            .create_room(RoomCreateSpec {
                tick_rate: Some(0),
                no_record: true,
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, RoomError::InvalidConfig(_)));
        assert!(!mgr.has_capture_or_fatal_error());

        // Create room with explicit ID 5, destroy, inject stale notices, recreate ID 5.
        let r1 = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(5),
                no_record: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r1.room_id, 5);
        assert_eq!(r1.match_seq, 1);

        let out1 = mgr.destroy_room(5).unwrap();
        assert_eq!(out1.room_id, 5);
        assert_eq!(out1.match_seq, 1);
        assert!(!out1.has_error);

        let r2 = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(5),
                no_record: true,
                set_default: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r2.room_id, 5);
        assert_eq!(r2.match_seq, 2);

        mgr.inject_stale_reaper_notice_for_test(5, 1);
        thread::sleep(Duration::from_millis(40));
        let active = mgr.room_summary(5).expect("new generation must stay alive");
        assert_eq!(active.match_seq, 2);
        assert!(active.is_default);
        assert_eq!(active.metrics.lifecycle_state, RoomLifecycleState::Running);

        mgr.shutdown_all();
        assert!(!mgr.has_capture_or_fatal_error());
    }

    #[test]
    fn test_room_manager_panic_before_and_after_publish_and_sticky_eviction() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let cfg = RoomManagerConfig {
            multi_room: true,
            ..Default::default()
        };
        let mgr = RoomManager::start(sock, cfg).unwrap();

        // Panic before publication -> InitFailed, no global error latch.
        let join_counter = Arc::new(AtomicUsize::new(0));
        let err = mgr
            .create_room(RoomCreateSpec {
                no_record: true,
                test_hooks: Some(RoomTestHooks {
                    panic_before_publish: true,
                    join_counter: Some(Arc::clone(&join_counter)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, RoomError::InitFailed(_)));
        assert_eq!(join_counter.load(Ordering::Relaxed), 1);
        assert!(!mgr.has_capture_or_fatal_error());

        // Panic after publication -> fatal RoomOutcome with unknown ticks & sticky global error.
        let join_counter2 = Arc::new(AtomicUsize::new(0));
        let _r = mgr
            .create_room(RoomCreateSpec {
                no_record: true,
                test_hooks: Some(RoomTestHooks {
                    panic_after_publish: true,
                    join_counter: Some(Arc::clone(&join_counter2)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while mgr.finished_history().is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(join_counter2.load(Ordering::Relaxed), 1);
        let history = mgr.finished_history();
        assert_eq!(history.len(), 1);
        assert!(history[0].has_error);
        assert_eq!(history[0].ticks_executed, None);
        assert_eq!(history[0].final_tick, None);
        assert!(matches!(
            history[0].reason,
            TerminationReason::FatalError {
                stage: FatalStage::WorkerPanic,
                ..
            }
        ));
        assert!(mgr.has_capture_or_fatal_error());

        // Evict the failing outcome with >64 clean outcomes -> sticky global error stays true.
        for seq in 10..80u64 {
            mgr.push_synthetic_outcome_for_test(RoomOutcome {
                server_run_id: mgr.server_run_id().to_string(),
                match_seq: seq,
                room_id: 99,
                map_name: "clean".into(),
                started_at_utc_ms: 0,
                finished_at_utc_ms: 0,
                reason: TerminationReason::OperatorDestroy,
                ticks_executed: Some(0),
                final_tick: None,
                no_verifiable_ticks: Some(true),
                capture: CaptureSummary::default(),
                has_error: false,
            });
        }
        assert_eq!(mgr.finished_history().len(), MAX_FINISHED_HISTORY);
        assert!(mgr.has_capture_or_fatal_error());

        mgr.shutdown_all();
    }

    fn await_reaper_test(stage: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "[{stage}] timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn assert_retired(mgr: &RoomManager) {
        let state = mgr.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(state.in_flight_spawns, 0);
        assert!(state.active_rooms.is_empty());
        assert!(mgr.default_room_id().is_none());
        assert!(!mgr.is_routed(1));
    }

    #[test]
    fn test_r4_01_recover_spawn_boundaries_without_initializing() {
        for (stage, fail_spawn, lose_spawn_ack, expected_joins) in [
            (Some(ReaperStage::BeforeSpawn), false, false, 0),
            (None, true, false, 0),
            (Some(ReaperStage::Spawned), false, false, 1),
            (None, false, true, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mgr = Arc::new(
                RoomManager::start(
                    Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    RoomManagerConfig {
                        replays_dir: Some(dir.path().to_owned()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            let joins = Arc::new(AtomicUsize::new(0));
            let initializations = Arc::new(AtomicUsize::new(0));
            let (events_tx, events_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let (result_tx, result_rx) = mpsc::channel();
            let creator = {
                let mgr = Arc::clone(&mgr);
                let joins = Arc::clone(&joins);
                let initializations = Arc::clone(&initializations);
                thread::spawn(move || {
                    let result = mgr.create_room(RoomCreateSpec {
                        set_default: true,
                        generate_access_token: true,
                        test_hooks: Some(RoomTestHooks {
                            fail_spawn,
                            lose_spawn_ack,
                            join_counter: Some(joins),
                            before_init_ack: Some(Arc::new(move |_, _| {
                                initializations.fetch_add(1, Ordering::Relaxed);
                            })),
                            reaper_stage: Some(Arc::new(move |room, generation, current| {
                                if Some(current) == stage {
                                    events_tx.send((room, generation, current)).unwrap();
                                    release_rx
                                        .lock()
                                        .unwrap()
                                        .recv_timeout(Duration::from_secs(5))
                                        .unwrap();
                                    panic!("injected spawn boundary failure");
                                }
                            })),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    result_tx.send(result).unwrap();
                })
            };
            if let Some(stage) = stage {
                assert_eq!(
                    events_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                    (1, 1, stage)
                );
                assert_eq!(
                    mgr.room_summary(1).unwrap().metrics.lifecycle_state,
                    RoomLifecycleState::Starting
                );
                assert!(!mgr.is_routed(1));
                assert_eq!(joins.load(Ordering::Acquire), 0);
                assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
                release_tx.send(()).unwrap();
            }
            let result = result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if fail_spawn {
                assert!(matches!(result, Err(RoomError::SpawnFailed(_))));
            } else {
                assert!(matches!(result, Err(RoomError::ReaperUnavailable)));
            }
            creator.join().unwrap();
            assert_eq!(joins.load(Ordering::Acquire), expected_joins);
            assert_eq!(initializations.load(Ordering::Acquire), 0);
            assert_eq!(mgr.is_reaper_failed(), stage.is_some());
            assert_eq!(mgr.should_exit_nonzero(), stage.is_some());
            assert!(mgr.finished_history().is_empty());
            assert_retired(&mgr);
            mgr.finish_shutdown();
            assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
        }
    }

    #[test]
    fn test_r4_01_recover_panic_payload_drop_before_ack_and_after_publication() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("injected panic while dropping worker panic payload");
            }
        }

        for published in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mgr = Arc::new(
                RoomManager::start(
                    Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    RoomManagerConfig {
                        replays_dir: Some(dir.path().to_owned()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            let joins = Arc::new(AtomicUsize::new(0));
            let (hit_tx, hit_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let panic_worker: RoomBeforeTickCallback = Arc::new(move |_: u64, _: u64| {
                hit_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                std::panic::panic_any(PanicOnDrop);
            });
            let (result_tx, result_rx) = mpsc::channel();
            let creator = {
                let mgr = Arc::clone(&mgr);
                let joins = Arc::clone(&joins);
                thread::spawn(move || {
                    result_tx
                        .send(mgr.create_room(RoomCreateSpec {
                            set_default: true,
                            test_hooks: Some(RoomTestHooks {
                                join_counter: Some(joins),
                                before_init_ack: (!published).then(|| Arc::clone(&panic_worker)),
                                before_tick: published.then(|| Arc::clone(&panic_worker)),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }))
                        .unwrap();
                })
            };
            hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(mgr.is_routed(1), published);
            assert_eq!(mgr.default_room_id(), published.then_some(1));
            assert_eq!(joins.load(Ordering::Acquire), 0);
            release_tx.send(()).unwrap();
            let result = result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if published {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(RoomError::InitFailed(_))));
            }
            creator.join().unwrap();
            await_reaper_test("payload drop/emergency retirement", || {
                mgr.list_rooms().is_empty()
            });
            assert_retired(&mgr);
            let history = mgr.finished_history();
            assert_eq!(history.len(), usize::from(published));
            if let Some(outcome) = history.first() {
                assert!(matches!(
                    outcome.reason,
                    TerminationReason::FatalError {
                        stage: FatalStage::WorkerPanic,
                        ..
                    }
                ));
                assert!(outcome.final_tick.is_none() && outcome.ticks_executed.is_none());
            } else {
                assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
            }
            assert!(mgr.is_reaper_failed() && mgr.should_exit_nonzero());
            assert!(!mgr.has_audit_error());
            assert_eq!(mgr.has_capture_or_fatal_error(), published);
            assert_eq!(joins.load(Ordering::Acquire), 1);
            mgr.finish_shutdown();
        }
    }

    #[test]
    fn test_r4_01_recover_post_join_progress_and_audit_uncertainty() {
        for boundary in [
            Some(ReaperStage::Joined),
            Some(ReaperStage::Consolidating),
            Some(ReaperStage::HistoryInserted),
            Some(ReaperStage::BeforeAudit),
            None, // An audit destination that unwinds after a potentially visible write.
            Some(ReaperStage::AuditResolved),
            Some(ReaperStage::WaiterNotified),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (hit_tx, hit_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let audit_calls = Arc::new(AtomicUsize::new(0));
            let mgr = Arc::new(
                RoomManager::start_with_audit_sink(
                    Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    RoomManagerConfig {
                        replays_dir: Some(dir.path().to_owned()),
                        ..Default::default()
                    },
                    Arc::new({
                        let hit_tx = hit_tx.clone();
                        let release_rx = Arc::clone(&release_rx);
                        let audit_calls = Arc::clone(&audit_calls);
                        move |_| {
                            let previous = audit_calls.fetch_add(1, Ordering::Relaxed);
                            assert_eq!(previous, 0, "audit repeated");
                            if boundary.is_none() {
                                hit_tx.send(None).unwrap();
                                release_rx
                                    .lock()
                                    .unwrap()
                                    .recv_timeout(Duration::from_secs(5))
                                    .unwrap();
                                panic!("audit persistence unconfirmed");
                            }
                            Ok(())
                        }
                    }),
                )
                .unwrap(),
            );

            for seq in 100..164 {
                mgr.push_synthetic_outcome_for_test(RoomOutcome {
                    room_id: 9,
                    match_seq: seq,
                    server_run_id: mgr.server_run_id().into(),
                    map_name: "prior".into(),
                    reason: TerminationReason::OperatorDestroy,
                    started_at_utc_ms: 0,
                    finished_at_utc_ms: 0,
                    ticks_executed: Some(0),
                    final_tick: None,
                    no_verifiable_ticks: Some(true),
                    capture: CaptureSummary::default(),
                    has_error: false,
                });
            }

            let joins = Arc::new(AtomicUsize::new(0));
            let created = mgr
                .create_room(RoomCreateSpec {
                    set_default: true,
                    test_hooks: Some(RoomTestHooks {
                        join_counter: Some(Arc::clone(&joins)),
                        reaper_stage: Some(Arc::new(move |room, generation, stage| {
                            if Some(stage) == boundary {
                                assert_eq!((room, generation), (1, 1));
                                hit_tx.send(Some(stage)).unwrap();
                                release_rx
                                    .lock()
                                    .unwrap()
                                    .recv_timeout(Duration::from_secs(5))
                                    .unwrap();
                                panic!("injected finalization boundary failure");
                            }
                        })),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();

            let (done_tx, done_rx) = mpsc::channel();
            let spawn_destroy = || {
                let mgr = Arc::clone(&mgr);
                let done_tx = done_tx.clone();
                thread::spawn(move || done_tx.send(mgr.destroy_room(1)).unwrap())
            };
            let first = spawn_destroy();
            assert_eq!(
                hit_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                boundary
            );
            assert_eq!(joins.load(Ordering::Acquire), 1);
            assert!(
                mgr.room_summary(1).is_some(),
                "ID and slot must remain reserved"
            );
            assert!(!mgr.is_routed(1));
            if matches!(
                boundary,
                Some(ReaperStage::Joined | ReaperStage::Consolidating)
            ) {
                assert_eq!(mgr.finished_history().first().unwrap().match_seq, 100);
            } else {
                assert_eq!(mgr.finished_history().first().unwrap().match_seq, 101);
            }
            let second = spawn_destroy();
            await_reaper_test("second destroy attached", || {
                let state = mgr.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = if boundary == Some(ReaperStage::WaiterNotified) {
                    1
                } else {
                    2
                };
                state.active_rooms[&1].waiters.len() == wanted
            });
            mgr.request_shutdown();
            release_tx.send(()).unwrap();
            let first_outcome = done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let second_outcome = done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(first_outcome, second_outcome);
            first.join().unwrap();
            second.join().unwrap();

            let history = mgr.finished_history();
            assert_eq!(history.len(), MAX_FINISHED_HISTORY);
            assert_eq!(history[0].match_seq, 101);
            assert_eq!(history.last(), Some(&first_outcome));
            assert_eq!(
                (first_outcome.room_id, first_outcome.match_seq),
                (created.room_id, created.match_seq)
            );
            assert!(!first_outcome.has_error);
            assert!(!mgr.has_capture_or_fatal_error());
            assert!(mgr.is_reaper_failed() && mgr.should_exit_nonzero());
            assert_eq!(mgr.has_audit_error(), boundary.is_none());
            assert_eq!(joins.load(Ordering::Acquire), 1);
            assert_eq!(audit_calls.load(Ordering::Acquire), 1);
            assert_retired(&mgr);
            mgr.finish_shutdown();
        }
    }

    #[test]
    fn test_r5_01_reservation_unwinds_before_submission() {
        for (stage, unwind) in [
            (SpawnPreparation::Reserved, true),
            (SpawnPreparation::PreparingInvite, true),
            (SpawnPreparation::PreparingChannels, false),
            (SpawnPreparation::PreparingChannels, true),
            (SpawnPreparation::BeforeSend, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mgr = RoomManager::start(
                Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                RoomManagerConfig { multi_room: true, replays_dir: Some(dir.path().into()), ..Default::default() },
            ).unwrap();
            let sibling = mgr.create_room(RoomCreateSpec {
                explicit_room_id: Some(2), set_default: true, ..Default::default()
            }).unwrap();
            let joins = Arc::new(AtomicUsize::new(0));
            let invites = Arc::new(AtomicUsize::new(0));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mgr.create_room(RoomCreateSpec {
                    explicit_room_id: Some(1), generate_access_token: true, set_default: true,
                    test_hooks: Some(RoomTestHooks {
                        join_counter: Some(Arc::clone(&joins)),
                        invite_generation_count: Some(Arc::clone(&invites)),
                        reaper_stage: Some(Arc::new(|_, _, _| panic!("local reservation reached reaper"))),
                        spawn_preparation: Some(Arc::new(move |id, seq, observed| {
                            assert_eq!((id, seq), (1, 2));
                            if observed == stage {
                                assert!(!unwind, "injected preparation unwind at {observed:?}");
                                return Err(RoomError::Cancelled);
                            }
                            Ok(())
                        })),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            }));
            if unwind {
                assert!(result.is_err(), "{stage:?}");
            } else {
                assert!(matches!(result, Ok(Err(RoomError::Cancelled))));
            }
            assert!(mgr.room_summary(1).is_none() && !mgr.is_routed(1));
            assert_eq!(mgr.shared.state.lock().unwrap().in_flight_spawns, 0);
            assert_eq!(mgr.default_room_id(), Some(2));
            assert_eq!(joins.load(Ordering::Acquire), 0);
            assert_eq!(invites.load(Ordering::Acquire), usize::from(matches!(stage, SpawnPreparation::PreparingChannels | SpawnPreparation::BeforeSend)));
            assert!(mgr.finished_history().is_empty());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
            assert!(std::path::Path::new(sibling.replay_path.as_ref().unwrap()).is_file());
            let recycled = mgr.create_room(RoomCreateSpec {
                explicit_room_id: Some(1), set_default: true, ..Default::default()
            }).unwrap();
            assert_eq!(recycled.match_seq, 3);
            mgr.inject_stale_reaper_notice_for_test(1, 2);
            let retired_sibling = mgr.destroy_room(2).unwrap();
            assert_eq!(retired_sibling.match_seq, sibling.match_seq);
            assert!(mgr.is_routed(1));
            assert_eq!(mgr.default_room_id(), Some(1));
            mgr.finish_shutdown();
            assert_retired(&mgr);
            assert!(!mgr.should_exit_nonzero());
        }
    }

    #[test]
    fn test_r5_01_send_refused_rolls_back_locally() {
        let mgr = RoomManager::start(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()), RoomManagerConfig::default()).unwrap();
        // Close the actual receiver while admission is still open.
        mgr.shared.reaper_tx.send(ReaperMsg::Shutdown).ok().unwrap();
        mgr.reaper_handle.lock().unwrap().take().unwrap().join().unwrap();
        let reached = Arc::new(AtomicBool::new(false));
        let result = mgr.create_room(RoomCreateSpec {
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                spawn_preparation: Some(Arc::new({
                    let reached = Arc::clone(&reached);
                    move |_, _, stage| {
                        assert_ne!(stage, SpawnPreparation::Submitted);
                        if stage == SpawnPreparation::BeforeSend {
                            reached.store(true, Ordering::Release);
                        }
                        Ok(())
                    }
                })),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(reached.load(Ordering::Acquire));
        assert!(matches!(result, Err(RoomError::ReaperUnavailable)));
        assert_retired(&mgr);
        assert!(mgr.finished_history().is_empty());
        mgr.finish_shutdown();
    }

    #[test]
    fn test_r5_01_shutdown_and_unwind_across_handoff() {
        for (stage, unwind, expected_joins) in [
            (SpawnPreparation::PreparingChannels, false, 0),
            (SpawnPreparation::Submitted, false, 0),
            (SpawnPreparation::Submitted, true, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mgr = Arc::new(RoomManager::start(
                Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                RoomManagerConfig { replays_dir: Some(dir.path().into()), ..Default::default() }
            ).unwrap());
            let joins = Arc::new(AtomicUsize::new(0));
            let (stage_tx, stage_rx) = mpsc::channel();
            let (stage_go, stage_wait) = mpsc::channel();
            let stage_wait = Mutex::new(stage_wait);
            let (reaper_tx, reaper_rx) = mpsc::channel();
            let (reaper_go, reaper_wait) = mpsc::channel();
            let reaper_wait = Mutex::new(reaper_wait);
            let (created_tx, created_rx) = mpsc::channel();
            let creator = {
                let mgr = Arc::clone(&mgr);
                let joins = Arc::clone(&joins);
                thread::spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mgr.create_room(RoomCreateSpec {
                        set_default: true, generate_access_token: true,
                        test_hooks: Some(RoomTestHooks {
                            join_counter: Some(joins),
                            before_init_ack: Some(Arc::new(|_, _| panic!("abandoned spawn initialized"))),
                            reaper_stage: Some(Arc::new(move |id, generation, current| {
                                let boundary = if unwind { ReaperStage::Spawned } else { ReaperStage::BeforeSpawn };
                                if current == boundary && stage == SpawnPreparation::Submitted {
                                    reaper_tx.send((id, generation, current)).unwrap();
                                    reaper_wait.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                                }
                            })),
                            spawn_preparation: Some(Arc::new(move |id, generation, current| {
                                if current == stage {
                                    stage_tx.send((id, generation, current)).unwrap();
                                    stage_wait.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                                    assert!(!unwind, "caller unwind after handoff");
                                }
                                Ok(())
                            })),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })));
                    created_tx.send(result.is_err() || matches!(result, Ok(Err(RoomError::Cancelled)))).unwrap();
                })
            };
            assert_eq!(stage_rx.recv_timeout(Duration::from_secs(5)).unwrap(), (1, 1, stage));
            if stage == SpawnPreparation::Submitted {
                let (room, generation, _) = reaper_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!((room, generation), (1, 1));
            }
            assert_eq!(mgr.shared.state.lock().unwrap().in_flight_spawns, 1);
            assert!(!mgr.is_routed(1));
            let (done_tx, done_rx) = mpsc::channel();
            let finisher = if unwind {
                // Keep the reaper paused after actual spawn until the guard has unwound.
                stage_go.send(()).unwrap();
                assert!(created_rx.recv_timeout(Duration::from_secs(5)).unwrap());
                assert_eq!(mgr.shared.state.lock().unwrap().in_flight_spawns, 0);
                assert!(mgr.room_summary(1).is_some(), "the reaper still owns this entry");
                reaper_go.send(()).unwrap();
                None
            } else {
                mgr.request_shutdown();
                assert!(mgr.is_start_cancelled_for_test(1, 1));
                let finisher = {
                    let mgr = Arc::clone(&mgr);
                    thread::spawn(move || { mgr.finish_shutdown(); done_tx.send(()).unwrap(); })
                };
                assert_eq!(mgr.shared.state.lock().unwrap().in_flight_spawns, 1);
                stage_go.send(()).unwrap();
                if stage == SpawnPreparation::Submitted {
                    reaper_go.send(()).unwrap();
                }
                assert!(created_rx.recv_timeout(Duration::from_secs(5)).unwrap());
                Some(finisher)
            };
            creator.join().unwrap();
            if let Some(finisher) = finisher {
                done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                finisher.join().unwrap();
            } else {
                await_reaper_test("abandoned worker collected without shutdown", || mgr.list_rooms().is_empty());
                mgr.finish_shutdown();
            }
            assert_retired(&mgr);
            assert_eq!(joins.load(Ordering::Acquire), expected_joins);
            assert!(mgr.finished_history().is_empty());
            assert!(!mgr.should_exit_nonzero());
            assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ShutdownCase {
        TwoPublished,
        PendingStart,
        SwitchedAlias,
        AlreadyStopping,
        Repeated,
        Emergency,
        Empty,
    }

    fn held_shutdown_room(
        manager: &RoomManager,
        room_id: u64,
        set_default: bool,
    ) -> (CreatedRoom, Sender<()>, Arc<AtomicUsize>) {
        let (entered, at_tick) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let joins = Arc::new(AtomicUsize::new(0));
        let room = manager
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(room_id),
                set_default,
                test_hooks: Some(RoomTestHooks {
                    join_counter: Some(Arc::clone(&joins)),
                    before_tick: Some(Arc::new(move |id, tick| {
                        entered
                            .send((id, tick))
                            .expect("announce first tick boundary");
                        resume
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("release published worker");
                    })),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            at_tick.recv_timeout(Duration::from_secs(5)).unwrap(),
            (room_id, 0)
        );
        (room, release, joins)
    }

    fn verify_shutdown_order(case: ShutdownCase) {
        let dir = tempfile::tempdir().unwrap();
        let manager = RoomManager::start(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
        let trace = GlobalStopTrace {
            observations: Vec::with_capacity(2),
            overflowed: false,
        };
        manager.shared.state.lock().unwrap().global_stop_trace = Some(trace);

        thread::scope(|scope| {
            let manager = &manager;
            let mut held = Vec::new();
            let mut pending = None;
            let mut expected = BTreeMap::new();
            if case != ShutdownCase::Empty {
                held.push(held_shutdown_room(manager, 10, true));
                let a = &held[0].0;
                if case != ShutdownCase::AlreadyStopping {
                    expected.insert((a.room_id, a.match_seq), RoomLifecycleState::Running);
                }
                if case == ShutdownCase::PendingStart {
                    let (entered, at_ack) = mpsc::channel();
                    let (release, resume) = mpsc::channel();
                    let resume = Mutex::new(resume);
                    let (done, result) = mpsc::channel();
                    let joins = Arc::new(AtomicUsize::new(0));
                    let capture = dir.path().join("pending.loci");
                    let telemetry = dir.path().join("pending.sessions.jsonl");
                    let creator = {
                        let joins = Arc::clone(&joins);
                        let capture = capture.clone();
                        scope.spawn(move || {
                            done.send(manager.create_room(RoomCreateSpec {
                                explicit_room_id: Some(20),
                                record_path: Some(capture),
                                set_default: true,
                                test_hooks: Some(RoomTestHooks {
                                    join_counter: Some(joins),
                                    before_init_ack: Some(Arc::new(move |id, seq| {
                                        entered
                                            .send((id, seq))
                                            .expect("announce pending generation");
                                        resume
                                            .lock()
                                            .unwrap()
                                            .recv_timeout(Duration::from_secs(5))
                                            .expect("release pending worker after shutdown");
                                    })),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }))
                            .expect("return pending creation result");
                        })
                    };
                    let key = at_ack.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert_eq!(key, (20, 2));
                    assert!(capture.is_file() && telemetry.is_file());
                    let summary = manager.room_summary(20).unwrap();
                    assert_eq!(summary.match_seq, key.1);
                    assert_eq!(
                        summary.metrics.lifecycle_state,
                        RoomLifecycleState::Starting
                    );
                    expected.insert(key, RoomLifecycleState::Starting);
                    pending = Some((release, result, creator, joins, capture, telemetry));
                } else {
                    held.push(held_shutdown_room(manager, 20, false));
                    let b = &held[1].0;
                    expected.insert((b.room_id, b.match_seq), RoomLifecycleState::Running);
                }
            }

            if case == ShutdownCase::SwitchedAlias {
                manager.set_default_room(20).unwrap();
            }

            let start_destroy = |id| {
                let (done, result) = mpsc::channel();
                let caller = scope.spawn(move || {
                    done.send(manager.destroy_room(id))
                        .expect("return destroy outcome");
                });
                (id, result, caller)
            };
            let mut destroyer = None;
            if case == ShutdownCase::AlreadyStopping {
                destroyer = Some(start_destroy(10));
                await_reaper_test("local destroy withdrew A", || !manager.is_routed(10));
            }
            let (routes_before, alias_before) = {
                let routes = manager.shared.routing_table.read().unwrap();
                (routes.route_count(), routes.default_generation())
            };
            let before = match case {
                ShutdownCase::Empty => (0, None),
                ShutdownCase::AlreadyStopping => (1, None),
                ShutdownCase::PendingStart => (1, Some((10, 1))),
                ShutdownCase::SwitchedAlias => (2, Some((20, 2))),
                _ => (2, Some((10, 1))),
            };
            assert_eq!((routes_before, alias_before), before);

            if case == ShutdownCase::Emergency {
                manager.inject_reaper_panic_for_test();
                await_reaper_test("real emergency shutdown", || manager.is_reaper_failed());
                destroyer = Some(start_destroy(20));
                await_reaper_test(
                    "destroy waiter attached after the emergency request",
                    || {
                        let state = manager.shared.state.lock().unwrap();
                        state
                            .active_rooms
                            .get(&20)
                            .is_some_and(|entry| !entry.waiters.is_empty())
                    },
                );
            } else {
                manager.request_shutdown();
                if case == ShutdownCase::Repeated {
                    manager.request_shutdown();
                    manager.request_shutdown();
                }
            }

            let signals: Vec<_> = {
                let state = manager.shared.state.lock().unwrap();
                state
                    .active_rooms
                    .values()
                    .map(|entry| {
                        (
                            entry.room_id,
                            entry.state,
                            entry.start_gate_tx.is_none(),
                            entry.running.load(Ordering::Acquire),
                            entry.stop_reason.load(Ordering::Acquire),
                        )
                    })
                    .collect()
            };
            assert_eq!(signals.len(), held.len() + usize::from(pending.is_some()));
            for (id, state, gate_released, running, reason) in signals {
                assert_eq!(state, RoomLifecycleState::Stopping);
                assert!(
                    gate_released && !running,
                    "{case:?}: generation {id} not signaled"
                );
                assert_eq!(
                    reason,
                    if case == ShutdownCase::AlreadyStopping && id == 10 {
                        STOP_OPERATOR_DESTROY
                    } else {
                        STOP_SERVER_SHUTDOWN
                    }
                );
            }

            let identities: Vec<_> = held
                .iter()
                .map(|(room, _, _)| (room.room_id, room.match_seq))
                .collect();
            let mut counters = Vec::new();
            for (room, release, joins) in held {
                release.send(()).expect("unblock published worker");
                counters.push((room.room_id, joins));
            }
            if let Some((release, result, creator, joins, replay, telemetry)) = pending {
                release.send(()).expect("unblock unpublished worker");
                assert!(matches!(
                    result.recv_timeout(Duration::from_secs(5)).unwrap(),
                    Err(RoomError::Cancelled)
                ));
                creator.join().unwrap();
                counters.push((20, joins));
                assert!(
                    !replay.exists() && !telemetry.exists(),
                    "cancelled capture rolled back"
                );
            }
            let destroy_outcome = destroyer.map(|(id, result, caller)| {
                let outcome = result
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                caller.join().unwrap();
                assert_eq!(outcome.room_id, id);
                outcome
            });

            manager.finish_shutdown();
            let (trace, final_state) = {
                let mut state = manager.shared.state.lock().unwrap();
                let trace = state.global_stop_trace.take();
                let state_after = (
                    state.admission_open,
                    state.in_flight_spawns,
                    state.active_rooms.len(),
                    state.shutdown_completed,
                );
                (trace, state_after)
            };
            let trace = trace.unwrap();
            assert!(!trace.overflowed, "{case:?}: observation capacity exceeded");
            for sample in &trace.observations {
                assert!(
                    !sample.admission_open,
                    "{case:?}: admission still open before worker signal: {sample:?}"
                );
                assert_eq!(
                    sample.route_count, 0,
                    "{case:?}: routes still present before worker signal: {sample:?}"
                );
                assert_eq!(
                    sample.default_generation, None,
                    "{case:?}: default generation still present before worker signal: {sample:?}"
                );
                assert_eq!(sample.emergency, case == ShutdownCase::Emergency);
            }
            let observed: BTreeMap<_, _> = trace
                .observations
                .iter()
                .map(|sample| (sample.generation, sample.previous_state))
                .collect();
            assert_eq!(
                trace.observations.len(),
                observed.len(),
                "{case:?}: duplicate first stop"
            );
            assert_eq!(
                observed, expected,
                "{case:?}: first-stop observations do not match eligible generations"
            );
            assert_eq!(final_state, (false, 0, 0, true));
            {
                let routes = manager.shared.routing_table.read().unwrap();
                let final_routes = (routes.route_count(), routes.default_generation());
                drop(routes);
                assert_eq!(final_routes, (0, None));
            }
            assert!(manager.reaper_handle.lock().unwrap().is_none());
            assert!(manager.demux_handle.lock().unwrap().is_none());
            let history = manager.finished_history();
            if let Some(outcome) = destroy_outcome {
                assert!(history.contains(&outcome));
            }
            let mut collected: Vec<_> = history.iter().map(|o| (o.room_id, o.match_seq)).collect();
            collected.sort_unstable();
            assert_eq!(collected, identities);
            for outcome in &history {
                assert_eq!(outcome.ticks_executed, Some(0));
                assert!(outcome.final_tick.is_none() && !outcome.has_error);
                let reason = if case == ShutdownCase::AlreadyStopping && outcome.room_id == 10 {
                    TerminationReason::OperatorDestroy
                } else {
                    TerminationReason::ServerShutdown
                };
                assert_eq!(outcome.reason, reason);
            }
            let joins: Vec<_> = counters
                .iter()
                .map(|(id, count)| (*id, count.load(Ordering::Acquire)))
                .collect();
            assert!(joins.iter().all(|&(_, count)| count == 1));
            assert_eq!(manager.is_reaper_failed(), case == ShutdownCase::Emergency);
            assert_eq!(
                manager.should_exit_nonzero(),
                case == ShutdownCase::Emergency
            );
            assert!(!manager.has_capture_or_fatal_error() && !manager.has_audit_error());
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                2 * identities.len()
            );
            let outcomes: Vec<_> = history
                .iter()
                .map(|o| ((o.room_id, o.match_seq), o.reason.label(), o.ticks_executed))
                .collect();
            eprintln!(
                "R6-01 {case:?}: initial={before:?} expected={expected:?} samples={:?} joins={joins:?} outcomes={outcomes:?} final={final_state:?}",
                trace.observations
            );
        });
    }

    #[test]
    fn test_r6_01_two_published() {
        verify_shutdown_order(ShutdownCase::TwoPublished);
    }

    #[test]
    fn test_r6_01_pending_start() {
        verify_shutdown_order(ShutdownCase::PendingStart);
    }

    #[test]
    fn test_r6_01_switched_alias() {
        verify_shutdown_order(ShutdownCase::SwitchedAlias);
    }

    #[test]
    fn test_r6_01_already_stopping() {
        verify_shutdown_order(ShutdownCase::AlreadyStopping);
    }

    #[test]
    fn test_r6_01_repeated() {
        verify_shutdown_order(ShutdownCase::Repeated);
    }

    #[test]
    fn test_r6_01_emergency() {
        verify_shutdown_order(ShutdownCase::Emergency);
    }

    #[test]
    fn test_r6_01_empty() {
        verify_shutdown_order(ShutdownCase::Empty);
    }
}
