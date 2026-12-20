use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ActionIntent, CAP_VERSIONED_OBSTACLES, ClientIntent, GamePacket, JoinIntent,
    MAX_OBSTACLE_SYNC_DATAGRAM_BYTES, MoveIntent, MoveToPositionIntent, ObstacleSyncChunk,
    ObstacleSyncRequest, PingIntent, ServerPacket, ServerResponse, StaticObstacleState, WorldState,
    client_intent, run_server, server_packet,
};
use loci2d::replay::player::ReplayPlayer;
use loci2d::replay::recorder::ReplayRecorder;
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn join_intent(name: &str, token: &str, client_capabilities: u32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: token.to_string(),
            client_capabilities,
        })),
    }
}

fn move_intent(dx: f32, dy: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(DeterministicVector2::from_f32(dx, dy).to_proto()),
        })),
    }
}

fn moveto_intent(tx: f32, ty: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(DeterministicVector2::from_f32(tx, ty).to_proto()),
        })),
    }
}

fn action_intent(ability_id: u32, dx: f32, dy: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Action(ActionIntent {
            ability_id,
            target_direction: Some(DeterministicVector2::from_f32(dx, dy).to_proto()),
        })),
    }
}

fn ping_intent() -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Ping(PingIntent {})),
    }
}

fn obstacle_sync_intent(expected_version: u32, missing_chunks: Vec<u32>) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::ObstacleSync(ObstacleSyncRequest {
            expected_version,
            missing_chunks,
        })),
    }
}

fn send_packet(sock: &UdpSocket, server_addr: std::net::SocketAddr, seq: u64, room_id: u64, intent: ClientIntent) {
    let pkt = GamePacket {
        sequence_id: seq,
        timestamp: seq,
        intent: Some(intent),
        room_id,
    };
    sock.send_to(&pkt.encode_to_vec(), server_addr).unwrap();
}

fn recv_server_packet(sock: &UdpSocket, timeout: Duration) -> Option<(ServerPacket, usize)> {
    let orig = sock.read_timeout().ok().flatten();
    sock.set_read_timeout(Some(timeout)).ok()?;
    let mut buf = [0u8; 65535];
    let res = match sock.recv_from(&mut buf) {
        Ok((n, _)) => ServerPacket::decode(&buf[..n]).ok().map(|p| (p, n)),
        Err(_) => None,
    };
    let _ = sock.set_read_timeout(orig);
    res
}

fn wait_for_response(sock: &UdpSocket, timeout: Duration) -> Option<ServerResponse> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some((
            ServerPacket {
                payload: Some(server_packet::Payload::Response(resp)),
                ack_movement_sequence_id,
                ..
            },
            _,
        )) = recv_server_packet(sock, Duration::from_millis(50))
        {
            assert_eq!(ack_movement_sequence_id, 0);
            return Some(resp);
        }
    }
    None
}

fn wait_for_world_state<F>(sock: &UdpSocket, timeout: Duration, mut pred: F) -> Option<(u64, WorldState)>
where
    F: FnMut(u64, &WorldState) -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some((
            ServerPacket {
                ack_movement_sequence_id,
                payload: Some(server_packet::Payload::WorldState(ws)),
                ..
            },
            _,
        )) = recv_server_packet(sock, Duration::from_millis(50))
            && pred(ack_movement_sequence_id, &ws)
        {
            return Some((ack_movement_sequence_id, ws));
        }
    }
    None
}

fn collect_obstacle_chunks(
    sock: &UdpSocket,
    expected_version: u32,
    timeout: Duration,
) -> (Vec<(ObstacleSyncChunk, usize)>, BTreeMap<u64, StaticObstacleState>) {
    let start = Instant::now();
    let mut raw_chunks = Vec::new();
    let mut by_index: BTreeMap<u32, ObstacleSyncChunk> = BTreeMap::new();

    while start.elapsed() < timeout {
        if let Some((
            ServerPacket {
                ack_movement_sequence_id,
                payload: Some(server_packet::Payload::ObstacleSync(chunk)),
                ..
            },
            n,
        )) = recv_server_packet(sock, Duration::from_millis(50))
        {
            assert_eq!(ack_movement_sequence_id, 0);
            if chunk.obstacles_version == expected_version {
                let count = chunk.chunk_count;
                by_index.insert(chunk.chunk_index, chunk.clone());
                raw_chunks.push((chunk, n));
                if by_index.len() == count as usize {
                    break;
                }
            }
        }
    }

    let mut assembled = BTreeMap::new();
    for chunk in by_index.values() {
        for obs in &chunk.obstacles {
            assembled.insert(obs.id, obs.clone());
        }
    }
    (raw_chunks, assembled)
}

#[test]
fn test_v06_legacy_wire_backwards_compatibility() {
    // Encode a v0.6-shaped JoinIntent packet with field numbers 1, 2, 3 only (no room_id, no client_capabilities)
    use prost::encoding::{encode_key, encode_varint, string, uint32, uint64, WireType};

    let mut join_buf = Vec::new();
    string::encode(1, &"LegacyPlayer".to_string(), &mut join_buf);
    uint32::encode(2, &SCHEMA_VERSION, &mut join_buf);

    let mut client_intent_buf = Vec::new();
    encode_key(5, WireType::LengthDelimited, &mut client_intent_buf);
    encode_varint(join_buf.len() as u64, &mut client_intent_buf);
    client_intent_buf.extend_from_slice(&join_buf);

    let mut game_pkt_buf = Vec::new();
    uint64::encode(1, &7, &mut game_pkt_buf);
    encode_key(3, WireType::LengthDelimited, &mut game_pkt_buf);
    encode_varint(client_intent_buf.len() as u64, &mut game_pkt_buf);
    game_pkt_buf.extend_from_slice(&client_intent_buf);

    let decoded = GamePacket::decode(&game_pkt_buf[..]).expect("decode legacy GamePacket");
    assert_eq!(decoded.room_id, 0);
    assert_eq!(decoded.sequence_id, 7);
    match decoded.intent.and_then(|ci| ci.intent) {
        Some(client_intent::Intent::Join(j)) => {
            assert_eq!(j.player_name, "LegacyPlayer");
            assert_eq!(j.schema_version, SCHEMA_VERSION);
            assert_eq!(j.client_capabilities, 0);
        }
        other => panic!("unexpected intent: {:?}", other),
    }

    // Confirm legacy client joins and receives full WorldState.obstacles
    let mut instance = Instance::new(5, 30, 60, 42);
    instance.load_script_from_file("examples/lua-template/main.lua").unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:41001".parse().unwrap();
    assert!(matches!(
        instance.apply_intent_with_seq(addr, 1, join_intent("Legacy", "", 0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    let resps = instance.drain_pending_responses();
    assert_eq!(resps.len(), 1);
    assert_eq!(resps[0].1.room_id, 5);
    assert!(instance.drain_pending_obstacle_chunks().is_empty());

    let ws = instance.create_snapshot(1);
    assert!(ws.obstacles_version > 0);
    assert_eq!(ws.obstacles.len(), 2);
}

#[test]
fn test_per_session_ack_movement_sequence_id_over_live_udp() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            if Loci.get_global("stunned") == "true" then
                return false, "Stunned"
            end
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
        function on_nav_intent(entity_id, tx, ty)
            Loci.Commands.set_navigation_target(entity_id, { x = tx, y = ty })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            return true
        end
    "#;

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(9, 60, 10, 42).with_grace_period_secs(30);
        instance.load_script(script).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let alice = UdpSocket::bind("127.0.0.1:0").unwrap();
    let bob = UdpSocket::bind("127.0.0.1:0").unwrap();

    // 1. Alice and Bob join; initial ack_movement_sequence_id == 0, room_id == 9
    send_packet(&alice, server_addr, 1, 0, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES));
    let alice_resp = wait_for_response(&alice, Duration::from_secs(2)).expect("alice join");
    assert_eq!(alice_resp.status, "joined");
    assert_eq!(alice_resp.room_id, 9);
    let alice_token = alice_resp.session_token;

    send_packet(&bob, server_addr, 1, 0, join_intent("Bob", "", 0));
    let bob_resp = wait_for_response(&bob, Duration::from_secs(2)).expect("bob join");
    assert_eq!(bob_resp.status, "joined");
    assert_eq!(bob_resp.room_id, 9);

    let (alice_ack0, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, _| true).unwrap();
    assert_eq!(alice_ack0, 0);

    // 2. Alice sends Move(10), Bob sends Move(3); verify independent per-session ACKs
    send_packet(&alice, server_addr, 10, 0, move_intent(1.0, 0.0));
    send_packet(&bob, server_addr, 3, 0, move_intent(0.0, 1.0));
    assert!(wait_for_world_state(&alice, Duration::from_secs(2), |ack, _| ack == 10).is_some());
    assert!(wait_for_world_state(&bob, Duration::from_secs(2), |ack, _| ack == 3).is_some());

    // 3. MoveToPos(12) advances ack_movement_sequence_id to 12
    send_packet(&alice, server_addr, 12, 0, moveto_intent(10.0, 0.0));
    assert!(wait_for_world_state(&alice, Duration::from_secs(2), |ack, _| ack == 12).is_some());

    // 4. Interleaved Ping(50000), Action(50001), ObstacleSync(50002) MUST NOT advance ack_movement_sequence_id
    send_packet(&alice, server_addr, 50000, 0, ping_intent());
    send_packet(&alice, server_addr, 50001, 0, action_intent(1, 1.0, 0.0));
    send_packet(&alice, server_addr, 50002, 0, obstacle_sync_intent(0, vec![]));
    let (ack_after_non_move, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, ws| ws.actions.iter().any(|a| a.ability_id == 1)).unwrap();
    assert_eq!(ack_after_non_move, 12);

    // 5. Same-address rejoin preserves ack_movement_sequence_id == 12
    send_packet(&alice, server_addr, 13, 0, join_intent("Alice", &alice_token, CAP_VERSIONED_OBSTACLES));
    let rejoin_resp = wait_for_response(&alice, Duration::from_secs(2)).expect("alice rejoin");
    assert_eq!(rejoin_resp.status, "resumed");
    let (ack_after_same_addr, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, _| true).unwrap();
    assert_eq!(ack_after_same_addr, 12);

    // 6. Active socket rebind (new SocketAddr) resets ack_movement_sequence_id to 0
    let alice_rebound = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&alice_rebound, server_addr, 1, 0, join_intent("Alice", &alice_token, CAP_VERSIONED_OBSTACLES));
    let rebound_resp = wait_for_response(&alice_rebound, Duration::from_secs(2)).expect("rebound ack");
    assert_eq!(rebound_resp.status, "resumed");
    assert!(wait_for_world_state(&alice_rebound, Duration::from_secs(2), |ack, _| ack == 0).is_some());

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    // 7. Also verify Lua-rejected movement advances ack_movement_sequence_id AND grace-period resume resets it
    let mut inst = Instance::new(1, 30, 0, 42).with_grace_period_secs(30);
    inst.load_script(script).unwrap();
    let a1: std::net::SocketAddr = "127.0.0.1:41010".parse().unwrap();
    inst.apply_intent_with_seq(a1, 1, join_intent("Carol", "", 0));
    let tok = inst.get_session(&a1).unwrap().session_token.clone();
    inst.globals.insert("stunned".to_string(), "true".to_string());
    assert!(matches!(
        inst.apply_intent_with_seq(a1, 20, move_intent(1.0, 0.0)),
        ApplyIntentResult::Rejected { .. }
    ));
    assert_eq!(
        inst.get_broadcast_targets()[0].ack_movement_sequence_id,
        20
    );
    inst.sweep_timeouts_for_loop().unwrap();
    let a2: std::net::SocketAddr = "127.0.0.1:41011".parse().unwrap();
    inst.apply_intent_with_seq(a2, 1, join_intent("Carol", &tok, 0));
    assert_eq!(
        inst.get_broadcast_targets()[0].ack_movement_sequence_id,
        0
    );
}

#[test]
fn test_versioned_and_legacy_clients_coexist_in_same_match() {
    let template_main = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/lua-template/main.lua");

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 60, 10, 42);
        instance.load_script_from_file(&template_main).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let v07_client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let legacy_client = UdpSocket::bind("127.0.0.1:0").unwrap();

    send_packet(&v07_client, server_addr, 1, 0, join_intent("V07", "", CAP_VERSIONED_OBSTACLES));
    let v07_resp = wait_for_response(&v07_client, Duration::from_secs(2)).expect("v07 join");
    assert_eq!(v07_resp.room_id, 1);

    send_packet(&legacy_client, server_addr, 1, 0, join_intent("Legacy", "", 0));
    let legacy_resp = wait_for_response(&legacy_client, Duration::from_secs(2)).expect("legacy join");
    assert_eq!(legacy_resp.room_id, 1);

    let (_, legacy_ws) = wait_for_world_state(&legacy_client, Duration::from_secs(2), |_, ws| !ws.obstacles.is_empty()).expect("legacy full obstacles");
    assert_eq!(legacy_ws.obstacles.len(), 2);
    assert!(legacy_ws.obstacles_version > 0);

    let (_, v07_ws) = wait_for_world_state(&v07_client, Duration::from_secs(2), |_, ws| ws.obstacles_version == legacy_ws.obstacles_version).expect("v07 compact snapshot");
    assert!(v07_ws.obstacles.is_empty(), "CAP_VERSIONED_OBSTACLES client must receive compact WorldState without repeated obstacles");

    // Request full obstacle sync cleanly (in case chunk arrived before wait_for_world_state drained it)
    send_packet(&v07_client, server_addr, 2, 0, obstacle_sync_intent(legacy_ws.obstacles_version, vec![]));
    let (chunks, assembled) = collect_obstacle_chunks(&v07_client, legacy_ws.obstacles_version, Duration::from_secs(2));
    assert!(!chunks.is_empty());
    assert_eq!(assembled.len(), 2);
    let legacy_ids: Vec<u64> = legacy_ws.obstacles.iter().map(|o| o.id).collect();
    let v07_ids: Vec<u64> = assembled.keys().copied().collect();
    assert_eq!(v07_ids, legacy_ids);

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_obstacle_chunking_respects_1200b_udp_budget_and_loss_recovery() {
    let script = r#"
        function on_init()
            for i = 1, 40 do
                Loci.Commands.spawn_static_obstacle({
                    blueprint = "wall_block_" .. tostring(i),
                    shape = "aabb",
                    position = { x = i * 5.0, y = -i * 2.0 },
                    width = 4.0,
                    height = 6.0,
                    is_solid = true,
                    collision_type = "solid",
                    properties = {
                        material = "reinforced_stone_wall",
                        sector = "north_quadrant_" .. tostring(i % 4)
                    }
                })
            end
        end
    "#;

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 60, 10, 42);
        instance.load_script(script).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&client, server_addr, 1, 0, join_intent("ChunkClient", "", CAP_VERSIONED_OBSTACLES));
    assert_eq!(wait_for_response(&client, Duration::from_secs(2)).unwrap().status, "joined");

    let (_, ws) = wait_for_world_state(&client, Duration::from_secs(2), |_, ws| ws.obstacles_version > 0).unwrap();
    let current_ver = ws.obstacles_version;
    assert!(ws.obstacles.is_empty());

    // 1. Request full chunk set and verify every UDP datagram <= 1200 B
    send_packet(&client, server_addr, 2, 0, obstacle_sync_intent(current_ver, vec![]));
    let (raw_chunks, assembled) = collect_obstacle_chunks(&client, current_ver, Duration::from_secs(2));
    assert!(raw_chunks.len() > 1, "40 obstacles must span multiple UDP chunks");
    let expected_chunk_count = raw_chunks[0].0.chunk_count;
    assert!(expected_chunk_count > 1);
    for (chunk, wire_len) in &raw_chunks {
        assert_eq!(chunk.chunk_count, expected_chunk_count);
        assert!(
            *wire_len <= MAX_OBSTACLE_SYNC_DATAGRAM_BYTES,
            "ObstacleSyncChunk wire size {} exceeded {} B",
            wire_len,
            MAX_OBSTACLE_SYNC_DATAGRAM_BYTES
        );
    }
    assert_eq!(assembled.len(), 40);

    // 2. Drain currently buffered packets non-blockingly, then send duplicated & out-of-range missing_chunks = [1, 1, 1, 999]
    client.set_nonblocking(true).unwrap();
    let mut drain_buf = [0u8; 65535];
    while client.recv_from(&mut drain_buf).is_ok() {}
    client.set_nonblocking(false).unwrap();
    send_packet(&client, server_addr, 3, 0, obstacle_sync_intent(current_ver, vec![1, 1, 1, 999]));
    let mut retry_chunks = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if let Some((
            ServerPacket {
                payload: Some(server_packet::Payload::ObstacleSync(chunk)),
                ..
            },
            _,
        )) = recv_server_packet(&client, Duration::from_millis(40))
        {
            retry_chunks.push(chunk);
        }
    }
    assert_eq!(retry_chunks.len(), 1, "duplicate/out-of-range missing_chunks must not amplify UDP traffic");
    assert_eq!(retry_chunks[0].chunk_index, 1);

    // 3. Stale expected_version must ignore missing_chunks and resend ALL chunks for current version
    send_packet(&client, server_addr, 4, 0, obstacle_sync_intent(current_ver - 1, vec![0]));
    let (stale_chunks, stale_assembled) = collect_obstacle_chunks(&client, current_ver, Duration::from_secs(2));
    assert_eq!(stale_chunks.len(), expected_chunk_count as usize);
    assert_eq!(stale_assembled.len(), 40);

    // 4. expected_version == 0 with non-empty missing_chunks while current_ver > 0 must also resend ALL chunks
    send_packet(&client, server_addr, 5, 0, obstacle_sync_intent(0, vec![0]));
    let (zero_ver_chunks, zero_ver_assembled) = collect_obstacle_chunks(&client, current_ver, Duration::from_secs(2));
    assert_eq!(zero_ver_chunks.len(), expected_chunk_count as usize);
    assert_eq!(zero_ver_assembled.len(), 40);

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_dynamic_obstacle_mutation_and_clear_version_push() {
    let script = r#"
        local WALL_ID = nil
        function on_init()
            WALL_ID = Loci.Commands.spawn_static_obstacle({
                blueprint = "gate",
                shape = "aabb",
                position = { x = 0.0, y = 0.0 },
                width = 4.0,
                height = 4.0,
                is_solid = true,
                collision_type = "solid",
                properties = { open = "false" }
            })
        end
        function on_action(entity_id, ability_id, dx, dy)
            if ability_id == 1 then
                Loci.Commands.set_obstacle_property(WALL_ID, "open", "false")
            elseif ability_id == 2 then
                Loci.Commands.set_obstacle_property(WALL_ID, "open", "true")
            elseif ability_id == 3 then
                Loci.Commands.destroy_static_obstacle(WALL_ID)
            end
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:41020".parse().unwrap();

    instance.apply_intent_with_seq(addr, 1, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES));
    let initial_ver = instance.obstacles_version;
    assert_eq!(initial_ver, 1);
    let init_chunks = instance.drain_pending_obstacle_chunks();
    assert_eq!(init_chunks.len(), 1);
    assert_eq!(init_chunks[0].1.obstacles.len(), 1);

    // 1. Setting property to same value must NOT bump obstacles_version
    instance.apply_intent_with_seq(addr, 2, action_intent(1, 0.0, 0.0));
    instance.queue_obstacle_sync_for_outdated_sessions();
    assert_eq!(instance.obstacles_version, initial_ver);
    assert!(instance.drain_pending_obstacle_chunks().is_empty());

    // 2. Changing property value MUST bump obstacles_version and push updated chunk
    instance.apply_intent_with_seq(addr, 3, action_intent(2, 0.0, 0.0));
    instance.queue_obstacle_sync_for_outdated_sessions();
    let ver_after_prop = instance.obstacles_version;
    assert_eq!(ver_after_prop, initial_ver + 1);
    let prop_chunks = instance.drain_pending_obstacle_chunks();
    assert_eq!(prop_chunks.len(), 1);
    assert_eq!(prop_chunks[0].1.obstacles_version, ver_after_prop);
    assert!(
        prop_chunks[0].1.obstacles[0]
            .properties
            .iter()
            .any(|p| p.key == "open" && p.value == "true")
    );

    // 3. Destroying last obstacle bumps version and pushes explicit empty clear chunk
    instance.apply_intent_with_seq(addr, 4, action_intent(3, 0.0, 0.0));
    instance.queue_obstacle_sync_for_outdated_sessions();
    let ver_after_clear = instance.obstacles_version;
    assert_eq!(ver_after_clear, ver_after_prop + 1);
    let clear_chunks = instance.drain_pending_obstacle_chunks();
    assert_eq!(clear_chunks.len(), 1);
    assert_eq!(clear_chunks[0].1.obstacles_version, ver_after_clear);
    assert_eq!(clear_chunks[0].1.chunk_index, 0);
    assert_eq!(clear_chunks[0].1.chunk_count, 1);
    assert!(clear_chunks[0].1.obstacles.is_empty());
}

#[test]
fn test_v07_obstacle_sync_preserves_replay_determinism() {
    let script = r#"
        function on_init()
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall",
                shape = "aabb",
                position = { x = 10.0, y = 0.0 },
                width = 4.0,
                height = 4.0,
                is_solid = true,
                collision_type = "solid"
            })
        end
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let mut hasher = Sha256::new();
    hasher.update(script.as_bytes());
    let script_hash = format!("{:x}", hasher.finalize());

    let mut author = Instance::new(1, 30, 60, 42);
    author.load_script(script).unwrap();
    let mut recorder =
        ReplayRecorder::new(1, 30, 42, "v07_sync".to_string(), 10, script_hash, script.to_string());
    let addr: std::net::SocketAddr = "127.0.0.1:41030".parse().unwrap();
    let mut sync_recorded = 0usize;

    for tick in 1..=20u64 {
        let mut tick_entries = Vec::new();
        let mut submit = |seq: u64, intent: ClientIntent| -> bool {
            if let ApplyIntentResult::Ok(Some(entry)) = author.apply_intent_with_seq(addr, seq, intent) {
                tick_entries.push(entry);
                true
            } else {
                false
            }
        };

        if tick == 1 {
            assert!(submit(1, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES)));
        } else if tick == 2 {
            assert!(submit(2, move_intent(1.0, 0.0)));
        } else if tick == 3 || tick == 7 || tick == 12 {
            if submit(100 + tick, obstacle_sync_intent(1, vec![])) {
                sync_recorded += 1;
            }
        } else if tick == 10 {
            assert!(submit(3, move_intent(0.0, 0.0)));
        }

        recorder.record_tick(tick, tick_entries);
        author.tick(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &author);
    }

    assert_eq!(sync_recorded, 0, "ObstacleSyncRequest must never be recorded in .loci replays");

    let temp_dir = tempfile::tempdir().unwrap();
    let replay_path = temp_dir.path().join("v07_sync.loci");
    std::fs::write(&replay_path, recorder.to_bytes().unwrap()).unwrap();

    let mut player = ReplayPlayer::load_from_file(&replay_path).unwrap();
    let mut verify_instance = Instance::new(1, 30, 60, 42);
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("v0.7 replay must verify bit-exactly");
    assert_eq!(report.total_ticks, 20);
}
