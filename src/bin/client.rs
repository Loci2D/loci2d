use chrono::Local;
use loci2d::network::{
    ActionIntent, CAP_DELTA_STATE, CAP_VERSIONED_OBSTACLES, ClientIntent, DisconnectIntent,
    EntityState, EntityType, GamePacket, JoinIntent, MAX_LOGICAL_WORLD_STATE_BYTES,
    MAX_WORLD_STATE_FRAGMENTS, MatchLifecycleState, MoveIntent, MoveToPositionIntent, ObstacleShape,
    ObstacleSyncChunk, ObstacleSyncRequest, PingIntent, Pong, Property, ServerPacket,
    ServerResponse, StaticObstacleState, Vector2, WorldState, WorldStateFragment, client_intent,
    is_u32_version_newer, server_packet,
};
use loci2d::world::instance::SCHEMA_VERSION;
use prost::Message;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_SERVER_ADDR: &str = "127.0.0.1:8080";
const RECV_BUFFER_SIZE: usize = 65535;
const KEEPALIVE_INTERVAL_MS: u64 = 2000;
const WAN_DELTA_KEEPALIVE_INTERVAL_MS: u64 = 150;
const HEARTBEAT_POLL_INTERVAL_MS: u64 = 20;
const STREAM_THROTTLE_MS: u64 = 1000;
const OBSTACLE_SYNC_RETRY_MS: u64 = 250;
const FIXED_POINT_SCALE: f32 = 65536.0;

fn keepalive_interval_for_mode(delta_enabled: bool, is_spectator: bool) -> Duration {
    if delta_enabled && !is_spectator {
        Duration::from_millis(WAN_DELTA_KEEPALIVE_INTERVAL_MS)
    } else {
        Duration::from_millis(KEEPALIVE_INTERVAL_MS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientCliOptions {
    server_addr: String,
    room_id: u64,
    versioned_obstacles: bool,
    delta_state: bool,
    access_token: String,
    spectate: bool,
    keepalive: bool,
    show_help: bool,
}

fn parse_cli_args(args: &[String], env_server_addr: Option<String>) -> Result<ClientCliOptions, String> {
    let mut opts = ClientCliOptions {
        server_addr: env_server_addr
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_ADDR.to_string()),
        room_id: 0,
        versioned_obstacles: false,
        delta_state: false,
        access_token: String::new(),
        spectate: false,
        keepalive: true,
        show_help: false,
    };

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--server" | "-a" => {
                if i + 1 >= args.len() {
                    return Err(format!("{} requires a host:port argument", args[i]));
                }
                opts.server_addr = args[i + 1].clone();
                i += 2;
            }
            "--room" => {
                if i + 1 >= args.len() {
                    return Err("--room requires a numeric room ID argument".to_string());
                }
                opts.room_id = args[i + 1]
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --room value '{}': expected u64", args[i + 1]))?;
                i += 2;
            }
            "--versioned-obstacles" => {
                opts.versioned_obstacles = true;
                i += 1;
            }
            "--delta-state" | "--wan" => {
                opts.versioned_obstacles = true;
                opts.delta_state = true;
                i += 1;
            }
            "--access-token" => {
                if i + 1 >= args.len() {
                    return Err("--access-token requires an invite token argument".to_string());
                }
                opts.access_token = args[i + 1].clone();
                i += 2;
            }
            "--spectate" | "--replay" | "-s" => {
                opts.spectate = true;
                i += 1;
            }
            "--no-keepalive" => {
                opts.keepalive = false;
                i += 1;
            }
            "--help" | "-h" => {
                opts.show_help = true;
                i += 1;
            }
            unknown => {
                return Err(format!("Unknown argument: '{}'. Use --help for usage.", unknown));
            }
        }
    }

    Ok(opts)
}

fn resolve_server_addr(raw: &str) -> Result<SocketAddr, String> {
    let mut addrs = raw
        .to_socket_addrs()
        .map_err(|e| format!("Invalid server address '{}': {}", raw, e))?;
    addrs
        .find(|a| a.is_ipv4())
        .or_else(|| raw.to_socket_addrs().ok().and_then(|mut it| it.next()))
        .ok_or_else(|| format!("Could not resolve server address '{}'", raw))
}

fn parse_join_command(cmd: &str) -> Result<(String, String), String> {
    let trimmed = cmd.trim();
    let rest = if trimmed == "join" {
        ""
    } else if let Some(after) = trimmed.strip_prefix("join ") {
        after.trim()
    } else {
        return Err("Usage: join <name> [--token <token>]".to_string());
    };

    if rest.is_empty() {
        return Ok(("Player".to_string(), String::new()));
    }

    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if let Some(flag_idx) = tokens.iter().position(|&t| t == "--token") {
        if flag_idx + 1 >= tokens.len() || flag_idx + 2 != tokens.len() {
            return Err("Usage: join <name> [--token <token>]".to_string());
        }
        let name_part = tokens[..flag_idx].join(" ");
        let player_name = if name_part.is_empty() {
            "Player".to_string()
        } else {
            name_part
        };
        let session_token = tokens[flag_idx + 1].to_string();
        return Ok((player_name, session_token));
    }

    Ok((tokens.join(" "), String::new()))
}

#[derive(Debug, Default, Clone, PartialEq)]
struct PendingWsFragments {
    fragment_count: u32,
    total_bytes: usize,
    fragments: BTreeMap<u32, Vec<u8>>,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct SessionState {
    last_player_name: Option<String>,
    session_token: Option<String>,
    pending_join_seq: Option<u64>,
    active_room_id: Option<u64>,
    active_session_epoch: Option<u32>,
    legacy_server: bool,
    spectator_mode: bool,
    last_ack_movement_seq: u64,
    last_applied_snapshot_tick: Option<u64>,
    latest_state: Option<WorldState>,
    needs_keyframe: bool,
    last_keyframe_request_at: Option<Instant>,
    cached_entities: BTreeMap<u64, EntityState>,
    cached_globals: BTreeMap<String, String>,
    pending_ws_fragments: BTreeMap<u64, PendingWsFragments>,
    latest_snapshot_obstacles_version: Option<u32>,
    assembled_obstacles_version: Option<u32>,
    assembled_obstacles: Vec<StaticObstacleState>,
    pending_obstacle_version: Option<u32>,
    pending_obstacle_chunk_count: u32,
    pending_obstacle_chunks: BTreeMap<u32, Vec<StaticObstacleState>>,
    last_obstacle_sync_request_at: Option<Instant>,
    inflight_pings: BTreeMap<u64, Instant>,
    last_app_rtt_ms: Option<f64>,
    last_transport_rtt_ms: Option<f64>,
}

impl SessionState {
    fn begin_join(&mut self, player_name: String, seq_id: u64, explicit_token: &str) {
        self.spectator_mode = false;
        self.last_player_name = Some(player_name);
        self.pending_join_seq = Some(seq_id);
        if explicit_token.is_empty() {
            self.session_token = None;
        } else {
            self.session_token = Some(explicit_token.to_string());
        }
    }

    fn prepare_resume(&mut self, seq_id: u64) -> Option<(String, String)> {
        let name = self.last_player_name.clone()?;
        let token = self.session_token.clone().filter(|t| !t.is_empty())?;
        self.spectator_mode = false;
        self.pending_join_seq = Some(seq_id);
        Some((name, token))
    }

    fn reset_sync_caches(&mut self) {
        self.last_ack_movement_seq = 0;
        self.last_applied_snapshot_tick = None;
        self.latest_state = None;
        self.needs_keyframe = false;
        self.last_keyframe_request_at = None;
        self.cached_entities.clear();
        self.cached_globals.clear();
        self.pending_ws_fragments.clear();
        self.latest_snapshot_obstacles_version = None;
        self.assembled_obstacles_version = None;
        self.assembled_obstacles.clear();
        self.pending_obstacle_version = None;
        self.pending_obstacle_chunk_count = 0;
        self.pending_obstacle_chunks.clear();
        self.last_obstacle_sync_request_at = None;
        self.inflight_pings.clear();
        self.last_app_rtt_ms = None;
        self.last_transport_rtt_ms = None;
    }

    fn clear_on_leave(&mut self) {
        self.pending_join_seq = None;
        self.session_token = None;
        self.active_room_id = None;
        self.active_session_epoch = None;
        self.legacy_server = false;
        self.reset_sync_caches();
    }

    fn matches_active_session(&self, pkt_room_id: u64, pkt_epoch: u32) -> bool {
        if self.spectator_mode {
            return true;
        }
        if self.legacy_server {
            return pkt_room_id == 0 && pkt_epoch == 0;
        }
        self.active_room_id == Some(pkt_room_id)
            && self.active_session_epoch == Some(pkt_epoch)
            && pkt_epoch != 0
    }

    fn record_ping_sent(&mut self, seq: u64, now: Instant) {
        self.inflight_pings.insert(seq, now);
        while self.inflight_pings.len() > 64 {
            if let Some(&oldest) = self.inflight_pings.keys().next() {
                self.inflight_pings.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn apply_pong(&mut self, pong: &Pong, now: Instant) -> Option<f64> {
        let sent_at = self.inflight_pings.remove(&pong.client_sequence_id)?;
        let app_rtt_ms = now.saturating_duration_since(sent_at).as_secs_f64() * 1000.0;
        let hold_ms = pong.server_hold_us as f64 / 1000.0;
        let transport_rtt_ms = (app_rtt_ms - hold_ms).max(0.0);
        self.last_app_rtt_ms = Some(app_rtt_ms);
        self.last_transport_rtt_ms = Some(transport_rtt_ms);
        Some(transport_rtt_ms)
    }

    fn current_client_rtt_us(&self) -> u32 {
        self.last_transport_rtt_ms
            .map_or(0, |ms| (ms * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32)
    }

    fn apply_server_response(&mut self, resp: &ServerResponse) -> bool {
        if self.pending_join_seq != Some(resp.sequence_id) {
            return false;
        }
        self.pending_join_seq = None;
        if (resp.status == "joined" || resp.status == "resumed") && !resp.session_token.is_empty() {
            let is_legacy = resp.room_id == 0 && resp.session_epoch == 0;
            let session_changed = if is_legacy {
                !self.legacy_server
            } else {
                self.legacy_server
                    || self.active_room_id != Some(resp.room_id)
                    || self.active_session_epoch != Some(resp.session_epoch)
            };
            if is_legacy {
                self.legacy_server = true;
                self.active_room_id = Some(0);
                self.active_session_epoch = Some(0);
            } else {
                self.legacy_server = false;
                self.active_room_id = Some(resp.room_id);
                self.active_session_epoch = Some(resp.session_epoch);
            }
            if session_changed {
                self.reset_sync_caches();
            } else {
                // Same-address rejoin: clear applied tick/fragments so a fresh keyframe is accepted
                self.last_applied_snapshot_tick = None;
                self.latest_state = None;
                self.needs_keyframe = false;
                self.last_keyframe_request_at = None;
                self.pending_ws_fragments.clear();
            }
            self.session_token = Some(resp.session_token.clone());
            true
        } else {
            false
        }
    }

    /// Merges a full or delta `WorldState` into cached entity/global state and returns
    /// the materialized full `WorldState`, or `None` if stale/missing baseline.
    fn apply_world_state(&mut self, ws: &WorldState, ack_movement_seq: u64) -> Option<WorldState> {
        if self
            .last_applied_snapshot_tick
            .is_some_and(|last| ws.tick <= last)
        {
            return None;
        }

        if ws.is_delta {
            let has_baseline = ws.baseline_tick > 0
                && self
                    .last_applied_snapshot_tick
                    .is_some_and(|last| ws.baseline_tick <= last);
            if !has_baseline {
                self.needs_keyframe = true;
                return None;
            }
            let mut next_entities = BTreeMap::new();
            for incoming in &ws.entities {
                let mut merged = incoming.clone();
                if let Some(prev) = self.cached_entities.get(&incoming.id) {
                    if merged.name.is_empty() {
                        merged.name = prev.name.clone();
                    }
                    let mut prop_map: BTreeMap<String, String> = prev
                        .properties
                        .iter()
                        .map(|p| (p.key.clone(), p.value.clone()))
                        .collect();
                    for p in &incoming.properties {
                        prop_map.insert(p.key.clone(), p.value.clone());
                    }
                    merged.properties = prop_map
                        .into_iter()
                        .map(|(key, value)| Property { key, value })
                        .collect();
                }
                next_entities.insert(merged.id, merged);
            }
            self.cached_entities = next_entities;

            for g in &ws.globals {
                self.cached_globals.insert(g.key.clone(), g.value.clone());
            }
        } else {
            self.cached_entities = ws
                .entities
                .iter()
                .map(|e| (e.id, e.clone()))
                .collect();
            self.cached_globals = ws
                .globals
                .iter()
                .map(|g| (g.key.clone(), g.value.clone()))
                .collect();
        }

        self.last_applied_snapshot_tick = Some(ws.tick);
        self.last_ack_movement_seq = ack_movement_seq;
        if !ws.is_delta {
            self.needs_keyframe = false;
            self.last_keyframe_request_at = None;
        }
        if ws.obstacles_version > 0
            && self
                .latest_snapshot_obstacles_version
                .is_none_or(|cur| is_u32_version_newer(ws.obstacles_version, cur))
        {
            self.latest_snapshot_obstacles_version = Some(ws.obstacles_version);
        }

        let mut materialized = ws.clone();
        materialized.is_delta = false;
        materialized.baseline_tick = 0;
        materialized.entities = self.cached_entities.values().cloned().collect();
        materialized.globals = self
            .cached_globals
            .iter()
            .map(|(k, v)| Property {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        Some(materialized)
    }

    /// Buffers a `WorldStateFragment` and atomically decodes & applies the `WorldState`
    /// once all fragments for `frag.tick` have arrived.
    fn apply_world_state_fragment(
        &mut self,
        frag: &WorldStateFragment,
        ack_movement_seq: u64,
    ) -> Option<WorldState> {
        if frag.fragment_count == 0
            || frag.fragment_count > MAX_WORLD_STATE_FRAGMENTS
            || frag.fragment_index >= frag.fragment_count
            || frag.payload.len() > MAX_LOGICAL_WORLD_STATE_BYTES
        {
            return None;
        }
        if self
            .last_applied_snapshot_tick
            .is_some_and(|last| frag.tick <= last)
        {
            return None;
        }

        let mut overflowed = false;
        let complete_bytes = {
            let entry = self.pending_ws_fragments.entry(frag.tick).or_default();
            if entry.fragment_count != frag.fragment_count {
                entry.fragment_count = frag.fragment_count;
                entry.total_bytes = 0;
                entry.fragments.clear();
            }
            let prev_len = entry.fragments.get(&frag.fragment_index).map_or(0, Vec::len);
            let new_total = entry
                .total_bytes
                .checked_sub(prev_len)
                .and_then(|b| b.checked_add(frag.payload.len()));
            match new_total {
                Some(total) if total <= MAX_LOGICAL_WORLD_STATE_BYTES => {
                    entry.total_bytes = total;
                    entry.fragments.insert(frag.fragment_index, frag.payload.clone());
                    if entry.fragments.len() == frag.fragment_count as usize {
                        let mut combined = Vec::with_capacity(entry.total_bytes);
                        for idx in 0..frag.fragment_count {
                            combined.extend_from_slice(entry.fragments.get(&idx)?);
                        }
                        if combined.len() <= MAX_LOGICAL_WORLD_STATE_BYTES {
                            Some(combined)
                        } else {
                            overflowed = true;
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => {
                    overflowed = true;
                    None
                }
            }
        };
        if overflowed {
            self.pending_ws_fragments.remove(&frag.tick);
            return None;
        }

        while self.pending_ws_fragments.len() > 2 {
            if let Some(&oldest) = self.pending_ws_fragments.keys().next() {
                self.pending_ws_fragments.remove(&oldest);
            } else {
                break;
            }
        }

        let bytes = complete_bytes?;
        self.pending_ws_fragments.remove(&frag.tick);
        let ws = WorldState::decode(&bytes[..]).ok()?;
        if ws.tick != frag.tick {
            return None;
        }
        self.apply_world_state(&ws, ack_movement_seq)
    }

    /// Buffers an `ObstacleSyncChunk` and returns `true` when the complete obstacle
    /// set for `chunk.obstacles_version` has been assembled. Ignores stale versions
    /// without disrupting newer in-progress assemblies (R4).
    fn apply_obstacle_chunk(&mut self, chunk: &ObstacleSyncChunk) -> bool {
        if chunk.chunk_count == 0 || chunk.chunk_index >= chunk.chunk_count {
            return false;
        }
        if self
            .assembled_obstacles_version
            .is_some_and(|cur| !is_u32_version_newer(chunk.obstacles_version, cur))
        {
            return false;
        }
        if self
            .latest_snapshot_obstacles_version
            .is_some_and(|snap_ver| is_u32_version_newer(snap_ver, chunk.obstacles_version))
        {
            return false;
        }
        if self
            .pending_obstacle_version
            .is_some_and(|pending| is_u32_version_newer(pending, chunk.obstacles_version))
        {
            return false;
        }

        if self.pending_obstacle_version != Some(chunk.obstacles_version)
            || self.pending_obstacle_chunk_count != chunk.chunk_count
        {
            self.pending_obstacle_version = Some(chunk.obstacles_version);
            self.pending_obstacle_chunk_count = chunk.chunk_count;
            self.pending_obstacle_chunks.clear();
        }
        self.pending_obstacle_chunks
            .insert(chunk.chunk_index, chunk.obstacles.clone());
        if self.pending_obstacle_chunks.len() == chunk.chunk_count as usize {
            let mut combined = Vec::new();
            for obstacles in self.pending_obstacle_chunks.values() {
                combined.extend(obstacles.iter().cloned());
            }
            self.assembled_obstacles_version = Some(chunk.obstacles_version);
            self.assembled_obstacles = combined;
            self.pending_obstacle_chunks.clear();
            self.pending_obstacle_version = None;
            self.pending_obstacle_chunk_count = 0;
            true
        } else {
            false
        }
    }

    /// Returns a throttled `ObstacleSyncRequest` when the latest known obstacle version
    /// (from snapshots or partial chunks) is ahead of `assembled_obstacles_version` (R5).
    /// Disabled on legacy servers and spectator mode.
    fn next_obstacle_sync_request(
        &mut self,
        now: Instant,
        versioned_enabled: bool,
        retry_interval: Duration,
    ) -> Option<ObstacleSyncRequest> {
        if !versioned_enabled
            || self.spectator_mode
            || self.legacy_server
            || self.active_session_epoch.is_none()
        {
            return None;
        }
        let target_ver = match (
            self.latest_snapshot_obstacles_version,
            self.pending_obstacle_version,
        ) {
            (Some(s), Some(p)) => Some(if is_u32_version_newer(p, s) { p } else { s }),
            (Some(s), None) => Some(s),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        }?;
        if target_ver == 0 {
            return None;
        }
        if self
            .assembled_obstacles_version
            .is_some_and(|cur| !is_u32_version_newer(target_ver, cur))
        {
            return None;
        }
        if self
            .last_obstacle_sync_request_at
            .is_some_and(|last| now.duration_since(last) < retry_interval)
        {
            return None;
        }
        self.last_obstacle_sync_request_at = Some(now);

        let missing_chunks = if self.pending_obstacle_version == Some(target_ver)
            && self.pending_obstacle_chunk_count > 0
        {
            (0..self.pending_obstacle_chunk_count)
                .filter(|idx| !self.pending_obstacle_chunks.contains_key(idx))
                .collect()
        } else {
            Vec::new()
        };

        Some(ObstacleSyncRequest {
            expected_version: target_ver,
            missing_chunks,
        })
    }

    /// Returns `true` when the delta receiver lost its baseline and should send an
    /// explicit `request_keyframe = true` packet (throttled by `retry_interval`, P1.3).
    fn next_keyframe_request(
        &mut self,
        now: Instant,
        delta_enabled: bool,
        retry_interval: Duration,
    ) -> bool {
        if !delta_enabled
            || !self.needs_keyframe
            || self.spectator_mode
            || self.legacy_server
            || self.active_session_epoch.is_none()
        {
            return false;
        }
        if self
            .last_keyframe_request_at
            .is_some_and(|last| now.duration_since(last) < retry_interval)
        {
            return false;
        }
        self.last_keyframe_request_at = Some(now);
        true
    }
}

fn clear_session_state(is_connected: &AtomicBool, session: &Mutex<SessionState>) {
    is_connected.store(false, Ordering::Relaxed);
    session.lock().unwrap().clear_on_leave();
}

fn format_server_response(resp: &ServerResponse) -> String {
    let room_note = if resp.room_id == 0 && resp.session_epoch == 0 {
        String::new()
    } else {
        format!(", room_id={}, epoch={}", resp.room_id, resp.session_epoch)
    };
    let token_note = if resp.session_token.is_empty() {
        String::new()
    } else {
        format!(", session_token={}", resp.session_token)
    };

    match resp.status.as_str() {
        "resumed" => format!(
            "[Server Response] Session RESUMED (sequence_id={}, status={}{}{})",
            resp.sequence_id, resp.status, room_note, token_note
        ),
        "joined" => format!(
            "[Server Response] New session JOINED (sequence_id={}, status={}{}{})",
            resp.sequence_id, resp.status, room_note, token_note
        ),
        _ => format!(
            "[Server Response] sequence_id={}, status={}{}{}",
            resp.sequence_id, resp.status, room_note, token_note
        ),
    }
}

fn process_server_datagram(
    src_addr: SocketAddr,
    expected_server: SocketAddr,
    data: &[u8],
    session: &Mutex<SessionState>,
) -> Option<(ServerPacket, bool, Option<WorldState>)> {
    if src_addr != expected_server {
        return None;
    }

    let server_packet = ServerPacket::decode(data).ok()?;
    let mut accepted = false;
    let mut applied_ws = None;
    let mut sess = session.lock().unwrap();
    match &server_packet.payload {
        Some(server_packet::Payload::Response(resp)) => {
            accepted = sess.apply_server_response(resp);
        }
        Some(server_packet::Payload::WorldState(ws)) => {
            if sess.matches_active_session(server_packet.room_id, server_packet.session_epoch)
                && let Some(full_ws) =
                    sess.apply_world_state(ws, server_packet.ack_movement_sequence_id)
            {
                sess.latest_state = Some(full_ws.clone());
                applied_ws = Some(full_ws);
                accepted = true;
            }
        }
        Some(server_packet::Payload::WorldStateFragment(frag)) => {
            if sess.matches_active_session(server_packet.room_id, server_packet.session_epoch)
                && let Some(full_ws) =
                    sess.apply_world_state_fragment(frag, server_packet.ack_movement_sequence_id)
            {
                sess.latest_state = Some(full_ws.clone());
                applied_ws = Some(full_ws);
                accepted = true;
            }
        }
        Some(server_packet::Payload::ObstacleSync(chunk)) => {
            if sess.matches_active_session(server_packet.room_id, server_packet.session_epoch) {
                accepted = sess.apply_obstacle_chunk(chunk);
            }
        }
        Some(server_packet::Payload::Pong(pong))
            if sess.matches_active_session(server_packet.room_id, server_packet.session_epoch) =>
        {
            accepted = sess.apply_pong(pong, Instant::now()).is_some();
        }
        _ => {}
    }

    Some((server_packet, accepted, applied_ws))
}

fn print_cli_help() {
    println!("loci2d-client - Headless UDP/Protobuf CLI Client for loci2d\n");
    println!("USAGE:");
    println!("  client [OPTIONS]\n");
    println!("OPTIONS:");
    println!(
        "  --server, -a <ADDR>      Server UDP address (default: SERVER_ADDR env or {})",
        DEFAULT_SERVER_ADDR
    );
    println!("  --room <ID>              Target room ID on GamePacket (default: 0)");
    println!("  --versioned-obstacles    Opt into v0.7 compact snapshots & chunked obstacle sync");
    println!("  --delta-state, --wan     Opt into v0.7 delta WorldState & fragmented WAN sync (implies --versioned-obstacles)");
    println!("  --access-token <CODE>    Room access/invite token sent on JoinIntent");
    println!("  --spectate, -s           Start in spectator/replay viewer mode");
    println!("  --no-keepalive           Disable automatic background heartbeat pings (150ms --wan, 2s legacy)");
    println!("  --help, -h               Show this help message");
}

fn print_interactive_commands() {
    println!("Commands:");
    println!("  join <name> [--token <tok>] Join server (supports compound names, e.g. join Ana Maria)");
    println!("  resume                      Rejoin using last player name and saved session token");
    println!("  move <dx> <dy>              Send directional MoveIntent (e.g. move 1.0 0.0)");
    println!("  moveto <x> <y>              Send click-to-move MoveToPositionIntent (alias: goto)");
    println!("  action <id> [dx dy]         Cast ability with optional aim direction");
    println!("  status                      Inspect latest WorldState (alias: state, entities)");
    println!("  stream <on|off>             Toggle 1s snapshot streaming");
    println!("  keepalive <on|off>          Toggle automatic heartbeat pings (150ms --wan/--delta-state, 2s legacy)");
    println!("  spectate                    Switch to spectator mode (streaming + heartbeat)");
    println!("  ping                        Send a single PingIntent");
    println!("  leave [reason]              Disconnect explicitly and clear resumable token");
    println!("  help                        Show this command list");
    println!("  quit                        Disconnect cleanly and exit (alias: exit)");
}

#[derive(Debug, Default)]
struct HeartbeatScheduler {
    last_sent_at: Option<Instant>,
    confirmed_since: Option<Instant>,
    last_epoch: Option<u32>,
}

impl HeartbeatScheduler {
    fn reset(&mut self) {
        self.last_sent_at = None;
        self.confirmed_since = None;
        self.last_epoch = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_packet(
        &mut self,
        now: Instant,
        keepalive_enabled: bool,
        is_spectator: bool,
        is_connected: bool,
        delta_enabled: bool,
        default_room_id: u64,
        seq: &mut u64,
        session: &Mutex<SessionState>,
    ) -> Option<GamePacket> {
        if !keepalive_enabled || (!is_spectator && !is_connected) {
            self.reset();
            return None;
        }

        let interval = keepalive_interval_for_mode(delta_enabled, is_spectator);
        let mut sess = session.lock().unwrap();

        if delta_enabled && !is_spectator {
            if sess.active_session_epoch.is_none() && !sess.legacy_server {
                self.reset();
                return None;
            }
            if self.last_epoch != sess.active_session_epoch {
                self.last_epoch = sess.active_session_epoch;
                self.last_sent_at = None;
                self.confirmed_since = Some(now);
            }
            let due = match self.last_sent_at {
                None => {
                    sess.last_applied_snapshot_tick.is_some()
                        || sess.needs_keyframe
                        || self
                            .confirmed_since
                            .is_some_and(|c| now.saturating_duration_since(c) >= interval)
                }
                Some(last) => now.saturating_duration_since(last) >= interval,
            };
            if !due {
                return None;
            }
        } else {
            let due = self
                .last_sent_at
                .is_none_or(|last| now.saturating_duration_since(last) >= interval);
            if !due {
                return None;
            }
        }

        let current_seq = *seq;
        *seq += 1;
        let client_rtt_us = sess.current_client_rtt_us();
        sess.record_ping_sent(current_seq, now);
        let (ack_tick, req_kf) = if sess.needs_keyframe {
            (0, true)
        } else {
            (sess.last_applied_snapshot_tick.unwrap_or(0), false)
        };
        let active_room = sess.active_room_id.unwrap_or(default_room_id);
        let epoch = sess.active_session_epoch.unwrap_or(0);
        drop(sess);

        self.last_sent_at = Some(now);
        Some(GamePacket {
            sequence_id: current_seq,
            timestamp: 0,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us })),
            }),
            room_id: active_room,
            session_epoch: epoch,
            ack_snapshot_tick: ack_tick,
            request_keyframe: req_kf,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_heartbeat_thread(
    socket: UdpSocket,
    server_addr: SocketAddr,
    room_id: u64,
    delta_enabled: bool,
    is_spectator: Arc<AtomicBool>,
    is_connected: Arc<AtomicBool>,
    keepalive_enabled: Arc<AtomicBool>,
    session: Arc<Mutex<SessionState>>,
    stop_flag: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut seq: u64 = 50000;
        let mut scheduler = HeartbeatScheduler::default();
        while !stop_flag.load(Ordering::Relaxed) {
            if let Some(packet) = scheduler.poll_packet(
                Instant::now(),
                keepalive_enabled.load(Ordering::Relaxed),
                is_spectator.load(Ordering::Relaxed),
                is_connected.load(Ordering::Relaxed),
                delta_enabled,
                room_id,
                &mut seq,
                &session,
            ) {
                let mut buf = Vec::new();
                if packet.encode(&mut buf).is_ok() {
                    let _ = socket.send_to(&buf, server_addr);
                }
            }
            thread::sleep(Duration::from_millis(HEARTBEAT_POLL_INTERVAL_MS));
        }
    })
}

fn prompt_line() {
    print!("[{}] Enter command: ", Local::now().format("%Y-%m-%d %H:%M:%S"));
    let _ = io::stdout().flush();
}

fn to_fixed_vec2(x: f32, y: f32) -> Vector2 {
    Vector2 {
        x_bits: (x * FIXED_POINT_SCALE) as i32,
        y_bits: (y * FIXED_POINT_SCALE) as i32,
    }
}

fn from_fixed_vec2(v: Option<&Vector2>) -> (f32, f32) {
    v.map(|vec| (vec.x_bits as f32 / FIXED_POINT_SCALE, vec.y_bits as f32 / FIXED_POINT_SCALE))
        .unwrap_or((0.0, 0.0))
}

fn send_packet(
    socket: &UdpSocket,
    server_addr: SocketAddr,
    target_room_id: u64,
    session_state: &Mutex<SessionState>,
    sequence_id: &mut u64,
    mut intent_inner: client_intent::Intent,
) {
    let seq = *sequence_id;
    *sequence_id += 1;

    let (room_id, session_epoch, ack_snapshot_tick, request_keyframe) = {
        let mut sess = session_state.lock().unwrap();
        let is_join = matches!(intent_inner, client_intent::Intent::Join(_));
        if let client_intent::Intent::Ping(ref mut ping) = intent_inner {
            ping.client_rtt_us = sess.current_client_rtt_us();
            sess.record_ping_sent(seq, Instant::now());
        }
        let room_id = if is_join {
            target_room_id
        } else {
            sess.active_room_id.unwrap_or(target_room_id)
        };
        let (ack_tick, req_kf) = if sess.needs_keyframe {
            (0, true)
        } else {
            (sess.last_applied_snapshot_tick.unwrap_or(0), false)
        };
        (
            room_id,
            sess.active_session_epoch.unwrap_or(0),
            ack_tick,
            req_kf,
        )
    };

    let packet = GamePacket {
        sequence_id: seq,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(intent_inner),
        }),
        room_id,
        session_epoch,
        ack_snapshot_tick,
        request_keyframe,
    };

    let mut serialized = Vec::new();
    if let Err(e) = packet.encode(&mut serialized) {
        println!(
            "[{}] Failed to serialize packet: {}",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            e
        );
        return;
    }

    match socket.send_to(&serialized, server_addr) {
        Ok(num_bytes) => {
            println!(
                "[{}] Sent {} bytes to {}: sequence_id={}",
                Local::now().format("%Y-%m-%d %H:%M:%S"),
                num_bytes,
                server_addr,
                packet.sequence_id,
            );
        }
        Err(e) => {
            println!(
                "[{}] Failed to send message to {}: {}",
                Local::now().format("%Y-%m-%d %H:%M:%S"),
                server_addr,
                e
            );
        }
    }
}

fn format_world_state(ws: &WorldState) -> String {
    let mut out = String::new();
    let match_state_str = match MatchLifecycleState::try_from(ws.match_state) {
        Ok(MatchLifecycleState::MatchRunning) => "Running",
        Ok(MatchLifecycleState::MatchPaused) => "Paused",
        Ok(MatchLifecycleState::MatchEnded) => "Ended",
        Err(_) => "Unknown",
    };

    if ws.match_winner.is_empty() {
        out.push_str(&format!(
            "\n--- [World State Snapshot | Tick {} | State: {} | Timestamp: {}] ---\n",
            ws.tick, match_state_str, ws.timestamp
        ));
    } else {
        out.push_str(&format!(
            "\n--- [World State Snapshot | Tick {} | State: {} (Winner: {}) | Timestamp: {}] ---\n",
            ws.tick, match_state_str, ws.match_winner, ws.timestamp
        ));
    }

    if !ws.globals.is_empty() {
        let mut globals: Vec<(&str, &str)> = ws
            .globals
            .iter()
            .map(|p| (p.key.as_str(), p.value.as_str()))
            .collect();
        globals.sort_by_key(|(k, _)| *k);
        let formatted_globals: Vec<String> = globals
            .into_iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        out.push_str(&format!("  Globals: {}\n", formatted_globals.join(", ")));
    }

    if ws.entities.is_empty() {
        out.push_str("  Active Entities (0): (none)\n");
    } else {
        out.push_str(&format!("  Active Entities ({}):\n", ws.entities.len()));
        for entity in &ws.entities {
            let type_str = match EntityType::try_from(entity.entity_type) {
                Ok(EntityType::Player) => "Player",
                Ok(EntityType::Npc) => "NPC",
                Ok(EntityType::Prop) => "Prop",
                Ok(EntityType::Projectile) => "Projectile",
                Err(_) => "Unknown",
            };
            let pos = from_fixed_vec2(entity.position.as_ref());
            let vel = from_fixed_vec2(entity.velocity.as_ref());
            let radius_str = if entity.radius_bits > 0 {
                format!(", r={:.2}", entity.radius_bits as f32 / FIXED_POINT_SCALE)
            } else {
                String::new()
            };

            let props_str = if entity.properties.is_empty() {
                String::new()
            } else {
                let mut props: Vec<(&str, &str)> = entity
                    .properties
                    .iter()
                    .map(|p| (p.key.as_str(), p.value.as_str()))
                    .collect();
                props.sort_by_key(|(k, _)| *k);
                let pairs: Vec<String> = props
                    .into_iter()
                    .map(|(k, v)| format!("{}={}", k, v))
                    .collect();
                format!(" [{}]", pairs.join(", "))
            };

            out.push_str(&format!(
                "    - Entity {} (\"{}\", {}) @ ({:.1}, {:.1}), vel=({:.1}, {:.1}){}{}\n",
                entity.id, entity.name, type_str, pos.0, pos.1, vel.0, vel.1, radius_str, props_str
            ));
        }
    }

    if !ws.obstacles.is_empty() {
        out.push_str(&format!("  Static Obstacles ({}):\n", ws.obstacles.len()));
        for obs in &ws.obstacles {
            let pos = from_fixed_vec2(obs.position.as_ref());
            let shape_str = match ObstacleShape::try_from(obs.shape) {
                Ok(ObstacleShape::ObstacleAabb) => format!(
                    "AABB {:.1}x{:.1}",
                    obs.width_bits as f32 / FIXED_POINT_SCALE,
                    obs.height_bits as f32 / FIXED_POINT_SCALE
                ),
                Ok(ObstacleShape::ObstacleCircle) => format!(
                    "Circle r={:.1}",
                    obs.radius_bits as f32 / FIXED_POINT_SCALE
                ),
                Err(_) => "Unknown".to_string(),
            };
            let kind = if obs.is_solid { "solid" } else { "trigger" };
            out.push_str(&format!(
                "    - Obstacle {} (\"{}\", {}, {}, type={}) @ ({:.1}, {:.1})\n",
                obs.id, obs.blueprint, shape_str, kind, obs.collision_type, pos.0, pos.1
            ));
        }
    }

    out.push_str("---------------------------------------------------------");
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opts = match parse_cli_args(&args, std::env::var("SERVER_ADDR").ok()) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("Error: {}", err);
            process::exit(1);
        }
    };

    if opts.show_help {
        print_cli_help();
        return;
    }

    let server_addr = match resolve_server_addr(&opts.server_addr) {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("Error: {}", err);
            process::exit(1);
        }
    };

    let mut client_capabilities = if opts.versioned_obstacles {
        CAP_VERSIONED_OBSTACLES
    } else {
        0
    };
    if opts.delta_state {
        client_capabilities |= CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE;
    }
    let room_id = opts.room_id;
    let access_token = opts.access_token.clone();
    let versioned_enabled = (client_capabilities & CAP_VERSIONED_OBSTACLES) != 0;
    let delta_enabled = (client_capabilities & CAP_DELTA_STATE) != 0;

    let socket = UdpSocket::bind("0.0.0.0:0").expect("Failed to bind UDP client socket");
    println!(
        "[{}] UDP Client started on {}",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        socket.local_addr().unwrap()
    );
    println!(
        "[{}] Target server: {} (schema_version={}, room_id={}, capabilities={})",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        server_addr,
        SCHEMA_VERSION,
        room_id,
        client_capabilities
    );

    let session_state: Arc<Mutex<SessionState>> = Arc::new(Mutex::new(SessionState {
        spectator_mode: opts.spectate,
        ..Default::default()
    }));

    let stream_enabled = Arc::new(AtomicBool::new(opts.spectate));
    let is_spectator = Arc::new(AtomicBool::new(opts.spectate));
    let is_connected = Arc::new(AtomicBool::new(false));
    let keepalive_enabled = Arc::new(AtomicBool::new(opts.keepalive));

    if opts.spectate {
        println!("[Spectator] Mode: SPECTATOR -> Streaming snapshots & heartbeat pings enabled.");
    }
    print_interactive_commands();

    let recv_socket = socket
        .try_clone()
        .expect("Failed to clone socket for receiver");
    let _ = recv_socket.set_read_timeout(Some(Duration::from_millis(100)));
    let stream_clone = Arc::clone(&stream_enabled);
    let session_clone = Arc::clone(&session_state);

    thread::spawn(move || {
        let mut buf = vec![0u8; RECV_BUFFER_SIZE];
        let mut last_stream_print = Instant::now();
        let mut sync_seq: u64 = 900_000;

        loop {
            match recv_socket.recv_from(&mut buf) {
                Ok((num_bytes, src_addr)) => {
                    if let Some((server_packet, response_accepted, applied_ws)) =
                        process_server_datagram(
                            src_addr,
                            server_addr,
                            &buf[..num_bytes],
                            &session_clone,
                        )
                    {
                        if let Some(ws) = applied_ws {
                            if !ws.actions.is_empty() {
                                for act in &ws.actions {
                                    let dir = from_fixed_vec2(act.target_direction.as_ref());
                                    println!(
                                        "\n[{}] [ActionBroadcast] tick={} entity={} ability={} dir=({:.2}, {:.2})",
                                        Local::now().format("%Y-%m-%d %H:%M:%S"),
                                        ws.tick,
                                        act.entity_id,
                                        act.ability_id,
                                        dir.0,
                                        dir.1
                                    );
                                }
                                prompt_line();
                            }

                            if stream_clone.load(Ordering::Relaxed)
                                && last_stream_print.elapsed()
                                    >= Duration::from_millis(STREAM_THROTTLE_MS)
                            {
                                let mut display_ws = ws.clone();
                                if display_ws.obstacles.is_empty() {
                                    let sess = session_clone.lock().unwrap();
                                    if sess.assembled_obstacles_version
                                        == Some(display_ws.obstacles_version)
                                    {
                                        display_ws.obstacles = sess.assembled_obstacles.clone();
                                    }
                                }
                                println!("{}", format_world_state(&display_ws));
                                prompt_line();
                                last_stream_print = Instant::now();
                            }
                        } else if let Some(server_packet::Payload::Response(resp)) =
                            server_packet.payload
                        {
                            let suffix = if (resp.status == "joined" || resp.status == "resumed")
                                && !response_accepted
                            {
                                " [ignored: stale/cancelled join]"
                            } else {
                                ""
                            };
                            println!(
                                "\n[{}] {}{}",
                                Local::now().format("%Y-%m-%d %H:%M:%S"),
                                format_server_response(&resp),
                                suffix
                            );
                            prompt_line();
                        } else if let Some(server_packet::Payload::ObstacleSync(chunk)) =
                            server_packet.payload
                            && response_accepted
                        {
                            let sess = session_clone.lock().unwrap();
                            println!(
                                "\n[{}] [ObstacleSync] Assembled {} obstacles for version {}",
                                Local::now().format("%Y-%m-%d %H:%M:%S"),
                                sess.assembled_obstacles.len(),
                                chunk.obstacles_version
                            );
                            prompt_line();
                        }
                    }
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }

            if versioned_enabled
                && let Some((req, active_room, epoch, ack_tick, req_kf)) = {
                    let mut sess = session_clone.lock().unwrap();
                    let req = sess.next_obstacle_sync_request(
                        Instant::now(),
                        versioned_enabled,
                        Duration::from_millis(OBSTACLE_SYNC_RETRY_MS),
                    );
                    req.map(|r| {
                        (
                            r,
                            sess.active_room_id.unwrap_or(room_id),
                            sess.active_session_epoch.unwrap_or(0),
                            if sess.needs_keyframe {
                                0
                            } else {
                                sess.last_applied_snapshot_tick.unwrap_or(0)
                            },
                            sess.needs_keyframe,
                        )
                    })
                }
            {
                let pkt = GamePacket {
                    sequence_id: sync_seq,
                    timestamp: 0,
                    intent: Some(ClientIntent {
                        intent: Some(client_intent::Intent::ObstacleSync(req)),
                    }),
                    room_id: active_room,
                    session_epoch: epoch,
                    ack_snapshot_tick: ack_tick,
                    request_keyframe: req_kf,
                };
                sync_seq += 1;
                let mut out = Vec::new();
                if pkt.encode(&mut out).is_ok() {
                    let _ = recv_socket.send_to(&out, server_addr);
                }
            }

            if delta_enabled {
                let maybe_kf = {
                    let mut sess = session_clone.lock().unwrap();
                    if sess.next_keyframe_request(
                        Instant::now(),
                        delta_enabled,
                        Duration::from_millis(OBSTACLE_SYNC_RETRY_MS),
                    ) {
                        let client_rtt_us = sess.current_client_rtt_us();
                        sess.record_ping_sent(sync_seq, Instant::now());
                        Some((
                            sess.active_room_id.unwrap_or(room_id),
                            sess.active_session_epoch.unwrap_or(0),
                            client_rtt_us,
                        ))
                    } else {
                        None
                    }
                };
                if let Some((active_room, epoch, client_rtt_us)) = maybe_kf {
                    let pkt = GamePacket {
                        sequence_id: sync_seq,
                        timestamp: 0,
                        intent: Some(ClientIntent {
                            intent: Some(client_intent::Intent::Ping(PingIntent {
                                client_rtt_us,
                            })),
                        }),
                        room_id: active_room,
                        session_epoch: epoch,
                        ack_snapshot_tick: 0,
                        request_keyframe: true,
                    };
                    sync_seq += 1;
                    let mut out = Vec::new();
                    if pkt.encode(&mut out).is_ok() {
                        let _ = recv_socket.send_to(&out, server_addr);
                    }
                }
            }
        }
    });

    let heartbeat_socket = socket
        .try_clone()
        .expect("Failed to clone socket for heartbeat");
    let heartbeat_stop = Arc::new(AtomicBool::new(false));
    let _heartbeat_handle = spawn_heartbeat_thread(
        heartbeat_socket,
        server_addr,
        room_id,
        delta_enabled,
        Arc::clone(&is_spectator),
        Arc::clone(&is_connected),
        Arc::clone(&keepalive_enabled),
        Arc::clone(&session_state),
        Arc::clone(&heartbeat_stop),
    );

    let mut sequence_id: u64 = 0;

    loop {
        prompt_line();

        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            break;
        }
        let input = input.trim();

        if input.is_empty() {
            continue;
        }

        if input == "quit" || input == "exit" {
            if is_connected.load(Ordering::Relaxed) && !is_spectator.load(Ordering::Relaxed) {
                println!(
                    "[{}] Sending disconnect and shutting down...",
                    Local::now().format("%Y-%m-%d %H:%M:%S")
                );
                send_packet(
                    &socket,
                    server_addr,
                    room_id,
                    &session_state,
                    &mut sequence_id,
                    client_intent::Intent::Disconnect(DisconnectIntent {
                        reason: "normal quit".to_string(),
                    }),
                );
                clear_session_state(&is_connected, &session_state);
            }
            break;
        }

        if input == "help" || input == "?" {
            print_interactive_commands();
            continue;
        }

        if input == "spectate" {
            is_spectator.store(true, Ordering::Relaxed);
            stream_enabled.store(true, Ordering::Relaxed);
            session_state.lock().unwrap().spectator_mode = true;
            println!(
                "[Spectator] Mode: SPECTATOR -> Periodic heartbeat pings & live snapshot streaming ENABLED."
            );
            continue;
        }

        if input == "status" || input == "state" || input == "entities" {
            let status_snapshot = {
                let sess = session_state.lock().unwrap();
                sess.latest_state.clone().map(|mut display_ws| {
                    if display_ws.obstacles.is_empty()
                        && sess.assembled_obstacles_version == Some(display_ws.obstacles_version)
                    {
                        display_ws.obstacles = sess.assembled_obstacles.clone();
                    }
                    (
                        display_ws,
                        sess.last_ack_movement_seq,
                        sess.last_app_rtt_ms,
                        sess.last_transport_rtt_ms,
                    )
                })
            };
            match status_snapshot {
                Some((display_ws, ack_seq, app_rtt_ms, transport_rtt_ms)) => {
                    print!("{}", format_world_state(&display_ws));
                    if ack_seq > 0
                        || display_ws.obstacles_version > 0
                        || app_rtt_ms.is_some()
                        || transport_rtt_ms.is_some()
                    {
                        let rtt_note = match (app_rtt_ms, transport_rtt_ms) {
                            (Some(app), Some(tr)) => {
                                format!(", app_rtt={:.2}ms, transport_rtt={:.2}ms", app, tr)
                            }
                            (Some(app), None) => format!(", app_rtt={:.2}ms", app),
                            _ => String::new(),
                        };
                        println!(
                            "  Sync: obstacles_version={}, ack_movement_sequence_id={}{}",
                            display_ws.obstacles_version, ack_seq, rtt_note
                        );
                    }
                }
                None => println!("[Status] No world state snapshot received yet from server."),
            }
            continue;
        }

        if input == "stream on" {
            stream_enabled.store(true, Ordering::Relaxed);
            println!("[Stream] Live snapshot logging ENABLED (throttled to 1s).");
            continue;
        }

        if input == "stream off" {
            stream_enabled.store(false, Ordering::Relaxed);
            println!(
                "[Stream] Live snapshot logging DISABLED. Use 'status' to inspect world state."
            );
            continue;
        }

        if input == "keepalive on" {
            keepalive_enabled.store(true, Ordering::Relaxed);
            println!("[Keepalive] Automatic heartbeat pings ENABLED.");
            continue;
        }

        if input == "keepalive off" {
            keepalive_enabled.store(false, Ordering::Relaxed);
            println!("[Keepalive] Automatic heartbeat pings DISABLED.");
            continue;
        }

        let intent_inner = match input {
            cmd if cmd == "join" || cmd.starts_with("join ") => {
                let (player_name, session_token) = match parse_join_command(cmd) {
                    Ok(parsed) => parsed,
                    Err(msg) => {
                        println!("[Usage] {}", msg);
                        continue;
                    }
                };

                let join_seq = sequence_id;
                session_state.lock().unwrap().begin_join(
                    player_name.clone(),
                    join_seq,
                    &session_token,
                );
                is_spectator.store(false, Ordering::Relaxed);
                is_connected.store(true, Ordering::Relaxed);

                client_intent::Intent::Join(JoinIntent {
                    player_name,
                    schema_version: SCHEMA_VERSION,
                    session_token,
                    client_capabilities,
                    access_token: access_token.clone(),
                })
            }
            "resume" => {
                let resume_seq = sequence_id;
                let resume_creds = session_state.lock().unwrap().prepare_resume(resume_seq);
                match resume_creds {
                    Some((player_name, session_token)) => {
                        is_spectator.store(false, Ordering::Relaxed);
                        is_connected.store(true, Ordering::Relaxed);
                        println!(
                            "[Session] Attempting resume for '{}' with token {}...",
                            player_name, session_token
                        );
                        client_intent::Intent::Join(JoinIntent {
                            player_name,
                            schema_version: SCHEMA_VERSION,
                            session_token,
                            client_capabilities,
                            access_token: access_token.clone(),
                        })
                    }
                    None => {
                        println!(
                            "[Session] No resumable session token available. Use 'join <name>' to start a new session."
                        );
                        continue;
                    }
                }
            }
            cmd if cmd == "leave" || cmd.starts_with("leave ") => {
                let parts: Vec<&str> = cmd.splitn(2, ' ').collect();
                let reason = if parts.len() > 1 && !parts[1].trim().is_empty() {
                    parts[1].trim().to_string()
                } else {
                    "leaving".to_string()
                };
                send_packet(
                    &socket,
                    server_addr,
                    room_id,
                    &session_state,
                    &mut sequence_id,
                    client_intent::Intent::Disconnect(DisconnectIntent { reason }),
                );
                clear_session_state(&is_connected, &session_state);
                continue;
            }
            "ping" => client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 }),
            cmd if cmd.starts_with("moveto") || cmd.starts_with("goto") => {
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                if parts.len() >= 3 {
                    let x: f32 = parts[1].parse().unwrap_or(0.0);
                    let y: f32 = parts[2].parse().unwrap_or(0.0);
                    client_intent::Intent::MoveToPos(MoveToPositionIntent {
                        target_position: Some(to_fixed_vec2(x, y)),
                    })
                } else {
                    println!("[Usage] moveto <x> <y> (e.g. moveto 10.0 5.0)");
                    continue;
                }
            }
            cmd if cmd.starts_with("move") => {
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                if parts.len() >= 3 {
                    let x: f32 = parts[1].parse().unwrap_or(0.0);
                    let y: f32 = parts[2].parse().unwrap_or(0.0);
                    client_intent::Intent::Move(MoveIntent {
                        direction: Some(to_fixed_vec2(x, y)),
                    })
                } else {
                    println!("[Usage] move <dx> <dy> (e.g. move 1.0 0.0)");
                    continue;
                }
            }
            cmd if cmd.starts_with("action") => {
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                let ability_id: u32 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
                let target_direction = if parts.len() >= 4 {
                    let dx: f32 = parts[2].parse().unwrap_or(1.0);
                    let dy: f32 = parts[3].parse().unwrap_or(0.0);
                    Some(to_fixed_vec2(dx, dy))
                } else {
                    None
                };
                client_intent::Intent::Action(ActionIntent {
                    ability_id,
                    target_direction,
                })
            }
            _ => {
                println!(
                    "Unknown command: '{}'. Type 'help' to see available commands.",
                    input
                );
                continue;
            }
        };

        send_packet(
            &socket,
            server_addr,
            room_id,
            &session_state,
            &mut sequence_id,
            intent_inner,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loci2d::network::{EntityState, Property, StaticObstacleState};

    #[test]
    fn test_parse_cli_args_defaults_and_flags() {
        let args = vec!["client".to_string()];
        let opts = parse_cli_args(&args, None).unwrap();
        assert_eq!(opts.server_addr, DEFAULT_SERVER_ADDR);
        assert_eq!(opts.room_id, 0);
        assert!(!opts.versioned_obstacles);
        assert!(!opts.spectate);
        assert!(opts.keepalive);
        assert!(!opts.show_help);

        let args_custom = vec![
            "client".to_string(),
            "--server".to_string(),
            "192.168.1.50:9000".to_string(),
            "--room".to_string(),
            "42".to_string(),
            "--versioned-obstacles".to_string(),
            "--delta-state".to_string(),
            "--access-token".to_string(),
            "room_pass".to_string(),
            "-s".to_string(),
            "--no-keepalive".to_string(),
        ];
        let opts_custom = parse_cli_args(&args_custom, None).unwrap();
        assert_eq!(opts_custom.server_addr, "192.168.1.50:9000");
        assert_eq!(opts_custom.room_id, 42);
        assert!(opts_custom.versioned_obstacles);
        assert!(opts_custom.delta_state);
        assert_eq!(opts_custom.access_token, "room_pass");
        assert!(opts_custom.spectate);
        assert!(!opts_custom.keepalive);
    }

    #[test]
    fn test_parse_cli_args_errors() {
        let missing_val = vec!["client".to_string(), "--server".to_string()];
        assert!(parse_cli_args(&missing_val, None).is_err());

        let missing_room = vec!["client".to_string(), "--room".to_string()];
        assert!(parse_cli_args(&missing_room, None).is_err());

        let bad_room = vec!["client".to_string(), "--room".to_string(), "abc".to_string()];
        assert!(parse_cli_args(&bad_room, None).is_err());

        let unknown = vec!["client".to_string(), "--bogus".to_string()];
        assert!(parse_cli_args(&unknown, None).is_err());
    }

    #[test]
    fn test_parse_join_command_simple_compound_and_token() {
        assert_eq!(
            parse_join_command("join").unwrap(),
            ("Player".to_string(), String::new())
        );
        assert_eq!(
            parse_join_command("join Alice").unwrap(),
            ("Alice".to_string(), String::new())
        );
        assert_eq!(
            parse_join_command("join Ana Maria").unwrap(),
            ("Ana Maria".to_string(), String::new())
        );
        assert_eq!(
            parse_join_command("join Ana Maria --token tok_123").unwrap(),
            ("Ana Maria".to_string(), "tok_123".to_string())
        );
        assert_eq!(
            parse_join_command("join Alice --token tok_456").unwrap(),
            ("Alice".to_string(), "tok_456".to_string())
        );
        assert!(parse_join_command("join Alice --token").is_err());
        assert!(parse_join_command("join Alice --token a b").is_err());
    }

    #[test]
    fn test_process_server_datagram_ignores_untrusted_sender() {
        let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let trusted_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rogue_sender = UdpSocket::bind("127.0.0.1:0").unwrap();

        let client_addr = client_sock.local_addr().unwrap();
        let trusted_addr = trusted_server.local_addr().unwrap();

        let session: Mutex<SessionState> = Mutex::new(SessionState::default());
        session
            .lock()
            .unwrap()
            .begin_join("Alice".to_string(), 1, "");

        // 1. Rogue sender sends WorldState and ServerResponse with fake token
        let rogue_ws = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            room_id: 0,
            session_epoch: 0,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick: 999,
                ..Default::default()
            })),
        };
        let mut rogue_buf = Vec::new();
        rogue_ws.encode(&mut rogue_buf).unwrap();
        rogue_sender.send_to(&rogue_buf, client_addr).unwrap();

        let rogue_resp = ServerPacket {
            sequence_id: 2,
            ack_movement_sequence_id: 0,
            room_id: 0,
            session_epoch: 0,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "evil_token".to_string(),
                room_id: 0,
                session_epoch: 0,
                entity_id: 0,
            })),
        };
        let mut rogue_resp_buf = Vec::new();
        rogue_resp.encode(&mut rogue_resp_buf).unwrap();
        rogue_sender.send_to(&rogue_resp_buf, client_addr).unwrap();

        let mut recv_buf = vec![0u8; 4096];
        for _ in 0..2 {
            let (n, src) = client_sock.recv_from(&mut recv_buf).unwrap();
            let parsed = process_server_datagram(
                src,
                trusted_addr,
                &recv_buf[..n],
                &session,
            );
            assert!(parsed.is_none(), "Packet from untrusted sender must be dropped");
        }
        assert!(session.lock().unwrap().latest_state.is_none());
        assert!(session.lock().unwrap().session_token.is_none());

        // 2. Trusted server sends ServerResponse (establishing room_id=1, epoch=7) then WorldState
        let valid_resp = ServerPacket {
            sequence_id: 11,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 7,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "trusted_token".to_string(),
                room_id: 1,
                session_epoch: 7,
                entity_id: 1,
            })),
        };
        let mut valid_resp_buf = Vec::new();
        valid_resp.encode(&mut valid_resp_buf).unwrap();
        trusted_server.send_to(&valid_resp_buf, client_addr).unwrap();

        let valid_ws = ServerPacket {
            sequence_id: 10,
            ack_movement_sequence_id: 5,
            room_id: 1,
            session_epoch: 7,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick: 7,
                ..Default::default()
            })),
        };
        let mut valid_buf = Vec::new();
        valid_ws.encode(&mut valid_buf).unwrap();
        trusted_server.send_to(&valid_buf, client_addr).unwrap();

        for _ in 0..2 {
            let (n, src) = client_sock.recv_from(&mut recv_buf).unwrap();
            let parsed = process_server_datagram(
                src,
                trusted_addr,
                &recv_buf[..n],
                &session,
            );
            assert!(parsed.is_some(), "Packet from trusted server must be accepted");
        }
        assert_eq!(session.lock().unwrap().latest_state.as_ref().unwrap().tick, 7);
        assert_eq!(
            session.lock().unwrap().session_token.as_deref(),
            Some("trusted_token")
        );
    }

    #[test]
    fn test_delayed_join_response_after_leave_does_not_restore_token_or_allow_resume() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Mutex::new(SessionState::default());
        let is_connected = AtomicBool::new(true);

        // 1. User runs `join Ana Maria` (seq 0), then immediately runs `leave` before ack arrives
        session
            .lock()
            .unwrap()
            .begin_join("Ana Maria".to_string(), 0, "");
        clear_session_state(&is_connected, &session);

        // 2. Delayed `joined` ServerResponse for seq 0 arrives from the trusted server
        let delayed_resp = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 1,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 0,
                status: "joined".to_string(),
                session_token: "tok_late".to_string(),
                room_id: 1,
                session_epoch: 1,
                entity_id: 1,
            })),
        };
        let mut buf = Vec::new();
        delayed_resp.encode(&mut buf).unwrap();

        let (_pkt, accepted, _) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &session)
                .unwrap();
        assert!(!accepted, "Delayed join response after leave must be ignored");
        assert!(
            session.lock().unwrap().session_token.is_none(),
            "Delayed join response must not restore session_token"
        );
        assert!(
            session.lock().unwrap().prepare_resume(2).is_none(),
            "resume must remain blocked with no JoinIntent sent"
        );
    }

    #[test]
    fn test_timeout_resume_flow_accepts_joined_and_resumed_tokens() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Mutex::new(SessionState::default());

        session
            .lock()
            .unwrap()
            .begin_join("Ana Maria".to_string(), 0, "");
        let join_ack = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 0,
                status: "joined".to_string(),
                session_token: "tok_1".to_string(),
                room_id: 1,
                session_epoch: 10,
                entity_id: 1,
            })),
        };
        let mut buf = Vec::new();
        join_ack.encode(&mut buf).unwrap();
        let (_pkt, accepted, _) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &session)
                .unwrap();
        assert!(accepted);

        // Simulate timeout -> user runs `resume` (seq 1)
        let creds = session.lock().unwrap().prepare_resume(1);
        assert_eq!(creds, Some(("Ana Maria".to_string(), "tok_1".to_string())));

        let resume_ack = ServerPacket {
            sequence_id: 2,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 11,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "resumed".to_string(),
                session_token: "tok_1".to_string(),
                room_id: 1,
                session_epoch: 11,
                entity_id: 1,
            })),
        };
        buf.clear();
        resume_ack.encode(&mut buf).unwrap();
        let (_pkt, accepted_resume, _) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &session)
                .unwrap();
        assert!(accepted_resume);
        assert_eq!(
            session.lock().unwrap().session_token.as_deref(),
            Some("tok_1")
        );
        assert_eq!(session.lock().unwrap().active_session_epoch, Some(11));
    }

    #[test]
    fn test_leave_clears_saved_session_token_and_distinguishes_response_status() {
        let is_connected = AtomicBool::new(true);
        let session = Mutex::new(SessionState {
            last_player_name: Some("Alice".to_string()),
            session_token: Some("tok_abc".to_string()),
            pending_join_seq: Some(3),
            ..Default::default()
        });

        clear_session_state(&is_connected, &session);
        assert!(!is_connected.load(Ordering::Relaxed));
        assert!(session.lock().unwrap().session_token.is_none());
        assert!(session.lock().unwrap().pending_join_seq.is_none());

        let joined_msg = format_server_response(&ServerResponse {
            sequence_id: 1,
            status: "joined".to_string(),
            session_token: "tok_1".to_string(),
            room_id: 3,
            session_epoch: 5,
            entity_id: 7,
        });
        assert!(joined_msg.contains("New session JOINED"));
        assert!(joined_msg.contains("room_id=3"));
        assert!(joined_msg.contains("epoch=5"));

        let resumed_msg = format_server_response(&ServerResponse {
            sequence_id: 2,
            status: "resumed".to_string(),
            session_token: "tok_1".to_string(),
            room_id: 0,
            session_epoch: 0,
            entity_id: 0,
        });
        assert!(resumed_msg.contains("Session RESUMED"));
    }

    #[test]
    fn test_format_world_state_includes_globals_properties_and_obstacles() {
        let ws = WorldState {
            tick: 42,
            timestamp: 123456,
            entities: vec![EntityState {
                id: 1,
                name: "Alice".to_string(),
                position: Some(to_fixed_vec2(-12.0, 0.0)),
                velocity: Some(to_fixed_vec2(0.8, 0.0)),
                entity_type: EntityType::Player as i32,
                properties: vec![
                    Property {
                        key: "team".to_string(),
                        value: "1".to_string(),
                    },
                    Property {
                        key: "hp".to_string(),
                        value: "100".to_string(),
                    },
                ],
                radius_bits: (1.5 * FIXED_POINT_SCALE) as i32,
            }],
            globals: vec![Property {
                key: "score_team_1".to_string(),
                value: "2".to_string(),
            }],
            actions: vec![],
            match_state: MatchLifecycleState::MatchEnded as i32,
            match_winner: "team_1".to_string(),
            obstacles_version: 2,
            is_delta: false,
            baseline_tick: 0,
            obstacles: vec![
                StaticObstacleState {
                    id: 1,
                    blueprint: "center_wall".to_string(),
                    shape: ObstacleShape::ObstacleAabb as i32,
                    position: Some(to_fixed_vec2(0.0, 0.0)),
                    width_bits: (4.0 * FIXED_POINT_SCALE) as i32,
                    height_bits: (8.0 * FIXED_POINT_SCALE) as i32,
                    radius_bits: 0,
                    is_solid: true,
                    collision_type: "solid".to_string(),
                    properties: vec![],
                },
                StaticObstacleState {
                    id: 2,
                    blueprint: "healing_zone".to_string(),
                    shape: ObstacleShape::ObstacleCircle as i32,
                    position: Some(to_fixed_vec2(0.0, 10.0)),
                    width_bits: 0,
                    height_bits: 0,
                    radius_bits: (4.0 * FIXED_POINT_SCALE) as i32,
                    is_solid: false,
                    collision_type: "trigger".to_string(),
                    properties: vec![],
                },
            ],
        };

        let formatted = format_world_state(&ws);
        assert!(formatted.contains("Tick 42"));
        assert!(formatted.contains("State: Ended (Winner: team_1)"));
        assert!(formatted.contains("Globals: score_team_1=2"));
        assert!(formatted.contains("Entity 1 (\"Alice\", Player)"));
        assert!(formatted.contains("r=1.50 [hp=100, team=1]"));
        assert!(formatted.contains("center_wall\", AABB 4.0x8.0, solid"));
        assert!(formatted.contains("healing_zone\", Circle r=4.0, trigger"));
    }

    #[test]
    fn test_obstacle_sync_chunk_reassembly_clear_and_r4_monotonicity() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Mutex::new(SessionState::default());
        {
            let mut s = session.lock().unwrap();
            s.begin_join("Alice".to_string(), 1, "");
            assert!(s.apply_server_response(&ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "tok_r4".to_string(),
                room_id: 1,
                session_epoch: 1,
                entity_id: 1,
            }));
        }

        let make_obs = |id: u64| StaticObstacleState {
            id,
            blueprint: format!("obs_{}", id),
            shape: ObstacleShape::ObstacleCircle as i32,
            position: Some(to_fixed_vec2(id as f32, 0.0)),
            width_bits: 0,
            height_bits: 0,
            radius_bits: FIXED_POINT_SCALE as i32,
            is_solid: true,
            collision_type: "solid".to_string(),
            properties: vec![],
        };
        let send_chunk = |seq: u64, ver: u32, idx: u32, count: u32, obs: Vec<StaticObstacleState>| {
            let pkt = ServerPacket {
                sequence_id: seq,
                ack_movement_sequence_id: 0,
                room_id: 1,
                session_epoch: 1,
                payload: Some(server_packet::Payload::ObstacleSync(ObstacleSyncChunk {
                    obstacles_version: ver,
                    chunk_index: idx,
                    chunk_count: count,
                    obstacles: obs,
                })),
            };
            process_server_datagram(
                trusted_addr,
                trusted_addr,
                &pkt.encode_to_vec(),
                &session,
            )
            .unwrap()
            .1
        };

        // 1. Out-of-order chunks 1 then 0 for version 3
        assert!(!send_chunk(10, 3, 1, 2, vec![make_obs(2)]));
        assert!(send_chunk(11, 3, 0, 2, vec![make_obs(1)]));
        assert_eq!(session.lock().unwrap().assembled_obstacles_version, Some(3));

        // 2. Empty clear chunk for version 4 resets assembled obstacles
        assert!(send_chunk(12, 4, 0, 1, vec![]));
        assert_eq!(session.lock().unwrap().assembled_obstacles_version, Some(4));
        assert!(session.lock().unwrap().assembled_obstacles.is_empty());

        // 3. R4: Late v3 chunk MUST NOT restore old wall over v4 empty map
        assert!(!send_chunk(13, 3, 0, 1, vec![make_obs(42)]));
        {
            let sess = session.lock().unwrap();
            assert_eq!(sess.assembled_obstacles_version, Some(4));
            assert!(sess.assembled_obstacles.is_empty());
        }

        // 4. R4: v5(0/2) -> late v3 -> v5(1/2) MUST still complete v5
        assert!(!send_chunk(14, 5, 0, 2, vec![make_obs(10)]));
        assert!(!send_chunk(15, 3, 0, 1, vec![make_obs(42)]));
        assert!(send_chunk(16, 5, 1, 2, vec![make_obs(11)]));
        {
            let sess = session.lock().unwrap();
            assert_eq!(sess.assembled_obstacles_version, Some(5));
            let ids: Vec<u64> = sess.assembled_obstacles.iter().map(|o| o.id).collect();
            assert_eq!(ids, vec![10, 11]);
        }

        // 5. Wrap-around u32::MAX -> 1 (from an established u32::MAX state)
        let mut wrap_sess = SessionState {
            assembled_obstacles_version: Some(u32::MAX),
            ..Default::default()
        };
        assert!(wrap_sess.apply_obstacle_chunk(&ObstacleSyncChunk {
            obstacles_version: 1,
            chunk_index: 0,
            chunk_count: 1,
            obstacles: vec![make_obs(100)],
        }));
        assert_eq!(wrap_sess.assembled_obstacles_version, Some(1));
        assert_eq!(wrap_sess.assembled_obstacles[0].id, 100);
        // Late u32::MAX chunk after wrap to 1 must be ignored as stale
        assert!(!wrap_sess.apply_obstacle_chunk(&ObstacleSyncChunk {
            obstacles_version: u32::MAX,
            chunk_index: 0,
            chunk_count: 1,
            obstacles: vec![make_obs(99)],
        }));
        assert_eq!(wrap_sess.assembled_obstacles_version, Some(1));
        assert_eq!(wrap_sess.assembled_obstacles[0].id, 100);
    }

    #[test]
    fn test_r5_cli_recovers_from_lost_initial_partial_and_clear_chunks_over_live_udp() {
        use loci2d::game_loop::tick::GameLoop;
        use loci2d::network::run_server;
        use loci2d::world::instance::Instance;
        use std::sync::mpsc;

        let script = r#"
            local IDS = {}
            function on_init()
                for i = 1, 35 do
                    IDS[i] = Loci.Commands.spawn_static_obstacle({
                        blueprint = "wall_" .. tostring(i),
                        shape = "aabb",
                        position = { x = i * 5.0, y = 0.0 },
                        width = 4.0,
                        height = 4.0,
                        is_solid = true,
                        collision_type = "solid",
                        properties = { material = "granite_block_" .. tostring(i) }
                    })
                end
            end
            function on_action(entity_id, ability_id, dx, dy)
                if ability_id == 77 then
                    for _, id in ipairs(IDS) do
                        Loci.Commands.destroy_static_obstacle(id)
                    end
                    IDS = {}
                end
                return true
            end
        "#;

        let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let server_addr = server_sock.local_addr().unwrap();
        let (intent_tx, intent_rx) = mpsc::channel();
        let net_sock = Arc::clone(&server_sock);
        thread::spawn(move || run_server(net_sock, intent_tx));

        let mut game_loop = GameLoop::new(60);
        let running = game_loop.running_handle();
        let loop_sock = Arc::clone(&server_sock);
        let loop_handle = thread::spawn(move || {
            let mut instance = Instance::new(3, 60, 10, 42);
            instance.load_script(script).unwrap();
            game_loop.start(instance, intent_rx, loop_sock);
        });

        let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let session_state: Mutex<SessionState> = Mutex::new(SessionState::default());
        let mut seq = 1u64;

        session_state
            .lock()
            .unwrap()
            .begin_join("CliSync".to_string(), seq, "");
        send_packet(
            &client_sock,
            server_addr,
            0,
            &session_state,
            &mut seq,
            client_intent::Intent::Join(JoinIntent {
                player_name: "CliSync".to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: String::new(),
                client_capabilities: CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE,
                access_token: String::new(),
            }),
        );

        // Simulate dropping ALL initial ObstacleSyncChunk packets while accepting Response & WorldState
        let mut buf = [0u8; 65535];
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok((n, src)) = client_sock.recv_from(&mut buf)
                && let Ok(pkt) = ServerPacket::decode(&buf[..n])
            {
                if matches!(pkt.payload, Some(server_packet::Payload::ObstacleSync(_))) {
                    continue; // Simulated UDP loss of initial push
                }
                process_server_datagram(src, server_addr, &buf[..n], &session_state);
                if session_state
                    .lock()
                    .unwrap()
                    .latest_snapshot_obstacles_version
                    == Some(35)
                {
                    break;
                }
            }
        }
        assert_eq!(
            session_state.lock().unwrap().assembled_obstacles_version,
            None
        );

        // Drive automatic retry + simulate dropping chunk 0 on first retry, then letting retry 2 complete it
        let mut dropped_chunk0_once = false;
        let retry_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < retry_deadline {
            let maybe_req = session_state.lock().unwrap().next_obstacle_sync_request(
                Instant::now(),
                true,
                Duration::from_millis(80),
            );
            if let Some(req) = maybe_req {
                send_packet(
                    &client_sock,
                    server_addr,
                    0,
                    &session_state,
                    &mut seq,
                    client_intent::Intent::ObstacleSync(req),
                );
            }
            if let Ok((n, src)) = client_sock.recv_from(&mut buf)
                && let Ok(pkt) = ServerPacket::decode(&buf[..n])
            {
                if let Some(server_packet::Payload::ObstacleSync(ref chunk)) = pkt.payload
                    && chunk.chunk_index == 0
                    && !dropped_chunk0_once
                {
                    dropped_chunk0_once = true;
                    continue;
                }
                process_server_datagram(src, server_addr, &buf[..n], &session_state);
                if session_state.lock().unwrap().assembled_obstacles_version == Some(35) {
                    break;
                }
            }
        }
        assert_eq!(
            session_state.lock().unwrap().assembled_obstacles_version,
            Some(35)
        );
        assert_eq!(session_state.lock().unwrap().assembled_obstacles.len(), 35);
        // Retry must stop once assembled
        assert!(session_state
            .lock()
            .unwrap()
            .next_obstacle_sync_request(Instant::now() + Duration::from_secs(1), true, Duration::from_millis(80))
            .is_none());

        // Destroy all obstacles (version advances to 70), drop initial clear chunk, verify recovery clears map
        send_packet(
            &client_sock,
            server_addr,
            0,
            &session_state,
            &mut seq,
            client_intent::Intent::Action(ActionIntent {
                ability_id: 77,
                target_direction: None,
            }),
        );
        let mut dropped_clear_once = false;
        let clear_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < clear_deadline {
            let maybe_req = session_state.lock().unwrap().next_obstacle_sync_request(
                Instant::now(),
                true,
                Duration::from_millis(80),
            );
            if let Some(req) = maybe_req {
                send_packet(
                    &client_sock,
                    server_addr,
                    0,
                    &session_state,
                    &mut seq,
                    client_intent::Intent::ObstacleSync(req),
                );
            }
            if let Ok((n, src)) = client_sock.recv_from(&mut buf)
                && let Ok(pkt) = ServerPacket::decode(&buf[..n])
            {
                if let Some(server_packet::Payload::ObstacleSync(ref chunk)) = pkt.payload
                    && chunk.obstacles_version == 70
                    && !dropped_clear_once
                {
                    dropped_clear_once = true;
                    continue;
                }
                process_server_datagram(src, server_addr, &buf[..n], &session_state);
                if session_state.lock().unwrap().assembled_obstacles_version == Some(70) {
                    break;
                }
            }
        }
        assert_eq!(
            session_state.lock().unwrap().assembled_obstacles_version,
            Some(70)
        );
        assert!(session_state.lock().unwrap().assembled_obstacles.is_empty());

        running.store(false, Ordering::Relaxed);
        loop_handle.join().unwrap();
    }

    #[test]
    fn test_r5_automatic_retry_state_machine_and_legacy_disable() {
        let mut sess = SessionState::default();
        let t0 = Instant::now();

        // Disabled before join
        assert!(sess
            .next_obstacle_sync_request(t0, true, Duration::from_millis(250))
            .is_none());

        // Legacy server (room_id=0, session_epoch=0) never sends ObstacleSyncRequest
        sess.begin_join("Legacy".to_string(), 1, "");
        assert!(sess.apply_server_response(&ServerResponse {
            sequence_id: 1,
            status: "joined".to_string(),
            session_token: "tok_leg".to_string(),
            room_id: 0,
            session_epoch: 0,
            entity_id: 0,
        }));
        sess.latest_snapshot_obstacles_version = Some(3);
        assert!(sess
            .next_obstacle_sync_request(t0, true, Duration::from_millis(250))
            .is_none());

        // Modern v0.7 server: total loss requests empty missing_chunks
        sess.begin_join("V07".to_string(), 2, "");
        assert!(sess.apply_server_response(&ServerResponse {
            sequence_id: 2,
            status: "joined".to_string(),
            session_token: "tok_v07".to_string(),
            room_id: 1,
            session_epoch: 5,
            entity_id: 2,
        }));
        sess.latest_snapshot_obstacles_version = Some(4);
        let req1 = sess
            .next_obstacle_sync_request(t0, true, Duration::from_millis(250))
            .expect("must request full sync");
        assert_eq!(req1.expected_version, 4);
        assert!(req1.missing_chunks.is_empty());

        // Throttled within retry_interval
        assert!(sess
            .next_obstacle_sync_request(
                t0 + Duration::from_millis(100),
                true,
                Duration::from_millis(250),
            )
            .is_none());

        // Partial assembly (chunk 0 of 3 arrived): requests only missing [1, 2]
        assert!(!sess.apply_obstacle_chunk(&ObstacleSyncChunk {
            obstacles_version: 4,
            chunk_index: 0,
            chunk_count: 3,
            obstacles: vec![],
        }));
        let req2 = sess
            .next_obstacle_sync_request(
                t0 + Duration::from_millis(300),
                true,
                Duration::from_millis(250),
            )
            .expect("must request missing indices");
        assert_eq!(req2.expected_version, 4);
        assert_eq!(req2.missing_chunks, vec![1, 2]);

        // Completion stops retries
        assert!(!sess.apply_obstacle_chunk(&ObstacleSyncChunk {
            obstacles_version: 4,
            chunk_index: 1,
            chunk_count: 3,
            obstacles: vec![],
        }));
        assert!(sess.apply_obstacle_chunk(&ObstacleSyncChunk {
            obstacles_version: 4,
            chunk_index: 2,
            chunk_count: 3,
            obstacles: vec![],
        }));
        assert!(sess
            .next_obstacle_sync_request(
                t0 + Duration::from_millis(600),
                true,
                Duration::from_millis(250),
            )
            .is_none());
    }

    #[test]
    fn test_r1_r2_r8_epoch_isolation_atomic_fragments_delta_and_pong_rtt() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Mutex::new(SessionState::default());

        // Join Room 1, Epoch 10
        session
            .lock()
            .unwrap()
            .begin_join("Alice".to_string(), 1, "");
        let join_a = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "tok_a".to_string(),
                room_id: 1,
                session_epoch: 10,
                entity_id: 1,
            })),
        };
        assert!(
            process_server_datagram(
                trusted_addr,
                trusted_addr,
                &join_a.encode_to_vec(),
                &session,
            )
            .unwrap()
            .1
        );

        // R8: Ping seq 52 must NOT be resolved by WorldState tick=52, ONLY by Pong(52)
        let now = Instant::now();
        session.lock().unwrap().record_ping_sent(52, now);
        let keyframe = WorldState {
            tick: 52,
            timestamp: 1700,
            entities: vec![EntityState {
                id: 1,
                name: "Alice".to_string(),
                position: Some(to_fixed_vec2(1.0, 2.0)),
                velocity: Some(to_fixed_vec2(0.0, 0.0)),
                entity_type: EntityType::Player as i32,
                properties: vec![
                    Property {
                        key: "hp".to_string(),
                        value: "5000".to_string(),
                    },
                    Property {
                        key: "mana".to_string(),
                        value: "100".to_string(),
                    },
                ],
                radius_bits: (2.0 * FIXED_POINT_SCALE) as i32,
            }],
            globals: vec![Property {
                key: "phase".to_string(),
                value: "1".to_string(),
            }],
            obstacles_version: 2,
            ..Default::default()
        };
        let keyframe_bytes = keyframe.encode_to_vec();
        let split_at = keyframe_bytes.len() / 2;
        let frag0 = ServerPacket {
            sequence_id: 52,
            ack_movement_sequence_id: 42,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::WorldStateFragment(
                WorldStateFragment {
                    tick: 52,
                    fragment_index: 0,
                    fragment_count: 2,
                    payload: keyframe_bytes[..split_at].to_vec(),
                },
            )),
        };
        let frag1 = ServerPacket {
            sequence_id: 52,
            ack_movement_sequence_id: 42,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::WorldStateFragment(
                WorldStateFragment {
                    tick: 52,
                    fragment_index: 1,
                    fragment_count: 2,
                    payload: keyframe_bytes[split_at..].to_vec(),
                },
            )),
        };
        // Partial fragment does not publish
        assert!(!process_server_datagram(
            trusted_addr,
            trusted_addr,
            &frag0.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        assert!(session.lock().unwrap().latest_state.is_none());
        // Second fragment atomically publishes tick 52, but does NOT resolve ping 52
        assert!(process_server_datagram(
            trusted_addr,
            trusted_addr,
            &frag1.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        assert!(session.lock().unwrap().last_transport_rtt_ms.is_none());

        // Delta snapshot tick 53 updates only hp=4500 while preserving name="Alice" and mana="100"
        let delta_ws = ServerPacket {
            sequence_id: 53,
            ack_movement_sequence_id: 43,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick: 53,
                timestamp: 1733,
                entities: vec![EntityState {
                    id: 1,
                    name: String::new(),
                    position: Some(to_fixed_vec2(2.0, 2.0)),
                    velocity: Some(to_fixed_vec2(1.0, 0.0)),
                    entity_type: EntityType::Player as i32,
                    properties: vec![Property {
                        key: "hp".to_string(),
                        value: "4500".to_string(),
                    }],
                    radius_bits: (2.0 * FIXED_POINT_SCALE) as i32,
                }],
                is_delta: true,
                baseline_tick: 52,
                obstacles_version: 2,
                ..Default::default()
            })),
        };
        assert!(process_server_datagram(
            trusted_addr,
            trusted_addr,
            &delta_ws.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        {
            let guard = session.lock().unwrap();
            let ws = guard.latest_state.as_ref().unwrap();
            assert_eq!(ws.tick, 53);
            assert_eq!(ws.entities[0].name, "Alice");
            let props: BTreeMap<&str, &str> = ws.entities[0]
                .properties
                .iter()
                .map(|p| (p.key.as_str(), p.value.as_str()))
                .collect();
            assert_eq!(props.get("hp"), Some(&"4500"));
            assert_eq!(props.get("mana"), Some(&"100"));
        }

        // Pong(52) resolves RTT
        let pong_pkt = ServerPacket {
            sequence_id: 52,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::Pong(Pong {
                client_sequence_id: 52,
                client_timestamp: 0,
                server_tick: 53,
                server_hold_us: 1500,
            })),
        };
        assert!(process_server_datagram(
            trusted_addr,
            trusted_addr,
            &pong_pkt.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        assert!(session.lock().unwrap().last_transport_rtt_ms.is_some());

        // R2: Switch to Room 2 (Epoch 11) on same socket -> stale Room 1 / Epoch 10 packet with high ACK MUST be rejected
        session
            .lock()
            .unwrap()
            .begin_join("Alice".to_string(), 2, "");
        let join_b = ServerPacket {
            sequence_id: 2,
            ack_movement_sequence_id: 0,
            room_id: 2,
            session_epoch: 11,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 2,
                status: "joined".to_string(),
                session_token: "tok_b".to_string(),
                room_id: 2,
                session_epoch: 11,
                entity_id: 1,
            })),
        };
        assert!(process_server_datagram(
            trusted_addr,
            trusted_addr,
            &join_b.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        assert!(session.lock().unwrap().latest_state.is_none());
        assert_eq!(session.lock().unwrap().last_ack_movement_seq, 0);

        let stale_room_a = ServerPacket {
            sequence_id: 54,
            ack_movement_sequence_id: 9999,
            room_id: 1,
            session_epoch: 10,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick: 1,
                ..Default::default()
            })),
        };
        assert!(!process_server_datagram(
            trusted_addr,
            trusted_addr,
            &stale_room_a.encode_to_vec(),
            &session,
        )
        .unwrap()
        .1);
        assert!(session.lock().unwrap().latest_state.is_none());
        assert_eq!(session.lock().unwrap().last_ack_movement_seq, 0);
    }

    #[test]
    fn test_p13_delta_missing_baseline_triggers_keyframe_request_and_recovers() {
        let mut sess = SessionState::default();
        sess.begin_join("Alice".to_string(), 1, "");
        assert!(sess.apply_server_response(&ServerResponse {
            sequence_id: 1,
            status: "joined".to_string(),
            session_token: "tok_kf".to_string(),
            room_id: 1,
            session_epoch: 5,
            entity_id: 1,
        }));

        let delta = WorldState {
            tick: 10,
            is_delta: true,
            baseline_tick: 8,
            ..Default::default()
        };
        assert!(sess.apply_world_state(&delta, 0).is_none());
        assert!(sess.needs_keyframe);
        let t0 = Instant::now();
        assert!(sess.next_keyframe_request(t0, true, Duration::from_millis(200)));
        assert!(!sess.next_keyframe_request(
            t0 + Duration::from_millis(50),
            true,
            Duration::from_millis(200)
        ));

        let kf = WorldState {
            tick: 11,
            is_delta: false,
            baseline_tick: 0,
            ..Default::default()
        };
        assert!(sess.apply_world_state(&kf, 0).is_some());
        assert!(!sess.needs_keyframe);
        assert!(!sess.next_keyframe_request(
            t0 + Duration::from_millis(500),
            true,
            Duration::from_millis(200)
        ));
    }

    #[test]
    fn test_p14_single_mutex_concurrent_receiver_status_rejoin_leave_no_deadlock() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Arc::new(Mutex::new(SessionState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let is_connected = Arc::new(AtomicBool::new(true));

        session.lock().unwrap().begin_join("Alice".to_string(), 1, "");
        let join_pkt = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            room_id: 1,
            session_epoch: 1,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "tok_1".to_string(),
                room_id: 1,
                session_epoch: 1,
                entity_id: 1,
            })),
        };
        process_server_datagram(trusted_addr, trusted_addr, &join_pkt.encode_to_vec(), &session);

        let rx_session = Arc::clone(&session);
        let rx_stop = Arc::clone(&stop);
        let rx_thread = thread::spawn(move || {
            for tick in 1..=200u64 {
                if rx_stop.load(Ordering::Relaxed) {
                    break;
                }
                let ws_pkt = ServerPacket {
                    sequence_id: tick,
                    ack_movement_sequence_id: tick,
                    room_id: 1,
                    session_epoch: 1,
                    payload: Some(server_packet::Payload::WorldState(WorldState {
                        tick,
                        ..Default::default()
                    })),
                };
                process_server_datagram(
                    trusted_addr,
                    trusted_addr,
                    &ws_pkt.encode_to_vec(),
                    &rx_session,
                );
            }
        });

        for _ in 0..200 {
            let sess = session.lock().unwrap();
            let _ = sess.latest_state.as_ref().map(|ws| (ws.tick, sess.last_ack_movement_seq));
        }
        clear_session_state(&is_connected, &session);
        stop.store(true, Ordering::Relaxed);
        rx_thread.join().unwrap();
        assert!(session.lock().unwrap().latest_state.is_none());
    }

    #[test]
    fn test_p21_client_accepts_64_fragments_and_rejects_65() {
        let mut sess = SessionState::default();
        let ws = WorldState {
            tick: 10,
            ..Default::default()
        };
        let bytes = ws.encode_to_vec();
        let frag_bytes = vec![bytes.clone(), vec![]];
        // 64 fragments (using empty padding after serialized message? Prost ignores trailing? Better: split real bytes across 64 fragments? Just test fragment_count == 65 rejection and fragment_count == 64 acceptance when payload is split)
        let _ = frag_bytes;
        // 65 fragments MUST be rejected immediately
        let res_65 = sess.apply_world_state_fragment(
            &WorldStateFragment {
                tick: 10,
                fragment_index: 0,
                fragment_count: MAX_WORLD_STATE_FRAGMENTS + 1,
                payload: vec![1, 2, 3],
            },
            0,
        );
        assert!(res_65.is_none());
        assert!(!sess.pending_ws_fragments.contains_key(&10));

        // 64 fragments MUST be accepted and reassembled atomically
        let big_ws = WorldState {
            tick: 11,
            globals: vec![Property {
                key: "g".to_string(),
                value: "v".repeat(256),
            }],
            ..Default::default()
        };
        let big_bytes = big_ws.encode_to_vec();
        // Build exact 64 slices covering big_bytes
        let mut exact_64 = Vec::with_capacity(64);
        let mut offset = 0usize;
        for i in 0..64 {
            let end = if i == 63 {
                big_bytes.len()
            } else {
                (offset + (big_bytes.len() / 64)).min(big_bytes.len())
            };
            exact_64.push(big_bytes[offset..end].to_vec());
            offset = end;
        }
        for (idx, part) in exact_64.into_iter().enumerate() {
            let out = sess.apply_world_state_fragment(
                &WorldStateFragment {
                    tick: 11,
                    fragment_index: idx as u32,
                    fragment_count: 64,
                    payload: part,
                },
                7,
            );
            if idx < 63 {
                assert!(out.is_none());
            } else {
                let decoded = out.expect("64 fragments must reassemble");
                assert_eq!(decoded.tick, 11);
                assert_eq!(decoded.globals[0].value.len(), 256);
            }
        }
    }

    #[test]
    fn test_p22_pong_separates_transport_rtt_from_server_hold() {
        let mut sess = SessionState::default();
        let t0 = Instant::now();
        sess.record_ping_sent(10, t0);
        let transport_ms = sess
            .apply_pong(
                &Pong {
                    client_sequence_id: 10,
                    client_timestamp: 0,
                    server_tick: 5,
                    server_hold_us: 15_000, // 15 ms server hold
                },
                t0 + Duration::from_millis(25),
            )
            .expect("pong matched");
        assert!((sess.last_app_rtt_ms.unwrap() - 25.0).abs() < 0.01);
        assert!((transport_ms - 10.0).abs() < 0.01);
        assert_eq!(sess.current_client_rtt_us(), 10_000);
    }

    #[test]
    fn test_p21_heartbeat_scheduler_wan_legacy_spectator_and_disabled() {
        assert_eq!(
            keepalive_interval_for_mode(true, false),
            Duration::from_millis(WAN_DELTA_KEEPALIVE_INTERVAL_MS)
        );
        assert_eq!(
            keepalive_interval_for_mode(false, false),
            Duration::from_millis(KEEPALIVE_INTERVAL_MS)
        );
        assert_eq!(
            keepalive_interval_for_mode(true, true),
            Duration::from_millis(KEEPALIVE_INTERVAL_MS)
        );

        let sess = Mutex::new(SessionState::default());
        let mut sched = HeartbeatScheduler::default();
        let mut seq = 50000;
        let t0 = Instant::now();

        // Pre-confirmation WAN delta session must NOT send bogus epoch=0 pings
        assert!(
            sched
                .poll_packet(t0, true, false, true, true, 1, &mut seq, &sess)
                .is_none()
        );

        // Once confirmed + first snapshot applied, first WAN ACK fires promptly
        {
            let mut s = sess.lock().unwrap();
            s.active_room_id = Some(1);
            s.active_session_epoch = Some(7);
            s.last_applied_snapshot_tick = Some(10);
        }
        let first = sched
            .poll_packet(
                t0 + Duration::from_millis(20),
                true,
                false,
                true,
                true,
                1,
                &mut seq,
                &sess,
            )
            .expect("first confirmed WAN ACK must fire promptly");
        assert_eq!(first.room_id, 1);
        assert_eq!(first.session_epoch, 7);
        assert_eq!(first.ack_snapshot_tick, 10);

        // Too soon (< 150ms) -> suppressed
        assert!(
            sched
                .poll_packet(
                    t0 + Duration::from_millis(120),
                    true,
                    false,
                    true,
                    true,
                    1,
                    &mut seq,
                    &sess
                )
                .is_none()
        );

        // At +150ms -> fires with updated snapshot tick
        sess.lock().unwrap().last_applied_snapshot_tick = Some(15);
        let second = sched
            .poll_packet(
                t0 + Duration::from_millis(170),
                true,
                false,
                true,
                true,
                1,
                &mut seq,
                &sess,
            )
            .expect("second WAN ACK must fire at 150ms");
        assert_eq!(second.ack_snapshot_tick, 15);

        // Disabled keepalive -> None
        assert!(
            sched
                .poll_packet(
                    t0 + Duration::from_millis(500),
                    false,
                    false,
                    true,
                    true,
                    1,
                    &mut seq,
                    &sess
                )
                .is_none()
        );

        // Legacy mode uses 2000ms cadence
        let mut legacy_sched = HeartbeatScheduler::default();
        assert!(
            legacy_sched
                .poll_packet(t0, true, false, true, false, 0, &mut seq, &sess)
                .is_some()
        );
        assert!(
            legacy_sched
                .poll_packet(
                    t0 + Duration::from_millis(500),
                    true,
                    false,
                    true,
                    false,
                    0,
                    &mut seq,
                    &sess
                )
                .is_none()
        );
        assert!(
            legacy_sched
                .poll_packet(
                    t0 + Duration::from_millis(2000),
                    true,
                    false,
                    true,
                    false,
                    0,
                    &mut seq,
                    &sess
                )
                .is_some()
        );
    }

    #[test]
    fn test_p21_idle_wan_session_sends_increasing_acks_within_200ms_cadence() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        server_sock
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();

        let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let session = Arc::new(Mutex::new(SessionState::default()));
        {
            let mut s = session.lock().unwrap();
            s.active_room_id = Some(1);
            s.active_session_epoch = Some(3);
            s.last_applied_snapshot_tick = Some(1);
        }
        let is_spectator = Arc::new(AtomicBool::new(false));
        let is_connected = Arc::new(AtomicBool::new(true));
        let keepalive_enabled = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let handle = spawn_heartbeat_thread(
            client_sock.try_clone().unwrap(),
            server_addr,
            1,
            true,
            Arc::clone(&is_spectator),
            Arc::clone(&is_connected),
            Arc::clone(&keepalive_enabled),
            Arc::clone(&session),
            Arc::clone(&stop_flag),
        );

        let start = Instant::now();
        let mut received: Vec<(Instant, GamePacket)> = Vec::new();
        let mut buf = [0u8; 4096];
        let mut next_tick = 2u64;
        while received.len() < 4 && start.elapsed() < Duration::from_secs(2) {
            // Advance applied snapshot tick as an idle WAN client receives snapshots
            {
                let mut s = session.lock().unwrap();
                s.last_applied_snapshot_tick = Some(next_tick);
            }
            next_tick += 1;
            if let Ok((n, _)) = server_sock.recv_from(&mut buf)
                && let Ok(pkt) = GamePacket::decode(&buf[..n])
            {
                received.push((Instant::now(), pkt));
            }
        }

        // Wait longer than one WAN heartbeat interval with the sender still running.
        keepalive_enabled.store(false, Ordering::Relaxed);
        server_sock
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let after_disable = server_sock.recv_from(&mut buf);

        stop_flag.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        let err = after_disable.expect_err("received a ping after disabling keepalive");
        assert!(
            matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut),
            "expected a receive timeout after disabling keepalive, got {err}"
        );
        assert_eq!(received.len(), 4, "expected 4 idle WAN ACKs within 2s");
        // First confirmed ACK + consecutive spacing <= 250ms (150ms nominal + OS scheduling tolerance)
        assert!(
            received[0].0.duration_since(start) <= Duration::from_millis(250),
            "first WAN ACK took {:?} (> 250ms)",
            received[0].0.duration_since(start)
        );
        for w in received[..4].windows(2) {
            let gap = w[1].0.duration_since(w[0].0);
            assert!(
                gap <= Duration::from_millis(250),
                "idle WAN ACK gap {:?} exceeded 250ms tolerance",
                gap
            );
            assert_eq!(w[0].1.room_id, 1);
            assert_eq!(w[0].1.session_epoch, 3);
            assert!(
                w[1].1.ack_snapshot_tick > w[0].1.ack_snapshot_tick,
                "expected strictly increasing ack_snapshot_tick: {} -> {}",
                w[0].1.ack_snapshot_tick,
                w[1].1.ack_snapshot_tick
            );
        }
    }

    #[test]
    fn test_p23_fragment_receiver_enforces_72192_byte_cap_with_reverse_and_duplicates() {
        let mut sess = SessionState {
            active_room_id: Some(1),
            active_session_epoch: Some(1),
            ..Default::default()
        };
        let baseline_ws = WorldState {
            tick: 10,
            globals: vec![Property {
                key: "g".to_string(),
                value: "ok".to_string(),
            }],
            ..Default::default()
        };
        assert!(sess.apply_world_state(&baseline_ws, 7).is_some());
        assert_eq!(sess.last_applied_snapshot_tick, Some(10));
        assert_eq!(sess.last_ack_movement_seq, 7);

        let split_64 = |raw: &[u8]| -> Vec<(u32, Vec<u8>)> {
            let chunk = raw.len().div_ceil(64);
            let parts: Vec<(u32, Vec<u8>)> = raw
                .chunks(chunk)
                .enumerate()
                .map(|(i, b)| (i as u32, b.to_vec()))
                .collect();
            assert_eq!(parts.len(), 64);
            parts
        };

        // 1) Exact 72,192 B in 64 parts, reverse order + duplicate -> accepted
        let exact_ws = WorldState {
            tick: 11,
            globals: vec![Property {
                key: "text".to_string(),
                value: "x".repeat(MAX_LOGICAL_WORLD_STATE_BYTES - 16),
            }],
            ..Default::default()
        };
        let exact_raw = exact_ws.encode_to_vec();
        assert_eq!(exact_raw.len(), MAX_LOGICAL_WORLD_STATE_BYTES);
        let mut exact_parts = split_64(&exact_raw);
        exact_parts.reverse();
        exact_parts.insert(10, exact_parts[5].clone()); // duplicate fragment
        let mut out_11 = None;
        for (idx, payload) in exact_parts {
            if let Some(ws) = sess.apply_world_state_fragment(
                &WorldStateFragment {
                    tick: 11,
                    fragment_index: idx,
                    fragment_count: 64,
                    payload,
                },
                8,
            ) {
                out_11 = Some(ws);
            }
        }
        let decoded_11 = out_11.expect("exact 72,192 B must reassemble");
        assert_eq!(decoded_11.tick, 11);
        assert_eq!(sess.last_applied_snapshot_tick, Some(11));
        assert_eq!(sess.last_ack_movement_seq, 8);
        sess.latest_state = Some(decoded_11);

        // 2) Exact 72,193 B in 64 parts, reverse order + duplicate -> rejected without advancing state/ACKs
        let over_ws = WorldState {
            tick: 12,
            globals: vec![Property {
                key: "text".to_string(),
                value: "x".repeat(MAX_LOGICAL_WORLD_STATE_BYTES + 1 - 16),
            }],
            ..Default::default()
        };
        let over_raw = over_ws.encode_to_vec();
        assert_eq!(over_raw.len(), MAX_LOGICAL_WORLD_STATE_BYTES + 1);
        let mut over_parts = split_64(&over_raw);
        over_parts.reverse();
        over_parts.insert(3, over_parts[1].clone());
        let mut out_12 = None;
        for (idx, payload) in over_parts {
            if let Some(ws) = sess.apply_world_state_fragment(
                &WorldStateFragment {
                    tick: 12,
                    fragment_index: idx,
                    fragment_count: 64,
                    payload,
                },
                99,
            ) {
                out_12 = Some(ws);
            }
        }
        assert!(out_12.is_none(), "72,193 B must be rejected by receiver");
        assert!(!sess.pending_ws_fragments.contains_key(&12));
        assert_eq!(sess.last_applied_snapshot_tick, Some(11));
        assert_eq!(sess.last_ack_movement_seq, 8);
        assert_eq!(sess.latest_state.as_ref().map(|s| s.tick), Some(11));

        // 3) Duplicate replacement pushing accumulated total from <=72,192 B to 72,193 B -> rejected
        let mut dup_overflow_parts = split_64(&exact_raw);
        let last_part_len = dup_overflow_parts[63].1.len();
        let mut bigger_part0 = dup_overflow_parts[0].1.clone();
        bigger_part0.extend(std::iter::repeat_n(b'y', last_part_len + 1));
        for (idx, payload) in dup_overflow_parts.drain(..63) {
            assert!(
                sess.apply_world_state_fragment(
                    &WorldStateFragment {
                        tick: 12,
                        fragment_index: idx,
                        fragment_count: 64,
                        payload,
                    },
                    99,
                )
                .is_none()
            );
        }
        assert!(
            sess.apply_world_state_fragment(
                &WorldStateFragment {
                    tick: 12,
                    fragment_index: 0,
                    fragment_count: 64,
                    payload: bigger_part0,
                },
                99,
            )
            .is_none()
        );
        assert!(!sess.pending_ws_fragments.contains_key(&12));
        assert_eq!(sess.last_applied_snapshot_tick, Some(11));
        assert_eq!(sess.last_ack_movement_seq, 8);

        // 4) Subsequent valid state at tick 13 still applies cleanly
        let next_ws = WorldState {
            tick: 13,
            globals: vec![Property {
                key: "g".to_string(),
                value: "recovered".to_string(),
            }],
            ..Default::default()
        };
        let decoded_13 = sess
            .apply_world_state(&next_ws, 9)
            .expect("receiver must recover after oversized rejection");
        assert_eq!(decoded_13.tick, 13);
        assert_eq!(sess.last_applied_snapshot_tick, Some(13));
        assert_eq!(sess.last_ack_movement_seq, 9);
    }

    #[test]
    fn test_b2_01_s7_cli_reads_frozen_legacy_and_v071_server_responses() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let session = Mutex::new(SessionState::default());

        // 1. Frozen v0.6 wire bytes (fields 1-3 only, no room/epoch/entity_id).
        let frozen_v06: &[u8] = &[
            0x08, 0x01, // outer.seq=1
            0x1a, 0x12, // payload.response len=18
            0x08, 0x01, // resp.seq=1
            0x12, 0x06, b'j', b'o', b'i', b'n', b'e', b'd', // status="joined"
            0x1a, 0x06, b't', b'o', b'k', b'_', b'0', b'6', // token="tok_06"
        ];
        session
            .lock()
            .unwrap()
            .begin_join("LegacyCli".to_string(), 1, "");
        let (pkt_legacy, accepted_legacy, _) =
            process_server_datagram(trusted_addr, trusted_addr, frozen_v06, &session)
                .expect("CLI must decode legacy ServerResponse");
        assert!(accepted_legacy);
        assert!(session.lock().unwrap().legacy_server);
        match pkt_legacy.payload {
            Some(server_packet::Payload::Response(r)) => {
                assert_eq!(r.status, "joined");
                assert_eq!(r.room_id, 0);
                assert_eq!(r.session_epoch, 0);
                assert_eq!(r.entity_id, 0);
            }
            other => panic!("unexpected legacy payload: {other:?}"),
        }

        // 2. Modern v0.7.1 response carrying multibyte entity_id=512.
        session
            .lock()
            .unwrap()
            .begin_join("ModernCli".to_string(), 2, "");
        let modern_pkt = ServerPacket {
            sequence_id: 2,
            ack_movement_sequence_id: 0,
            room_id: 3,
            session_epoch: 9,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 2,
                status: "joined".to_string(),
                session_token: "tok_v071".to_string(),
                room_id: 3,
                session_epoch: 9,
                entity_id: 512,
            })),
        };
        let (pkt_modern, accepted_modern, _) = process_server_datagram(
            trusted_addr,
            trusted_addr,
            &modern_pkt.encode_to_vec(),
            &session,
        )
        .expect("CLI must decode v0.7.1 ServerResponse");
        assert!(accepted_modern);
        assert!(!session.lock().unwrap().legacy_server);
        assert_eq!(session.lock().unwrap().active_room_id, Some(3));
        assert_eq!(session.lock().unwrap().active_session_epoch, Some(9));
        match pkt_modern.payload {
            Some(server_packet::Payload::Response(r)) => {
                assert_eq!(r.status, "joined");
                assert_eq!(r.entity_id, 512);
            }
            other => panic!("unexpected modern payload: {other:?}"),
        }
    }
}
