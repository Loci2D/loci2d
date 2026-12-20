use chrono::Local;
use loci2d::network::{
    ActionIntent, CAP_VERSIONED_OBSTACLES, ClientIntent, DisconnectIntent, EntityType, GamePacket,
    JoinIntent, MatchLifecycleState, MoveIntent, MoveToPositionIntent, ObstacleShape,
    ObstacleSyncChunk, PingIntent, ServerPacket, ServerResponse, StaticObstacleState, Vector2,
    WorldState, client_intent, server_packet,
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
const STREAM_THROTTLE_MS: u64 = 1000;
const FIXED_POINT_SCALE: f32 = 65536.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientCliOptions {
    server_addr: String,
    room_id: u64,
    versioned_obstacles: bool,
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
struct SessionState {
    last_player_name: Option<String>,
    session_token: Option<String>,
    pending_join_seq: Option<u64>,
    last_ack_movement_seq: u64,
    assembled_obstacles_version: Option<u32>,
    assembled_obstacles: Vec<StaticObstacleState>,
    pending_obstacle_version: Option<u32>,
    pending_obstacle_chunk_count: u32,
    pending_obstacle_chunks: BTreeMap<u32, Vec<StaticObstacleState>>,
}

impl SessionState {
    fn begin_join(&mut self, player_name: String, seq_id: u64, explicit_token: &str) {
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
        self.pending_join_seq = Some(seq_id);
        Some((name, token))
    }

    fn clear_on_leave(&mut self) {
        self.pending_join_seq = None;
        self.session_token = None;
        self.last_ack_movement_seq = 0;
        self.assembled_obstacles_version = None;
        self.assembled_obstacles.clear();
        self.pending_obstacle_version = None;
        self.pending_obstacle_chunk_count = 0;
        self.pending_obstacle_chunks.clear();
    }

    fn apply_server_response(&mut self, resp: &ServerResponse) -> bool {
        if self.pending_join_seq != Some(resp.sequence_id) {
            return false;
        }
        self.pending_join_seq = None;
        if (resp.status == "joined" || resp.status == "resumed") && !resp.session_token.is_empty() {
            self.session_token = Some(resp.session_token.clone());
            true
        } else {
            false
        }
    }

    /// Buffers an `ObstacleSyncChunk` and returns `true` when the complete obstacle
    /// set for `chunk.obstacles_version` has been assembled.
    fn apply_obstacle_chunk(&mut self, chunk: &ObstacleSyncChunk) -> bool {
        if chunk.chunk_count == 0 || chunk.chunk_index >= chunk.chunk_count {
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
}

fn clear_session_state(is_connected: &AtomicBool, session: &Mutex<SessionState>) {
    is_connected.store(false, Ordering::Relaxed);
    session.lock().unwrap().clear_on_leave();
}

fn format_server_response(resp: &ServerResponse) -> String {
    let room_note = if resp.room_id == 0 {
        String::new()
    } else {
        format!(", room_id={}", resp.room_id)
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
    latest_state: &Mutex<Option<WorldState>>,
    session: &Mutex<SessionState>,
) -> Option<(ServerPacket, bool)> {
    if src_addr != expected_server {
        return None;
    }

    let server_packet = ServerPacket::decode(data).ok()?;
    let mut response_accepted = false;
    match &server_packet.payload {
        Some(server_packet::Payload::WorldState(ws)) => {
            session.lock().unwrap().last_ack_movement_seq = server_packet.ack_movement_sequence_id;
            *latest_state.lock().unwrap() = Some(ws.clone());
        }
        Some(server_packet::Payload::Response(resp)) => {
            response_accepted = session.lock().unwrap().apply_server_response(resp);
        }
        Some(server_packet::Payload::ObstacleSync(chunk)) => {
            response_accepted = session.lock().unwrap().apply_obstacle_chunk(chunk);
        }
        None => {}
    }

    Some((server_packet, response_accepted))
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
    println!("  --spectate, -s           Start in spectator/replay viewer mode");
    println!("  --no-keepalive           Disable automatic background heartbeat pings");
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
    println!("  keepalive <on|off>          Toggle automatic 2s heartbeat pings");
    println!("  spectate                    Switch to spectator mode (streaming + heartbeat)");
    println!("  ping                        Send a single PingIntent");
    println!("  leave [reason]              Disconnect explicitly and clear resumable token");
    println!("  help                        Show this command list");
    println!("  quit                        Disconnect cleanly and exit (alias: exit)");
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
    room_id: u64,
    sequence_id: &mut u64,
    intent_inner: client_intent::Intent,
) {
    let packet = GamePacket {
        sequence_id: *sequence_id,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(intent_inner),
        }),
        room_id,
    };
    *sequence_id += 1;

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

    let client_capabilities = if opts.versioned_obstacles {
        CAP_VERSIONED_OBSTACLES
    } else {
        0
    };
    let room_id = opts.room_id;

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

    let latest_state: Arc<Mutex<Option<WorldState>>> = Arc::new(Mutex::new(None));
    let session_state: Arc<Mutex<SessionState>> = Arc::new(Mutex::new(SessionState::default()));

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
    let state_clone = Arc::clone(&latest_state);
    let stream_clone = Arc::clone(&stream_enabled);
    let session_clone = Arc::clone(&session_state);

    thread::spawn(move || {
        let mut buf = vec![0u8; RECV_BUFFER_SIZE];
        let mut last_stream_print = Instant::now();

        while let Ok((num_bytes, src_addr)) = recv_socket.recv_from(&mut buf) {
            if let Some((server_packet, response_accepted)) = process_server_datagram(
                src_addr,
                server_addr,
                &buf[..num_bytes],
                &state_clone,
                &session_clone,
            ) {
                match server_packet.payload {
                    Some(server_packet::Payload::WorldState(ws)) => {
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
                            && last_stream_print.elapsed() >= Duration::from_millis(STREAM_THROTTLE_MS)
                        {
                            let mut display_ws = ws.clone();
                            if display_ws.obstacles.is_empty() {
                                let sess = session_clone.lock().unwrap();
                                if !sess.assembled_obstacles.is_empty() {
                                    display_ws.obstacles = sess.assembled_obstacles.clone();
                                }
                            }
                            println!("{}", format_world_state(&display_ws));
                            prompt_line();
                            last_stream_print = Instant::now();
                        }
                    }
                    Some(server_packet::Payload::Response(resp)) => {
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
                    }
                    Some(server_packet::Payload::ObstacleSync(chunk)) if response_accepted => {
                        let sess = session_clone.lock().unwrap();
                        println!(
                            "\n[{}] [ObstacleSync] Assembled {} obstacles for version {}",
                            Local::now().format("%Y-%m-%d %H:%M:%S"),
                            sess.assembled_obstacles.len(),
                            chunk.obstacles_version
                        );
                        prompt_line();
                    }
                    Some(server_packet::Payload::ObstacleSync(_)) | None => {}
                }
            }
        }
    });

    let heartbeat_socket = socket
        .try_clone()
        .expect("Failed to clone socket for heartbeat");
    let is_spec_hb = Arc::clone(&is_spectator);
    let is_conn_hb = Arc::clone(&is_connected);
    let keepalive_hb = Arc::clone(&keepalive_enabled);

    thread::spawn(move || {
        let mut seq: u64 = 50000;
        loop {
            let should_ping = keepalive_hb.load(Ordering::Relaxed)
                && (is_spec_hb.load(Ordering::Relaxed) || is_conn_hb.load(Ordering::Relaxed));

            if should_ping {
                let packet = GamePacket {
                    sequence_id: seq,
                    timestamp: 0,
                    intent: Some(ClientIntent {
                        intent: Some(client_intent::Intent::Ping(PingIntent {})),
                    }),
                    room_id,
                };
                seq += 1;
                let mut buf = Vec::new();
                if packet.encode(&mut buf).is_ok() {
                    let _ = heartbeat_socket.send_to(&buf, server_addr);
                }
            }
            thread::sleep(Duration::from_millis(KEEPALIVE_INTERVAL_MS));
        }
    });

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
                clear_session_state(&is_connected, &session_state);
                send_packet(
                    &socket,
                    server_addr,
                    room_id,
                    &mut sequence_id,
                    client_intent::Intent::Disconnect(DisconnectIntent {
                        reason: "normal quit".to_string(),
                    }),
                );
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
            println!(
                "[Spectator] Mode: SPECTATOR -> Periodic heartbeat pings & live snapshot streaming ENABLED."
            );
            continue;
        }

        if input == "status" || input == "state" || input == "entities" {
            let guard = latest_state.lock().unwrap();
            match &*guard {
                Some(ws) => {
                    let mut display_ws = ws.clone();
                    let sess = session_state.lock().unwrap();
                    if display_ws.obstacles.is_empty() && !sess.assembled_obstacles.is_empty() {
                        display_ws.obstacles = sess.assembled_obstacles.clone();
                    }
                    let ack_seq = sess.last_ack_movement_seq;
                    drop(sess);
                    print!("{}", format_world_state(&display_ws));
                    if ack_seq > 0 || display_ws.obstacles_version > 0 {
                        println!(
                            "  Sync: obstacles_version={}, ack_movement_sequence_id={}",
                            display_ws.obstacles_version, ack_seq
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
                clear_session_state(&is_connected, &session_state);
                client_intent::Intent::Disconnect(DisconnectIntent { reason })
            }
            "ping" => client_intent::Intent::Ping(PingIntent {}),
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

        send_packet(&socket, server_addr, room_id, &mut sequence_id, intent_inner);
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
            "-s".to_string(),
            "--no-keepalive".to_string(),
        ];
        let opts_custom = parse_cli_args(&args_custom, None).unwrap();
        assert_eq!(opts_custom.server_addr, "192.168.1.50:9000");
        assert_eq!(opts_custom.room_id, 42);
        assert!(opts_custom.versioned_obstacles);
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

        let latest_state: Mutex<Option<WorldState>> = Mutex::new(None);
        let session: Mutex<SessionState> = Mutex::new(SessionState::default());
        session
            .lock()
            .unwrap()
            .begin_join("Alice".to_string(), 1, "");

        // 1. Rogue sender sends WorldState and ServerResponse with fake token
        let rogue_ws = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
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
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "evil_token".to_string(),
                room_id: 0,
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
                &latest_state,
                &session,
            );
            assert!(parsed.is_none(), "Packet from untrusted sender must be dropped");
        }
        assert!(latest_state.lock().unwrap().is_none());
        assert!(session.lock().unwrap().session_token.is_none());

        // 2. Trusted server sends WorldState and ServerResponse
        let valid_ws = ServerPacket {
            sequence_id: 10,
            ack_movement_sequence_id: 5,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick: 7,
                ..Default::default()
            })),
        };
        let mut valid_buf = Vec::new();
        valid_ws.encode(&mut valid_buf).unwrap();
        trusted_server.send_to(&valid_buf, client_addr).unwrap();

        let valid_resp = ServerPacket {
            sequence_id: 11,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "joined".to_string(),
                session_token: "trusted_token".to_string(),
                room_id: 1,
            })),
        };
        let mut valid_resp_buf = Vec::new();
        valid_resp.encode(&mut valid_resp_buf).unwrap();
        trusted_server.send_to(&valid_resp_buf, client_addr).unwrap();

        for _ in 0..2 {
            let (n, src) = client_sock.recv_from(&mut recv_buf).unwrap();
            let parsed = process_server_datagram(
                src,
                trusted_addr,
                &recv_buf[..n],
                &latest_state,
                &session,
            );
            assert!(parsed.is_some(), "Packet from trusted server must be accepted");
        }
        assert_eq!(latest_state.lock().unwrap().as_ref().unwrap().tick, 7);
        assert_eq!(
            session.lock().unwrap().session_token.as_deref(),
            Some("trusted_token")
        );
    }

    #[test]
    fn test_delayed_join_response_after_leave_does_not_restore_token_or_allow_resume() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let latest_state: Mutex<Option<WorldState>> = Mutex::new(None);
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
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 0,
                status: "joined".to_string(),
                session_token: "tok_late".to_string(),
                room_id: 1,
            })),
        };
        let mut buf = Vec::new();
        delayed_resp.encode(&mut buf).unwrap();

        let (_pkt, accepted) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &latest_state, &session)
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
        let latest_state: Mutex<Option<WorldState>> = Mutex::new(None);
        let session = Mutex::new(SessionState::default());

        session
            .lock()
            .unwrap()
            .begin_join("Ana Maria".to_string(), 0, "");
        let join_ack = ServerPacket {
            sequence_id: 1,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 0,
                status: "joined".to_string(),
                session_token: "tok_1".to_string(),
                room_id: 1,
            })),
        };
        let mut buf = Vec::new();
        join_ack.encode(&mut buf).unwrap();
        let (_pkt, accepted) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &latest_state, &session)
                .unwrap();
        assert!(accepted);

        // Simulate timeout -> user runs `resume` (seq 1)
        let creds = session.lock().unwrap().prepare_resume(1);
        assert_eq!(creds, Some(("Ana Maria".to_string(), "tok_1".to_string())));

        let resume_ack = ServerPacket {
            sequence_id: 2,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::Response(ServerResponse {
                sequence_id: 1,
                status: "resumed".to_string(),
                session_token: "tok_1".to_string(),
                room_id: 1,
            })),
        };
        buf.clear();
        resume_ack.encode(&mut buf).unwrap();
        let (_pkt, accepted_resume) =
            process_server_datagram(trusted_addr, trusted_addr, &buf, &latest_state, &session)
                .unwrap();
        assert!(accepted_resume);
        assert_eq!(
            session.lock().unwrap().session_token.as_deref(),
            Some("tok_1")
        );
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
        });
        assert!(joined_msg.contains("New session JOINED"));
        assert!(joined_msg.contains("room_id=3"));

        let resumed_msg = format_server_response(&ServerResponse {
            sequence_id: 2,
            status: "resumed".to_string(),
            session_token: "tok_1".to_string(),
            room_id: 0,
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
    fn test_obstacle_sync_chunk_reassembly_and_clear() {
        let trusted_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let latest_state: Mutex<Option<WorldState>> = Mutex::new(None);
        let session = Mutex::new(SessionState::default());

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

        // Out-of-order chunks 1 then 0 for version 3
        let chunk_1 = ServerPacket {
            sequence_id: 10,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::ObstacleSync(ObstacleSyncChunk {
                obstacles_version: 3,
                chunk_index: 1,
                chunk_count: 2,
                obstacles: vec![make_obs(2)],
            })),
        };
        let chunk_0 = ServerPacket {
            sequence_id: 11,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::ObstacleSync(ObstacleSyncChunk {
                obstacles_version: 3,
                chunk_index: 0,
                chunk_count: 2,
                obstacles: vec![make_obs(1)],
            })),
        };

        let (_, complete_1) = process_server_datagram(
            trusted_addr,
            trusted_addr,
            &chunk_1.encode_to_vec(),
            &latest_state,
            &session,
        )
        .unwrap();
        assert!(!complete_1);

        let (_, complete_0) = process_server_datagram(
            trusted_addr,
            trusted_addr,
            &chunk_0.encode_to_vec(),
            &latest_state,
            &session,
        )
        .unwrap();
        assert!(complete_0);
        {
            let sess = session.lock().unwrap();
            assert_eq!(sess.assembled_obstacles_version, Some(3));
            let ids: Vec<u64> = sess.assembled_obstacles.iter().map(|o| o.id).collect();
            assert_eq!(ids, vec![1, 2]);
        }

        // Empty clear chunk for version 4 resets assembled obstacles
        let clear_chunk = ServerPacket {
            sequence_id: 12,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::ObstacleSync(ObstacleSyncChunk {
                obstacles_version: 4,
                chunk_index: 0,
                chunk_count: 1,
                obstacles: vec![],
            })),
        };
        let (_, complete_clear) = process_server_datagram(
            trusted_addr,
            trusted_addr,
            &clear_chunk.encode_to_vec(),
            &latest_state,
            &session,
        )
        .unwrap();
        assert!(complete_clear);
        let sess = session.lock().unwrap();
        assert_eq!(sess.assembled_obstacles_version, Some(4));
        assert!(sess.assembled_obstacles.is_empty());
    }
}
