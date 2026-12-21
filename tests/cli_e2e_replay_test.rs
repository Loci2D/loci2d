use loci2d::network::{
    ActionIntent, ClientIntent, DisconnectIntent, GamePacket, JoinIntent, MoveIntent, ServerPacket,
    Vector2, WorldState, client_intent, server_packet,
};
use loci2d::replay::player::ReplayPlayer;
use loci2d::world::instance::SCHEMA_VERSION;
use prost::Message;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn write_multi_file_vfs_arena(scripts_dir: &Path) {
    let arena_dir = scripts_dir.join("e2e_vfs_arena");
    let modules_dir = arena_dir.join("modules");
    std::fs::create_dir_all(&modules_dir).expect("create e2e_vfs_arena/modules");

    let movement_lua = r#"
local M = {}

function M.apply_move(entity_id, dx, dy)
    Loci.Commands.set_velocity(entity_id, { x = dx * 2, y = dy * 2 })
end

return M
"#;

    let combat_lua = r#"
local M = {}

function M.fire_projectile(entity_id, ability_id, dir_x, dir_y)
    local pos = Loci.get_entity_position(entity_id)
    if not pos then
        return
    end
    local shots = tonumber(Loci.get_entity_property(entity_id, "shots")) or 0
    Loci.Commands.set_property(entity_id, "shots", tostring(shots + 1))

    Loci.Commands.spawn_entity({
        blueprint = "e2e_bolt",
        entity_type = "Projectile",
        position = pos,
        velocity = { x = dir_x * 3, y = dir_y * 3 },
        radius = 0.5,
        lifetime_ticks = 20,
        is_sensor = true,
        properties = {
            owner = tostring(entity_id),
            ability = tostring(ability_id),
        },
    })
end

return M
"#;

    let main_lua = r#"
local movement = require("modules.movement")
local combat = require("modules.combat")

function on_init()
    Loci.Commands.set_map_bounds({ x = -40, y = -40 }, { x = 40, y = 40 })
    Loci.Commands.spawn_static_obstacle({
        blueprint = "center_wall",
        position = { x = 0, y = 12 },
        width = 6,
        height = 4,
        is_solid = true,
    })
    Loci.Commands.spawn_static_obstacle({
        blueprint = "mid_zone",
        position = { x = 0, y = 0 },
        radius = 4,
        is_solid = false,
    })
    Loci.Commands.set_global("match_phase", "live")
    Loci.Commands.set_global("leaves", "0")
end

function on_player_join(entity_id)
    Loci.Commands.set_property(entity_id, "hp", "100")
    Loci.Commands.set_property(entity_id, "shots", "0")
    local name = Loci.get_entity_name(entity_id)
    if name == "Alice" then
        Loci.Commands.set_position(entity_id, { x = -10, y = 0 })
    elseif name == "Bob" then
        Loci.Commands.set_position(entity_id, { x = 10, y = 0 })
    end
end

function on_move_intent(entity_id, dx, dy)
    movement.apply_move(entity_id, dx, dy)
end

function on_action(entity_id, ability_id, dir_x, dir_y)
    combat.fire_projectile(entity_id, ability_id, dir_x, dir_y)
end

function on_collision(entity_a, entity_b)
    if Loci.get_entity_type(entity_a) == "Projectile" then
        Loci.Commands.destroy_entity(entity_a)
        Loci.Commands.set_global("last_hit", tostring(entity_a) .. ":" .. tostring(entity_b))
    elseif Loci.get_entity_type(entity_b) == "Projectile" then
        Loci.Commands.destroy_entity(entity_b)
        Loci.Commands.set_global("last_hit", tostring(entity_a) .. ":" .. tostring(entity_b))
    end
end

function on_static_collision(entity_id, obstacle_id, nx, ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

function on_boundary_collision(entity_id, nx, ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

function on_player_leave(entity_id)
    local leaves = tonumber(Loci.get_global("leaves")) or 0
    Loci.Commands.set_global("leaves", tostring(leaves + 1))
end
"#;

    std::fs::write(modules_dir.join("movement.lua"), movement_lua).expect("write movement.lua");
    std::fs::write(modules_dir.join("combat.lua"), combat_lua).expect("write combat.lua");
    std::fs::write(arena_dir.join("main.lua"), main_lua).expect("write main.lua");
}

struct ServerProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    addr: SocketAddr,
    stdout_log: Arc<Mutex<String>>,
    stderr_log: Arc<Mutex<String>>,
}

fn spawn_recording_server(scripts_dir: &Path, replay_path: &Path, seed: u64) -> ServerProcess {
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--scripts-dir",
        scripts_dir.to_str().unwrap(),
        "--map",
        "e2e_vfs_arena",
        "--record",
        replay_path.to_str().unwrap(),
        "--checkpoint-interval",
        "20",
        "--seed",
        &seed.to_string(),
    ])
    .env("BIND_ADDR", "127.0.0.1:0")
    .env("TICK_RATE", "60")
    .env("LOCI_LOG", "info")
    .env_remove("SCRIPT_PATH")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn loci2d server");
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("take stdout");
    let stderr = child.stderr.take().expect("take stderr");

    let stdout_log = Arc::new(Mutex::new(String::new()));
    let stderr_log = Arc::new(Mutex::new(String::new()));

    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();

    let stdout_buf = Arc::clone(&stdout_log);
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(pos) = line.find("Bound to ") {
                let addr_str = line[pos + "Bound to ".len()..].trim();
                if let Ok(addr) = addr_str.parse::<SocketAddr>() {
                    let _ = addr_tx.send(addr);
                }
            }
            if line.contains("Server running") {
                let _ = ready_tx.send(());
            }
            if let Ok(mut guard) = stdout_buf.lock() {
                guard.push_str(&line);
                guard.push('\n');
            }
        }
    });

    let stderr_buf = Arc::clone(&stderr_log);
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(mut guard) = stderr_buf.lock() {
                guard.push_str(&line);
                guard.push('\n');
            }
        }
    });

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|e| {
            let _ = child.kill();
            let out = stdout_log.lock().map(|g| g.clone()).unwrap_or_default();
            let err = stderr_log.lock().map(|g| g.clone()).unwrap_or_default();
            panic!("Timed out waiting for Bound to addr ({e}).\nstdout:\n{out}\nstderr:\n{err}");
        });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|e| {
            let _ = child.kill();
            let out = stdout_log.lock().map(|g| g.clone()).unwrap_or_default();
            let err = stderr_log.lock().map(|g| g.clone()).unwrap_or_default();
            panic!("Timed out waiting for Server running ({e}).\nstdout:\n{out}\nstderr:\n{err}");
        });

    ServerProcess {
        child,
        stdin,
        addr,
        stdout_log,
        stderr_log,
    }
}

fn recv_server_packet(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
    let orig = sock.read_timeout().ok().flatten();
    sock.set_read_timeout(Some(timeout)).ok()?;
    let mut buf = [0u8; 4096];
    let res = match sock.recv_from(&mut buf) {
        Ok((n, _)) => ServerPacket::decode(&buf[..n]).ok(),
        Err(_) => None,
    };
    let _ = sock.set_read_timeout(orig);
    res
}

fn join_client(sock: &UdpSocket, server_addr: SocketAddr, name: &str) {
    let join_pkt = GamePacket {
        sequence_id: 1,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: name.to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    let payload = join_pkt.encode_to_vec();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        sock.send_to(&payload, server_addr).expect("send join");
        let attempt_end = Instant::now() + Duration::from_millis(100);
        while Instant::now() < attempt_end {
            if let Some(ServerPacket {
                payload: Some(server_packet::Payload::Response(resp)),
                ..
            }) = recv_server_packet(sock, Duration::from_millis(25))
                && resp.status == "joined"
            {
                return;
            }
        }
    }
    panic!("Client '{name}' timed out waiting for 'joined' ServerResponse");
}

fn wait_for_tick(sock: &UdpSocket, min_tick: u64, timeout: Duration) -> WorldState {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ServerPacket {
            payload: Some(server_packet::Payload::WorldState(ws)),
            ..
        }) = recv_server_packet(sock, Duration::from_millis(50))
            && ws.tick >= min_tick
        {
            return ws;
        }
    }
    panic!("Timed out waiting for WorldState tick >= {min_tick}");
}

fn run_two_client_session(server_addr: SocketAddr) {
    let sock_alice = UdpSocket::bind("127.0.0.1:0").expect("bind Alice socket");
    let sock_bob = UdpSocket::bind("127.0.0.1:0").expect("bind Bob socket");

    join_client(&sock_alice, server_addr, "Alice");
    join_client(&sock_bob, server_addr, "Bob");

    let move_alice = GamePacket {
        sequence_id: 2,
        timestamp: 1,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: 65536,
                    y_bits: 0,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_alice
        .send_to(&move_alice.encode_to_vec(), server_addr)
        .expect("send Alice move");

    let move_bob = GamePacket {
        sequence_id: 2,
        timestamp: 1,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: -65536,
                    y_bits: 0,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_bob
        .send_to(&move_bob.encode_to_vec(), server_addr)
        .expect("send Bob move");

    let action_alice = GamePacket {
        sequence_id: 3,
        timestamp: 2,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: Some(Vector2 {
                    x_bits: 65536,
                    y_bits: 0,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_alice
        .send_to(&action_alice.encode_to_vec(), server_addr)
        .expect("send Alice action");

    let _ = wait_for_tick(&sock_alice, 41, Duration::from_secs(10));

    let dc_bob = GamePacket {
        sequence_id: 3,
        timestamp: 3,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                reason: "match_finished".to_string(),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_bob
        .send_to(&dc_bob.encode_to_vec(), server_addr)
        .expect("send Bob disconnect");

    let dc_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < dc_deadline,
            "Timed out waiting for Bob's disconnect to be reflected in WorldState"
        );
        if let Some(ServerPacket {
            payload: Some(server_packet::Payload::WorldState(ws)),
            ..
        }) = recv_server_packet(&sock_alice, Duration::from_millis(50))
            && ws.entities.iter().all(|e| e.name != "Bob")
        {
            assert!(
                ws.tick < 60,
                "Expected Bob disconnect before next checkpoint at tick 60, saw tick {}",
                ws.tick
            );
            break;
        }
    }
}

fn wait_for_exit(proc: &mut ServerProcess, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        match proc.child.try_wait().expect("try_wait server") {
            Some(status) => return status,
            None => {
                if Instant::now() >= deadline {
                    let _ = proc.child.kill();
                    let out = proc
                        .stdout_log
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let err = proc
                        .stderr_log
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    panic!(
                        "Server process did not exit within {timeout:?}.\nstdout:\n{out}\nstderr:\n{err}"
                    );
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn run_verify(replay_path: &Path) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_loci2d");
    Command::new(bin)
        .env("LOCI_LOG", "info")
        .env_remove("RUST_LOG")
        .env_remove("SCRIPT_PATH")
        .args(["--replay", replay_path.to_str().unwrap(), "--verify"])
        .output()
        .expect("run loci2d --replay --verify")
}

fn verify_embedded_replay_cli(replay_path: &Path) {
    let output = run_verify(replay_path);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "loci2d --replay --verify failed.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Loading embedded script payload from replay header"),
        "Expected embedded VFS script load log, got:\n{stdout}"
    );
    assert!(
        stdout.contains("✅"),
        "Expected verification success marker in stdout, got:\n{stdout}"
    );
}

fn assert_recorded_replay_flushed_post_checkpoint(replay_path: &Path) -> ReplayPlayer {
    let player = ReplayPlayer::load_from_file(replay_path).expect("load recorded replay");
    assert_eq!(player.header().map_name, "e2e_vfs_arena");
    assert!(
        player.frames().len() >= 4,
        "expected >= 4 recorded frames, got {}",
        player.frames().len()
    );
    let checkpoints = player.checkpoints();
    assert!(checkpoints.len() >= 3);
    assert_eq!((checkpoints[0].tick, checkpoints[1].tick), (20, 40));
    assert!(
        checkpoints
            .windows(2)
            .all(|pair| pair[0].tick < pair[1].tick)
    );
    let terminal_tick = checkpoints.last().unwrap().tick;

    let disconnect_tick = player
        .frames()
        .iter()
        .find_map(|frame| {
            frame.entries.iter().find_map(|entry| {
                if let Some(ClientIntent {
                    intent: Some(client_intent::Intent::Disconnect(dc)),
                }) = &entry.intent
                    && dc.reason == "match_finished"
                {
                    return Some(frame.tick);
                }
                None
            })
        })
        .expect("finalized replay must contain Bob's post-checkpoint DisconnectIntent");

    assert!(
        disconnect_tick > 40 && disconnect_tick <= terminal_tick,
        "disconnect at tick {disconnect_tick} must follow tick 40 and be covered by tick {terminal_tick}"
    );

    player
}

#[test]
fn verify_rejects_replay_without_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unverified.loci");
    let recorder = loci2d::replay::ReplayRecorder::new(
        1,
        30,
        42,
        "no_checkpoints".into(),
        60,
        String::new(),
        String::new(),
    );
    recorder.save_to_file(&path).unwrap();
    let mut player = ReplayPlayer::load_from_file(&path).unwrap();
    assert!(player.verify_determinism().is_err());

    let output = run_verify(&path);
    assert_eq!(output.status.code(), Some(1));
    let logs = [output.stdout, output.stderr].concat();
    assert!(String::from_utf8_lossy(&logs).contains("no checkpoints"));
}

#[test]
fn test_cli_e2e_record_stop_and_verify_vfs() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let scripts_dir = dir.path().join("scripts");
    let replay_path = dir.path().join("match_stop.loci");
    write_multi_file_vfs_arena(&scripts_dir);

    let mut proc = spawn_recording_server(&scripts_dir, &replay_path, 777);
    run_two_client_session(proc.addr);

    {
        let stdin = proc.stdin.as_mut().expect("server stdin open");
        stdin.write_all(b"stop\n").expect("write stop");
        stdin.flush().expect("flush stop");
    }

    let status = wait_for_exit(&mut proc, Duration::from_secs(10));
    assert!(status.success(), "server did not exit cleanly on 'stop'");
    assert!(replay_path.exists(), "recorded .loci file must exist");

    let player = assert_recorded_replay_flushed_post_checkpoint(&replay_path);

    let vfs: BTreeMap<String, String> =
        serde_json::from_str(&player.header().script_payload).expect("parse VFS JSON payload");
    assert!(vfs.contains_key("main.lua"));
    assert!(vfs.contains_key("modules/movement.lua"));
    assert!(vfs.contains_key("modules/combat.lua"));

    if let Ok(artifact_out) = std::env::var("LOCI_E2E_ARTIFACT_OUT")
        && !artifact_out.trim().is_empty()
    {
        let out_path = Path::new(&artifact_out);
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).expect("create artifact parent dir");
        }
        std::fs::copy(&replay_path, out_path).expect("copy E2E replay artifact");
    }

    // Remove local scripts directory so --verify must rely on embedded VFS payload
    std::fs::remove_dir_all(&scripts_dir).expect("remove temporary scripts dir");
    verify_embedded_replay_cli(&replay_path);

    // The final hash must actually be checked, even after the last periodic save.
    let bytes = std::fs::read(&replay_path).unwrap();
    let mut replay = loci2d::network::ReplayFile::decode(&bytes[..]).unwrap();
    let terminal = replay.checkpoints.last_mut().unwrap();
    let tick = terminal.tick;
    terminal.state_sha256[0] ^= 1;
    let tampered = dir.path().join("tampered.loci");
    std::fs::write(&tampered, replay.encode_to_vec()).unwrap();
    let output = run_verify(&tampered);
    assert_eq!(output.status.code(), Some(1));
    let logs = [output.stdout, output.stderr].concat();
    assert!(String::from_utf8_lossy(&logs).lines().any(|line| {
        line.strip_prefix("Desync Tick:")
            .is_some_and(|value| value.trim() == tick.to_string())
    }));
}

#[cfg(unix)]
#[test]
fn test_cli_e2e_record_sigint_and_verify() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let scripts_dir = dir.path().join("scripts");
    let replay_path = dir.path().join("match_sigint.loci");
    write_multi_file_vfs_arena(&scripts_dir);

    let mut proc = spawn_recording_server(&scripts_dir, &replay_path, 999);
    run_two_client_session(proc.addr);

    let kill_status = Command::new("kill")
        .args(["-s", "INT", &proc.child.id().to_string()])
        .status()
        .expect("send SIGINT to server");
    assert!(kill_status.success(), "kill -s INT failed");

    let status = wait_for_exit(&mut proc, Duration::from_secs(10));
    assert!(status.success(), "server did not exit cleanly on SIGINT");
    assert!(replay_path.exists(), "recorded .loci file must exist");

    let _ = assert_recorded_replay_flushed_post_checkpoint(&replay_path);

    std::fs::remove_dir_all(&scripts_dir).expect("remove temporary scripts dir");
    verify_embedded_replay_cli(&replay_path);
}

fn spawn_recording_server_with_timeouts(
    scripts_dir: &Path,
    replay_path: &Path,
    seed: u64,
    tick_rate: u32,
    checkpoint_interval: u64,
    client_timeout_secs: u64,
    grace_period_secs: u64,
) -> ServerProcess {
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--scripts-dir",
        scripts_dir.to_str().unwrap(),
        "--map",
        "e2e_vfs_arena",
        "--record",
        replay_path.to_str().unwrap(),
        "--checkpoint-interval",
        &checkpoint_interval.to_string(),
        "--seed",
        &seed.to_string(),
    ])
    .env("BIND_ADDR", "127.0.0.1:0")
    .env("TICK_RATE", tick_rate.to_string())
    .env("CLIENT_TIMEOUT_SECS", client_timeout_secs.to_string())
    .env("SESSION_GRACE_PERIOD_SECS", grace_period_secs.to_string())
    .env("LOCI_LOG", "info")
    .env_remove("SCRIPT_PATH")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn loci2d server");
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("take stdout");
    let stderr = child.stderr.take().expect("take stderr");

    let stdout_log = Arc::new(Mutex::new(String::new()));
    let stderr_log = Arc::new(Mutex::new(String::new()));

    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();

    let stdout_buf = Arc::clone(&stdout_log);
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(pos) = line.find("Bound to ") {
                let addr_str = line[pos + "Bound to ".len()..].trim();
                if let Ok(addr) = addr_str.parse::<SocketAddr>() {
                    let _ = addr_tx.send(addr);
                }
            }
            if line.contains("Server running") {
                let _ = ready_tx.send(());
            }
            if let Ok(mut guard) = stdout_buf.lock() {
                guard.push_str(&line);
                guard.push('\n');
            }
        }
    });

    let stderr_buf = Arc::clone(&stderr_log);
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(mut guard) = stderr_buf.lock() {
                guard.push_str(&line);
                guard.push('\n');
            }
        }
    });

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("Timed out waiting for Bound to addr");
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("Timed out waiting for Server running");

    ServerProcess {
        child,
        stdin,
        addr,
        stdout_log,
        stderr_log,
    }
}

fn join_client_returning_token(sock: &UdpSocket, server_addr: SocketAddr, name: &str, token: &str) -> String {
    let join_pkt = GamePacket {
        sequence_id: 1,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: name.to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: token.to_string(),
                client_capabilities: 0,
                access_token: String::new(),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    let payload = join_pkt.encode_to_vec();
    let expected = if token.is_empty() { "joined" } else { "resumed" };

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        sock.send_to(&payload, server_addr).expect("send join");
        let attempt_end = Instant::now() + Duration::from_millis(100);
        while Instant::now() < attempt_end {
            if let Some(ServerPacket {
                payload: Some(server_packet::Payload::Response(resp)),
                ..
            }) = recv_server_packet(sock, Duration::from_millis(25))
                && resp.status == expected
            {
                return resp.session_token;
            }
        }
    }
    panic!("Client '{name}' timed out waiting for '{expected}' ServerResponse");
}

fn run_verify_forced_embedded(replay_path: &Path) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_loci2d");
    Command::new(bin)
        .env("LOCI_LOG", "info")
        .env("SCRIPT_PATH", "")
        .env_remove("RUST_LOG")
        .args([
            "--replay",
            replay_path.to_str().unwrap(),
            "--scripts-dir",
            "/nonexistent",
            "--verify",
        ])
        .output()
        .expect("run loci2d --replay --scripts-dir /nonexistent --verify")
}

/// Separate live UDP integration test for grace-period entry (`StopMovement`) and session resume.
/// Uses an active observer client to detect canonical velocity zeroing without fragile sleep timing
/// or hard-coded tick numbers.
#[test]
fn test_live_udp_grace_entry_and_resume_replay_determinism() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let scripts_dir = dir.path().join("scripts");
    let replay_path = dir.path().join("live_grace.loci");
    write_multi_file_vfs_arena(&scripts_dir);

    let mut proc = spawn_recording_server_with_timeouts(&scripts_dir, &replay_path, 42, 30, 60, 1, 30);
    let observer = UdpSocket::bind("127.0.0.1:0").expect("bind observer");
    let mover1 = UdpSocket::bind("127.0.0.1:0").expect("bind mover1");

    // e2e_vfs_arena places Alice at (-10, 0) and Bob at (10, 0) so they do not overlap at spawn.
    join_client_returning_token(&observer, proc.addr, "Bob", "");
    let token = join_client_returning_token(&mover1, proc.addr, "Alice", "");

    let move_right = GamePacket {
        sequence_id: 2,
        timestamp: 1,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: 8192, // 0.125: keeps Alice well clear of Bob and arena walls during the 1s timeout
                    y_bits: 0,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    mover1
        .send_to(&move_right.encode_to_vec(), proc.addr)
        .expect("send mover move");

    let ping = GamePacket {
        sequence_id: 2,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Ping(loci2d::network::PingIntent {
                client_rtt_us: 0,
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    let ping_bytes = ping.encode_to_vec();

    // Wait for mover to be observed moving, then stop sending from mover and wait for grace stop.
    let mut saw_moving = false;
    let mut last_vel: Option<(i32, i32)> = None;
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut grace_stopped_pos: Option<(i32, i32)> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if last_ping.elapsed() >= Duration::from_millis(200) {
            let _ = observer.send_to(&ping_bytes, proc.addr);
            last_ping = Instant::now();
        }
        if let Some(ServerPacket {
            payload: Some(server_packet::Payload::WorldState(ws)),
            ..
        }) = recv_server_packet(&observer, Duration::from_millis(50))
            && let Some(mover_state) = ws.entities.iter().find(|e| e.name == "Alice")
            && let (Some(vel), Some(pos)) = (&mover_state.velocity, &mover_state.position)
        {
            last_vel = Some((vel.x_bits, vel.y_bits));
            if vel.x_bits > 0 {
                saw_moving = true;
            } else if saw_moving && vel.x_bits == 0 && vel.y_bits == 0 {
                grace_stopped_pos = Some((pos.x_bits, pos.y_bits));
                break;
            }
        }
    }
    let stopped_pos = grace_stopped_pos.unwrap_or_else(|| {
        let out = proc.stdout_log.lock().map(|g| g.clone()).unwrap_or_default();
        let err = proc.stderr_log.lock().map(|g| g.clone()).unwrap_or_default();
        let _ = proc.child.kill();
        panic!(
            "observer must see Mover stopped during grace (saw_moving={saw_moving}, last_vel={last_vel:?})\nstdout:\n{out}\nstderr:\n{err}"
        );
    });
    drop(mover1);

    // Resume Alice from a new UDP socket with its session_token.
    let mover2 = UdpSocket::bind("127.0.0.1:0").expect("bind mover2");
    let returned_token = join_client_returning_token(&mover2, proc.addr, "Alice", &token);
    assert_eq!(returned_token, token);

    let ws_after_resume = wait_for_tick(&mover2, 1, Duration::from_secs(5));
    let resumed_state = ws_after_resume
        .entities
        .iter()
        .find(|e| e.name == "Alice")
        .expect("resumed Alice entity must exist");
    let pos_after = resumed_state.position.as_ref().unwrap();
    let vel_after = resumed_state.velocity.as_ref().unwrap();
    assert_eq!((pos_after.x_bits, pos_after.y_bits), stopped_pos);
    assert_eq!((vel_after.x_bits, vel_after.y_bits), (0, 0));

    // Send one more move after resume and shut down cleanly.
    let move_left = GamePacket {
        sequence_id: 3,
        timestamp: 2,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: -65536,
                    y_bits: 0,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    mover2
        .send_to(&move_left.encode_to_vec(), proc.addr)
        .expect("send post-resume move");
    let _ = wait_for_tick(&mover2, ws_after_resume.tick + 2, Duration::from_secs(5));

    if let Some(stdin) = proc.stdin.as_mut() {
        stdin.write_all(b"stop\n").expect("write stop");
        stdin.flush().expect("flush stop");
    }
    let status = wait_for_exit(&mut proc, Duration::from_secs(10));
    assert!(status.success(), "server did not exit cleanly");

    // Validate recorded v2 replay contains StopMovement with empty player_name and grace checkpoint.
    let player = ReplayPlayer::load_from_file(&replay_path).expect("load recorded grace replay");
    assert_eq!(player.header().version, 2);
    let stop_tick = player
        .frames()
        .iter()
        .find_map(|f| {
            f.entries.iter().find_map(|e| {
                matches!(
                    &e.engine_event,
                    Some(loci2d::network::EngineEvent {
                        event: Some(loci2d::network::engine_event::Event::StopMovement(_))
                    })
                )
                .then(|| {
                    assert!(e.player_name.is_empty());
                    f.tick
                })
            })
        })
        .expect("live grace replay must contain a StopMovement entry");
    assert!(
        player.checkpoints().iter().any(|cp| cp.tick == stop_tick),
        "grace transition tick {stop_tick} must have a checkpoint"
    );

    std::fs::remove_dir_all(&scripts_dir).expect("remove scripts dir");
    let out = run_verify_forced_embedded(&replay_path);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "live grace replay verify failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Loading embedded script payload from replay header"));
    assert!(stdout.contains("✅"));
}

/// P2.3 dedicated controlled cross-architecture grace replay (ticks 0, 1, 2; fixed seed;
/// embedded script; periodic interval 60 > 2). Produces `LOCI_GRACE_ARTIFACT_OUT` when set.
#[test]
fn test_p23_controlled_grace_entry_artifact_and_negative_desync() {
    use loci2d::replay::ReplayRecorder;
    use loci2d::world::instance::{ApplyIntentResult, Instance};

    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
            return true
        end
        function on_player_leave(entity_id)
            Loci.Commands.set_global("last_left", tostring(entity_id))
        end
    "#;

    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(5);
    let t2 = t1 + Duration::from_secs(10);

    let mut live = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    live.load_script(script).unwrap();
    let mut recorder = ReplayRecorder::new(
        1,
        30,
        42,
        "p23_grace_arena".to_string(),
        60, // > 2 so tick 1 checkpoint can only come from the grace transition
        live.script_hash.clone(),
        live.script_payload.clone(),
    );

    let addr: SocketAddr = "127.0.0.1:49001".parse().unwrap();
    let mut t0_entries = Vec::new();
    let join = ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: "GracePlayer".to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: String::new(),
            client_capabilities: 0,
            access_token: String::new(),
        })),
    };
    let mv = ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: 65536 * 2,
                y_bits: 0,
            }),
        })),
    };
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(addr, join) {
        t0_entries.push(e);
    }
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(addr, mv) {
        t0_entries.push(e);
    }
    live.sessions.get_mut(&addr).unwrap().last_seen = t0;
    let o0 = live.sweep_timeouts_for_loop_outcome_at(t0).unwrap();
    assert!(o0.entries.is_empty());
    live.tick_without_timeouts(0).unwrap();
    assert!(!recorder.commit_completed_tick(0, t0_entries, o0.grace_state_changed, &live));

    // Tick 1: zero client inputs, enter grace -> 1 StopMovement + transition checkpoint at tick 1
    let o1 = live.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(o1.grace_state_changed);
    assert_eq!(o1.entries.len(), 1);
    live.tick_without_timeouts(1).unwrap();
    assert!(!recorder.commit_completed_tick(1, o1.entries, o1.grace_state_changed, &live));

    // Tick 2: zero client inputs, grace expires -> 1 Disconnect + terminal checkpoint at tick 2
    let o2 = live.sweep_timeouts_for_loop_outcome_at(t2).unwrap();
    assert!(!o2.grace_state_changed);
    assert_eq!(o2.entries.len(), 1);
    live.tick_without_timeouts(2).unwrap();
    assert!(!recorder.commit_completed_tick(2, o2.entries, o2.grace_state_changed, &live));
    assert!(recorder.record_state_checkpoint(2, &live));

    let dir = tempfile::tempdir().expect("create tempdir");
    let replay_path = dir.path().join("grace_p23.loci");
    recorder.save_to_file(&replay_path).expect("save P2.3 grace replay");

    // Reopen and assert exact P2.3 structure before upload
    let player = ReplayPlayer::load_from_file(&replay_path).expect("reopen P2.3 replay");
    assert_eq!(player.header().version, 2);
    let stop_frames: Vec<_> = player
        .frames()
        .iter()
        .filter(|f| f.tick == 1)
        .collect();
    assert_eq!(stop_frames.len(), 1);
    assert_eq!(stop_frames[0].entries.len(), 1);
    assert_eq!(stop_frames[0].entries[0].entity_id, 1);
    assert!(stop_frames[0].entries[0].player_name.is_empty());
    assert!(matches!(
        &stop_frames[0].entries[0].engine_event,
        Some(loci2d::network::EngineEvent {
            event: Some(loci2d::network::engine_event::Event::StopMovement(_))
        })
    ));
    let cp_ticks: Vec<u64> = player.checkpoints().iter().map(|cp| cp.tick).collect();
    assert_eq!(cp_ticks, vec![1, 2]);
    let disc_frames: Vec<_> = player.frames().iter().filter(|f| f.tick == 2).collect();
    assert_eq!(disc_frames.len(), 1);
    assert_eq!(disc_frames[0].entries[0].player_name, "GracePlayer");
    assert!(matches!(
        &disc_frames[0].entries[0].intent,
        Some(ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(_))
        })
    ));

    // Verify original locally forcing embedded script payload
    let out = run_verify_forced_embedded(&replay_path);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "P2.3 grace replay verify failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Loading embedded script payload from replay header"));
    assert!(stdout.contains("✅"));

    // Negative test on a separate copy: strip only StopMovement at tick 1 -> Desync Tick: 1
    let raw = std::fs::read(&replay_path).unwrap();
    let mut stripped = loci2d::network::ReplayFile::decode(&raw[..]).unwrap();
    stripped.frames.retain(|f| f.tick != 1);
    let stripped_path = dir.path().join("grace_p23_stripped.loci");
    std::fs::write(&stripped_path, stripped.encode_to_vec()).unwrap();
    let neg_out = run_verify_forced_embedded(&stripped_path);
    assert_eq!(neg_out.status.code(), Some(1));
    let neg_logs = format!(
        "{}\n{}",
        String::from_utf8_lossy(&neg_out.stdout),
        String::from_utf8_lossy(&neg_out.stderr)
    );
    assert!(
        neg_logs.lines().any(|line| {
            line.strip_prefix("Desync Tick:")
                .is_some_and(|val| val.trim() == "1")
        }),
        "expected Desync Tick: 1, got:\n{neg_logs}"
    );

    // Stage ONLY the verified original for cross-architecture CI upload
    if let Ok(artifact_out) = std::env::var("LOCI_GRACE_ARTIFACT_OUT")
        && !artifact_out.trim().is_empty()
    {
        let out_path = Path::new(&artifact_out);
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).expect("create grace artifact parent dir");
        }
        std::fs::copy(&replay_path, out_path).expect("copy P2.3 grace replay artifact");
    }
}
