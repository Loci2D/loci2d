use super::entity::{Entity, EntityType};
use super::physics::{ColliderShape, MapBounds, StaticObstacle, TriggerEvent};
use super::session::{ClientSession, SessionState};
use crate::config::DEFAULT_SESSION_GRACE_PERIOD_SECS;
use crate::network::InboundClientPacket;
use crate::network::packets::client_intent::Intent;
use crate::network::packets::{
    ActionBroadcast, ClientIntent, EntityState, EntityType as ProtoEntityType,
    MAX_OBSTACLE_SYNC_DATAGRAM_BYTES, MatchLifecycleState, ObstacleShape, ObstacleSyncChunk,
    Pong, Property, ReplayIntentEntry, ServerResponse, StaticObstacleState, WorldState,
    chunk_static_obstacles, validate_single_obstacle_budget,
};
use crate::scripting::{CommandBuffer, ScriptEngine};
use fixed::types::I16F16;
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::BuildHasher;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

// Re-export Vector2 from network and DeterministicVector2 from fixed_point
pub use super::fixed_point::DeterministicVector2;
pub use crate::network::packets::Vector2;

pub const SCHEMA_VERSION: u32 = 1;

static GLOBAL_SESSION_EPOCH: AtomicU32 = AtomicU32::new(1);

fn allocate_session_epoch() -> u32 {
    loop {
        let val = GLOBAL_SESSION_EPOCH.fetch_add(1, Ordering::Relaxed);
        if val != 0 {
            return val;
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    diff == 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinResult {
    Joined {
        entity_id: u64,
        session_token: String,
    },
    Resumed {
        entity_id: u64,
        session_token: String,
    },
}

impl JoinResult {
    pub fn entity_id(&self) -> u64 {
        match self {
            JoinResult::Joined { entity_id, .. } | JoinResult::Resumed { entity_id, .. } => {
                *entity_id
            }
        }
    }

    pub fn session_token(&self) -> &str {
        match self {
            JoinResult::Joined { session_token, .. }
            | JoinResult::Resumed { session_token, .. } => session_token,
        }
    }

    pub fn is_resume(&self) -> bool {
        matches!(self, JoinResult::Resumed { .. })
    }
}

fn current_utc_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinError {
    AddressOccupied,
    RoomFull { max_players: usize },
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinError::AddressOccupied => {
                write!(f, "Target address is already bound to another active session")
            }
            JoinError::RoomFull { max_players } => {
                write!(f, "Room is full (max_players={max_players})")
            }
        }
    }
}

impl std::error::Error for JoinError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionScope {
    Unbound,
    SessionBound { room_id: u64, session_epoch: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEpochEndReason {
    Rebind,
    ResumeReplace,
    Disconnect,
    Timeout,
    GraceExpired,
    MatchEnded,
    RoomDestroyed,
    FatalError,
    ServerShutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTelemetryEvent {
    EpochOpened {
        session_id: u64,
        session_epoch: u32,
        entity_id: u64,
        at_utc_ms: u64,
    },
    EpochClosed {
        session_id: u64,
        session_epoch: u32,
        reason: SessionEpochEndReason,
        at_utc_ms: u64,
    },
    MovementReceived {
        session_id: u64,
        session_epoch: u32,
    },
    StaleMovementDropped {
        session_id: u64,
        session_epoch: u32,
    },
    DuplicateMovementDropped {
        session_id: u64,
        session_epoch: u32,
    },
    RttReported {
        session_id: u64,
        session_epoch: u32,
        rtt_us: u32,
    },
    PongQueued {
        session_id: u64,
        session_epoch: u32,
    },
}

#[derive(Debug, Clone)]
pub struct PendingPong {
    pub addr: SocketAddr,
    pub session_id: u64,
    pub session_epoch: u32,
    pub pong: Pong,
    pub received_at: Instant,
}

#[derive(Debug, Clone)]
pub enum ApplyIntentResult {
    Ok(Option<ReplayIntentEntry>),
    Rejected {
        reason: String,
        replay_entry: Option<ReplayIntentEntry>,
        scope: RejectionScope,
    },
    FatalError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayEntryError {
    Format(String),
    Execution(String),
}

impl std::fmt::Display for ReplayEntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayEntryError::Format(msg) => write!(f, "{msg}"),
            ReplayEntryError::Execution(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ReplayEntryError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchState {
    Paused,
    Running,
    Ended { winner_data: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTimer {
    pub timer_id: String,
    pub remaining_ticks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BroadcastTarget {
    pub addr: SocketAddr,
    pub ack_movement_sequence_id: u64,
    pub session_epoch: u32,
    pub versioned_obstacles: bool,
    pub delta_state: bool,
    pub last_acked_snapshot_tick: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetworkDiagnosticsSnapshot {
    pub movement_intents_received: u64,
    pub stale_movement_dropped: u64,
    pub duplicate_movement_dropped: u64,
}

/// Non-canonical per-instance network diagnostics counters (excluded from
/// deterministic state hashing and replay verification).
#[derive(Debug, Default)]
pub struct NetworkDiagnostics {
    pub movement_intents_received: std::sync::atomic::AtomicU64,
    pub stale_movement_dropped: std::sync::atomic::AtomicU64,
    pub duplicate_movement_dropped: std::sync::atomic::AtomicU64,
}

impl NetworkDiagnostics {
    pub fn snapshot(&self) -> NetworkDiagnosticsSnapshot {
        use std::sync::atomic::Ordering;
        NetworkDiagnosticsSnapshot {
            movement_intents_received: self.movement_intents_received.load(Ordering::Relaxed),
            stale_movement_dropped: self.stale_movement_dropped.load(Ordering::Relaxed),
            duplicate_movement_dropped: self.duplicate_movement_dropped.load(Ordering::Relaxed),
        }
    }
}

// [2026-08-08] Allowed dead_code: fields like id and tick_rate are essential metadata for multi-room management (Phase 5).
#[allow(dead_code)]
#[derive(Debug)]
pub struct Instance {
    pub id: u64,
    pub entities: BTreeMap<u64, Entity>,
    pub sessions: BTreeMap<SocketAddr, ClientSession>,
    pub entity_to_addr: BTreeMap<u64, SocketAddr>,
    pub tokens: BTreeMap<String, u64>,
    pub disconnected_sessions: BTreeMap<u64, ClientSession>,
    pub tick_rate: u32, // ticks per second
    pub client_timeout_secs: u64,
    pub grace_period_secs: u64,
    // Phase 5 Additions:
    pub map_bounds: MapBounds,
    pub static_obstacles: BTreeMap<u64, StaticObstacle>,
    pub active_trigger_overlaps: BTreeSet<(u64, u64)>,
    pub previous_trigger_overlaps: BTreeSet<(u64, u64)>,
    pub trigger_events: Vec<TriggerEvent>,
    pub active_solid_collisions: BTreeSet<(u64, u64)>,
    pub active_dynamic_collisions: BTreeSet<(u64, u64)>,
    pub logging_enabled: bool,
    pub(crate) simulation_buffers: super::simulation::SimulationBuffers,
    // Phase 6 Additions:
    pub script_engine: ScriptEngine,
    pub script_hash: String,
    pub script_payload: String,
    pub globals: BTreeMap<String, String>,
    pub state: MatchState,
    pub active_timers: BTreeMap<String, ActiveTimer>,
    // Phase 6.5.3-1 Additions: Transient action broadcasts for clients
    pub(crate) tick_actions: Vec<ActionBroadcast>,
    pending_responses: Vec<(SocketAddr, u32, ServerResponse)>,
    // Phase 7 (ADR-0022): Non-canonical obstacle sync versioning, delta tracking, epoch & access control
    pub obstacles_version: u32,
    pending_obstacle_chunks: Vec<(SocketAddr, u32, ObstacleSyncChunk)>,
    pending_pongs: Vec<PendingPong>,
    pending_session_events: Vec<SessionTelemetryEvent>,
    pub(crate) active_tick: u64,
    last_simulated_tick: Option<u64>,
    global_changed_tick: BTreeMap<String, u64>,
    access_token: Option<String>,
    max_players: Option<usize>,
    network_diagnostics: std::sync::Arc<NetworkDiagnostics>,
    // NOTE: Cell<u64> is intentionally not PartialEq-comparable. Instance equality
    // must be established via canonical_hash(), not structural comparison.
    // TODO(Phase 7+): If Instance is ever moved to a multi-threaded runtime,
    // replace Cell<u64> with AtomicU64 for Send + Sync compliance.
    next_entity_id: std::cell::Cell<u64>,
    next_obstacle_id: std::cell::Cell<u64>,
    next_session_id: u64,
}

/// Outcome of a single live timeout sweep, pairing ordered replay entries with whether
/// any grace-period transition actually mutated entity velocity or navigation (ADR-0024, P1.2).
#[derive(Debug, Clone, Default)]
pub struct TimeoutSweepOutcome {
    pub entries: Vec<ReplayIntentEntry>,
    pub grace_state_changed: bool,
}

struct CheckTimeoutsDetail {
    stopped_entity_ids: Vec<u64>,
    expired_entities: Vec<(u64, String)>,
    grace_state_changed: bool,
}

impl Instance {
    /// Allocates and returns a unique deterministic entity ID.
    pub fn allocate_entity_id(&self) -> u64 {
        let id = self.next_entity_id.get();
        self.next_entity_id.set(id + 1);
        id
    }

    /// Allocates and returns a unique deterministic static obstacle ID.
    pub fn allocate_obstacle_id(&self) -> u64 {
        let id = self.next_obstacle_id.get();
        self.next_obstacle_id.set(id + 1);
        id
    }

    pub fn new(id: u64, tick_rate: u32, client_timeout_secs: u64, seed: u64) -> Self {
        let grace_period_secs = if client_timeout_secs == 0 {
            0
        } else {
            DEFAULT_SESSION_GRACE_PERIOD_SECS
        };
        Self {
            id,
            entities: BTreeMap::new(),
            sessions: BTreeMap::new(),
            entity_to_addr: BTreeMap::new(),
            tokens: BTreeMap::new(),
            disconnected_sessions: BTreeMap::new(),
            tick_rate,
            client_timeout_secs,
            grace_period_secs,
            map_bounds: MapBounds::default_arena(),
            static_obstacles: BTreeMap::new(),
            active_trigger_overlaps: BTreeSet::new(),
            previous_trigger_overlaps: BTreeSet::new(),
            trigger_events: Vec::new(),
            active_solid_collisions: BTreeSet::new(),
            active_dynamic_collisions: BTreeSet::new(),
            logging_enabled: false,
            simulation_buffers: super::simulation::SimulationBuffers::default(),
            script_engine: ScriptEngine::new(seed).expect("Failed to initialize ScriptEngine"),
            script_hash: String::new(),
            script_payload: String::new(),
            globals: BTreeMap::new(),
            state: MatchState::Running,
            active_timers: BTreeMap::new(),
            tick_actions: Vec::new(),
            pending_responses: Vec::new(),
            obstacles_version: 0,
            pending_obstacle_chunks: Vec::new(),
            pending_pongs: Vec::new(),
            pending_session_events: Vec::new(),
            active_tick: 0,
            last_simulated_tick: None,
            global_changed_tick: BTreeMap::new(),
            access_token: None,
            max_players: None,
            network_diagnostics: std::sync::Arc::new(NetworkDiagnostics::default()),
            next_entity_id: std::cell::Cell::new(1),
            next_obstacle_id: std::cell::Cell::new(1),
            next_session_id: 1,
        }
    }

    pub fn set_grace_period_secs(&mut self, secs: u64) {
        self.grace_period_secs = secs;
    }

    pub fn with_grace_period_secs(mut self, secs: u64) -> Self {
        self.grace_period_secs = secs;
        self
    }

    pub fn try_with_access_token(mut self, token: impl Into<String>) -> Result<Self, String> {
        let token = token.into();
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Err("Room access_token must not be empty or whitespace-only".to_string());
        }
        self.access_token = Some(trimmed.to_string());
        Ok(self)
    }

    pub fn with_access_token(self, token: impl Into<String>) -> Self {
        self.try_with_access_token(token)
            .expect("access_token must not be empty or whitespace-only")
    }

    pub fn access_token(&self) -> Option<&str> {
        self.access_token.as_deref()
    }

    pub fn try_with_max_players(mut self, max_players: usize) -> Result<Self, String> {
        if max_players == 0 {
            return Err("Room max_players must be at least 1".to_string());
        }
        self.max_players = Some(max_players);
        Ok(self)
    }

    pub fn set_max_players(&mut self, max_players: Option<usize>) -> Result<(), String> {
        if max_players == Some(0) {
            return Err("Room max_players must be at least 1".to_string());
        }
        self.max_players = max_players;
        Ok(())
    }

    pub fn max_players(&self) -> Option<usize> {
        self.max_players
    }

    /// Returns total occupied player slots (active sessions plus sessions in grace period).
    pub fn occupied_player_slots(&self) -> usize {
        self.sessions.len() + self.disconnected_sessions.len()
    }

    /// Returns `(session_id, session_epoch)` pairs for all active and grace-period sessions.
    pub fn active_and_grace_epochs(&self) -> Vec<(u64, u32)> {
        self.sessions
            .values()
            .chain(self.disconnected_sessions.values())
            .map(|s| (s.session_id, s.session_epoch))
            .collect()
    }

    pub fn set_network_diagnostics_handle(
        &mut self,
        handle: std::sync::Arc<NetworkDiagnostics>,
    ) {
        self.network_diagnostics = handle;
    }

    /// Generates an unpredictable 16-hex-character invite code for server-controlled playtests.
    pub fn generate_random_access_token() -> String {
        let e1 = RandomState::new().hash_one(Instant::now());
        let e2 = RandomState::new().hash_one(allocate_session_epoch());
        let mut hasher = Sha256::new();
        hasher.update(e1.to_le_bytes());
        hasher.update(e2.to_le_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(16);
        for byte in &digest[..8] {
            hex.push_str(&format!("{:02x}", byte));
        }
        hex
    }

    pub(crate) fn set_active_tick(&mut self, tick: u64) {
        self.active_tick = tick;
    }

    pub(crate) fn finish_simulated_tick(&mut self, tick: u64) {
        self.last_simulated_tick = Some(tick);
        self.active_tick = tick.saturating_add(1);
    }

    pub fn set_entity_property(&mut self, entity_id: u64, key: String, value: String) -> bool {
        let Some(entity) = self.entities.get_mut(&entity_id) else {
            return false;
        };
        if entity.properties.get(&key) == Some(&value) {
            return false;
        }
        entity.property_changed_tick.insert(key.clone(), self.active_tick);
        entity.properties.insert(key, value);
        true
    }

    pub fn set_global(&mut self, key: String, value: String) -> bool {
        if self.globals.get(&key) == Some(&value) {
            return false;
        }
        self.global_changed_tick.insert(key.clone(), self.active_tick);
        self.globals.insert(key, value);
        true
    }

    pub fn drain_pending_responses(&mut self) -> Vec<(SocketAddr, u32, ServerResponse)> {
        std::mem::take(&mut self.pending_responses)
    }

    pub fn drain_pending_obstacle_chunks(&mut self) -> Vec<(SocketAddr, u32, ObstacleSyncChunk)> {
        std::mem::take(&mut self.pending_obstacle_chunks)
    }

    pub fn drain_pending_pongs(&mut self) -> Vec<PendingPong> {
        std::mem::take(&mut self.pending_pongs)
    }

    pub fn drain_pending_session_events(&mut self) -> Vec<SessionTelemetryEvent> {
        std::mem::take(&mut self.pending_session_events)
    }

    fn room_matches(&self, pkt_room_id: u64) -> bool {
        pkt_room_id == 0 || pkt_room_id == self.id
    }

    fn validate_and_touch_session_at(
        session: &mut ClientSession,
        pkt_epoch: u32,
        ack_snapshot_tick: u64,
        request_keyframe: bool,
        active_tick: u64,
        max_valid_ack: u64,
        now: Instant,
    ) -> bool {
        if pkt_epoch == 0 && (session.client_capabilities != 0 || session.seen_nonzero_epoch) {
            return false;
        }
        if pkt_epoch != 0 && pkt_epoch != session.session_epoch {
            return false;
        }
        if pkt_epoch != 0 {
            session.seen_nonzero_epoch = true;
        }
        session.refresh_activity_at(now);
        if session.supports_delta_state() {
            if request_keyframe {
                session.last_acked_snapshot_tick = 0;
                session.keyframe_floor_tick = active_tick;
            } else if ack_snapshot_tick > session.last_acked_snapshot_tick
                && ack_snapshot_tick >= session.keyframe_floor_tick
                && ack_snapshot_tick <= max_valid_ack
            {
                session.last_acked_snapshot_tick = ack_snapshot_tick;
            }
        }
        true
    }

    fn sanitize_intent_for_replay(
        mut intent: ClientIntent,
        authoritative_player_name: Option<&str>,
    ) -> ClientIntent {
        if let Some(Intent::Join(ref mut join_intent)) = intent.intent {
            if let Some(name) = authoritative_player_name {
                join_intent.player_name = name.to_string();
            }
            join_intent.session_token.clear();
            join_intent.access_token.clear();
            join_intent.client_capabilities = 0;
        }
        intent
    }

    fn bump_obstacles_version(&mut self) {
        self.obstacles_version = self.obstacles_version.wrapping_add(1).max(1);
    }

    pub fn network_diagnostics(&self) -> NetworkDiagnosticsSnapshot {
        self.network_diagnostics.snapshot()
    }

    pub fn network_diagnostics_handle(&self) -> std::sync::Arc<NetworkDiagnostics> {
        std::sync::Arc::clone(&self.network_diagnostics)
    }

    fn generate_session_token(&self, session_id: u64, entity_id: u64) -> String {
        let entropy = RandomState::new().hash_one((session_id, entity_id));
        let mut hasher = Sha256::new();
        hasher.update(self.id.to_le_bytes());
        hasher.update(session_id.to_le_bytes());
        hasher.update(entity_id.to_le_bytes());
        hasher.update(entropy.to_le_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            hex.push_str(&format!("{:02x}", byte));
        }
        hex
    }

    /// Computes the canonical lowercase hex SHA-256 digest of a script payload string.
    pub fn hash_script_payload(payload: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        let hash_bytes: [u8; 32] = hasher.finalize().into();
        hash_bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    /// Evaluates a Lua script content string inside the instance's script engine.
    pub fn load_script(&mut self, script_content: &str) -> Result<(), String> {
        self.script_engine.load_script(script_content)?;

        let mut cmd_buffer = CommandBuffer::new();
        self.script_engine
            .on_init(self, &mut cmd_buffer)
            .map_err(|e| e.to_string())?;
        cmd_buffer.flush_and_apply(self);

        self.script_hash = Self::hash_script_payload(script_content);
        self.script_payload = script_content.to_string();
        Ok(())
    }

    /// Prepares the exact normalized script content or deterministic JSON VFS bundle from disk
    /// without initializing Lua.
    pub fn prepare_script_payload_from_file<P: AsRef<Path>>(path: P) -> Result<String, String> {
        let path_ref = path.as_ref();

        // If path is a directory containing main.lua, or a main.lua file inside a map directory, bundle as VFS.
        let (map_dir, is_bundle) = if path_ref.is_dir() {
            (path_ref, true)
        } else if path_ref.file_name().and_then(|s| s.to_str()) == Some("main.lua") {
            (path_ref.parent().unwrap_or(Path::new("")), true)
        } else {
            (Path::new(""), false)
        };

        // Fallback if not a bundle or map_dir is empty or doesn't exist
        if !is_bundle || !map_dir.exists() || !map_dir.is_dir() {
            return std::fs::read_to_string(path_ref)
                .map_err(|e| format!("Failed to read script file '{}': {e}", path_ref.display()))
                .map(|content| content.replace("\r\n", "\n"));
        }

        const MAX_VFS_FILES: usize = 256;
        const MAX_VFS_TOTAL_BYTES: usize = 10 * 1024 * 1024; // 10 MB

        let mut vfs = std::collections::BTreeMap::new();
        let mut total_bytes = 0usize;

        // Helper closure to crawl directories
        fn crawl_dir(
            dir: &Path,
            base_dir: &Path,
            vfs: &mut std::collections::BTreeMap<String, String>,
            total_bytes: &mut usize,
        ) -> Result<(), String> {
            let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let file_type = entry.file_type().map_err(|e| e.to_string())?;
                if file_type.is_symlink() {
                    // Skip symlinks to prevent infinite recursion and directory escape
                    continue;
                }

                let path = entry.path();
                if file_type.is_dir() {
                    crawl_dir(&path, base_dir, vfs, total_bytes)?;
                } else if file_type.is_file() && path.extension().and_then(|s| s.to_str()) == Some("lua") {
                    if vfs.len() >= MAX_VFS_FILES {
                        return Err(format!("VFS exceeded maximum file limit of {} files", MAX_VFS_FILES));
                    }
                    let content = std::fs::read_to_string(&path)
                        .map_err(|e| e.to_string())?
                        .replace("\r\n", "\n");
                    *total_bytes += content.len();
                    if *total_bytes > MAX_VFS_TOTAL_BYTES {
                        return Err(format!("VFS exceeded maximum total payload size of {} bytes", MAX_VFS_TOTAL_BYTES));
                    }
                    let relative = path.strip_prefix(base_dir).map_err(|e| e.to_string())?;
                    // Convert backslashes to forward slashes for cross-platform consistency
                    let relative_str = relative.to_string_lossy().replace('\\', "/");
                    vfs.insert(relative_str, content);
                }
            }
            Ok(())
        }

        crawl_dir(map_dir, map_dir, &mut vfs, &mut total_bytes)?;

        if !vfs.contains_key("main.lua") {
            return Err(format!("'main.lua' not found in map directory '{}'", map_dir.display()));
        }

        serde_json::to_string(&vfs).map_err(|e| e.to_string())
    }

    /// Evaluates a Lua script file from the specified path inside the instance's script engine.
    /// It recursively bundles all `.lua` files in the parent directory of `path` (the map directory)
    /// into a JSON Virtual Filesystem (VFS) to support multi-file modules and replay self-containment.
    ///
    /// NOTE: Map directories must be dedicated exclusively to a single map; all `.lua` files and
    /// subdirectories within will be bundled into the map's authoritative VFS.
    pub fn load_script_from_file<P: AsRef<Path>>(&mut self, path: P) -> Result<(), String> {
        let payload = Self::prepare_script_payload_from_file(path)?;
        self.load_script(&payload)
    }

    /// Handles an incoming client intent and returns an optional replay entry for match logging.
    pub fn apply_intent(
        &mut self,
        addr: SocketAddr,
        intent: ClientIntent,
    ) -> ApplyIntentResult {
        self.apply_intent_with_seq(addr, 0, intent)
    }

    /// Handles an incoming client intent paired with its originating UDP `sequence_id`,
    /// echoing that `sequence_id` on any generated `ServerResponse` (Issue #15).
    pub fn apply_intent_with_seq(
        &mut self,
        addr: SocketAddr,
        sequence_id: u64,
        intent: ClientIntent,
    ) -> ApplyIntentResult {
        let session_epoch = self.sessions.get(&addr).map_or(0, |s| s.session_epoch);
        self.apply_inbound_packet(InboundClientPacket {
            addr,
            sequence_id,
            timestamp: 0,
            room_id: self.id,
            session_epoch,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: Instant::now(),
            intent,
        })
    }

    /// Handles a full `InboundClientPacket` using the current monotonic instant.
    pub fn apply_inbound_packet(&mut self, pkt: InboundClientPacket) -> ApplyIntentResult {
        self.apply_inbound_packet_at(pkt, Instant::now())
    }

    /// Handles a full `InboundClientPacket` including envelope `timestamp`, `room_id`,
    /// `session_epoch`, `ack_snapshot_tick`, `request_keyframe`, and `received_at` for
    /// R1 delta tracking, R2/P1.1 room & epoch isolation, R3 access control, P1.2 replay
    /// sanitization, P1.3 keyframe recovery, R6 sync semantics, R8/P2.2 `Pong` RTT (ADR-0022),
    /// R4-04 occupied-address rejection, and R4-05 epoch telemetry events (ADR-0023).
    pub fn apply_inbound_packet_at(
        &mut self,
        pkt: InboundClientPacket,
        now: Instant,
    ) -> ApplyIntentResult {
        let InboundClientPacket {
            addr,
            sequence_id,
            timestamp,
            room_id: pkt_room_id,
            session_epoch: pkt_epoch,
            ack_snapshot_tick,
            request_keyframe,
            received_at,
            intent,
        } = pkt;

        if !self.room_matches(pkt_room_id) {
            return ApplyIntentResult::Ok(None);
        }

        let inner_intent = match intent.intent.as_ref() {
            Some(i) => i,
            None => return ApplyIntentResult::Ok(None),
        };

        if matches!(self.state, MatchState::Ended { .. })
            && matches!(
                inner_intent,
                Intent::Action(_) | Intent::Move(_) | Intent::MoveToPos(_)
            ) {
                return ApplyIntentResult::Ok(None);
            }

        let active_tick = self.active_tick;
        let max_valid_ack = self.last_simulated_tick.unwrap_or(0);
        let now_utc_ms = current_utc_ms();

        let (entity_id, player_name, join_result, join_capabilities, reject_scope) =
            match inner_intent {
                Intent::Join(join_intent) => {
                    if join_intent.schema_version != SCHEMA_VERSION {
                        return ApplyIntentResult::Rejected {
                            reason: format!(
                                "Version mismatch. Server expects schema_version {}",
                                SCHEMA_VERSION
                            ),
                            replay_entry: None,
                            scope: RejectionScope::Unbound,
                        };
                    }
                    let token_opt = if join_intent.session_token.trim().is_empty() {
                        None
                    } else {
                        Some(join_intent.session_token.trim())
                    };
                    if let Some(ref expected_access) = self.access_token {
                        let valid_access = constant_time_eq(
                            join_intent.access_token.trim().as_bytes(),
                            expected_access.as_bytes(),
                        );
                        let valid_resume = token_opt.is_some_and(|tok| {
                            self.tokens
                                .get(tok)
                                .is_some_and(|eid| self.entities.contains_key(eid))
                        });
                        if !valid_access && !valid_resume {
                            return ApplyIntentResult::Rejected {
                                reason: "Invalid or missing room access token".to_string(),
                                replay_entry: None,
                                scope: RejectionScope::Unbound,
                            };
                        }
                    }
                    let player_name = if join_intent.player_name.trim().is_empty() {
                        format!("Player_{}", self.next_entity_id.get())
                    } else {
                        join_intent.player_name.clone()
                    };
                    let res = match self.handle_join_with_token_internal(
                        addr,
                        player_name.clone(),
                        token_opt,
                        now,
                        false,
                    ) {
                        Ok(r) => r,
                        Err(err) => {
                            return ApplyIntentResult::Rejected {
                                reason: err.to_string(),
                                replay_entry: None,
                                scope: RejectionScope::Unbound,
                            };
                        }
                    };
                    let eid = res.entity_id();
                    (
                        eid,
                        player_name,
                        Some(res),
                        Some(join_intent.client_capabilities),
                        RejectionScope::Unbound,
                    )
                }
                Intent::Disconnect(disconnect_intent) => {
                    let (entity_id, player_name, session_epoch) = {
                        let Some(session) = self.sessions.get_mut(&addr) else {
                            return ApplyIntentResult::Ok(None);
                        };
                        if !Self::validate_and_touch_session_at(
                            session,
                            pkt_epoch,
                            ack_snapshot_tick,
                            request_keyframe,
                            active_tick,
                            max_valid_ack,
                            now,
                        ) {
                            return ApplyIntentResult::Ok(None);
                        }
                        (
                            session.entity_id,
                            session.player_name.clone(),
                            session.session_epoch,
                        )
                    };
                    self.handle_disconnect_at(addr, &disconnect_intent.reason, now_utc_ms);
                    (
                        entity_id,
                        player_name,
                        None,
                        None,
                        RejectionScope::SessionBound {
                            room_id: self.id,
                            session_epoch,
                        },
                    )
                }
                Intent::Ping(ping_intent) => {
                    if let Some(session) = self.sessions.get_mut(&addr) {
                        if !Self::validate_and_touch_session_at(
                            session,
                            pkt_epoch,
                            ack_snapshot_tick,
                            request_keyframe,
                            active_tick,
                            max_valid_ack,
                            now,
                        ) {
                            return ApplyIntentResult::Ok(None);
                        }
                        let session_id = session.session_id;
                        let session_epoch = session.session_epoch;
                        if ping_intent.client_rtt_us > 0 {
                            session.last_reported_rtt_us = Some(ping_intent.client_rtt_us);
                            self.pending_session_events.push(
                                SessionTelemetryEvent::RttReported {
                                    session_id,
                                    session_epoch,
                                    rtt_us: ping_intent.client_rtt_us,
                                },
                            );
                        }
                        let server_tick = self.last_simulated_tick.unwrap_or(self.active_tick);
                        self.pending_pongs.push(PendingPong {
                            addr,
                            session_id,
                            session_epoch,
                            pong: Pong {
                                client_sequence_id: sequence_id,
                                client_timestamp: timestamp,
                                server_tick,
                                server_hold_us: 0,
                            },
                            received_at,
                        });
                        self.pending_session_events.push(SessionTelemetryEvent::PongQueued {
                            session_id,
                            session_epoch,
                        });
                    }
                    return ApplyIntentResult::Ok(None);
                }
                Intent::ObstacleSync(req) => {
                    let sync_target = if let Some(session) = self.sessions.get_mut(&addr) {
                        if !Self::validate_and_touch_session_at(
                            session,
                            pkt_epoch,
                            ack_snapshot_tick,
                            request_keyframe,
                            active_tick,
                            max_valid_ack,
                            now,
                        ) {
                            return ApplyIntentResult::Ok(None);
                        }
                        if !session.supports_versioned_obstacles() {
                            None
                        } else {
                            Some(session.session_epoch)
                        }
                    } else {
                        None
                    };

                    if let Some(epoch) = sync_target {
                        let chunks = self.build_obstacle_sync_chunks();
                        let send_all = req.missing_chunks.is_empty()
                            || req.expected_version != self.obstacles_version;
                        if send_all {
                            if let Some(session) = self.sessions.get_mut(&addr) {
                                session.last_pushed_obstacles_version = self.obstacles_version;
                            }
                            for chunk in chunks {
                                self.pending_obstacle_chunks.push((addr, epoch, chunk));
                            }
                        } else {
                            let unique_indices: BTreeSet<u32> =
                                req.missing_chunks.iter().copied().collect();
                            for idx in unique_indices {
                                if let Some(chunk) = chunks.get(idx as usize) {
                                    self.pending_obstacle_chunks
                                        .push((addr, epoch, chunk.clone()));
                                }
                            }
                        }
                    }
                    return ApplyIntentResult::Ok(None);
                }
                _ => {
                    let session = match self.sessions.get_mut(&addr) {
                        Some(s) => s,
                        None => return ApplyIntentResult::Ok(None),
                    };
                    if !Self::validate_and_touch_session_at(
                        session,
                        pkt_epoch,
                        ack_snapshot_tick,
                        request_keyframe,
                        active_tick,
                        max_valid_ack,
                        now,
                    ) {
                        return ApplyIntentResult::Ok(None);
                    }
                    let session_id = session.session_id;
                    let session_epoch = session.session_epoch;
                    let is_movement =
                        matches!(inner_intent, Intent::Move(_) | Intent::MoveToPos(_));
                    if is_movement {
                        self.network_diagnostics
                            .movement_intents_received
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.pending_session_events.push(
                            SessionTelemetryEvent::MovementReceived {
                                session_id,
                                session_epoch,
                            },
                        );
                        if sequence_id > 0 {
                            if let Some(last_seq) = session.last_movement_sequence_id
                                && sequence_id <= last_seq
                            {
                                if sequence_id < last_seq {
                                    self.network_diagnostics
                                        .stale_movement_dropped
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    self.pending_session_events.push(
                                        SessionTelemetryEvent::StaleMovementDropped {
                                            session_id,
                                            session_epoch,
                                        },
                                    );
                                } else {
                                    self.network_diagnostics
                                        .duplicate_movement_dropped
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    self.pending_session_events.push(
                                        SessionTelemetryEvent::DuplicateMovementDropped {
                                            session_id,
                                            session_epoch,
                                        },
                                    );
                                }
                                crate::log_debug!(
                                    "Network",
                                    "Dropping stale/duplicate movement intent for EntityId {} (seq {} <= last {})",
                                    session.entity_id,
                                    sequence_id,
                                    last_seq
                                );
                                return ApplyIntentResult::Ok(None);
                            }
                            session.last_movement_sequence_id = Some(sequence_id);
                        }
                    }
                    (
                        session.entity_id,
                        String::new(),
                        None,
                        None,
                        RejectionScope::SessionBound {
                            room_id: self.id,
                            session_epoch,
                        },
                    )
                }
            };

        let is_resume = join_result.as_ref().is_some_and(JoinResult::is_resume);

        match crate::world::intent_handler::apply_resolved_intent(
            self,
            entity_id,
            player_name.clone(),
            inner_intent,
            is_resume,
        ) {
            crate::world::intent_handler::IntentResult::Ok => {
                if let Some(ref res) = join_result {
                    let (session_id, epoch) = self
                        .sessions
                        .get(&addr)
                        .map_or((0, 0), |s| (s.session_id, s.session_epoch));
                    if !res.is_resume() && session_id != 0 {
                        self.pending_session_events
                            .push(SessionTelemetryEvent::EpochOpened {
                                session_id,
                                session_epoch: epoch,
                                entity_id,
                                at_utc_ms: now_utc_ms,
                            });
                    }
                    self.pending_responses.push((
                        addr,
                        epoch,
                        ServerResponse {
                            sequence_id,
                            status: if res.is_resume() {
                                "resumed".to_string()
                            } else {
                                "joined".to_string()
                            },
                            session_token: res.session_token().to_string(),
                            room_id: self.id,
                            session_epoch: epoch,
                            entity_id: res.entity_id(),
                        },
                    ));
                    if let Some(caps) = join_capabilities {
                        let supports_versioned = if let Some(session) = self.sessions.get_mut(&addr)
                        {
                            session.client_capabilities = caps;
                            session.supports_versioned_obstacles()
                        } else {
                            false
                        };
                        if supports_versioned {
                            if self.obstacles_version > 0 {
                                let chunks = self.build_obstacle_sync_chunks();
                                for chunk in chunks {
                                    self.pending_obstacle_chunks.push((addr, epoch, chunk));
                                }
                            }
                            if let Some(session) = self.sessions.get_mut(&addr) {
                                session.last_pushed_obstacles_version = self.obstacles_version;
                            }
                        }
                    }
                }
            }
            crate::world::intent_handler::IntentResult::Rejected(reason) => {
                if let Some(ref res) = join_result
                    && !res.is_resume()
                {
                    self.tokens.remove(res.session_token());
                    self.sessions.remove(&addr);
                    self.entities.remove(&entity_id);
                    self.entity_to_addr.remove(&entity_id);
                }
                let replay_entry = if matches!(inner_intent, Intent::Ping(_)) {
                    None
                } else {
                    Some(ReplayIntentEntry {
                        entity_id,
                        player_name: player_name.clone(),
                        intent: Some(Self::sanitize_intent_for_replay(
                            intent,
                            Some(&player_name),
                        )),
                        engine_event: None,
                    })
                };
                return ApplyIntentResult::Rejected {
                    reason,
                    replay_entry,
                    scope: reject_scope,
                };
            }
            crate::world::intent_handler::IntentResult::FatalError(e) => {
                return ApplyIntentResult::FatalError(e);
            }
        }

        let intent_for_replay = if matches!(inner_intent, Intent::Ping(_)) {
            None
        } else {
            let sanitized_intent = {
                let auth_name = self
                    .entities
                    .get(&entity_id)
                    .map(|e| e.name.as_str())
                    .or(if player_name.is_empty() {
                        None
                    } else {
                        Some(player_name.as_str())
                    });
                Self::sanitize_intent_for_replay(intent, auth_name)
            };
            Some(ReplayIntentEntry {
                entity_id,
                player_name,
                intent: Some(sanitized_intent),
                engine_event: None,
            })
        };

        ApplyIntentResult::Ok(intent_for_replay)
    }

    /// Explicit client join without a resume token (preserved for direct Rust callers/tests).
    pub fn handle_join(&mut self, addr: SocketAddr, player_name: String) -> u64 {
        self.handle_join_with_token(addr, player_name, None)
            .expect("handle_join failed; use handle_join_with_token for fallible admission")
            .entity_id()
    }

    /// Client join supporting `session_token`-based Session Resume across IP/port or socket changes.
    /// Enforces `max_players` and R4-04 occupied-address rejection before mutating state.
    pub fn handle_join_with_token(
        &mut self,
        addr: SocketAddr,
        player_name: String,
        token: Option<&str>,
    ) -> Result<JoinResult, JoinError> {
        self.handle_join_with_token_at(addr, player_name, token, Instant::now())
    }

    /// Controlled-clock variant of [`Instance::handle_join_with_token`].
    pub fn handle_join_with_token_at(
        &mut self,
        addr: SocketAddr,
        player_name: String,
        token: Option<&str>,
        now: Instant,
    ) -> Result<JoinResult, JoinError> {
        self.handle_join_with_token_internal(addr, player_name, token, now, true)
    }

    fn handle_join_with_token_internal(
        &mut self,
        addr: SocketAddr,
        player_name: String,
        token: Option<&str>,
        now: Instant,
        emit_fresh_open: bool,
    ) -> Result<JoinResult, JoinError> {
        let now_utc_ms = current_utc_ms();
        let trimmed_token = token.map(str::trim).filter(|t| !t.is_empty());

        let mut stale_token_to_remove: Option<(String, u64)> = None;

        if let Some(tok) = trimmed_token
            && let Some(&entity_id) = self.tokens.get(tok)
        {
            if self.entities.contains_key(&entity_id) {
                // Grace-period resume: slot is reserved, address is free unless occupied by another active session.
                if self.disconnected_sessions.contains_key(&entity_id) {
                    if self.sessions.contains_key(&addr) {
                        return Err(JoinError::AddressOccupied);
                    }
                    let mut session = self
                        .disconnected_sessions
                        .remove(&entity_id)
                        .expect("grace session verified present");
                    let old_session_id = session.session_id;
                    let old_epoch = session.session_epoch;
                    let new_epoch = allocate_session_epoch();
                    session.addr = addr;
                    session.state = SessionState::Active;
                    session.session_epoch = new_epoch;
                    session.seen_nonzero_epoch = false;
                    session.last_movement_sequence_id = None;
                    session.last_acked_snapshot_tick = 0;
                    session.keyframe_floor_tick = self.active_tick;
                    session.last_pushed_obstacles_version = 0;
                    session.refresh_activity_at(now);
                    let session_token = session.session_token.clone();
                    self.sessions.insert(addr, session);
                    self.entity_to_addr.insert(entity_id, addr);
                    self.pending_session_events
                        .push(SessionTelemetryEvent::EpochClosed {
                            session_id: old_session_id,
                            session_epoch: old_epoch,
                            reason: SessionEpochEndReason::ResumeReplace,
                            at_utc_ms: now_utc_ms,
                        });
                    self.pending_session_events
                        .push(SessionTelemetryEvent::EpochOpened {
                            session_id: old_session_id,
                            session_epoch: new_epoch,
                            entity_id,
                            at_utc_ms: now_utc_ms,
                        });
                    crate::log_info!(
                        "Session",
                        "Resumed grace-period session for '{}' (EntityId {}) at {}",
                        player_name,
                        entity_id,
                        addr
                    );
                    return Ok(JoinResult::Resumed {
                        entity_id,
                        session_token,
                    });
                }

                // Active session identified by valid token.
                if let Some(&old_addr) = self.entity_to_addr.get(&entity_id)
                    && self.sessions.contains_key(&old_addr)
                {
                    let rebind_socket = old_addr != addr;
                    if rebind_socket {
                        // R4-04: Reject BEFORE removing old_addr if destination belongs to another active session.
                        if self.sessions.contains_key(&addr) {
                            return Err(JoinError::AddressOccupied);
                        }
                        let mut session = self
                            .sessions
                            .remove(&old_addr)
                            .expect("active session verified present");
                        let old_session_id = session.session_id;
                        let old_epoch = session.session_epoch;
                        let new_epoch = allocate_session_epoch();
                        session.addr = addr;
                        session.state = SessionState::Active;
                        session.session_epoch = new_epoch;
                        session.seen_nonzero_epoch = false;
                        session.last_movement_sequence_id = None;
                        session.last_pushed_obstacles_version = 0;
                        session.last_acked_snapshot_tick = 0;
                        session.keyframe_floor_tick = self.active_tick;
                        session.refresh_activity_at(now);
                        let session_token = session.session_token.clone();
                        self.sessions.insert(addr, session);
                        self.entity_to_addr.insert(entity_id, addr);
                        self.pending_session_events
                            .push(SessionTelemetryEvent::EpochClosed {
                                session_id: old_session_id,
                                session_epoch: old_epoch,
                                reason: SessionEpochEndReason::Rebind,
                                at_utc_ms: now_utc_ms,
                            });
                        self.pending_session_events
                            .push(SessionTelemetryEvent::EpochOpened {
                                session_id: old_session_id,
                                session_epoch: new_epoch,
                                entity_id,
                                at_utc_ms: now_utc_ms,
                            });
                        crate::log_info!(
                            "Session",
                            "Rebound active session for '{}' (EntityId {}) from {} to {}",
                            player_name,
                            entity_id,
                            old_addr,
                            addr
                        );
                        return Ok(JoinResult::Resumed {
                            entity_id,
                            session_token,
                        });
                    } else {
                        // Same-address active rejoin: preserve epoch, movement seq, and telemetry epoch.
                        let session = self
                            .sessions
                            .get_mut(&old_addr)
                            .expect("active session verified present");
                        session.state = SessionState::Active;
                        session.last_acked_snapshot_tick = 0;
                        session.keyframe_floor_tick = self.active_tick;
                        session.refresh_activity_at(now);
                        let session_token = session.session_token.clone();
                        crate::log_info!(
                            "Session",
                            "Re-joined active session for '{}' (EntityId {}) at {}",
                            player_name,
                            entity_id,
                            addr
                        );
                        return Ok(JoinResult::Resumed {
                            entity_id,
                            session_token,
                        });
                    }
                }
            } else {
                // Defer stale token cleanup until after capacity check so a rejected fresh join mutates nothing.
                stale_token_to_remove = Some((tok.to_string(), entity_id));
            }
        }

        // Same-address active rejoin (no valid foreign token). Allowed at capacity.
        if let Some(session) = self.sessions.get_mut(&addr) {
            session.player_name = player_name.clone();
            session.last_acked_snapshot_tick = 0;
            session.keyframe_floor_tick = self.active_tick;
            session.refresh_activity_at(now);
            let session_entity_id = session.entity_id;
            let session_player_name = session.player_name.clone();
            let session_token = session.session_token.clone();
            if let Some(entity) = self.entities.get_mut(&session_entity_id)
                && entity.name != player_name
            {
                entity.name = player_name;
                entity.name_changed_tick = self.active_tick;
            }
            if let Some((stale_tok, stale_eid)) = stale_token_to_remove {
                self.tokens.remove(&stale_tok);
                self.disconnected_sessions.remove(&stale_eid);
            }
            crate::log_info!(
                "Session",
                "Client {} re-joined as '{}' (EntityId {})",
                addr,
                session_player_name,
                session_entity_id
            );
            return Ok(JoinResult::Resumed {
                entity_id: session_entity_id,
                session_token,
            });
        }

        // Fresh admission (including expired/stale token treated as fresh join): check capacity first.
        if let Some(cap) = self.max_players
            && self.occupied_player_slots() >= cap
        {
            return Err(JoinError::RoomFull { max_players: cap });
        }

        if let Some((stale_tok, stale_eid)) = stale_token_to_remove {
            self.tokens.remove(&stale_tok);
            self.disconnected_sessions.remove(&stale_eid);
        }

        let entity_id = self.allocate_entity_id();

        let session_id = self.next_session_id;
        self.next_session_id += 1;

        let session_epoch = allocate_session_epoch();
        let session_token = self.generate_session_token(session_id, entity_id);
        let session = ClientSession::new_at(
            session_id,
            addr,
            entity_id,
            player_name.clone(),
            session_token.clone(),
            session_epoch,
            now,
        );
        let mut entity = Entity::new(entity_id, player_name.clone(), EntityType::Player)
            .with_default_navigation(I16F16::from_num(1), I16F16::from_num(1))
            .with_circle_collider(Entity::DEFAULT_COLLIDER_RADIUS);
        entity.name_changed_tick = self.active_tick;

        self.entities.insert(entity_id, entity);
        self.sessions.insert(addr, session);
        self.entity_to_addr.insert(entity_id, addr);
        self.tokens.insert(session_token.clone(), entity_id);

        if emit_fresh_open {
            self.pending_session_events
                .push(SessionTelemetryEvent::EpochOpened {
                    session_id,
                    session_epoch,
                    entity_id,
                    at_utc_ms: now_utc_ms,
                });
        }

        crate::log_info!(
            "Session",
            "Client {} joined as '{}' (SessionId {}, EntityId {})",
            addr,
            player_name,
            session_id,
            entity_id
        );
        Ok(JoinResult::Joined {
            entity_id,
            session_token,
        })
    }

    /// Explicit client disconnect
    pub fn handle_disconnect(&mut self, addr: SocketAddr, reason: &str) {
        self.handle_disconnect_at(addr, reason, current_utc_ms());
    }

    fn handle_disconnect_at(&mut self, addr: SocketAddr, reason: &str, at_utc_ms: u64) {
        if let Some(mut session) = self.sessions.remove(&addr) {
            session.state = SessionState::Disconnected;
            self.entity_to_addr.remove(&session.entity_id);
            self.tokens.remove(&session.session_token);
            self.disconnected_sessions.remove(&session.entity_id);
            self.pending_session_events
                .push(SessionTelemetryEvent::EpochClosed {
                    session_id: session.session_id,
                    session_epoch: session.session_epoch,
                    reason: SessionEpochEndReason::Disconnect,
                    at_utc_ms,
                });
            // We do not remove the entity from self.entities here, to allow on_player_leave
            // to access its properties. The intent handler will issue a DestroyEntity command.
            let display_reason = if reason.trim().is_empty() {
                "normal quit"
            } else {
                reason
            };
            crate::log_info!(
                "Session",
                "Client {} ('{}', EntityId {}) disconnected gracefully (reason: '{}')",
                addr,
                session.player_name,
                session.entity_id,
                display_reason
            );
        }
    }

    /// Advance physics using deterministic fixed-point integration, resolve solid collisions against
    /// static obstacles and dynamic entities, evaluate trigger sensor zones, clamp to map boundaries,
    /// and sweep for timed-out sessions.
    /// Returns a list of (entity_id, player_name) for any sessions whose grace period expired (or timed out with 0s grace).
    pub fn tick(&mut self, tick_count: u64) -> Result<Vec<(u64, String)>, String> {
        crate::world::simulation::tick(self, tick_count)
    }

    /// Advances simulation physics without running the wall-clock timeout sweep.
    /// Used by `GameLoop` after `sweep_timeouts_for_loop()` so live and replay execute
    /// disconnects and physics in identical order.
    pub fn tick_without_timeouts(&mut self, tick_count: u64) -> Result<(), String> {
        crate::world::simulation::tick_without_timeouts(self, tick_count)
    }

    /// Sweeps timed-out / expired grace-period sessions before the tick simulation step
    /// using a single monotonic instant `now` (ADR-0024, F-03), emitting `StopMovement`
    /// entries for grace transitions that mutated movement state followed by synthetic
    /// `Disconnect` entries for expired sessions.
    pub fn sweep_timeouts_for_loop_outcome_at(
        &mut self,
        now: Instant,
    ) -> Result<TimeoutSweepOutcome, String> {
        let detail = self.check_timeouts_detailed_at(now);
        let mut entries =
            Vec::with_capacity(detail.stopped_entity_ids.len() + detail.expired_entities.len());

        for entity_id in detail.stopped_entity_ids {
            entries.push(ReplayIntentEntry {
                entity_id,
                // ADR-0024 (F-07): omit player_name on StopMovement so Proto3 uses 0 bytes.
                player_name: String::new(),
                intent: None,
                engine_event: Some(crate::network::packets::EngineEvent {
                    event: Some(crate::network::packets::engine_event::Event::StopMovement(
                        crate::network::packets::StopMovementEvent {},
                    )),
                }),
            });
        }

        for (entity_id, player_name) in detail.expired_entities {
            let disconnect_intent = Intent::Disconnect(crate::network::packets::DisconnectIntent {
                reason: "Inactivity timeout".to_string(),
            });
            match crate::world::intent_handler::apply_resolved_intent(
                self,
                entity_id,
                player_name.clone(),
                &disconnect_intent,
                false,
            ) {
                crate::world::intent_handler::IntentResult::Ok
                | crate::world::intent_handler::IntentResult::Rejected(_) => {}
                crate::world::intent_handler::IntentResult::FatalError(e) => {
                    return Err(e);
                }
            }
            entries.push(ReplayIntentEntry {
                entity_id,
                player_name,
                intent: Some(ClientIntent {
                    intent: Some(disconnect_intent),
                }),
                engine_event: None,
            });
        }

        Ok(TimeoutSweepOutcome {
            entries,
            grace_state_changed: detail.grace_state_changed,
        })
    }

    /// Samples the monotonic clock once and sweeps timeouts for the authoritative game loop.
    pub fn sweep_timeouts_for_loop_outcome(&mut self) -> Result<TimeoutSweepOutcome, String> {
        self.sweep_timeouts_for_loop_outcome_at(Instant::now())
    }

    /// Sweeps timeouts at an explicit monotonic instant `now`, returning only ordered replay entries.
    pub fn sweep_timeouts_for_loop_at(
        &mut self,
        now: Instant,
    ) -> Result<Vec<ReplayIntentEntry>, String> {
        self.sweep_timeouts_for_loop_outcome_at(now)
            .map(|outcome| outcome.entries)
    }

    /// Sweeps timed-out / expired grace-period sessions before the tick simulation step,
    /// emitting `StopMovement` and synthetic `Disconnect` replay entries so live execution
    /// and `.loci` playback stay identical.
    pub fn sweep_timeouts_for_loop(&mut self) -> Result<Vec<ReplayIntentEntry>, String> {
        self.sweep_timeouts_for_loop_outcome()
            .map(|outcome| outcome.entries)
    }

    /// Sweeps inactive sessions into `GracePeriod` (or expires immediately when `grace_period_secs == 0`)
    /// using the single monotonic instant `now` (ADR-0024, F-03).
    pub fn check_timeouts_at(&mut self, now: Instant) -> Vec<(u64, String)> {
        self.check_timeouts_detailed_at(now).expired_entities
    }

    /// Sweeps inactive sessions into `GracePeriod` (or expires immediately when `grace_period_secs == 0`)
    /// and returns `(entity_id, player_name)` pairs for entities ready to be cleaned up.
    pub fn check_timeouts(&mut self) -> Vec<(u64, String)> {
        self.check_timeouts_at(Instant::now())
    }

    fn check_timeouts_detailed_at(&mut self, now: Instant) -> CheckTimeoutsDetail {
        let timeout_secs = self.client_timeout_secs;
        let grace_secs = self.grace_period_secs;
        let mut timed_out_addrs = Vec::new();

        for (addr, session) in &self.sessions {
            if session.is_timed_out_at(now, timeout_secs) {
                timed_out_addrs.push((*addr, session.entity_id, session.player_name.clone()));
            }
        }

        let mut stopped_entity_ids = Vec::new();
        let mut grace_state_changed = false;
        let mut expired_entities = Vec::new();
        let now_utc_ms = current_utc_ms();
        for (addr, entity_id, player_name) in timed_out_addrs {
            if let Some(mut session) = self.sessions.remove(&addr) {
                self.entity_to_addr.remove(&entity_id);
                if grace_secs == 0 {
                    self.tokens.remove(&session.session_token);
                    self.pending_session_events
                        .push(SessionTelemetryEvent::EpochClosed {
                            session_id: session.session_id,
                            session_epoch: session.session_epoch,
                            reason: SessionEpochEndReason::Timeout,
                            at_utc_ms: now_utc_ms,
                        });
                    expired_entities.push((entity_id, player_name.clone()));
                    crate::log_info!(
                        "Session",
                        "Client {} ('{}', EntityId {}) timed out after {}s of inactivity",
                        addr,
                        player_name,
                        entity_id,
                        timeout_secs
                    );
                } else {
                    // R4-05: Entering grace period leaves the epoch pending until resume, expiry, or shutdown.
                    session.state = SessionState::GracePeriod { entered_at: now };
                    if self.apply_stop_movement(entity_id).unwrap_or(false) {
                        grace_state_changed = true;
                        stopped_entity_ids.push(entity_id);
                    }
                    self.disconnected_sessions.insert(entity_id, session);
                    crate::log_info!(
                        "Session",
                        "Client {} ('{}', EntityId {}) entered {}s grace period after {}s inactivity",
                        addr,
                        player_name,
                        entity_id,
                        grace_secs,
                        timeout_secs
                    );
                }
            }
        }

        let mut expired_grace_ids = Vec::new();
        for (&entity_id, session) in &self.disconnected_sessions {
            if session.is_grace_expired_at(now, grace_secs)
                || !self.entities.contains_key(&entity_id)
            {
                expired_grace_ids.push(entity_id);
            }
        }

        for entity_id in expired_grace_ids {
            if let Some(session) = self.disconnected_sessions.remove(&entity_id) {
                self.tokens.remove(&session.session_token);
                self.pending_session_events
                    .push(SessionTelemetryEvent::EpochClosed {
                        session_id: session.session_id,
                        session_epoch: session.session_epoch,
                        reason: SessionEpochEndReason::GraceExpired,
                        at_utc_ms: now_utc_ms,
                    });
                if self.entities.contains_key(&entity_id) {
                    expired_entities.push((entity_id, session.player_name.clone()));
                }
                crate::log_info!(
                    "Session",
                    "Grace period expired for '{}' (EntityId {}) after {}s",
                    session.player_name,
                    entity_id,
                    grace_secs
                );
            }
        }

        CheckTimeoutsDetail {
            stopped_entity_ids,
            expired_entities,
            grace_state_changed,
        }
    }

    // [2026-08-08] Allowed dead_code: entity/session lifecycle helper methods for upcoming phases.
    #[allow(dead_code)]
    pub fn add_entity(&mut self, entity: Entity) {
        self.entities.insert(entity.id, entity);
    }

    #[allow(dead_code)]
    pub fn remove_entity(&mut self, entity_id: u64) -> Option<Entity> {
        self.entities.remove(&entity_id)
    }

    pub fn get_entity(&self, entity_id: u64) -> Option<&Entity> {
        self.entities.get(&entity_id)
    }

    #[allow(dead_code)]
    pub fn get_session(&self, addr: &SocketAddr) -> Option<&ClientSession> {
        self.sessions.get(addr)
    }

    pub fn static_obstacle_to_proto(obs: &StaticObstacle) -> StaticObstacleState {
        let (shape, position, width_bits, height_bits, radius_bits) = match &obs.shape {
            ColliderShape::AABB(aabb) => (
                ObstacleShape::ObstacleAabb as i32,
                aabb.center().to_proto(),
                aabb.width().to_bits(),
                aabb.height().to_bits(),
                0,
            ),
            ColliderShape::Circle(circle) => (
                ObstacleShape::ObstacleCircle as i32,
                circle.center.to_proto(),
                0,
                0,
                circle.radius.to_bits(),
            ),
        };

        StaticObstacleState {
            id: obs.id,
            blueprint: obs.blueprint.clone(),
            shape,
            position: Some(position),
            width_bits,
            height_bits,
            radius_bits,
            is_solid: obs.is_solid,
            collision_type: obs.collision_type.clone(),
            properties: obs
                .properties
                .iter()
                .map(|(k, v)| Property {
                    key: k.clone(),
                    value: v.clone(),
                })
                .collect(),
        }
    }

    pub fn try_add_static_obstacle(&mut self, obstacle: StaticObstacle) -> Result<(), String> {
        let proto = Self::static_obstacle_to_proto(&obstacle);
        validate_single_obstacle_budget(&proto, MAX_OBSTACLE_SYNC_DATAGRAM_BYTES)?;
        let current_next = self.next_obstacle_id.get();
        if obstacle.id >= current_next {
            self.next_obstacle_id.set(obstacle.id + 1);
        }
        self.static_obstacles.insert(obstacle.id, obstacle);
        self.bump_obstacles_version();
        Ok(())
    }

    pub fn add_static_obstacle(&mut self, obstacle: StaticObstacle) {
        if let Err(e) = self.try_add_static_obstacle(obstacle) {
            crate::log_warn!("Physics", "Rejected oversized static obstacle: {}", e);
        }
    }

    pub fn remove_static_obstacle(&mut self, obstacle_id: u64) -> Option<StaticObstacle> {
        let removed = self.static_obstacles.remove(&obstacle_id);
        if removed.is_some() {
            self.bump_obstacles_version();
        }
        removed
    }

    pub fn try_set_obstacle_property(
        &mut self,
        obstacle_id: u64,
        key: String,
        value: String,
    ) -> Result<bool, String> {
        let Some(existing) = self.static_obstacles.get(&obstacle_id) else {
            return Ok(false);
        };
        if existing.properties.get(&key) == Some(&value) {
            return Ok(false);
        }
        let mut candidate = existing.clone();
        candidate.properties.insert(key.clone(), value.clone());
        let proto = Self::static_obstacle_to_proto(&candidate);
        validate_single_obstacle_budget(&proto, MAX_OBSTACLE_SYNC_DATAGRAM_BYTES)?;

        if let Some(obstacle) = self.static_obstacles.get_mut(&obstacle_id) {
            obstacle.properties.insert(key, value);
            self.bump_obstacles_version();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn set_obstacle_property(
        &mut self,
        obstacle_id: u64,
        key: String,
        value: String,
    ) -> bool {
        match self.try_set_obstacle_property(obstacle_id, key, value) {
            Ok(changed) => changed,
            Err(e) => {
                crate::log_warn!("Physics", "Rejected oversized obstacle property update: {}", e);
                false
            }
        }
    }

    pub fn get_static_obstacle(&self, obstacle_id: u64) -> Option<&StaticObstacle> {
        self.static_obstacles.get(&obstacle_id)
    }

    pub fn set_map_bounds(&mut self, bounds: MapBounds) {
        self.map_bounds = bounds;
    }

    /// Serializes all static obstacles in deterministic ascending ID order.
    pub fn build_static_obstacle_states(&self) -> Vec<StaticObstacleState> {
        self.static_obstacles
            .values()
            .map(Self::static_obstacle_to_proto)
            .collect()
    }

    /// Partitions current static obstacles into MTU-safe `ObstacleSyncChunk` frames.
    pub fn build_obstacle_sync_chunks(&self) -> Vec<ObstacleSyncChunk> {
        chunk_static_obstacles(
            self.obstacles_version,
            self.build_static_obstacle_states(),
            MAX_OBSTACLE_SYNC_DATAGRAM_BYTES,
        )
        .expect("all validated static obstacles must fit within MAX_OBSTACLE_SYNC_DATAGRAM_BYTES")
    }

    /// Queues obstacle sync chunks once for every active `CAP_VERSIONED_OBSTACLES`
    /// session whose `last_pushed_obstacles_version` lags behind `self.obstacles_version`.
    pub fn queue_obstacle_sync_for_outdated_sessions(&mut self) {
        let outdated_targets: Vec<(SocketAddr, u32)> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.supports_versioned_obstacles()
                    && s.last_pushed_obstacles_version != self.obstacles_version
            })
            .map(|(&addr, s)| (addr, s.session_epoch))
            .collect();
        if outdated_targets.is_empty() {
            return;
        }
        let chunks = self.build_obstacle_sync_chunks();
        for (addr, epoch) in outdated_targets {
            for chunk in &chunks {
                self.pending_obstacle_chunks.push((addr, epoch, chunk.clone()));
            }
            if let Some(session) = self.sessions.get_mut(&addr) {
                session.last_pushed_obstacles_version = self.obstacles_version;
            }
        }
    }

    /// Records an action executed in the current tick to broadcast to clients.
    pub fn record_action(
        &mut self,
        entity_id: u64,
        ability_id: u32,
        target_direction: Option<Vector2>,
    ) {
        self.tick_actions.push(ActionBroadcast {
            entity_id,
            ability_id,
            target_direction,
        });
    }

    /// Clears the transient tick actions buffer after snapshot generation.
    pub fn clear_tick_actions(&mut self) {
        self.tick_actions.clear();
    }

    /// Generates a Level 1 full `WorldState` snapshot including all static obstacles
    /// (`client_capabilities = 0`; also compatible with `v0.6` clients).
    pub fn create_snapshot(&self, tick: u64) -> WorldState {
        self.create_snapshot_internal(tick, true, None)
    }

    /// Generates a compact WorldState keyframe snapshot omitting repeated static obstacles (ADR-0022).
    pub fn create_snapshot_without_obstacles(&self, tick: u64) -> WorldState {
        self.create_snapshot_internal(tick, false, None)
    }

    /// Generates a delta `WorldState` snapshot against `baseline_tick` (falling back to a full
    /// keyframe when `baseline_tick == 0 || baseline_tick >= tick`).
    pub fn create_delta_snapshot(
        &self,
        tick: u64,
        baseline_tick: u64,
        include_obstacles: bool,
    ) -> WorldState {
        if baseline_tick == 0 || baseline_tick >= tick {
            self.create_snapshot_internal(tick, include_obstacles, None)
        } else {
            self.create_snapshot_internal(tick, include_obstacles, Some(baseline_tick))
        }
    }

    fn create_snapshot_internal(
        &self,
        tick: u64,
        include_obstacles: bool,
        baseline_tick: Option<u64>,
    ) -> WorldState {
        let entities = self
            .entities
            .values()
            .map(|e| {
                let name = match baseline_tick {
                    Some(b) if e.name_changed_tick <= b => String::new(),
                    _ => e.name.clone(),
                };
                let properties = e
                    .properties
                    .iter()
                    .filter(|(k, _)| match baseline_tick {
                        Some(b) => e.property_changed_tick.get(*k).copied().unwrap_or(u64::MAX) > b,
                        None => true,
                    })
                    .map(|(k, v)| Property {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();

                EntityState {
                    id: e.id,
                    name,
                    position: Some(e.position.to_proto()),
                    velocity: Some(e.velocity.to_proto()),
                    entity_type: match e.entity_type {
                        EntityType::Player => ProtoEntityType::Player as i32,
                        EntityType::NPC => ProtoEntityType::Npc as i32,
                        EntityType::Prop => ProtoEntityType::Prop as i32,
                        EntityType::Projectile => ProtoEntityType::Projectile as i32,
                    },
                    properties,
                    radius_bits: e.collider_radius().map_or(0, I16F16::to_bits),
                }
            })
            .collect();

        let obstacles = if include_obstacles {
            self.build_static_obstacle_states()
        } else {
            Vec::new()
        };

        let timestamp = tick * (1000 / self.tick_rate as u64);

        let (match_state, match_winner) = match &self.state {
            MatchState::Running => (MatchLifecycleState::MatchRunning as i32, String::new()),
            MatchState::Paused => (MatchLifecycleState::MatchPaused as i32, String::new()),
            MatchState::Ended { winner_data } => (
                MatchLifecycleState::MatchEnded as i32,
                winner_data.clone(),
            ),
        };

        let (is_delta, resolved_baseline) = match baseline_tick {
            Some(b) => (true, b),
            None => (false, 0),
        };

        WorldState {
            tick,
            timestamp,
            entities,
            globals: self
                .globals
                .iter()
                .filter(|(k, _)| match baseline_tick {
                    Some(b) => self.global_changed_tick.get(*k).copied().unwrap_or(u64::MAX) > b,
                    None => true,
                })
                .map(|(k, v)| Property {
                    key: k.clone(),
                    value: v.clone(),
                })
                .collect(),
            actions: self.tick_actions.clone(),
            match_state,
            match_winner,
            obstacles,
            obstacles_version: self.obstacles_version,
            is_delta,
            baseline_tick: resolved_baseline,
        }
    }

    /// Returns per-session broadcast metadata for framing `WorldState` snapshots.
    pub fn get_broadcast_targets(&self) -> Vec<BroadcastTarget> {
        self.sessions
            .iter()
            .map(|(&addr, session)| BroadcastTarget {
                addr,
                ack_movement_sequence_id: session.last_movement_sequence_id.unwrap_or(0),
                session_epoch: session.session_epoch,
                versioned_obstacles: session.supports_versioned_obstacles(),
                delta_state: session.supports_delta_state(),
                last_acked_snapshot_tick: session.last_acked_snapshot_tick,
            })
            .collect()
    }

    /// Returns a list of all active client destination addresses for broadcasting.
    pub fn get_broadcast_addresses(&self) -> Vec<SocketAddr> {
        self.sessions.keys().copied().collect()
    }

    /// Applies the canonical `StopMovement` operation to `entity_id` (ADR-0024):
    /// zeroes `velocity` and clears `navigation` if present.
    ///
    /// Returns `None` if the entity does not exist, `Some(true)` if velocity or navigation
    /// actually changed, or `Some(false)` if the entity was already stationary with clear navigation.
    pub fn apply_stop_movement(&mut self, entity_id: u64) -> Option<bool> {
        let entity = self.entities.get_mut(&entity_id)?;
        let had_velocity = entity.velocity != DeterministicVector2::ZERO;
        let had_navigation = entity.navigation.as_ref().is_some_and(|n| {
            n.target.is_some() || !n.waypoints.is_empty() || n.current_waypoint_index != 0
        });
        entity.velocity = DeterministicVector2::ZERO;
        if let Some(ref mut nav) = entity.navigation {
            nav.clear();
        }
        Some(had_velocity || had_navigation)
    }

    /// Applies a recorded replay intent or engine event entry directly by `entity_id`
    /// without requiring network sockets.
    pub fn apply_replay_entry(
        &mut self,
        entry: &ReplayIntentEntry,
    ) -> Result<(), ReplayEntryError> {
        let inner_intent = match (&entry.intent, &entry.engine_event) {
            (Some(_), Some(_)) => {
                return Err(ReplayEntryError::Format(
                    "Replay entry cannot contain both intent and engine_event".to_string(),
                ));
            }
            (None, None) => {
                return Err(ReplayEntryError::Format(
                    "Replay entry must contain either intent or engine_event".to_string(),
                ));
            }
            (None, Some(ee)) => match &ee.event {
                Some(crate::network::packets::engine_event::Event::StopMovement(_)) => {
                    // ADR-0024 (F-07): identify target by entity_id alone and ignore player_name.
                    if self.apply_stop_movement(entry.entity_id).is_none() {
                        return Err(ReplayEntryError::Format(format!(
                            "StopMovement target entity {} does not exist",
                            entry.entity_id
                        )));
                    }
                    // ADR-0024 (F-04): return immediately before any client-intent ID bookkeeping.
                    return Ok(());
                }
                None => {
                    return Err(ReplayEntryError::Format(
                        "EngineEvent payload is empty".to_string(),
                    ));
                }
            },
            (Some(ci), None) => match ci.intent.as_ref() {
                Some(intent) => intent,
                None => {
                    return Err(ReplayEntryError::Format(
                        "ClientIntent payload is empty".to_string(),
                    ));
                }
            },
        };

        let is_resume =
            matches!(inner_intent, Intent::Join(_)) && self.entities.contains_key(&entry.entity_id);

        match crate::world::intent_handler::apply_resolved_intent(
            self,
            entry.entity_id,
            entry.player_name.clone(),
            inner_intent,
            is_resume,
        ) {
            crate::world::intent_handler::IntentResult::FatalError(e) => {
                crate::log_error!("Replay", "Error applying intent: {}", e);
                return Err(ReplayEntryError::Execution(e));
            }
            crate::world::intent_handler::IntentResult::Rejected(r) => {
                if matches!(inner_intent, Intent::Join(_)) && !is_resume {
                    self.entities.remove(&entry.entity_id);
                }
                crate::log_warn!("Replay", "Intent rejected: {}", r);
            }
            crate::world::intent_handler::IntentResult::Ok => {}
        }

        // Keep next_entity_id in sync so Lua dynamic spawning uses correct IDs during replay
        let current_next = self.next_entity_id.get();
        if entry.entity_id >= current_next {
            self.next_entity_id.set(entry.entity_id + 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packets::{
        ActionIntent, ClientIntent, DisconnectIntent, JoinIntent, MoveIntent, PingIntent,
        client_intent,
    };

    #[test]
    fn test_explicit_join_and_move_intent() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        // 0. Load movement Lua stub
        let script = r#"
            function on_move_intent(id, x, y)
                Loci.Commands.set_velocity(id, Loci.Vector2(x, y))
            end
        "#;
        instance.load_script(script).unwrap();

        // 1. Explicit Join
        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance.apply_intent(addr, join_intent);

        assert_eq!(instance.sessions.len(), 1);
        assert_eq!(instance.entities.len(), 1);

        let entity_id = {
            let session = instance.sessions.get(&addr).expect("Session should exist");
            assert_eq!(session.player_name, "Alice");
            assert_eq!(session.state, SessionState::Active);
            session.entity_id
        };

        let entity = instance.get_entity(entity_id).expect("Entity should exist");
        assert_eq!(entity.name, "Alice");
        assert_eq!(entity.position, DeterministicVector2::ZERO);

        // 2. Move Intent
        let move_intent = ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(DeterministicVector2::from_f32(2.5, -1.0).to_proto()),
            })),
        };
        let _ = instance.apply_intent(addr, move_intent);

        let entity = instance.get_entity(entity_id).unwrap();
        assert_eq!(entity.velocity.to_f32(), (2.5, -1.0));

        // 3. Tick
        let _ = instance.tick(1);

        let updated_entity = instance.get_entity(entity_id).unwrap();
        assert_eq!(updated_entity.position.to_f32(), (2.5, -1.0));
    }

    #[test]
    fn test_explicit_disconnect() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        // Join
        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Bob".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance.apply_intent(addr, join_intent);
        assert_eq!(instance.sessions.len(), 1);
        assert_eq!(instance.entities.len(), 1);

        // Disconnect
        let disconnect_intent = ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                reason: "Leaving match".to_string(),
            })),
        };
        let _ = instance.apply_intent(addr, disconnect_intent);

        assert_eq!(instance.sessions.len(), 0);
        assert_eq!(instance.entities.len(), 0);
        assert_eq!(instance.entity_to_addr.len(), 0);
    }

    #[test]
    fn test_unjoined_client_intents_dropped() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:34567".parse().unwrap();

        // Send move intent without prior join — should be dropped
        let move_intent = ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(DeterministicVector2::from_f32(1.0, 1.0).to_proto()),
            })),
        };
        let _ = instance.apply_intent(addr, move_intent);

        assert_eq!(instance.sessions.len(), 0);
        assert_eq!(instance.entities.len(), 0);

        // Send action intent without prior join — should be dropped
        let action_intent = ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: None,
            })),
        };
        let _ = instance.apply_intent(addr, action_intent);
        assert_eq!(instance.sessions.len(), 0);
        assert_eq!(instance.entities.len(), 0);

        // Send ping intent without prior join — should be dropped
        let ping_intent = ClientIntent {
            intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
        };
        let _ = instance.apply_intent(addr, ping_intent);
        assert_eq!(instance.sessions.len(), 0);
        assert_eq!(instance.entities.len(), 0);
    }

    #[test]
    fn test_timeout_detection() {
        let mut instance = Instance::new(1, 30, 0, 42); // 0-second timeout for immediate expiry
        let addr: SocketAddr = "127.0.0.1:45678".parse().unwrap();

        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Charlie".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance.apply_intent(addr, join_intent);
        assert_eq!(instance.sessions.len(), 1);
        assert_eq!(instance.entities.len(), 1);

        // Advance tick, should trigger check_timeouts and clean up
        let _ = instance.tick(1);

        assert_eq!(instance.sessions.len(), 0);
        assert_eq!(instance.entities.len(), 0);
        assert_eq!(instance.entity_to_addr.len(), 0);
    }

    #[test]
    fn test_ping_and_action_intents() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:56789".parse().unwrap();

        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Dave".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance.apply_intent(addr, join_intent);
        assert_eq!(instance.sessions.len(), 1);

        let ping_intent = ClientIntent {
            intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
        };
        let _ = instance.apply_intent(addr, ping_intent);
        assert_eq!(instance.sessions.len(), 1);

        let action_intent = ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 42,
                target_direction: None,
            })),
        };
        let _ = instance.apply_intent(addr, action_intent);
        assert_eq!(instance.sessions.len(), 1);
    }

    #[test]
    fn test_rejoin_updates_player_name() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:60001".parse().unwrap();

        // Initial join
        instance.handle_join(addr, "InitialName".to_string());
        {
            let session = instance.sessions.get(&addr).unwrap();
            let entity = instance.get_entity(session.entity_id).unwrap();
            assert_eq!(entity.name, "InitialName");
        }

        // Rejoin with new name
        instance.handle_join(addr, "NewName".to_string());
        {
            let session = instance.sessions.get(&addr).unwrap();
            let entity = instance.get_entity(session.entity_id).unwrap();
            assert_eq!(entity.name, "NewName");
            assert_eq!(session.player_name, "NewName");
        }
    }

    #[test]
    fn test_create_snapshot_and_broadcast_addresses() {
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr1: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let addr2: SocketAddr = "127.0.0.1:50002".parse().unwrap();

        instance.handle_join(addr1, "Alice".to_string());
        instance.handle_join(addr2, "Bob".to_string());

        let addrs = instance.get_broadcast_addresses();
        assert_eq!(addrs.len(), 2);
        assert!(addrs.contains(&addr1));
        assert!(addrs.contains(&addr2));

        let snapshot = instance.create_snapshot(42);
        assert_eq!(snapshot.tick, 42);
        assert!(snapshot.timestamp > 0);
        assert_eq!(snapshot.entities.len(), 2);

        let names: Vec<String> = snapshot.entities.iter().map(|e| e.name.clone()).collect();
        assert!(names.contains(&"Alice".to_string()));
        assert!(names.contains(&"Bob".to_string()));
    }

    #[test]
    fn test_instance_map_bounds_clamping_on_tick() {
        use crate::world::physics::MapBounds;
        use fixed::types::I16F16;
        let mut instance = Instance::new(1, 30, 10, 42);
        instance.set_map_bounds(MapBounds::new(
            DeterministicVector2::new(I16F16::from_num(-100), I16F16::from_num(-100)),
            DeterministicVector2::new(I16F16::from_num(100), I16F16::from_num(100)),
        ));

        // 1. Point entity (no collider)
        let mut e1 = Entity::new(1, "PointEntity".to_string(), EntityType::Player);
        e1.position = DeterministicVector2::new(I16F16::from_num(90), I16F16::from_num(90));
        e1.velocity = DeterministicVector2::new(I16F16::from_num(30), I16F16::from_num(30)); // would reach 120, 120
        instance.add_entity(e1);

        // 2. Circle entity (radius 10)
        let mut e2 = Entity::new(2, "CircleEntity".to_string(), EntityType::Player)
            .with_circle_collider(I16F16::from_num(10));
        e2.position = DeterministicVector2::new(I16F16::from_num(85), I16F16::from_num(-85));
        e2.velocity = DeterministicVector2::new(I16F16::from_num(20), I16F16::from_num(-20)); // would reach 105, -105
        instance.add_entity(e2);

        // 3. AABB entity (half extents 15, 15)
        let mut e3 =
            Entity::new(3, "AABBEntity".to_string(), EntityType::Player).with_aabb_collider(
                DeterministicVector2::new(I16F16::from_num(15), I16F16::from_num(15)),
            );
        e3.position = DeterministicVector2::new(I16F16::from_num(-80), I16F16::from_num(0));
        e3.velocity = DeterministicVector2::new(I16F16::from_num(-30), I16F16::from_num(0)); // would reach -110, 0
        instance.add_entity(e3);

        let _ = instance.tick(1);

        // e1 clamped to (100, 100)
        let updated_e1 = instance.get_entity(1).unwrap();
        assert_eq!(
            updated_e1.position,
            DeterministicVector2::new(I16F16::from_num(100), I16F16::from_num(100))
        );

        // e2 clamped to (90, -90) because radius is 10 and max is 100 / min is -100
        let updated_e2 = instance.get_entity(2).unwrap();
        assert_eq!(
            updated_e2.position,
            DeterministicVector2::new(I16F16::from_num(90), I16F16::from_num(-90))
        );

        // e3 clamped to (-85, 0) because half_extent.x is 15 and min is -100
        let updated_e3 = instance.get_entity(3).unwrap();
        assert_eq!(
            updated_e3.position,
            DeterministicVector2::new(I16F16::from_num(-85), I16F16::from_num(0))
        );
    }

    #[test]
    fn test_instance_static_obstacle_management() {
        use crate::world::physics::{ColliderShape, DeterministicCircle, StaticObstacle};
        use fixed::types::I16F16;

        let mut instance = Instance::new(1, 30, 10, 42);
        let obs1 = StaticObstacle::solid_wall(
            1,
            ColliderShape::Circle(DeterministicCircle::new(
                DeterministicVector2::new(I16F16::from_num(10), I16F16::from_num(20)),
                I16F16::from_num(5),
            )),
        );
        let obs2 = StaticObstacle::trigger_zone(
            2,
            ColliderShape::Circle(DeterministicCircle::new(
                DeterministicVector2::new(I16F16::from_num(50), I16F16::from_num(50)),
                I16F16::from_num(10),
            )),
        );

        instance.add_static_obstacle(obs1.clone());
        instance.add_static_obstacle(obs2.clone());

        assert_eq!(instance.static_obstacles.len(), 2);
        assert_eq!(instance.get_static_obstacle(1), Some(&obs1));
        assert_eq!(instance.get_static_obstacle(2), Some(&obs2));

        let removed = instance.remove_static_obstacle(1);
        assert_eq!(removed, Some(obs1));
        assert_eq!(instance.static_obstacles.len(), 1);
        assert_eq!(instance.get_static_obstacle(1), None);
    }

    #[test]
    fn test_explicit_move_to_pos_intent_and_preemption() {
        use crate::network::packets::MoveToPositionIntent;
        let mut instance = Instance::new(1, 30, 10, 42);
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        // 0. Load navigation Lua stub
        let script = r#"
            function on_move_intent(id, x, y)
                Loci.Commands.set_velocity(id, Loci.Vector2(x, y))
            end
            function on_nav_intent(id, x, y)
                Loci.Commands.set_navigation_target(id, Loci.Vector2(x, y))
            end
        "#;
        instance.load_script(script).unwrap();

        // 1. Join
        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance.apply_intent(addr, join_intent);

        // 2. MoveToPos Intent
        let target_x = I16F16::from_num(10);
        let target_y = I16F16::from_num(0);
        let move_to_pos = ClientIntent {
            intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
                target_position: Some(Vector2 {
                    x_bits: target_x.to_bits(),
                    y_bits: target_y.to_bits(),
                }),
            })),
        };
        let _ = instance.apply_intent(addr, move_to_pos);

        let entity = instance.get_entity(1).unwrap();
        assert!(entity.navigation.as_ref().unwrap().is_navigating());
        assert_eq!(
            entity.navigation.as_ref().unwrap().target,
            Some(DeterministicVector2::new(target_x, target_y))
        );

        // 3. Tick: entity moves toward (10, 0) with move_speed = 1.0
        let _ = instance.tick(1);
        let entity = instance.get_entity(1).unwrap();
        assert_eq!(
            entity.velocity,
            DeterministicVector2::new(I16F16::from_num(1), I16F16::ZERO)
        );
        assert_eq!(
            entity.position,
            DeterministicVector2::new(I16F16::from_num(1), I16F16::ZERO)
        );

        // 4. Preemption by direct Move intent
        let move_intent = ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(
                    DeterministicVector2::new(I16F16::ZERO, I16F16::from_num(-2)).to_proto(),
                ),
            })),
        };
        let _ = instance.apply_intent(addr, move_intent);

        let entity = instance.get_entity(1).unwrap();
        assert!(!entity.navigation.as_ref().unwrap().is_navigating());
        assert_eq!(
            entity.velocity,
            DeterministicVector2::new(I16F16::ZERO, I16F16::from_num(-2))
        );
    }

    #[test]
    fn test_property_commands() {
        use crate::scripting::command::{Command, CommandBuffer};

        let mut instance = Instance::new(1, 30, 10, 42);
        let e = Entity::new(1, "Player1".to_string(), EntityType::Player);
        instance.add_entity(e);

        let mut cmd_buf = CommandBuffer::new();
        cmd_buf.push(Command::SetEntityProperty {
            entity_id: 1,
            key: "health".to_string(),
            value: "100".to_string(),
        });
        cmd_buf.push(Command::SetGlobalProperty {
            key: "round_number".to_string(),
            value: "2".to_string(),
        });

        cmd_buf.flush_and_apply(&mut instance);

        assert_eq!(
            instance
                .get_entity(1)
                .unwrap()
                .properties
                .get("health")
                .unwrap(),
            "100"
        );
        assert_eq!(instance.globals.get("round_number").unwrap(), "2");
    }

    #[test]
    fn test_hash_stability() {
        use prost::Message;

        let mut instance1 = Instance::new(1, 30, 10, 42);
        let mut e1 = Entity::new(1, "Player1".to_string(), EntityType::Player);
        e1.properties
            .insert("health".to_string(), "100".to_string());
        e1.properties.insert("team".to_string(), "red".to_string());
        instance1.add_entity(e1);
        let snap1 = instance1.create_snapshot(1);
        let mut buf1 = Vec::new();
        snap1.encode(&mut buf1).unwrap();

        let mut instance2 = Instance::new(1, 30, 10, 42);
        let mut e2 = Entity::new(1, "Player1".to_string(), EntityType::Player);
        // Insert in reverse order to ensure BTreeMap sorts it internally
        e2.properties.insert("team".to_string(), "red".to_string());
        e2.properties
            .insert("health".to_string(), "100".to_string());
        instance2.add_entity(e2);
        let snap2 = instance2.create_snapshot(1);
        let mut buf2 = Vec::new();
        snap2.encode(&mut buf2).unwrap();

        // Prove ADR-0007 compliance: iteration order and hence serialization bytes are identical
        assert_eq!(buf1, buf2);
    }

    #[test]
    fn test_timer_determinism_and_execution_order() {
        use crate::world::instance::ActiveTimer;
        use crate::world::instance::MatchState;

        let mut instance = Instance::new(1, 30, 10, 12345);
        instance.state = MatchState::Running;

        // Add timers out of alphabetical order
        instance.active_timers.insert(
            "timer_B".to_string(),
            ActiveTimer {
                timer_id: "timer_B".to_string(),
                remaining_ticks: 1,
            },
        );
        instance.active_timers.insert(
            "timer_A".to_string(),
            ActiveTimer {
                timer_id: "timer_A".to_string(),
                remaining_ticks: 1,
            },
        );

        // Add a script that logs timer completion
        instance
            .script_engine
            .load_script(
                r#"
            _G.timer_log = _G.timer_log or {}
            function on_timer_complete(timer_id)
                table.insert(_G.timer_log, timer_id)
            end
        "#,
            )
            .unwrap();

        let _ = instance.tick(1);

        assert!(instance.active_timers.is_empty());

        // Verify execution order in Lua
        instance
            .script_engine
            .lua()
            .scope(|_scope| {
                let log: mlua::Table = instance
                    .script_engine
                    .lua()
                    .globals()
                    .get("timer_log")
                    .unwrap();
                let first: String = log.get(1).unwrap();
                let second: String = log.get(2).unwrap();

                assert_eq!(first, "timer_A");
                assert_eq!(second, "timer_B");
                Ok::<(), mlua::Error>(())
            })
            .unwrap();
    }

    #[test]
    fn test_match_state_machine_lock() {
        use crate::world::instance::MatchState;

        let mut instance = Instance::new(1, 30, 10, 12345);
        instance.state = MatchState::Paused;

        // Load a script to track callbacks
        instance
            .script_engine
            .load_script(
                r#"
            _G.tick_called = false
            _G.join_called = false
            
            function on_tick(tick)
                _G.tick_called = true
            end
            
            function on_player_join(entity_id)
                _G.join_called = true
            end
        "#,
            )
            .unwrap();

        let _ = instance.tick(1);

        // Tick should be skipped because we're paused
        let tick_called: bool = instance
            .script_engine
            .lua()
            .globals()
            .get("tick_called")
            .unwrap();
        assert!(!tick_called);

        // But join events should still process
        use crate::network::packets::{ClientIntent, JoinIntent, client_intent};
        let join_intent = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
            schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
        };
        let _ = instance
            .apply_intent("127.0.0.1:1234".parse().unwrap(), join_intent);

        let join_called: bool = instance
            .script_engine
            .lua()
            .globals()
            .get("join_called")
            .unwrap();
        assert!(join_called);
    }

    #[test]
    fn test_intent_filtering_when_ended() {
        use crate::network::packets::{
            ActionIntent, ClientIntent, MoveIntent, PingIntent, Vector2, client_intent,
        };
        use crate::world::instance::MatchState;

        let mut instance = Instance::new(1, 30, 10, 12345);
        instance.state = MatchState::Ended {
            winner_data: "Alice".to_string(),
        };

        let action_intent = ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: None,
            })),
        };

        let move_intent = ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: 1,
                    y_bits: 0,
                }),
            })),
        };

        let ping_intent = ClientIntent {
            intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
        };

        let addr: std::net::SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // These should be ignored and return Ok(None)
        let res_action = instance.apply_intent(addr, action_intent);
        assert!(matches!(res_action, ApplyIntentResult::Ok(None)));

        let res_move = instance.apply_intent(addr, move_intent);
        assert!(matches!(res_move, ApplyIntentResult::Ok(None)));

        let res_ping = instance.apply_intent(addr, ping_intent);
        assert!(matches!(res_ping, ApplyIntentResult::Ok(None)));
    }

    #[test]
    fn test_apply_intent_with_seq_sets_join_and_resume_response_sequence_id() {
        let mut instance = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
        let addr1: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let addr2: SocketAddr = "127.0.0.1:41002".parse().unwrap();

        let join_pkt = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
            })),
        };
        let res = instance.apply_intent_with_seq(addr1, 42, join_pkt);
        assert!(matches!(res, ApplyIntentResult::Ok(Some(_))));

        let responses = instance.drain_pending_responses();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].0, addr1);
        assert_eq!(responses[0].2.sequence_id, 42);
        assert_eq!(responses[0].2.status, "joined");
        assert!(responses[0].2.entity_id > 0);
        let joined_entity_id = responses[0].2.entity_id;
        assert_eq!(
            joined_entity_id,
            instance.get_session(&addr1).unwrap().entity_id
        );
        let token = responses[0].2.session_token.clone();
        assert!(!token.is_empty());

        let resume_pkt = ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: token,
                client_capabilities: 0,
                access_token: String::new(),
            })),
        };
        let resume_res = instance.apply_intent_with_seq(addr2, 99, resume_pkt);
        assert!(matches!(resume_res, ApplyIntentResult::Ok(Some(_))));

        let resume_responses = instance.drain_pending_responses();
        assert_eq!(resume_responses.len(), 1);
        assert_eq!(resume_responses[0].0, addr2);
        assert_eq!(resume_responses[0].2.sequence_id, 99);
        assert_eq!(resume_responses[0].2.status, "resumed");
        assert_eq!(resume_responses[0].2.entity_id, joined_entity_id);
    }

    fn make_join_pkt(
        addr: SocketAddr,
        seq: u64,
        name: &str,
        schema_version: u32,
        session_token: &str,
        access_token: &str,
        caps: u32,
    ) -> InboundClientPacket {
        InboundClientPacket {
            addr,
            sequence_id: seq,
            timestamp: 0,
            room_id: 1,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: Instant::now(),
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: name.to_string(),
                    schema_version,
                    session_token: session_token.to_string(),
                    client_capabilities: caps,
                    access_token: access_token.to_string(),
                })),
            },
        }
    }

    #[test]
    fn test_max_players_validation_and_admission_matrix() {
        assert!(Instance::new(1, 30, 10, 42).try_with_max_players(0).is_err());

        let mut inst = Instance::new(1, 30, 10, 42)
            .with_grace_period_secs(30)
            .try_with_max_players(2)
            .unwrap();
        let a1: SocketAddr = "127.0.0.1:44001".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:44002".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:44003".parse().unwrap();
        let a4: SocketAddr = "127.0.0.1:44004".parse().unwrap();

        let r1 = inst.handle_join_with_token(a1, "A".into(), None).unwrap();
        let tok_a = r1.session_token().to_string();
        let epoch_a = inst.get_session(&a1).unwrap().session_epoch;
        inst.sessions.get_mut(&a1).unwrap().last_movement_sequence_id = Some(77);
        inst.sessions.get_mut(&a1).unwrap().last_acked_snapshot_tick = 12;

        let _r2 = inst.handle_join_with_token(a2, "B".into(), None).unwrap();
        assert_eq!(inst.occupied_player_slots(), 2);

        // Fresh join at capacity rejected without mutating IDs or entities.
        let before_next_entity = inst.next_entity_id.get();
        let err = inst
            .handle_join_with_token(a3, "C".into(), None)
            .unwrap_err();
        assert_eq!(err, JoinError::RoomFull { max_players: 2 });
        assert_eq!(inst.next_entity_id.get(), before_next_entity);
        assert_eq!(inst.entities.len(), 2);

        // Inbound fresh join at capacity returns Unbound rejection with no replay entry.
        let res = inst.apply_inbound_packet(make_join_pkt(a3, 1, "C", SCHEMA_VERSION, "", "", 0));
        assert!(matches!(
            res,
            ApplyIntentResult::Rejected {
                replay_entry: None,
                scope: RejectionScope::Unbound,
                ..
            }
        ));

        // Same-address active rejoin allowed at capacity; preserves epoch & movement seq, resets snapshot baseline.
        let rejoin = inst
            .handle_join_with_token(a1, "A".into(), Some(&tok_a))
            .unwrap();
        assert!(rejoin.is_resume());
        let sess_a = inst.get_session(&a1).unwrap();
        assert_eq!(sess_a.session_epoch, epoch_a);
        assert_eq!(sess_a.last_movement_sequence_id, Some(77));
        assert_eq!(sess_a.last_acked_snapshot_tick, 0);

        // Active rebind to free address allowed at capacity; allocates new epoch.
        let rebind = inst
            .handle_join_with_token(a3, "A".into(), Some(&tok_a))
            .unwrap();
        assert!(rebind.is_resume());
        assert_ne!(inst.get_session(&a3).unwrap().session_epoch, epoch_a);
        assert_eq!(inst.occupied_player_slots(), 2);

        // Grace period reserves slot; fresh join at capacity is still rejected.
        let t0 = inst.get_session(&a3).unwrap().last_seen;
        let _ = inst
            .sweep_timeouts_for_loop_outcome_at(t0 + std::time::Duration::from_secs(11))
            .unwrap();
        assert_eq!(inst.sessions.len(), 0);
        assert_eq!(inst.disconnected_sessions.len(), 2);
        assert_eq!(inst.occupied_player_slots(), 2);
        assert_eq!(
            inst.handle_join_with_token(a4, "D".into(), None)
                .unwrap_err(),
            JoinError::RoomFull { max_players: 2 }
        );

        // Grace resume to free address allowed at capacity.
        let resumed = inst
            .handle_join_with_token(a4, "A".into(), Some(&tok_a))
            .unwrap();
        assert!(resumed.is_resume());
        assert_eq!(inst.occupied_player_slots(), 2);
    }

    #[test]
    fn test_r404_occupied_address_rejection_and_recovery() {
        for max_players in [Some(2), Some(8)] {
            let mut inst = Instance::new(1, 30, 10, 42)
                .with_grace_period_secs(30)
                .with_access_token("secret_invite");
            inst.set_max_players(max_players).unwrap();

            let script = r#"
                JOIN_CALLS = 0
                function on_player_join(id)
                    JOIN_CALLS = JOIN_CALLS + 1
                end
            "#;
            inst.load_script(script).unwrap();

            let addr_a: SocketAddr = "127.0.0.1:45001".parse().unwrap();
            let addr_b: SocketAddr = "127.0.0.1:45002".parse().unwrap();
            let addr_free: SocketAddr = "127.0.0.1:45003".parse().unwrap();

            let t0 = Instant::now();
            let join_a = inst
                .handle_join_with_token_at(addr_a, "Alice".into(), None, t0)
                .unwrap();
            let tok_a = join_a.session_token().to_string();
            let epoch_a = inst.get_session(&addr_a).unwrap().session_epoch;
            let _join_b = inst
                .handle_join_with_token_at(addr_b, "Bob".into(), None, t0)
                .unwrap();
            let epoch_b = inst.get_session(&addr_b).unwrap().session_epoch;
            let id_b = inst.get_session(&addr_b).unwrap().entity_id;

            // Active A trying to rebind to active B's address (direct + inbound) must fail cleanly.
            let next_eid_before = inst.next_entity_id.get();
            assert_eq!(
                inst.handle_join_with_token_at(addr_b, "Alice".into(), Some(&tok_a), t0)
                    .unwrap_err(),
                JoinError::AddressOccupied
            );
            assert_eq!(inst.next_entity_id.get(), next_eid_before);
            assert_eq!(inst.get_session(&addr_a).unwrap().session_epoch, epoch_a);
            assert_eq!(inst.get_session(&addr_b).unwrap().session_epoch, epoch_b);
            assert_eq!(inst.get_session(&addr_b).unwrap().entity_id, id_b);

            let inbound_res = inst.apply_inbound_packet_at(
                make_join_pkt(addr_b, 99, "Alice", SCHEMA_VERSION, &tok_a, "", 0),
                t0,
            );
            match inbound_res {
                ApplyIntentResult::Rejected {
                    reason,
                    replay_entry,
                    scope,
                } => {
                    assert!(replay_entry.is_none());
                    assert_eq!(scope, RejectionScope::Unbound);
                    assert!(!reason.contains(&tok_a));
                    assert!(!reason.contains(&epoch_b.to_string()));
                }
                other => panic!("Expected Rejected, got {other:?}"),
            }

            // Schema & auth checks still run before conflict disclosure.
            let bad_ver = inst.apply_inbound_packet_at(
                make_join_pkt(addr_b, 100, "Alice", 999, &tok_a, "", 0),
                t0,
            );
            assert!(matches!(
                bad_ver,
                ApplyIntentResult::Rejected {
                    reason,
                    replay_entry: None,
                    scope: RejectionScope::Unbound,
                } if reason.contains("Version mismatch")
            ));
            let bad_auth = inst.apply_inbound_packet_at(
                make_join_pkt(addr_b, 101, "Alice", SCHEMA_VERSION, "bad_tok", "", 0),
                t0,
            );
            assert!(matches!(
                bad_auth,
                ApplyIntentResult::Rejected {
                    reason,
                    replay_entry: None,
                    scope: RejectionScope::Unbound,
                } if reason.contains("access token")
            ));

            // Grace A trying to resume at active B's address must also fail cleanly.
            inst.sessions.get_mut(&addr_b).unwrap().last_seen =
                t0 + std::time::Duration::from_secs(5);
            let _ = inst
                .sweep_timeouts_for_loop_outcome_at(t0 + std::time::Duration::from_secs(11))
                .unwrap();
            assert!(inst.disconnected_sessions.contains_key(&join_a.entity_id()));
            assert!(inst.sessions.contains_key(&addr_b));

            let grace_err = inst
                .handle_join_with_token_at(addr_b, "Alice".into(), Some(&tok_a), t0)
                .unwrap_err();
            assert_eq!(grace_err, JoinError::AddressOccupied);
            assert!(inst.disconnected_sessions.contains_key(&join_a.entity_id()));
            assert_eq!(inst.get_session(&addr_b).unwrap().session_epoch, epoch_b);

            // Retry A at a free address succeeds without new invite and assigns a new epoch.
            let retry = inst
                .handle_join_with_token_at(addr_free, "Alice".into(), Some(&tok_a), t0)
                .unwrap();
            assert!(retry.is_resume());
            assert_eq!(retry.entity_id(), join_a.entity_id());
            assert_ne!(inst.get_session(&addr_free).unwrap().session_epoch, epoch_a);
            assert_eq!(inst.get_session(&addr_b).unwrap().session_epoch, epoch_b);
            assert_eq!(inst.occupied_player_slots(), 2);

            let joins: i64 = inst
                .script_engine
                .lua()
                .globals()
                .get("JOIN_CALLS")
                .unwrap();
            assert_eq!(joins, 0, "on_player_join must not run on conflicts or resume");
        }
    }

    #[test]
    fn test_full_snapshot_level1_coexists_with_wan_delta_client() {
        let mut inst = Instance::new(1, 30, 10, 42);
        inst.load_script("function on_move_intent(id, dx, dy) return true end")
            .unwrap();
        inst.set_global("mode".into(), "coexist".into());
        assert!(
            inst.try_add_static_obstacle(StaticObstacle::solid_wall(
                1,
                ColliderShape::AABB(
                    crate::world::physics::DeterministicAABB::from_center_half_extents(
                        DeterministicVector2::from_f32(0.0, 0.0),
                        DeterministicVector2::from_f32(2.0, 2.0),
                    ),
                ),
            ))
            .is_ok()
        );

        let full_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let wan_addr: SocketAddr = "127.0.0.1:41002".parse().unwrap();
        let t0 = Instant::now();

        // Client A joins at Level 1 (client_capabilities = 0: Full Snapshot)
        let res_full = inst.apply_inbound_packet_at(
            make_join_pkt(full_addr, 1, "FullClient", SCHEMA_VERSION, "", "", 0),
            t0,
        );
        let full_eid = match res_full {
            ApplyIntentResult::Ok(Some(r)) => r.entity_id,
            other => panic!("expected full client join ok, got {:?}", other),
        };
        assert!(full_eid > 0);
        let full_epoch = inst.get_session(&full_addr).unwrap().session_epoch;
        assert!(full_epoch > 0);

        // Client B joins at Level 3 (CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE)
        let wan_caps = crate::network::CAP_VERSIONED_OBSTACLES | crate::network::CAP_DELTA_STATE;
        let res_wan = inst.apply_inbound_packet_at(
            make_join_pkt(wan_addr, 1, "WanClient", SCHEMA_VERSION, "", "", wan_caps),
            t0,
        );
        let wan_eid = match res_wan {
            ApplyIntentResult::Ok(Some(r)) => r.entity_id,
            other => panic!("expected wan client join ok, got {:?}", other),
        };
        assert!(wan_eid > 0 && wan_eid != full_eid);
        let wan_epoch = inst.get_session(&wan_addr).unwrap().session_epoch;

        // Tick 1 establishes initial baseline; mutate a property at tick 2
        inst.active_tick = 1;
        inst.set_entity_property(full_eid, "hp".into(), "100".into());

        // Client A echoes room_id + session_epoch on a sequenced MoveIntent
        let move_pkt = InboundClientPacket {
            addr: full_addr,
            sequence_id: 7,
            timestamp: 100,
            room_id: inst.id,
            session_epoch: full_epoch,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(crate::network::packets::client_intent::Intent::Move(
                    crate::network::packets::MoveIntent {
                        direction: Some(DeterministicVector2::from_f32(1.0, 0.0).to_proto()),
                    },
                )),
            },
        };
        match inst.apply_inbound_packet_at(move_pkt, t0) {
            ApplyIntentResult::Ok(Some(_)) => {}
            other => panic!("expected move ok(Some(_)), got {:?}", other),
        }
        assert!(inst.get_session(&full_addr).unwrap().seen_nonzero_epoch);

        // Advance to tick 2 so tick 1 is a valid acknowledged baseline
        inst.last_simulated_tick = Some(1);
        inst.active_tick = 2;
        inst.set_entity_property(full_eid, "status".into(), "ready".into());

        // Client B acknowledges snapshot tick 1 to establish a delta baseline
        let ack_pkt = InboundClientPacket {
            addr: wan_addr,
            sequence_id: 2,
            timestamp: 100,
            room_id: inst.id,
            session_epoch: wan_epoch,
            ack_snapshot_tick: 1,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(crate::network::packets::client_intent::Intent::Ping(
                    crate::network::packets::PingIntent::default(),
                )),
            },
        };
        assert!(matches!(
            inst.apply_inbound_packet_at(ack_pkt, t0),
            ApplyIntentResult::Ok(None)
        ));

        let targets = inst.get_broadcast_targets();
        let target_full = targets.iter().find(|t| t.addr == full_addr).unwrap();
        let target_wan = targets.iter().find(|t| t.addr == wan_addr).unwrap();

        assert!(!target_full.versioned_obstacles);
        assert!(!target_full.delta_state);
        assert_eq!(target_full.session_epoch, full_epoch);
        assert_eq!(target_full.ack_movement_sequence_id, 7);

        assert!(target_wan.versioned_obstacles);
        assert!(target_wan.delta_state);
        assert_eq!(target_wan.session_epoch, wan_epoch);
        assert_eq!(target_wan.last_acked_snapshot_tick, 1);

        // Full client receives full unfragmented snapshot with obstacles and all properties
        let ws_full = inst.create_delta_snapshot(2, 0, !target_full.versioned_obstacles);
        assert!(!ws_full.is_delta);
        assert_eq!(ws_full.baseline_tick, 0);
        assert_eq!(ws_full.obstacles.len(), 1);
        let full_ent = ws_full.entities.iter().find(|e| e.id == full_eid).unwrap();
        assert!(full_ent.properties.iter().any(|p| p.key == "hp" && p.value == "100"));
        assert!(full_ent.properties.iter().any(|p| p.key == "status" && p.value == "ready"));

        // WAN client receives compact delta without obstacles and with changed properties only
        let ws_wan = inst.create_delta_snapshot(
            2,
            target_wan.last_acked_snapshot_tick,
            !target_wan.versioned_obstacles,
        );
        assert!(ws_wan.is_delta);
        assert_eq!(ws_wan.baseline_tick, 1);
        assert!(ws_wan.obstacles.is_empty());
        let wan_ent = ws_wan.entities.iter().find(|e| e.id == full_eid).unwrap();
        assert!(!wan_ent.properties.iter().any(|p| p.key == "hp"));
        assert!(wan_ent.properties.iter().any(|p| p.key == "status" && p.value == "ready"));
    }
}
