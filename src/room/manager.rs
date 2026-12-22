use crate::game_loop::tick::{
    DEFAULT_MAX_PACKETS_PER_TICK, GameLoop, PongSender, STOP_OPERATOR_DESTROY,
    STOP_SERVER_SHUTDOWN,
};
use crate::network::edge::{
    DEFAULT_ROOM_QUEUE_CAPACITY, EdgeMetrics, EdgeMetricsSnapshot, IpRateLimiter,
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
        if self.room_queue_capacity == 0 {
            return Err("room_queue_capacity must be at least 1".to_string());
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
    pub before_tick: Option<RoomBeforeTickCallback>,
    pub step_clock_factory: Option<RoomStepClockFactory>,
    pub telemetry_fault_hook_factory: Option<Arc<dyn Fn() -> TelemetryFaultHook + Send + Sync>>,
    pub csv_fault_hook_factory: Option<Arc<dyn Fn() -> CsvFaultHook + Send + Sync>>,
    pub pong_sender: Option<Arc<dyn PongSender>>,
    pub join_counter: Option<Arc<AtomicUsize>>,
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
    RegisterWorker {
        room_id: u64,
        match_seq: u64,
        handle: JoinHandle<()>,
        join_counter: Option<Arc<AtomicUsize>>,
        registered_ack: Sender<()>,
    },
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
    state: Mutex<ManagerState>,
    state_cv: Condvar,
    reaper_tx: Sender<ReaperMsg>,
}

impl SharedManager {
    fn latch_global_error(&self) {
        self.has_capture_or_fatal_error
            .store(true, Ordering::Release);
    }

    /// Serializes reaper failure strictly under `state -> routing_table` (R3-01 Option B):
    /// - Sets `reaper_failed` independently of `has_capture_or_fatal_error` / `has_audit_error`.
    /// - Closes admission permanently.
    /// - Withdraws all routes and default alias BEFORE signalling active/starting workers.
    /// - Cancels pending start gates and wakes waiters/coordinator.
    fn enter_reaper_failure_mode(&self) {
        self.reaper_failed.store(true, Ordering::Release);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.admission_open = false;
        {
            let mut rt = self.routing_table.write().unwrap_or_else(|e| e.into_inner());
            rt.clear_all();
        }
        for entry in st.active_rooms.values_mut() {
            if matches!(
                entry.state,
                RoomLifecycleState::Starting | RoomLifecycleState::Running
            ) {
                entry.state = RoomLifecycleState::Stopping;
                entry.metrics.set_lifecycle_state(RoomLifecycleState::Stopping);
                if let Some(gate_tx) = entry.start_gate_tx.take() {
                    let _ = gate_tx.send(StartGateDecision::Cancel);
                }
                entry
                    .stop_reason
                    .compare_exchange(
                        0,
                        STOP_SERVER_SHUTDOWN,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .ok();
                entry.running.store(false, Ordering::Release);
            }
        }
        self.state_cv.notify_all();
    }

    fn latch_audit_error(&self) {
        self.has_audit_error.store(true, Ordering::Release);
    }

    fn withdraw_route(&self, room_id: u64, match_seq: u64) {
        let mut guard = self.routing_table.write().unwrap_or_else(|e| e.into_inner());
        guard.remove_route_if_match(room_id, match_seq);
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
        if matches!(
            entry.state,
            RoomLifecycleState::Starting | RoomLifecycleState::Running
        ) {
            entry.state = RoomLifecycleState::Stopping;
            entry.metrics.set_lifecycle_state(RoomLifecycleState::Stopping);
            if let Some(gate_tx) = entry.start_gate_tx.take() {
                let _ = gate_tx.send(StartGateDecision::Cancel);
            }
            if stop_code != 0 {
                entry
                    .stop_reason
                    .compare_exchange(0, stop_code, Ordering::AcqRel, Ordering::Acquire)
                    .ok();
            }
            entry.running.store(false, Ordering::Release);
        }
        // Always ensure route & matching alias are withdrawn before releasing `state` lock,
        // even if another caller entered `Stopping` first (R-06).
        {
            let mut rt = self.routing_table.write().unwrap_or_else(|e| e.into_inner());
            rt.remove_route_if_match(room_id, match_seq);
        }
        self.state_cv.notify_all();
    }

    fn finalize_joined_worker(
        &self,
        room_id: u64,
        match_seq: u64,
        completion: Option<RoomCompletion>,
        panicked: bool,
    ) {
        // Ensure route & matching alias are gone even on silent panic without WorkerStopping.
        self.withdraw_route(room_id, match_seq);

        let (outcome_opt, waiters) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let should_remove = st
                .active_rooms
                .get(&room_id)
                .is_some_and(|e| e.match_seq == match_seq);
            if !should_remove {
                return;
            }
            let entry = st
                .active_rooms
                .remove(&room_id)
                .expect("verified matching room entry");
            entry.metrics.set_lifecycle_state(RoomLifecycleState::Finished);

            if !entry.published {
                // Unpublished start rollback: no RoomOutcome, no global failure latch.
                self.state_cv.notify_all();
                (None, entry.waiters)
            } else {
                let finished_at_utc_ms = now_utc_ms();
                let outcome = match completion {
                    Some(comp) if !panicked => {
                        let o = comp.outcome;
                        RoomOutcome {
                            server_run_id: self.server_run_id.clone(),
                            match_seq,
                            room_id,
                            map_name: entry.map_name,
                            started_at_utc_ms: entry.started_at_utc_ms,
                            finished_at_utc_ms,
                            reason: o.reason,
                            ticks_executed: Some(o.ticks_executed),
                            final_tick: o.final_tick,
                            no_verifiable_ticks: Some(o.no_verifiable_ticks),
                            capture: o.capture,
                            has_error: o.has_error,
                        }
                    }
                    _ => {
                        // Worker panicked after publication without delivering a valid completion.
                        let known_capture_failed =
                            entry.metrics.capture_failed.load(Ordering::Acquire);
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
                            map_name: entry.map_name,
                            started_at_utc_ms: entry.started_at_utc_ms,
                            finished_at_utc_ms,
                            reason: TerminationReason::FatalError {
                                stage: FatalStage::WorkerPanic,
                                failed_tick: None,
                                cause: "room worker thread panicked unexpectedly".to_string(),
                            },
                            ticks_executed: None,
                            final_tick: None,
                            no_verifiable_ticks: None,
                            capture,
                            has_error: true,
                        }
                    }
                };

                if outcome.has_error {
                    self.latch_global_error();
                }
                if st.finished_history.len() >= MAX_FINISHED_HISTORY {
                    st.finished_history.pop_front();
                }
                st.finished_history.push_back(outcome.clone());
                self.state_cv.notify_all();
                (Some(outcome), entry.waiters)
            }
        };

        // Audit persistence, logging, and waiter wakeup strictly outside locks (R-08 / R2-03 Option B).
        // Latch audit error FIRST before attempting direct stderr diagnostic so a failed stderr
        // write can never mask the audit failure.
        if let Some(ref outcome) = outcome_opt
            && let Err(cause) = (self.audit_sink)(outcome)
        {
            self.latch_audit_error();
            emit_audit_failure_stderr(outcome, &cause);
        }
        for waiter in waiters {
            let _ = waiter.send(outcome_opt.clone());
        }
    }
}

struct TrackedWorker {
    room_id: u64,
    match_seq: u64,
    handle: JoinHandle<()>,
    join_counter: Option<Arc<AtomicUsize>>,
    completion: Option<RoomCompletion>,
}

struct ReaperState {
    workers: BTreeMap<(u64, u64), TrackedWorker>,
    shutting_down: bool,
}

impl ReaperState {
    fn apply_msg(&mut self, shared: &SharedManager, msg: ReaperMsg, allow_panic_hook: bool) {
        match msg {
            ReaperMsg::RegisterWorker {
                room_id,
                match_seq,
                handle,
                join_counter,
                registered_ack,
            } => {
                self.workers.insert(
                    (room_id, match_seq),
                    TrackedWorker {
                        room_id,
                        match_seq,
                        handle,
                        join_counter,
                        completion: None,
                    },
                );
                let _ = registered_ack.send(());
            }
            ReaperMsg::WorkerStopping { room_id, match_seq } => {
                if self.workers.contains_key(&(room_id, match_seq)) {
                    shared.transition_stopping(room_id, match_seq, 0);
                }
            }
            ReaperMsg::WorkerCompleted(comp) => {
                let key = (comp.room_id, comp.match_seq);
                if let Some(w) = self.workers.get_mut(&key)
                    && w.completion.is_none()
                {
                    w.completion = Some(*comp);
                }
            }
            ReaperMsg::Shutdown => {
                self.shutting_down = true;
            }
            ReaperMsg::PanicForTest => {
                if allow_panic_hook {
                    panic!("injected reaper panic for R3-01 test");
                }
            }
        }
    }

    fn collect_finished(&mut self, shared: &SharedManager, rx: &Receiver<ReaperMsg>) {
        let finished_keys: Vec<(u64, u64)> = self
            .workers
            .iter()
            .filter(|(_, w)| w.handle.is_finished())
            .map(|(k, _)| *k)
            .collect();

        for key in finished_keys {
            if let Some(mut worker) = self.workers.remove(&key) {
                let panicked = worker.handle.join().is_err();
                if let Some(ref counter) = worker.join_counter {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                // Drain buffered messages for happens-before visibility of WorkerCompleted,
                // including any completion arriving for `key` itself right after join.
                while let Ok(msg) = rx.try_recv() {
                    if let ReaperMsg::WorkerCompleted(comp) = msg {
                        let ckey = (comp.room_id, comp.match_seq);
                        if ckey == key {
                            if worker.completion.is_none() {
                                worker.completion = Some(*comp);
                            }
                        } else if let Some(other) = self.workers.get_mut(&ckey)
                            && other.completion.is_none()
                        {
                            other.completion = Some(*comp);
                        }
                    } else {
                        self.apply_msg(shared, msg, false);
                    }
                }
                shared.finalize_joined_worker(
                    worker.room_id,
                    worker.match_seq,
                    worker.completion,
                    panicked,
                );
            }
        }
    }
}

struct ReaperPanicGuard {
    shared: Arc<SharedManager>,
    completed_cleanly: bool,
}

impl Drop for ReaperPanicGuard {
    fn drop(&mut self) {
        if !self.completed_cleanly {
            self.shared.enter_reaper_failure_mode();
            // Wake any remaining waiters with `None` without fabricating fake `RoomOutcome`s.
            let waiters_to_wake: Vec<Sender<Option<RoomOutcome>>> = {
                let mut st = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut all = Vec::new();
                for entry in st.active_rooms.values_mut() {
                    all.append(&mut entry.waiters);
                }
                self.shared.state_cv.notify_all();
                all
            };
            for waiter in waiters_to_wake {
                let _ = waiter.send(None);
            }
        }
    }
}

fn run_reaper_thread(shared: Arc<SharedManager>, rx: Receiver<ReaperMsg>) {
    let mut panic_guard = ReaperPanicGuard {
        shared: Arc::clone(&shared),
        completed_cleanly: false,
    };
    // R3-01 Option B: Keep ALL worker handles, pending registrations, and shutdown state
    // outside `catch_unwind`. `AssertUnwindSafe` invariant: `ReaperState` owns only `JoinHandle`,
    // `Option<RoomCompletion>`, `Option<Arc<AtomicUsize>>`, and `bool`; handles are moved out only
    // immediately before `join()` and never joined twice; no manager/routing lock is held here.
    let mut state = ReaperState {
        workers: BTreeMap::new(),
        shutting_down: false,
    };

    let normal_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            match rx.recv_timeout(Duration::from_millis(REAPER_POLL_INTERVAL_MS)) {
                Ok(msg) => state.apply_msg(&shared, msg, true),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    state.shutting_down = true;
                }
            }
            state.collect_finished(&shared, &rx);
            if state.shutting_down && state.workers.is_empty() {
                break;
            }
        }
    }));

    if normal_res.is_err() {
        // Switch exclusively to emergency collection on the SAME reaper thread.
        // Never restart normal operation; close admission, withdraw routes/alias, cancel starts.
        shared.enter_reaper_failure_mode();
        while !(state.shutting_down && state.workers.is_empty()) {
            match rx.recv_timeout(Duration::from_millis(REAPER_POLL_INTERVAL_MS)) {
                Ok(msg) => state.apply_msg(&shared, msg, false),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    state.shutting_down = true;
                }
            }
            state.collect_finished(&shared, &rx);
        }
        // Any remaining waiters after all spawned workers were joined receive `None`.
        let waiters_to_wake: Vec<Sender<Option<RoomOutcome>>> = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut all = Vec::new();
            for entry in st.active_rooms.values_mut() {
                all.append(&mut entry.waiters);
            }
            shared.state_cv.notify_all();
            all
        };
        for waiter in waiters_to_wake {
            let _ = waiter.send(None);
        }
    }

    panic_guard.completed_cleanly = true;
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
        mut config: RoomManagerConfig,
        audit_sink: AuditSink,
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
        let demux_handle = {
            let sock = Arc::clone(&socket);
            let rt = Arc::clone(&routing_table);
            let em = Arc::clone(&edge_metrics);
            let run = Arc::clone(&demux_running);
            thread::Builder::new()
                .name("loci-demux".to_string())
                .spawn(move || run_demux_server(sock, rt, em, rate_limiter, run))
                .map_err(|e| format!("Failed to spawn demux thread: {e}"))?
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

        let (access_token, generated_invite_token) = if let Some(ref raw) = spec.access_token {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(RoomError::InvalidConfig(
                    "access_token must not be empty or whitespace-only".to_string(),
                ));
            }
            (Some(trimmed.to_string()), None)
        } else if spec.generate_access_token || cfg.playtest {
            let tok = Instance::generate_random_access_token();
            (Some(tok.clone()), Some(tok))
        } else {
            (None, None)
        };

        if cfg.playtest && spec.set_default && access_token.is_none() {
            return Err(RoomError::PlaytestPolicyViolation(
                "default-room in --playtest requires a room access token".to_string(),
            ));
        }

        let map_name = if spec.map_name.trim().is_empty() {
            "default_arena".to_string()
        } else {
            spec.map_name.trim().to_string()
        };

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

            st.in_flight_spawns += 1;
            st.active_rooms.insert(
                room_id,
                RoomEntry {
                    room_id,
                    match_seq,
                    map_name: map_name.clone(),
                    tick_rate,
                    max_players,
                    has_access_token: access_token.is_some(),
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

        let (intent_tx, intent_rx) = mpsc::sync_channel(cfg.room_queue_capacity);
        let (init_release_tx, init_release_rx) = mpsc::channel::<()>();
        let (init_ack_tx, init_ack_rx) = mpsc::channel::<(InitAck, Option<String>, Option<String>, Option<String>)>();

        let test_hooks = spec.test_hooks.clone().unwrap_or_default();
        let join_counter = test_hooks.join_counter.clone();

        // Spawn worker (or simulate spawn failure via test hook).
        let spawn_result = if test_hooks.fail_spawn {
            Err(std::io::Error::other("injected spawn failure"))
        } else {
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

            thread::Builder::new()
                .name(format!("loci-room-{room_id}-gen-{match_seq}"))
                .spawn(move || {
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
                    let mut instance = Instance::new(
                        room_id,
                        tick_rate,
                        cfg_worker.client_timeout_secs,
                        seed,
                    );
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
                    let explicit_script = script_path_worker.as_ref().or(cfg_worker.script_path.as_ref());
                    let resolved_script_path = explicit_script
                        .cloned()
                        .unwrap_or_else(|| format!("{}/{}/main.lua", cfg_worker.scripts_dir, map_worker));
                    let script_exists = std::path::Path::new(&resolved_script_path).exists();
                    let (script_hash, script_payload) = if explicit_script.is_some() || script_exists {
                        let payload = match Instance::prepare_script_payload_from_file(&resolved_script_path) {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = init_ack_tx.send((InitAck::Err(format!("Failed to prepare script '{}': {e}", resolved_script_path)), None, None, None));
                                return;
                            }
                        };
                        if let Err(e) = instance.load_script(&payload) {
                            let _ = init_ack_tx.send((InitAck::Err(format!("Failed to load script '{}': {e}", resolved_script_path)), None, None, None));
                            return;
                        }
                        (instance.script_hash.clone(), instance.script_payload.clone())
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
                    if let Some(ref cb) = hooks_worker.after_tick_hash {
                        let cb_clone = Arc::clone(cb);
                        game_loop = game_loop.with_after_tick_hash_callback(Arc::new(
                            move |tick, hash| cb_clone(room_id, tick, hash),
                        ));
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
                                InitAck::Err(format!("Failed to reserve replay path '{}': {e}", explicit_replay.display())),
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
                                    InitAck::Err(format!("Failed to reserve telemetry path '{}': {e}", tel_path.display())),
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
                                InitAck::Err(format!("Failed to reserve replay path '{}': {e}", replay_path.display())),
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
                                    InitAck::Err(format!("Failed to reserve telemetry path '{}': {e}", tel_path.display())),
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
                                    InitAck::Err(format!("Failed to reserve CSV path '{}': {e}", csv_path.display())),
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
                        .send((
                            InitAck::Ok,
                            replay_path_str,
                            tel_path_str,
                            csv_path_str,
                        ))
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
                    let _ = shared_worker.reaper_tx.send(ReaperMsg::WorkerCompleted(Box::new(RoomCompletion {
                        room_id,
                        match_seq,
                        outcome,
                    })));
                })
        };

        let worker_handle = match spawn_result {
            Ok(h) => h,
            Err(e) => {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.in_flight_spawns = st.in_flight_spawns.saturating_sub(1);
                st.active_rooms.remove(&room_id);
                self.shared.state_cv.notify_all();
                return Err(RoomError::SpawnFailed(e.to_string()));
            }
        };

        // Register JoinHandle with dedicated reaper BEFORE releasing worker initialization (R3-01).
        let (reg_ack_tx, reg_ack_rx) = mpsc::channel();
        let send_res = self.shared.reaper_tx.send(ReaperMsg::RegisterWorker {
            room_id,
            match_seq,
            handle: worker_handle,
            join_counter,
            registered_ack: reg_ack_tx,
        });
        let reg_ok = send_res.is_ok() && reg_ack_rx.recv().is_ok();

        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.in_flight_spawns = st.in_flight_spawns.saturating_sub(1);
            if !reg_ok || self.shared.reaper_failed.load(Ordering::Acquire) {
                if let Some(entry) = st.active_rooms.get_mut(&room_id)
                    && entry.match_seq == match_seq
                    && let Some(gate_tx) = entry.start_gate_tx.take()
                {
                    let _ = gate_tx.send(StartGateDecision::Cancel);
                }
                self.shared.state_cv.notify_all();
                drop(init_release_tx);
                return Err(RoomError::ReaperUnavailable);
            }
            self.shared.state_cv.notify_all();
        }

        // Release worker to initialize VM, script bundle, and capture files.
        if init_release_tx.send(()).is_err() {
            return Err(RoomError::InitFailed(
                "room worker exited before initialization release".to_string(),
            ));
        }

        let (ack, replay_path, telemetry_path, csv_path) = match init_ack_rx.recv() {
            Ok(res) => res,
            Err(_) => {
                // Worker exited/panicked before sending InitAck. Wait for reaper rollback.
                let _ = rollback_wait_rx.recv();
                return Err(RoomError::InitFailed(
                    "room worker exited before initialization completed".to_string(),
                ));
            }
        };

        match ack {
            InitAck::Ok => {}
            InitAck::Cancelled => {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                let _ = rollback_wait_rx.recv();
                return Err(RoomError::Cancelled);
            }
            InitAck::Err(err_msg) => {
                let _ = start_gate_tx.send(StartGateDecision::Cancel);
                let _ = rollback_wait_rx.recv();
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
            let _ = rollback_wait_rx.recv();
            return Err(RoomError::Cancelled);
        }

        Ok(CreatedRoom {
            room_id,
            match_seq,
            map_name,
            tick_rate,
            max_players,
            is_default: spec.set_default,
            has_access_token: access_token.is_some(),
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
            if self.shared.reaper_failed.load(Ordering::Acquire) {
                return Err(RoomError::ReaperUnavailable);
            }
            let (tx, rx) = mpsc::channel();
            entry.waiters.push(tx);
            (entry.match_seq, rx)
        };

        self.shared
            .transition_stopping(room_id, match_seq, STOP_OPERATOR_DESTROY);

        match wait_rx.recv() {
            Ok(Some(outcome)) => Ok(outcome),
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
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.admission_open = false;
            {
                let mut rt = self
                    .shared
                    .routing_table
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                rt.clear_all();
            }
            for entry in st.active_rooms.values_mut() {
                if matches!(
                    entry.state,
                    RoomLifecycleState::Starting | RoomLifecycleState::Running
                ) {
                    entry.state = RoomLifecycleState::Stopping;
                    entry.metrics.set_lifecycle_state(RoomLifecycleState::Stopping);
                    if let Some(gate_tx) = entry.start_gate_tx.take() {
                        let _ = gate_tx.send(StartGateDecision::Cancel);
                    }
                    entry
                        .stop_reason
                        .compare_exchange(
                            0,
                            STOP_SERVER_SHUTDOWN,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .ok();
                    entry.running.store(false, Ordering::Release);
                }
            }
            self.shared.state_cv.notify_all();
        }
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

        // Wait for any in-flight spawn threads to hand their handles to the reaper.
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
            self.shared.enter_reaper_failure_mode();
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
}
