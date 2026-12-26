use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ActionIntent, CAP_DELTA_STATE, CAP_VERSIONED_OBSTACLES, ClientIntent, GamePacket,
    InboundClientPacket, JoinIntent, MAX_OBSTACLE_SYNC_DATAGRAM_BYTES, MAX_UDP_DATAGRAM_BYTES,
    MoveIntent, MoveToPositionIntent, ObstacleSyncChunk, ObstacleSyncRequest, PingIntent, Pong,
    ServerPacket, ServerResponse, StaticObstacleState, WorldState, client_intent, run_server,
    server_packet,
};
use loci2d::replay::player::ReplayPlayer;
use loci2d::replay::recorder::ReplayRecorder;
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use loci2d::world::physics::{ColliderShape, DeterministicAABB, StaticObstacle};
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

fn join_intent(
    name: &str,
    token: &str,
    client_capabilities: u32,
    access_token: &str,
) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: token.to_string(),
            client_capabilities,
            access_token: access_token.to_string(),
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
        intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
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

fn send_packet(
    sock: &UdpSocket,
    server_addr: std::net::SocketAddr,
    seq: u64,
    room_id: u64,
    session_epoch: u32,
    ack_snapshot_tick: u64,
    intent: ClientIntent,
) {
    let pkt = GamePacket {
        sequence_id: seq,
        timestamp: seq * 10,
        intent: Some(intent),
        room_id,
        session_epoch,
        ack_snapshot_tick,
        request_keyframe: false,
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
        instance.apply_intent_with_seq(addr, 1, join_intent("Legacy", "", 0, "")),
        ApplyIntentResult::Ok(Some(_))
    ));
    let resps = instance.drain_pending_responses();
    assert_eq!(resps.len(), 1);
    assert_eq!(resps[0].2.room_id, 5);
    assert!(resps[0].2.session_epoch > 0);
    assert!(resps[0].2.entity_id > 0);
    assert_eq!(
        resps[0].2.entity_id,
        instance.get_session(&addr).unwrap().entity_id
    );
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
    send_packet(&alice, server_addr, 1, 0, 0, 0, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES, ""));
    let alice_resp = wait_for_response(&alice, Duration::from_secs(2)).expect("alice join");
    assert_eq!(alice_resp.status, "joined");
    assert_eq!(alice_resp.room_id, 9);
    assert!(alice_resp.entity_id > 0);
    let alice_eid = alice_resp.entity_id;
    let alice_epoch = alice_resp.session_epoch;
    let alice_token = alice_resp.session_token;

    send_packet(&bob, server_addr, 1, 0, 0, 0, join_intent("Bob", "", 0, ""));
    let bob_resp = wait_for_response(&bob, Duration::from_secs(2)).expect("bob join");
    assert_eq!(bob_resp.status, "joined");
    assert_eq!(bob_resp.room_id, 9);
    assert!(bob_resp.entity_id > 0);
    assert_ne!(bob_resp.entity_id, alice_eid);
    let bob_epoch = bob_resp.session_epoch;

    let (alice_ack0, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, _| true).unwrap();
    assert_eq!(alice_ack0, 0);

    // 2. Alice sends Move(10), Bob sends Move(3); verify independent per-session ACKs
    send_packet(&alice, server_addr, 10, 0, alice_epoch, 0, move_intent(1.0, 0.0));
    send_packet(&bob, server_addr, 3, 0, bob_epoch, 0, move_intent(0.0, 1.0));
    assert!(wait_for_world_state(&alice, Duration::from_secs(2), |ack, _| ack == 10).is_some());
    assert!(wait_for_world_state(&bob, Duration::from_secs(2), |ack, _| ack == 3).is_some());

    // 3. MoveToPos(12) advances ack_movement_sequence_id to 12
    send_packet(&alice, server_addr, 12, 0, alice_epoch, 0, moveto_intent(10.0, 0.0));
    assert!(wait_for_world_state(&alice, Duration::from_secs(2), |ack, _| ack == 12).is_some());

    // 4. Interleaved Ping(50000), Action(50001), ObstacleSync(50002) MUST NOT advance ack_movement_sequence_id
    send_packet(&alice, server_addr, 50000, 0, alice_epoch, 0, ping_intent());
    send_packet(&alice, server_addr, 50001, 0, alice_epoch, 0, action_intent(1, 1.0, 0.0));
    send_packet(&alice, server_addr, 50002, 0, alice_epoch, 0, obstacle_sync_intent(0, vec![]));
    let (ack_after_non_move, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, ws| ws.actions.iter().any(|a| a.ability_id == 1)).unwrap();
    assert_eq!(ack_after_non_move, 12);

    // 5. Same-address rejoin preserves ack_movement_sequence_id == 12 and session_epoch
    send_packet(&alice, server_addr, 13, 0, alice_epoch, 0, join_intent("Alice", &alice_token, CAP_VERSIONED_OBSTACLES, ""));
    let rejoin_resp = wait_for_response(&alice, Duration::from_secs(2)).expect("alice rejoin");
    assert_eq!(rejoin_resp.status, "resumed");
    assert_eq!(rejoin_resp.session_epoch, alice_epoch);
    assert_eq!(rejoin_resp.entity_id, alice_eid);
    let (ack_after_same_addr, _) = wait_for_world_state(&alice, Duration::from_secs(2), |_, _| true).unwrap();
    assert_eq!(ack_after_same_addr, 12);

    // 6. Active socket rebind (new SocketAddr) allocates a new session_epoch and resets ack_movement_sequence_id to 0
    let alice_rebound = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&alice_rebound, server_addr, 1, 0, 0, 0, join_intent("Alice", &alice_token, CAP_VERSIONED_OBSTACLES, ""));
    let rebound_resp = wait_for_response(&alice_rebound, Duration::from_secs(2)).expect("rebound ack");
    assert_eq!(rebound_resp.status, "resumed");
    assert_ne!(rebound_resp.session_epoch, alice_epoch);
    assert_eq!(rebound_resp.entity_id, alice_eid);
    assert!(wait_for_world_state(&alice_rebound, Duration::from_secs(2), |ack, _| ack == 0).is_some());

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    // 7. Also verify Lua-rejected movement advances ack_movement_sequence_id AND grace-period resume resets it
    let mut inst = Instance::new(1, 30, 0, 42).with_grace_period_secs(30);
    inst.load_script(script).unwrap();
    let a1: std::net::SocketAddr = "127.0.0.1:41010".parse().unwrap();
    inst.apply_intent_with_seq(a1, 1, join_intent("Carol", "", 0, ""));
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
    inst.apply_intent_with_seq(a2, 1, join_intent("Carol", &tok, 0, ""));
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

    send_packet(&v07_client, server_addr, 1, 0, 0, 0, join_intent("V07", "", CAP_VERSIONED_OBSTACLES, ""));
    let v07_resp = wait_for_response(&v07_client, Duration::from_secs(2)).expect("v07 join");
    assert_eq!(v07_resp.room_id, 1);

    send_packet(&legacy_client, server_addr, 1, 0, 0, 0, join_intent("Legacy", "", 0, ""));
    let legacy_resp = wait_for_response(&legacy_client, Duration::from_secs(2)).expect("legacy join");
    assert_eq!(legacy_resp.room_id, 1);

    let (_, legacy_ws) = wait_for_world_state(&legacy_client, Duration::from_secs(2), |_, ws| !ws.obstacles.is_empty()).expect("legacy full obstacles");
    assert_eq!(legacy_ws.obstacles.len(), 2);
    assert!(legacy_ws.obstacles_version > 0);

    let (_, v07_ws) = wait_for_world_state(&v07_client, Duration::from_secs(2), |_, ws| ws.obstacles_version == legacy_ws.obstacles_version).expect("v07 compact snapshot");
    assert!(v07_ws.obstacles.is_empty(), "CAP_VERSIONED_OBSTACLES client must receive compact WorldState without repeated obstacles");

    // Request full obstacle sync cleanly (in case chunk arrived before wait_for_world_state drained it)
    send_packet(&v07_client, server_addr, 2, 0, v07_resp.session_epoch, 0, obstacle_sync_intent(legacy_ws.obstacles_version, vec![]));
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
    send_packet(&client, server_addr, 1, 0, 0, 0, join_intent("ChunkClient", "", CAP_VERSIONED_OBSTACLES, ""));
    let join_resp = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    assert_eq!(join_resp.status, "joined");
    let epoch = join_resp.session_epoch;

    let (_, ws) = wait_for_world_state(&client, Duration::from_secs(2), |_, ws| ws.obstacles_version > 0).unwrap();
    let current_ver = ws.obstacles_version;
    assert!(ws.obstacles.is_empty());

    // 1. Request full chunk set and verify every UDP datagram <= 1200 B
    send_packet(&client, server_addr, 2, 0, epoch, 0, obstacle_sync_intent(current_ver, vec![]));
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
    send_packet(&client, server_addr, 3, 0, epoch, 0, obstacle_sync_intent(current_ver, vec![1, 1, 1, 999]));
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
    send_packet(&client, server_addr, 4, 0, epoch, 0, obstacle_sync_intent(current_ver - 1, vec![0]));
    let (stale_chunks, stale_assembled) = collect_obstacle_chunks(&client, current_ver, Duration::from_secs(2));
    assert_eq!(stale_chunks.len(), expected_chunk_count as usize);
    assert_eq!(stale_assembled.len(), 40);

    // 4. expected_version == 0 with non-empty missing_chunks while current_ver > 0 must also resend ALL chunks
    send_packet(&client, server_addr, 5, 0, epoch, 0, obstacle_sync_intent(0, vec![0]));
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

    instance.apply_intent_with_seq(addr, 1, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES, ""));
    let initial_ver = instance.obstacles_version;
    assert_eq!(initial_ver, 1);
    let init_chunks = instance.drain_pending_obstacle_chunks();
    assert_eq!(init_chunks.len(), 1);
    assert_eq!(init_chunks[0].2.obstacles.len(), 1);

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
    assert_eq!(prop_chunks[0].2.obstacles_version, ver_after_prop);
    assert!(
        prop_chunks[0].2.obstacles[0]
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
    assert_eq!(clear_chunks[0].2.obstacles_version, ver_after_clear);
    assert_eq!(clear_chunks[0].2.chunk_index, 0);
    assert_eq!(clear_chunks[0].2.chunk_count, 1);
    assert!(clear_chunks[0].2.obstacles.is_empty());
}

const SYNC_SCRIPT: &str = r#"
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

#[test]
fn legacy_and_v07_transport_produce_identical_gameplay_each_tick() {
    use loci2d::replay::compute_canonical_state_hash;

    let addr = "127.0.0.1:41031".parse().unwrap();
    let mut legacy = Instance::new(1, 30, 60, 42);
    let mut wan = Instance::new(1, 30, 60, 42);
    let caps = CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE;
    for (instance, capabilities) in [(&mut legacy, 0), (&mut wan, caps)] {
        instance.load_script(SYNC_SCRIPT).unwrap();
        let join = join_intent("Alice", "", capabilities, "");
        assert!(matches!(
            instance.apply_intent_with_seq(addr, 1, join),
            ApplyIntentResult::Ok(Some(_))
        ));
    }

    let epoch = wan.get_session(&addr).unwrap().session_epoch;
    for tick in 0..=20u64 {
        let seq = 2 + tick * 2;
        let packet = |intent, sequence_id, session_epoch| InboundClientPacket {
            addr,
            sequence_id,
            timestamp: sequence_id * 10,
            room_id: if session_epoch == 0 { 0 } else { 1 },
            session_epoch,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: Instant::now(),
            intent,
        };
        if matches!(tick, 1 | 10 | 16) {
            let movement = move_intent(if tick == 10 { -1.0 } else { 1.0 }, 0.0);
            let ApplyIntentResult::Ok(Some(entry)) =
                legacy.apply_inbound_packet(packet(movement.clone(), seq, 0))
            else {
                panic!("legacy movement rejected at tick {tick}");
            };
            let ApplyIntentResult::Ok(Some(wan_entry)) =
                wan.apply_inbound_packet(packet(movement, seq, epoch))
            else {
                panic!("WAN movement rejected at tick {tick}");
            };
            assert_eq!(entry, wan_entry);
        }

        // Only the WAN client acknowledges snapshots and requests recovery.
        let control = if tick == 5 {
            obstacle_sync_intent(0, vec![])
        } else {
            ping_intent()
        };
        let mut inbound = packet(control, seq + 1, epoch);
        inbound.ack_snapshot_tick = tick.saturating_sub(1);
        inbound.request_keyframe = tick == 9;
        assert!(
            matches!(
                wan.apply_inbound_packet(inbound),
                ApplyIntentResult::Ok(None)
            ),
            "transport traffic must not produce replay entries"
        );
        if tick == 5 {
            assert!(!wan.drain_pending_obstacle_chunks().is_empty());
        } else {
            assert_eq!(wan.drain_pending_pongs().len(), 1);
        }

        legacy.tick(tick).unwrap();
        wan.tick(tick).unwrap();
        let baseline = wan.get_session(&addr).unwrap().last_acked_snapshot_tick;
        let snapshot = wan.create_delta_snapshot(tick, baseline, false);
        assert_eq!(snapshot.is_delta, tick >= 2 && tick != 9);
        assert!(!legacy.create_snapshot(tick).is_delta);
        assert_eq!(
            compute_canonical_state_hash(&legacy, tick),
            compute_canonical_state_hash(&wan, tick),
            "transport changed gameplay at tick {tick}"
        );
    }
}

#[test]
fn test_v07_obstacle_sync_preserves_replay_determinism() {
    let script = SYNC_SCRIPT;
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
            assert!(submit(1, join_intent("Alice", "", CAP_VERSIONED_OBSTACLES, "")));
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

#[test]
fn test_r1_synthetic_arena_scale_delta_and_fragmentation_over_live_udp() {
    let script = r#"
        function on_init()
            for i = 1, 20 do
                Loci.Commands.spawn_static_obstacle({
                    blueprint = "arena_wall_" .. tostring(i),
                    shape = "aabb",
                    position = { x = i * 8.0, y = -i * 3.0 },
                    width = 4.0,
                    height = 4.0,
                    is_solid = true,
                    collision_type = "solid"
                })
            end
        end
        function on_player_join(entity_id, name, is_resume)
            if not is_resume then
                for p = 1, 44 do
                    Loci.Commands.set_property(entity_id, string.format("attr_%02d", p), "init_val_" .. tostring(p))
                end
            end
        end
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            Loci.Commands.set_property(entity_id, "attr_01", "changed_" .. tostring(ability_id))
            Loci.Commands.spawn_entity({
                blueprint = "bolt",
                entity_type = "Projectile",
                position = { x = 1.0, y = 1.0 },
                velocity = { x = 10.0, y = 0.0 },
                radius = 0.5,
                lifetime_ticks = 30
            })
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
        let mut instance = Instance::new(11, 60, 10, 42);
        instance.load_script(script).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let wan_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let legacy_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut extras = Vec::new();

    send_packet(
        &wan_sock,
        server_addr,
        1,
        0,
        0,
        0,
        join_intent("WanP1", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    );
    let wan_resp = wait_for_response(&wan_sock, Duration::from_secs(2)).expect("wan join");
    let wan_epoch = wan_resp.session_epoch;

    send_packet(&legacy_sock, server_addr, 1, 0, 0, 0, join_intent("LegacyP2", "", 0, ""));
    let _legacy_resp = wait_for_response(&legacy_sock, Duration::from_secs(2)).expect("legacy join");

    for idx in 3..=6 {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        send_packet(
            &s,
            server_addr,
            1,
            0,
            0,
            0,
            join_intent(&format!("P{}", idx), "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
        );
        let _ = wait_for_response(&s, Duration::from_secs(2)).unwrap();
        extras.push(s);
    }

    // 1. Collect fragmented initial keyframe for WanP1 and verify every datagram <= 1200 B
    let mut keyframe_ws: Option<WorldState> = None;
    let mut frag_groups: BTreeMap<u64, (u32, BTreeMap<u32, Vec<u8>>)> = BTreeMap::new();
    let mut saw_fragmented = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some((pkt, wire_len)) = recv_server_packet(&wan_sock, Duration::from_millis(50)) {
            assert!(
                wire_len <= MAX_UDP_DATAGRAM_BYTES,
                "WAN datagram {} exceeded {} B",
                wire_len,
                MAX_UDP_DATAGRAM_BYTES
            );
            match pkt.payload {
                Some(server_packet::Payload::WorldStateFragment(frag)) => {
                    saw_fragmented = true;
                    let entry = frag_groups
                        .entry(frag.tick)
                        .or_insert_with(|| (frag.fragment_count, BTreeMap::new()));
                    entry.1.insert(frag.fragment_index, frag.payload);
                    if entry.1.len() == entry.0 as usize {
                        let mut bytes = Vec::new();
                        for idx in 0..entry.0 {
                            bytes.extend_from_slice(entry.1.get(&idx).unwrap());
                        }
                        let ws = WorldState::decode(&bytes[..]).unwrap();
                        if ws.entities.len() == 6 {
                            keyframe_ws = Some(ws);
                            break;
                        }
                    }
                }
                Some(server_packet::Payload::WorldState(ws)) if ws.entities.len() == 6 => {
                    keyframe_ws = Some(ws);
                    break;
                }
                _ => {}
            }
        }
    }
    let keyframe = keyframe_ws.expect("6-player keyframe");
    assert!(saw_fragmented, "6-player 44-prop keyframe must fragment to stay <= 1200 B");
    assert!(!keyframe.is_delta);
    assert_eq!(keyframe.entities[0].properties.len(), 44);
    assert!(keyframe.obstacles.is_empty());

    // 2. Echo ack_snapshot_tick + MoveIntent + ActionIntent -> steady-state delta MUST arrive in 1 datagram <= 1200 B
    send_packet(&wan_sock, server_addr, 10, 0, wan_epoch, keyframe.tick, move_intent(1.0, 0.0));
    send_packet(&wan_sock, server_addr, 11, 0, wan_epoch, keyframe.tick, action_intent(55, 1.0, 0.0));

    let mut delta_ws: Option<(u64, WorldState, usize)> = None;
    let delta_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < delta_deadline {
        if let Some((pkt, wire_len)) = recv_server_packet(&wan_sock, Duration::from_millis(50)) {
            assert!(wire_len <= MAX_UDP_DATAGRAM_BYTES);
            if let Some(server_packet::Payload::WorldState(ws)) = pkt.payload
                && ws.is_delta
                && !ws.actions.is_empty()
            {
                delta_ws = Some((pkt.ack_movement_sequence_id, ws, wire_len));
                break;
            }
        }
    }
    let (ack_seq, dws, dlen) = delta_ws.expect("steady-state single-datagram delta");
    assert_eq!(ack_seq, 10);
    assert_eq!(dws.baseline_tick, keyframe.tick);
    assert!(dlen <= MAX_UDP_DATAGRAM_BYTES);
    // Only the mutated property attr_01 should be in WanP1's delta properties (plus spawned projectile!)
    let p1 = dws.entities.iter().find(|e| e.id == 1).unwrap();
    assert!(p1.name.is_empty());
    assert_eq!(p1.properties.len(), 1);
    assert_eq!(p1.properties[0].key, "attr_01");
    assert_eq!(p1.properties[0].value, "changed_55");

    // 3. Simulate dropping that delta tick (do NOT advance ack_snapshot_tick beyond keyframe.tick),
    // wait for a later tick and verify it STILL includes attr_01 = changed_55 (self-healing!)
    let mut healed_ws: Option<WorldState> = None;
    let heal_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < heal_deadline {
        if let Some((pkt, wire_len)) = recv_server_packet(&wan_sock, Duration::from_millis(50)) {
            assert!(wire_len <= MAX_UDP_DATAGRAM_BYTES);
            if let Some(server_packet::Payload::WorldState(ws)) = pkt.payload
                && ws.is_delta
                && ws.tick > dws.tick
            {
                healed_ws = Some(ws);
                break;
            }
        }
    }
    let healed = healed_ws.expect("subsequent delta tick");
    let p1_healed = healed.entities.iter().find(|e| e.id == 1).unwrap();
    assert!(
        p1_healed
            .properties
            .iter()
            .any(|p| p.key == "attr_01" && p.value == "changed_55")
    );

    // 4. Legacy client in the same match still receives full unfragmented WorldState with 20 obstacles & 44 props
    let (_, legacy_ws) = wait_for_world_state(&legacy_sock, Duration::from_secs(2), |_, ws| {
        !ws.is_delta && ws.entities.len() >= 6 && ws.obstacles.len() == 20
    })
    .expect("legacy full WorldState");
    assert_eq!(legacy_ws.entities[0].properties.len(), 44);

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_r2_room_and_session_epoch_isolation_and_recycled_ids() {
    let addr: std::net::SocketAddr = "127.0.0.1:41050".parse().unwrap();

    // Room 1 instance A
    let mut room_a = Instance::new(1, 30, 60, 42);
    room_a.apply_intent_with_seq(addr, 1, join_intent("Alice", "", 0, ""));
    let resp_a = room_a.drain_pending_responses();
    let epoch_a = resp_a[0].2.session_epoch;
    assert_eq!(resp_a[0].2.room_id, 1);
    assert_ne!(epoch_a, 0);
    assert!(resp_a[0].2.entity_id > 0);

    // Recycled room ID 1 (instance B) MUST allocate a strictly different session_epoch
    let mut room_b = Instance::new(1, 30, 60, 42);
    room_b.apply_intent_with_seq(addr, 1, join_intent("Alice", "", 0, ""));
    let resp_b = room_b.drain_pending_responses();
    let epoch_b = resp_b[0].2.session_epoch;
    assert_ne!(epoch_b, 0);
    assert!(resp_b[0].2.entity_id > 0);
    assert_ne!(epoch_a, epoch_b, "recycled room ID must get a new session_epoch");

    // Stale GamePacket tagged with epoch_a MUST be ignored on room_b
    let stale_res = room_b.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 999,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch_a,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: move_intent(1.0, 0.0),
    });
    assert!(matches!(stale_res, ApplyIntentResult::Ok(None)));
    assert_eq!(room_b.get_broadcast_targets()[0].ack_movement_sequence_id, 0);

    // Current epoch_b packet succeeds
    let valid_res = room_b.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 7,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch_b,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: move_intent(1.0, 0.0),
    });
    assert!(matches!(valid_res, ApplyIntentResult::Ok(Some(_))));
    assert_eq!(room_b.get_broadcast_targets()[0].ack_movement_sequence_id, 7);
}

#[test]
fn test_r3_access_token_blocks_unauthorized_and_allows_authorized() {
    let mut instance = Instance::new(4, 30, 60, 42).with_access_token("arena_secret_42");
    let bad_addr: std::net::SocketAddr = "127.0.0.1:41060".parse().unwrap();
    let good_addr: std::net::SocketAddr = "127.0.0.1:41061".parse().unwrap();
    let rebound_addr: std::net::SocketAddr = "127.0.0.1:41062".parse().unwrap();

    // 1. Missing or wrong access_token is rejected with 0 entity / 0 session allocation
    assert!(matches!(
        instance.apply_intent_with_seq(bad_addr, 1, join_intent("Intruder", "", 0, "")),
        ApplyIntentResult::Rejected { .. }
    ));
    assert!(matches!(
        instance.apply_intent_with_seq(bad_addr, 2, join_intent("Intruder", "", 0, "wrong_code")),
        ApplyIntentResult::Rejected { .. }
    ));
    assert!(instance.entities.is_empty());
    assert!(instance.sessions.is_empty());

    // 2. Authorized client joins and gets session_token
    assert!(matches!(
        instance.apply_intent_with_seq(good_addr, 3, join_intent("Student", "", 0, "arena_secret_42")),
        ApplyIntentResult::Ok(Some(_))
    ));
    let resps = instance.drain_pending_responses();
    assert_eq!(resps.len(), 1);
    let session_token = resps[0].2.session_token.clone();
    assert_eq!(instance.entities.len(), 1);

    // 3. Authorized session can resume via session_token
    assert!(matches!(
        instance.apply_intent_with_seq(rebound_addr, 4, join_intent("Student", &session_token, 0, "")),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities.len(), 1);
}

#[test]
fn test_r6_partial_or_invalid_sync_request_does_not_suppress_auto_push_and_legacy_ignored() {
    let mut instance = Instance::new(1, 30, 60, 42);
    let v07_addr: std::net::SocketAddr = "127.0.0.1:41070".parse().unwrap();
    let legacy_addr: std::net::SocketAddr = "127.0.0.1:41071".parse().unwrap();

    for i in 1..=35u64 {
        let mut obs = StaticObstacle::solid_wall(
            i,
            ColliderShape::AABB(DeterministicAABB::from_center_half_extents(
                DeterministicVector2::from_f32(i as f32 * 5.0, 0.0),
                DeterministicVector2::from_f32(2.0, 2.0),
            )),
        );
        obs.properties
            .insert("material".to_string(), format!("stone_{}", i));
        instance.add_static_obstacle(obs);
    }

    instance.apply_intent_with_seq(v07_addr, 1, join_intent("V07", "", CAP_VERSIONED_OBSTACLES, ""));
    instance.apply_intent_with_seq(legacy_addr, 1, join_intent("Legacy", "", 0, ""));
    let _ = instance.drain_pending_obstacle_chunks();

    // Mutate obstacle 1 -> obstacles_version advances to 36
    assert!(instance.set_obstacle_property(1, "material".to_string(), "steel".to_string()));
    assert_eq!(instance.obstacles_version, 36);

    // Partial/invalid ObstacleSyncRequest for v36 BEFORE automatic push
    instance.apply_intent_with_seq(v07_addr, 2, obstacle_sync_intent(36, vec![999]));
    assert!(instance.drain_pending_obstacle_chunks().is_empty());

    // Automatic push MUST still enqueue the full chunk set for v36!
    instance.queue_obstacle_sync_for_outdated_sessions();
    let auto_chunks = instance.drain_pending_obstacle_chunks();
    assert!(auto_chunks.len() > 1);
    assert!(auto_chunks.iter().all(|(a, _, c)| *a == v07_addr && c.obstacles_version == 36));

    // Legacy client (capabilities = 0) sending ObstacleSyncRequest receives 0 chunks
    instance.apply_intent_with_seq(legacy_addr, 2, obstacle_sync_intent(36, vec![]));
    assert!(instance.drain_pending_obstacle_chunks().is_empty());
}

#[test]
fn test_r7_oversized_single_obstacle_is_explicitly_rejected() {
    let mut instance = Instance::new(1, 30, 60, 42);
    let mut oversized = StaticObstacle::solid_wall(
        1,
        ColliderShape::AABB(DeterministicAABB::from_center_half_extents(
            DeterministicVector2::ZERO,
            DeterministicVector2::from_f32(2.0, 2.0),
        )),
    );
    oversized
        .properties
        .insert("description".to_string(), "x".repeat(1300));
    assert!(instance.try_add_static_obstacle(oversized).is_err());
    assert!(instance.static_obstacles.is_empty());
    assert_eq!(instance.obstacles_version, 0);

    // Valid obstacle added, then oversized property mutation is rejected without mutating or bumping version
    let valid = StaticObstacle::solid_wall(
        2,
        ColliderShape::AABB(DeterministicAABB::from_center_half_extents(
            DeterministicVector2::ZERO,
            DeterministicVector2::from_f32(2.0, 2.0),
        )),
    );
    instance.try_add_static_obstacle(valid).unwrap();
    let ver_before = instance.obstacles_version;
    assert_eq!(ver_before, 1);
    assert!(
        instance
            .try_set_obstacle_property(2, "description".to_string(), "y".repeat(1300))
            .is_err()
    );
    assert_eq!(instance.obstacles_version, ver_before);
    assert!(instance.get_static_obstacle(2).unwrap().properties.is_empty());
}

#[test]
fn test_r8_ping_returns_correlated_pong_without_advancing_movement_ack_or_replay() {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let instance = Instance::new(7, 60, 10, 42);
        game_loop.start(instance, intent_rx, loop_socket);
    });

    // Unauthenticated Ping gets no Pong
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&stranger, server_addr, 52, 0, 0, 0, ping_intent());
    let stranger_deadline = Instant::now() + Duration::from_millis(120);
    while Instant::now() < stranger_deadline {
        if let Some((pkt, _)) = recv_server_packet(&stranger, Duration::from_millis(30)) {
            assert!(!matches!(pkt.payload, Some(server_packet::Payload::Pong(_))));
        }
    }

    // Authenticated client Ping returns correlated Pong with server_tick and ack_movement_sequence_id == 0
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&client, server_addr, 1, 0, 0, 0, join_intent("Pinger", "", 0, ""));
    let resp = wait_for_response(&client, Duration::from_secs(2)).expect("join");
    let epoch = resp.session_epoch;

    send_packet(&client, server_addr, 52, 0, epoch, 0, ping_intent());
    let mut got_pong: Option<Pong> = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((pkt, _)) = recv_server_packet(&client, Duration::from_millis(40))
            && let Some(server_packet::Payload::Pong(pong)) = pkt.payload
        {
            assert_eq!(pkt.room_id, 7);
            assert_eq!(pkt.session_epoch, epoch);
            assert_eq!(pkt.ack_movement_sequence_id, 0);
            got_pong = Some(pong);
            break;
        }
    }
    let pong = got_pong.expect("must receive Pong");
    assert_eq!(pong.client_sequence_id, 52);
    assert_eq!(pong.client_timestamp, 520);

    // Movement ACK remains 0
    let (ack, _) = wait_for_world_state(&client, Duration::from_secs(2), |_, _| true).unwrap();
    assert_eq!(ack, 0);

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_p11_room_and_zero_epoch_validation_and_legacy_compatibility() {
    let addr_v07: std::net::SocketAddr = "127.0.0.1:41101".parse().unwrap();
    let addr_legacy: std::net::SocketAddr = "127.0.0.1:41102".parse().unwrap();
    let mut instance = Instance::new(1, 30, 60, 42);

    // Join v0.7 session with WAN capabilities
    instance.apply_inbound_packet(InboundClientPacket {
        addr: addr_v07,
        sequence_id: 1,
        timestamp: 0,
        room_id: 1,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: join_intent("WanUser", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    });
    let epoch = instance.get_session(&addr_v07).unwrap().session_epoch;
    let _ = instance.drain_pending_responses();

    let pkt = |addr, room_id, session_epoch, seq, intent| InboundClientPacket {
        addr,
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent,
    };

    // 1. Wrong room_id (2 on room 1) MUST be ignored
    instance.apply_inbound_packet(pkt(addr_v07, 2, epoch, 20, move_intent(1.0, 0.0)));
    assert_eq!(
        instance
            .get_session(&addr_v07)
            .unwrap()
            .last_movement_sequence_id,
        None
    );

    // 2. Zero epoch on established v0.7 session MUST be ignored for Move, Action, Ping, ObstacleSync, and Disconnect
    instance.apply_inbound_packet(pkt(addr_v07, 1, 0, 21, move_intent(1.0, 0.0)));
    instance.apply_inbound_packet(pkt(addr_v07, 1, 0, 22, action_intent(1, 1.0, 0.0)));
    instance.apply_inbound_packet(pkt(addr_v07, 1, 0, 23, ping_intent()));
    instance.apply_inbound_packet(pkt(addr_v07, 1, 0, 24, obstacle_sync_intent(0, vec![])));
    instance.apply_inbound_packet(pkt(
        addr_v07,
        1,
        0,
        25,
        ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(
                loci2d::network::DisconnectIntent {
                    reason: "spoof".to_string(),
                },
            )),
        },
    ));
    assert!(instance.get_session(&addr_v07).is_some());
    assert_eq!(
        instance
            .get_session(&addr_v07)
            .unwrap()
            .last_movement_sequence_id,
        None
    );
    assert!(instance.drain_pending_pongs().is_empty());

    // 3. Correct room_id (1 or 0 alias) + correct epoch succeeds
    instance.apply_inbound_packet(pkt(addr_v07, 0, epoch, 30, move_intent(1.0, 0.0)));
    assert_eq!(
        instance
            .get_session(&addr_v07)
            .unwrap()
            .last_movement_sequence_id,
        Some(30)
    );
    instance.apply_inbound_packet(pkt(
        addr_v07,
        1,
        epoch,
        31,
        ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(
                loci2d::network::DisconnectIntent {
                    reason: "clean".to_string(),
                },
            )),
        },
    ));
    assert!(instance.get_session(&addr_v07).is_none());

    // 4. Legacy v0.6 client (capabilities=0, epoch=0) still works
    instance.apply_inbound_packet(pkt(
        addr_legacy,
        0,
        0,
        1,
        join_intent("Legacy", "", 0, ""),
    ));
    instance.apply_inbound_packet(pkt(addr_legacy, 0, 0, 2, move_intent(1.0, 0.0)));
    assert_eq!(
        instance
            .get_session(&addr_legacy)
            .unwrap()
            .last_movement_sequence_id,
        Some(2)
    );

    assert_r01_deterministic_invalid_epoch_ping_invariance();
}

fn assert_r01_deterministic_invalid_epoch_ping_invariance() {
    let addr_v07: std::net::SocketAddr = "127.0.0.1:41201".parse().unwrap();
    let addr_legacy: std::net::SocketAddr = "127.0.0.1:41202".parse().unwrap();
    let mut inst = Instance::new(7, 30, 60, 42);
    let t0 = Instant::now();

    // Admit modern session and drain all handshake residuals.
    let join_res = inst.apply_inbound_packet_at(
        InboundClientPacket {
            addr: addr_v07,
            sequence_id: 1,
            timestamp: 10,
            room_id: 7,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: join_intent("ModernR01", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
        },
        t0,
    );
    assert!(matches!(join_res, ApplyIntentResult::Ok(Some(_))));
    let epoch = inst.get_session(&addr_v07).unwrap().session_epoch;
    assert!(epoch > 0);
    let _ = inst.drain_pending_responses();
    let _ = inst.drain_pending_obstacle_chunks();
    let _ = inst.drain_pending_pongs();
    let _ = inst.drain_pending_session_events();

    for tick in 1..=10u64 {
        inst.tick_without_timeouts(tick).unwrap();
    }

    // Establish non-zero baseline and RTT at t1.
    let t1 = t0 + Duration::from_secs(1);
    let ping_pkt = |addr, room_id, session_epoch, seq, ack_tick, req_kf, rtt_us, at| {
        InboundClientPacket {
            addr,
            sequence_id: seq,
            timestamp: seq * 10,
            room_id,
            session_epoch,
            ack_snapshot_tick: ack_tick,
            request_keyframe: req_kf,
            received_at: at,
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Ping(PingIntent {
                    client_rtt_us: rtt_us,
                })),
            },
        }
    };
    assert!(matches!(
        inst.apply_inbound_packet_at(ping_pkt(addr_v07, 7, epoch, 100, 4, false, 11_111, t1), t1),
        ApplyIntentResult::Ok(None)
    ));
    let base_pongs = inst.drain_pending_pongs();
    assert_eq!(base_pongs.len(), 1);
    assert_eq!(base_pongs[0].pong.client_sequence_id, 100);
    let _ = inst.drain_pending_session_events();
    let _ = inst.drain_pending_responses();
    let _ = inst.drain_pending_obstacle_chunks();

    let s = inst.get_session(&addr_v07).unwrap();
    assert_eq!(s.last_seen, t1);
    assert_eq!(s.last_acked_snapshot_tick, 4);
    assert_eq!(s.keyframe_floor_tick, 0);
    assert_eq!(s.last_reported_rtt_us, Some(11_111));

    // Invalid pings carrying state-mutating RTT, ACK, request_keyframe, and later timestamps.
    let stale_epoch = if epoch == u32::MAX { 1 } else { epoch + 1 };
    let t2 = t0 + Duration::from_secs(5);
    let t3 = t0 + Duration::from_secs(7);
    for (seq, rid, ep, ack, req_kf, rtt, at) in [
        (310u64, 7u64, stale_epoch, 8u64, false, 22_222u32, t2),
        (311u64, 7u64, 0u32, 9u64, true, 33_333u32, t3),
        (319u64, 999u64, epoch, 9u64, true, 39_999u32, t3),
    ] {
        let res = inst.apply_inbound_packet_at(
            ping_pkt(addr_v07, rid, ep, seq, ack, req_kf, rtt, at),
            at,
        );
        assert!(matches!(res, ApplyIntentResult::Ok(None)), "invalid ping {seq} must be dropped");
        assert!(inst.drain_pending_pongs().is_empty(), "invalid ping {seq} must queue no Pong");
        assert!(
            inst.drain_pending_responses().is_empty(),
            "invalid ping {seq} must queue no ServerResponse"
        );
        assert!(
            inst.drain_pending_session_events().is_empty(),
            "invalid ping {seq} must emit no telemetry event"
        );
        assert!(
            inst.drain_pending_obstacle_chunks().is_empty(),
            "invalid ping {seq} must queue no obstacle chunk"
        );
        let sess = inst.get_session(&addr_v07).unwrap();
        assert_eq!(sess.last_seen, t1, "invalid ping {seq} must not refresh last_seen");
        assert_eq!(
            sess.last_acked_snapshot_tick, 4,
            "invalid ping {seq} must not mutate last_acked_snapshot_tick"
        );
        assert_eq!(
            sess.keyframe_floor_tick, 0,
            "invalid ping {seq} must not mutate keyframe_floor_tick"
        );
        assert_eq!(
            sess.last_reported_rtt_us,
            Some(11_111),
            "invalid ping {seq} must not mutate last_reported_rtt_us"
        );
    }

    // Valid control ping 312 produces exactly one Pong and mutates state as expected.
    let t4 = t0 + Duration::from_secs(9);
    assert!(matches!(
        inst.apply_inbound_packet_at(ping_pkt(addr_v07, 7, epoch, 312, 8, false, 44_444, t4), t4),
        ApplyIntentResult::Ok(None)
    ));
    let valid_pongs = inst.drain_pending_pongs();
    assert_eq!(valid_pongs.len(), 1);
    assert_eq!(valid_pongs[0].pong.client_sequence_id, 312);
    assert_eq!(valid_pongs[0].session_epoch, epoch);
    assert!(inst.drain_pending_responses().is_empty());
    assert!(!inst.drain_pending_session_events().is_empty());
    let sess_after = inst.get_session(&addr_v07).unwrap();
    assert_eq!(sess_after.last_seen, t4);
    assert_eq!(sess_after.last_acked_snapshot_tick, 8);
    assert_eq!(sess_after.keyframe_floor_tick, 0);
    assert_eq!(sess_after.last_reported_rtt_us, Some(44_444));

    // Confirm valid request_keyframe=true mutates both baseline and floor (proving 311 would have).
    assert!(matches!(
        inst.apply_inbound_packet_at(ping_pkt(addr_v07, 7, epoch, 313, 0, true, 44_444, t4), t4),
        ApplyIntentResult::Ok(None)
    ));
    let _ = inst.drain_pending_pongs();
    let _ = inst.drain_pending_session_events();
    let sess_kf = inst.get_session(&addr_v07).unwrap();
    assert_eq!(sess_kf.last_acked_snapshot_tick, 0);
    assert_eq!(sess_kf.keyframe_floor_tick, 11);

    // Legacy zero-epoch path remains allowed for client_capabilities == 0 before seen_nonzero_epoch.
    assert!(matches!(
        inst.apply_inbound_packet_at(
            InboundClientPacket {
                addr: addr_legacy,
                sequence_id: 1,
                timestamp: 10,
                room_id: 0,
                session_epoch: 0,
                ack_snapshot_tick: 0,
                request_keyframe: false,
                received_at: t0,
                intent: join_intent("LegacyR01", "", 0, ""),
            },
            t0,
        ),
        ApplyIntentResult::Ok(Some(_))
    ));
    let _ = inst.drain_pending_responses();
    let _ = inst.drain_pending_session_events();
    let t5 = t0 + Duration::from_secs(2);
    assert!(matches!(
        inst.apply_inbound_packet_at(ping_pkt(addr_legacy, 0, 0, 400, 0, false, 7_777, t5), t5),
        ApplyIntentResult::Ok(None)
    ));
    let leg_pongs = inst.drain_pending_pongs();
    assert_eq!(leg_pongs.len(), 1);
    assert_eq!(leg_pongs[0].pong.client_sequence_id, 400);
    let leg_sess = inst.get_session(&addr_legacy).unwrap();
    assert_eq!(leg_sess.last_seen, t5);
    assert_eq!(leg_sess.last_reported_rtt_us, Some(7_777));
}

#[test]
fn test_b2_01_r01_invalid_epoch_pings_preserve_session_state_and_queues() {
    assert_r01_deterministic_invalid_epoch_ping_invariance();
}

#[test]
fn test_p12_replays_strip_credentials_and_capabilities_while_preserving_determinism() {
    let mut author = Instance::new(1, 30, 60, 42)
        .try_with_access_token("secret_invite_marker_99")
        .unwrap()
        .with_grace_period_secs(30);
    let script = r#"
        function on_player_join(entity_id)
            if Loci.get_entity_name(entity_id) == "BlockedUser" then
                return false, "Blocked"
            end
            return true
        end
    "#;
    author.load_script(script).unwrap();

    let mut hasher = Sha256::new();
    hasher.update(script.as_bytes());
    let script_hash = format!("{:x}", hasher.finalize());

    let mut recorder =
        ReplayRecorder::new(1, 30, 42, "p12_sanitize".to_string(), 1, script_hash, script.to_string());

    let a1: std::net::SocketAddr = "127.0.0.1:41110".parse().unwrap();
    let a2: std::net::SocketAddr = "127.0.0.1:41111".parse().unwrap();
    let mut captured_tokens: Vec<String> = Vec::new();

    // Tick 1: Accepted join with access_token + WAN capabilities + Lua-rejected join
    let mut t1_entries = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) = author.apply_intent_with_seq(
        a1,
        1,
        join_intent("Alice", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, "secret_invite_marker_99"),
    ) {
        t1_entries.push(e);
    }
    captured_tokens.push(author.get_session(&a1).unwrap().session_token.clone());
    if let ApplyIntentResult::Rejected {
        replay_entry: Some(e),
        ..
    } = author.apply_intent_with_seq(
        a2,
        1,
        join_intent("BlockedUser", "", CAP_DELTA_STATE, "secret_invite_marker_99"),
    ) {
        t1_entries.push(e);
    }
    assert_eq!(
        t1_entries.len(),
        2,
        "both accepted Alice join and Lua-rejected BlockedUser join must produce sanitized replay entries"
    );
    recorder.record_tick(1, t1_entries);
    author.tick(1).unwrap();
    recorder.maybe_record_checkpoint(1, &author);

    // Tick 2: Same-address rename
    let mut t2_entries = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) = author.apply_intent_with_seq(
        a1,
        2,
        join_intent("AliceRenamed", "", CAP_DELTA_STATE, "secret_invite_marker_99"),
    ) {
        t2_entries.push(e);
    }
    recorder.record_tick(2, t2_entries);
    author.tick(2).unwrap();
    recorder.maybe_record_checkpoint(2, &author);

    // Tick 3: Active socket rebind with session_token (must keep AliceRenamed and strip session_token from .loci)
    let mut t3_entries = Vec::new();
    let tok = captured_tokens[0].clone();
    if let ApplyIntentResult::Ok(Some(e)) = author.apply_intent_with_seq(
        a2,
        1,
        join_intent("IgnorableName", &tok, CAP_DELTA_STATE, ""),
    ) {
        t3_entries.push(e);
    }
    recorder.record_tick(3, t3_entries);
    author.tick(3).unwrap();
    recorder.maybe_record_checkpoint(3, &author);

    let replay_bytes = recorder.to_bytes().unwrap();
    assert!(
        !replay_bytes
            .windows(b"secret_invite_marker_99".len())
            .any(|w| w == b"secret_invite_marker_99"),
        "access_token must never appear in serialized .loci bytes"
    );
    assert!(
        !replay_bytes
            .windows(tok.len())
            .any(|w| w == tok.as_bytes()),
        "session_token must never appear in serialized .loci bytes"
    );

    let decoded = loci2d::network::ReplayFile::decode(&replay_bytes[..]).unwrap();
    for frame in &decoded.frames {
        for entry in &frame.entries {
            if let Some(client_intent::Intent::Join(j)) =
                entry.intent.as_ref().and_then(|ci| ci.intent.as_ref())
            {
                assert!(j.access_token.is_empty());
                assert!(j.session_token.is_empty());
                assert_eq!(j.client_capabilities, 0);
            }
        }
    }

    let mut player = ReplayPlayer::from_bytes(&replay_bytes).unwrap();
    let mut verify_inst = Instance::new(1, 30, 60, 42);
    verify_inst.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_inst)
        .expect("sanitized replay must verify bit-exactly");
    assert_eq!(report.verified_checkpoints, 3);
    assert_eq!(verify_inst.get_entity(1).unwrap().name, "AliceRenamed");
}

#[test]
fn test_p13_explicit_request_keyframe_resets_baseline_and_ignores_delayed_acks() {
    let mut instance = Instance::new(1, 30, 60, 42);
    let addr: std::net::SocketAddr = "127.0.0.1:41120".parse().unwrap();

    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 1,
        timestamp: 0,
        room_id: 1,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: join_intent("Alice", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    });
    let epoch = instance.get_session(&addr).unwrap().session_epoch;
    for t in 1..=6 {
        instance.tick(t).unwrap();
    }

    // Movement intent sets ack_movement_sequence_id = 10; subsequent PingIntent ACKs must preserve it
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 10,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: move_intent(1.0, 0.0),
    });

    // ACK 4 fixes baseline at 4
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 2,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 4,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: ping_intent(),
    });
    assert_eq!(
        instance.get_session(&addr).unwrap().last_acked_snapshot_tick,
        4
    );
    assert_eq!(
        instance.get_session(&addr).unwrap().last_movement_sequence_id,
        Some(10)
    );

    // ACK 0 WITHOUT request_keyframe=true MUST preserve established baseline 4 and movement ACK 10
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 20,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: ping_intent(),
    });
    assert_eq!(
        instance.get_session(&addr).unwrap().last_acked_snapshot_tick,
        4
    );
    assert_eq!(
        instance.get_session(&addr).unwrap().last_movement_sequence_id,
        Some(10)
    );

    // Explicit request_keyframe=true resets baseline to 0 and sets keyframe_floor_tick = 7
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 3,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: true,
        received_at: Instant::now(),
        intent: ping_intent(),
    });
    assert_eq!(
        instance.get_session(&addr).unwrap().last_acked_snapshot_tick,
        0
    );
    assert_eq!(
        instance.get_session(&addr).unwrap().last_movement_sequence_id,
        Some(10)
    );

    // Delayed pre-reset ACK 4 MUST NOT restore baseline 4
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 4,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 4,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: ping_intent(),
    });
    assert_eq!(
        instance.get_session(&addr).unwrap().last_acked_snapshot_tick,
        0
    );

    // Tick 7 simulates; subsequent ACK 7 advances baseline cleanly
    instance.tick(7).unwrap();
    instance.apply_inbound_packet(InboundClientPacket {
        addr,
        sequence_id: 5,
        timestamp: 0,
        room_id: 1,
        session_epoch: epoch,
        ack_snapshot_tick: 7,
        request_keyframe: false,
        received_at: Instant::now(),
        intent: ping_intent(),
    });
    assert_eq!(
        instance.get_session(&addr).unwrap().last_acked_snapshot_tick,
        7
    );
}

#[test]
fn test_p22_and_p23_pong_server_hold_client_rtt_and_empty_token_rejection() {
    assert!(Instance::new(1, 30, 60, 42).try_with_access_token("").is_err());
    assert!(Instance::new(1, 30, 60, 42).try_with_access_token("   ").is_err());

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(30);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let instance = Instance::new(1, 30, 10, 42);
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&client, server_addr, 1, 1, 0, 0, join_intent("RttUser", "", 0, ""));
    let resp = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    let epoch = resp.session_epoch;

    send_packet(
        &client,
        server_addr,
        99,
        1,
        epoch,
        0,
        ClientIntent {
            intent: Some(client_intent::Intent::Ping(PingIntent {
                client_rtt_us: 12_345,
            })),
        },
    );

    let mut got_pong: Option<Pong> = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((pkt, _)) = recv_server_packet(&client, Duration::from_millis(40))
            && let Some(server_packet::Payload::Pong(pong)) = pkt.payload
        {
            got_pong = Some(pong);
            break;
        }
    }
    let pong = got_pong.expect("Pong with server_hold_us");
    assert_eq!(pong.client_sequence_id, 99);
    assert!(pong.server_hold_us > 0, "server_hold_us must instrument queue/tick hold");

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

// ============================================================================
// Phase 7 · B2-01 Authoritative Local Player Identity (S1, S2, S7, S8)
// ============================================================================

fn assert_envelope_matches_response(pkt: &ServerPacket) -> &ServerResponse {
    assert_eq!(
        pkt.ack_movement_sequence_id, 0,
        "ServerResponse envelope must have ack_movement_sequence_id == 0"
    );
    let Some(server_packet::Payload::Response(resp)) = pkt.payload.as_ref() else {
        panic!("expected ServerResponse payload");
    };
    assert_eq!(
        pkt.sequence_id, resp.sequence_id,
        "envelope/response sequence_id mismatch"
    );
    assert_eq!(
        pkt.room_id, resp.room_id,
        "envelope/response room_id mismatch"
    );
    assert_eq!(
        pkt.session_epoch, resp.session_epoch,
        "envelope/response session_epoch mismatch"
    );
    resp
}

fn validate_b2_01_error_packet(
    pkt: &ServerPacket,
    expected_seq: u64,
    expected_room_id: u64,
    expected_epoch: u32,
    expected_prefix: &str,
) -> Result<(), String> {
    if pkt.ack_movement_sequence_id != 0 {
        return Err("ack_movement_sequence_id must be 0".to_string());
    }
    let Some(server_packet::Payload::Response(resp)) = pkt.payload.as_ref() else {
        return Err("missing ServerResponse payload".to_string());
    };
    if pkt.sequence_id != resp.sequence_id || resp.sequence_id != expected_seq {
        return Err("sequence_id mismatch".to_string());
    }
    if pkt.room_id != resp.room_id || resp.room_id != expected_room_id {
        return Err("room_id mismatch".to_string());
    }
    if pkt.session_epoch != resp.session_epoch || resp.session_epoch != expected_epoch {
        return Err("session_epoch mismatch".to_string());
    }
    if resp.entity_id != 0 {
        return Err("error response leaked non-zero entity_id".to_string());
    }
    if !resp.session_token.is_empty() {
        return Err("error response leaked non-empty session_token".to_string());
    }
    if !resp.status.starts_with(expected_prefix) {
        return Err(format!(
            "status '{}' does not start with '{}'",
            resp.status, expected_prefix
        ));
    }
    Ok(())
}

fn wait_for_response_packet(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some((pkt, _)) = recv_server_packet(sock, Duration::from_millis(50))
            && matches!(pkt.payload, Some(server_packet::Payload::Response(_)))
        {
            return Some(pkt);
        }
    }
    None
}

fn inbound_for_udp(
    sock: &UdpSocket,
    seq: u64,
    room_id: u64,
    session_epoch: u32,
    now: Instant,
    intent: ClientIntent,
) -> InboundClientPacket {
    InboundClientPacket {
        addr: sock.local_addr().unwrap(),
        sequence_id: seq,
        timestamp: seq * 10,
        room_id,
        session_epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: now,
        intent,
    }
}

#[test]
fn test_b2_01_s1_error_and_rejection_paths_emit_zero_entity_id_and_empty_token() {
    let script = r#"
        function on_player_join(entity_id)
            if Loci.get_entity_name(entity_id) == "BlockedLua" then
                return false, "lua_join_denied"
            end
            return true
        end
        function on_move_intent(entity_id, dx, dy)
            if Loci.get_global("deny_move") == "true" then
                return false, "stunned"
            end
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            if ability_id == 99 then
                Loci.Commands.set_global("huge_blob", string.rep("x", 75000))
                return true
            end
            return false, "action_denied"
        end
        function on_tick(t)
            if Loci.get_global("boom_now") == "true" then
                error("synthetic_fatal_tick")
            end
        end
    "#;

    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut game_loop = GameLoop::new(30);
    let mut inst = Instance::new(5, 30, 10, 42)
        .with_grace_period_secs(30)
        .try_with_access_token("synthetic_s1_invite")
        .unwrap()
        .try_with_max_players(2)
        .unwrap();
    inst.load_script(script).unwrap();

    let (tx, rx) = mpsc::channel();
    let mut out_buf = Vec::new();
    let mut t = Instant::now();
    let mut tick = 0u64;

    let sock_bad = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_c = UdpSocket::bind("127.0.0.1:0").unwrap();

    // 1. Schema mismatch -> Unbound (0/0), entity_id=0, empty token.
    let mut bad_schema = join_intent("BadVer", "", 0, "synthetic_s1_invite");
    if let Some(client_intent::Intent::Join(ref mut j)) = bad_schema.intent {
        j.schema_version = 999;
    }
    tx.send(inbound_for_udp(&sock_bad, 10, 5, 0, t, bad_schema))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let schema_rej = wait_for_response_packet(&sock_bad, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&schema_rej, 10, 0, 0, "rejected:"),
        Ok(())
    );

    // 2. Invalid / missing invite -> Unbound (0/0), entity_id=0, empty token.
    tx.send(inbound_for_udp(
        &sock_bad,
        11,
        5,
        0,
        t,
        join_intent("Intruder", "", 0, "wrong_invite"),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let invite_rej = wait_for_response_packet(&sock_bad, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&invite_rej, 11, 0, 0, "rejected:"),
        Ok(())
    );

    // 3. Lua join rejection (room still has capacity) -> Unbound (0/0), entity_id=0, empty token.
    tx.send(inbound_for_udp(
        &sock_bad,
        12,
        5,
        0,
        t,
        join_intent("BlockedLua", "", 0, "synthetic_s1_invite"),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let lua_join_rej = wait_for_response_packet(&sock_bad, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&lua_join_rej, 12, 0, 0, "rejected:"),
        Ok(())
    );

    // 4. Admit Alice (caps=0) and Bob (CAP_DELTA_STATE).
    tx.send(inbound_for_udp(
        &sock_a,
        1,
        5,
        0,
        t,
        join_intent("Alice", "", 0, "synthetic_s1_invite"),
    ))
    .unwrap();
    tx.send(inbound_for_udp(
        &sock_b,
        2,
        5,
        0,
        t,
        join_intent("Bob", "", CAP_DELTA_STATE, "synthetic_s1_invite"),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let pkt_a = wait_for_response_packet(&sock_a, Duration::from_secs(1)).unwrap();
    let resp_a = assert_envelope_matches_response(&pkt_a);
    assert_eq!(resp_a.status, "joined");
    assert!(resp_a.entity_id > 0);
    let eid_a = resp_a.entity_id;
    let tok_a = resp_a.session_token.clone();

    let pkt_b = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    let resp_b = assert_envelope_matches_response(&pkt_b);
    assert_eq!(resp_b.status, "joined");
    assert!(resp_b.entity_id > 0);
    assert_ne!(resp_b.entity_id, eid_a);
    let eid_b = resp_b.entity_id;
    let epoch_b = resp_b.session_epoch;

    // 5. Full room rejection -> Unbound (0/0), entity_id=0, empty token.
    tx.send(inbound_for_udp(
        &sock_c,
        13,
        5,
        0,
        t,
        join_intent("Carol", "", 0, "synthetic_s1_invite"),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let full_rej = wait_for_response_packet(&sock_c, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&full_rej, 13, 0, 0, "rejected:"),
        Ok(())
    );

    // 6. Occupied address rebind (active Alice -> Bob's socket) -> Unbound (0/0), entity_id=0, empty token.
    tx.send(inbound_for_udp(
        &sock_b,
        14,
        5,
        0,
        t,
        join_intent("Alice", &tok_a, 0, ""),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let occ_rej = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&occ_rej, 14, 0, 0, "rejected:"),
        Ok(())
    );

    // 7. Occupied address resume during Alice's grace period -> Unbound (0/0), entity_id=0, empty token.
    inst.sessions.get_mut(&sock_b.local_addr().unwrap()).unwrap().last_seen =
        t + Duration::from_secs(6);
    t += Duration::from_secs(11);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.disconnected_sessions.contains_key(&eid_a));
    tx.send(inbound_for_udp(
        &sock_b,
        15,
        5,
        0,
        t,
        join_intent("Alice", &tok_a, 0, ""),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let grace_occ_rej = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&grace_occ_rej, 15, 0, 0, "rejected:"),
        Ok(())
    );

    // 8. Session-bound Lua rejection -> SessionBound (room_id=5, epoch_b), entity_id=0, empty token.
    inst.globals.insert("deny_move".to_string(), "true".to_string());
    tx.send(inbound_for_udp(
        &sock_b,
        16,
        5,
        epoch_b,
        t,
        move_intent(1.0, 0.0),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let lua_move_rej = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&lua_move_rej, 16, 5, epoch_b, "rejected:"),
        Ok(())
    );

    // 9. Oversized WorldState error (> 64 fragments) -> SessionBound (room_id=5, epoch_b, seq=tick), entity_id=0, empty token.
    let oversized_tick = tick;
    tx.send(inbound_for_udp(
        &sock_b,
        17,
        5,
        epoch_b,
        t,
        action_intent(99, 1.0, 0.0),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, oversized_tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let oversized_err = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(&oversized_err, oversized_tick, 5, epoch_b, "error:"),
        Ok(())
    );

    // 10. Fatal simulation tick disconnect -> SessionBound (room_id=5, epoch_b, seq=failed_tick), entity_id=0, empty token.
    let fatal_tick = tick;
    inst.globals.insert("boom_now".to_string(), "true".to_string());
    let fatal_res =
        game_loop.step_single_tick_at(&mut inst, &rx, &server_sock, fatal_tick, t, t, &mut out_buf);
    assert!(fatal_res.is_err());
    let fatal_err = wait_for_response_packet(&sock_b, Duration::from_secs(1)).unwrap();
    assert_eq!(
        validate_b2_01_error_packet(
            &fatal_err,
            fatal_tick,
            5,
            epoch_b,
            "Disconnect: Server Error",
        ),
        Ok(())
    );

    // Negative control: mutating any error response to carry occupant entity_id MUST fail validation.
    for (sample, seq, rid, ep, prefix) in [
        (&schema_rej, 10, 0, 0, "rejected:"),
        (&invite_rej, 11, 0, 0, "rejected:"),
        (&lua_join_rej, 12, 0, 0, "rejected:"),
        (&full_rej, 13, 0, 0, "rejected:"),
        (&occ_rej, 14, 0, 0, "rejected:"),
        (&lua_move_rej, 16, 5, epoch_b, "rejected:"),
        (&oversized_err, oversized_tick, 5, epoch_b, "error:"),
        (&fatal_err, fatal_tick, 5, epoch_b, "Disconnect: Server Error"),
    ] {
        let mut tampered = sample.clone();
        if let Some(server_packet::Payload::Response(ref mut r)) = tampered.payload {
            r.entity_id = eid_b;
        }
        assert!(
            validate_b2_01_error_packet(&tampered, seq, rid, ep, prefix).is_err(),
            "negative control failed to detect leaked entity_id on {prefix}"
        );
    }
}

#[test]
fn test_b2_01_s2_duplicate_names_live_udp_movement_oracle_and_nameless_delta() {
    let script = r#"
        local spawn_idx = 0
        function on_player_join(entity_id)
            spawn_idx = spawn_idx + 1
            Loci.Commands.set_position(entity_id, { x = spawn_idx * 25.0, y = 0.0 })
            return true
        end
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 4.0, y = dy * 4.0 })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            Loci.Commands.set_property(entity_id, "stance", "cast_" .. tostring(ability_id))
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
        let mut instance = Instance::new(3, 60, 10, 42);
        instance.load_script(script).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let sock_a1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_a2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_b = UdpSocket::bind("127.0.0.1:0").unwrap();

    // Two clients share "player_A" and a third control client uses "player_B".
    send_packet(&sock_a1, server_addr, 1, 0, 0, 0, join_intent("player_A", "", 0, ""));
    let pkt_a1 = wait_for_response_packet(&sock_a1, Duration::from_secs(2)).expect("a1 join");
    let resp_a1 = assert_envelope_matches_response(&pkt_a1);
    let eid_a1 = resp_a1.entity_id;
    let ep_a1 = resp_a1.session_epoch;

    send_packet(
        &sock_a2,
        server_addr,
        2,
        0,
        0,
        0,
        join_intent("player_A", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    );
    let pkt_a2 = wait_for_response_packet(&sock_a2, Duration::from_secs(2)).expect("a2 join");
    let resp_a2 = assert_envelope_matches_response(&pkt_a2);
    let eid_a2 = resp_a2.entity_id;
    let ep_a2 = resp_a2.session_epoch;

    send_packet(&sock_b, server_addr, 3, 0, 0, 0, join_intent("player_B", "", 0, ""));
    let pkt_b = wait_for_response_packet(&sock_b, Duration::from_secs(2)).expect("b join");
    let resp_b = assert_envelope_matches_response(&pkt_b);
    let eid_b = resp_b.entity_id;
    let ep_b = resp_b.session_epoch;

    assert!(eid_a1 > 0 && eid_a2 > 0 && eid_b > 0);
    assert_ne!(eid_a1, eid_a2);
    assert_ne!(eid_a1, eid_b);
    assert_ne!(eid_a2, eid_b);

    // Wait until full WorldState contains all three players and record baseline positions.
    let (_, base_ws) = wait_for_world_state(&sock_a1, Duration::from_secs(2), |_, ws| {
        ws.entities.len() == 3 && !ws.is_delta
    })
    .expect("initial 3-player snapshot");
    assert_eq!(
        base_ws.entities.iter().filter(|e| e.name == "player_A").count(),
        2
    );
    let mut prev_pos: BTreeMap<u64, (i32, i32)> = base_ws
        .entities
        .iter()
        .map(|e| {
            let p = e.position.as_ref().unwrap();
            (e.id, (p.x_bits, p.y_bits))
        })
        .collect();

    let wait_sole_mover = |observer: &UdpSocket,
                           baseline: &BTreeMap<u64, (i32, i32)>,
                           axis_check: fn((i32, i32), (i32, i32)) -> bool|
     -> (u64, WorldState) {
        let (_, ws) = wait_for_world_state(observer, Duration::from_secs(2), |_, ws| {
            !ws.is_delta
                && ws.entities.len() == 3
                && ws.entities.iter().any(|e| {
                    let p = e.position.as_ref().unwrap();
                    let cur = (p.x_bits, p.y_bits);
                    axis_check(baseline[&e.id], cur)
                })
        })
        .expect("observed controlled movement");
        let moved: Vec<u64> = ws
            .entities
            .iter()
            .filter_map(|e| {
                let p = e.position.as_ref().unwrap();
                let cur = (p.x_bits, p.y_bits);
                if cur != baseline[&e.id] {
                    Some(e.id)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(moved.len(), 1, "exactly one entity should have moved");
        (moved[0], ws)
    };

    // Move ONLY sock_a2 (+X), independently identifying its entity from physics displacement.
    send_packet(&sock_a2, server_addr, 10, 3, ep_a2, 0, move_intent(1.0, 0.0));
    let (oracle_a2, ws_after_a2) = wait_sole_mover(&sock_a1, &prev_pos, |b, c| c.0 > b.0 && c.1 == b.1);
    send_packet(&sock_a2, server_addr, 11, 3, ep_a2, 0, move_intent(0.0, 0.0));
    let (_, ws_stopped_a2) = wait_for_world_state(&sock_a1, Duration::from_secs(2), |_, ws| {
        !ws.is_delta
            && ws
                .entities
                .iter()
                .find(|e| e.id == oracle_a2)
                .is_some_and(|e| e.velocity.as_ref().unwrap().x_bits == 0)
    })
    .unwrap();
    let _ = ws_after_a2;
    prev_pos = ws_stopped_a2
        .entities
        .iter()
        .map(|e| {
            let p = e.position.as_ref().unwrap();
            (e.id, (p.x_bits, p.y_bits))
        })
        .collect();

    // Move ONLY sock_a1 (+Y).
    send_packet(&sock_a1, server_addr, 10, 3, ep_a1, 0, move_intent(0.0, 1.0));
    let (oracle_a1, _) = wait_sole_mover(&sock_a1, &prev_pos, |b, c| c.1 > b.1 && c.0 == b.0);
    send_packet(&sock_a1, server_addr, 11, 3, ep_a1, 0, move_intent(0.0, 0.0));
    let (_, ws_stopped_a1) = wait_for_world_state(&sock_a1, Duration::from_secs(2), |_, ws| {
        !ws.is_delta
            && ws
                .entities
                .iter()
                .find(|e| e.id == oracle_a1)
                .is_some_and(|e| e.velocity.as_ref().unwrap().y_bits == 0)
    })
    .unwrap();
    prev_pos = ws_stopped_a1
        .entities
        .iter()
        .map(|e| {
            let p = e.position.as_ref().unwrap();
            (e.id, (p.x_bits, p.y_bits))
        })
        .collect();

    // Move ONLY sock_b (-X).
    send_packet(&sock_b, server_addr, 10, 3, ep_b, 0, move_intent(-1.0, 0.0));
    let (oracle_b, _) = wait_sole_mover(&sock_a1, &prev_pos, |b, c| c.0 < b.0 && c.1 == b.1);

    // Compare handshake IDs strictly against the independent movement oracle.
    let verify_oracle = |pairs: &[(u64, u64)]| -> Result<(), &'static str> {
        for &(reported, observed) in pairs {
            if reported != observed {
                return Err("reported entity_id does not match movement oracle");
            }
        }
        Ok(())
    };
    assert_eq!(
        verify_oracle(&[(eid_a1, oracle_a1), (eid_a2, oracle_a2), (eid_b, oracle_b)]),
        Ok(())
    );
    // Negative control: swapping the two namesakes MUST fail verification.
    assert!(
        verify_oracle(&[(eid_a2, oracle_a1), (eid_a1, oracle_a2), (eid_b, oracle_b)]).is_err()
    );

    // Nameless delta check on sock_a2: ACK a full keyframe, trigger property change, observe empty name.
    let (_, a2_kf) =
        wait_for_world_state(&sock_a2, Duration::from_secs(2), |_, ws| !ws.is_delta && ws.entities.len() == 3)
            .expect("sock_a2 keyframe");
    send_packet(
        &sock_a2,
        server_addr,
        20,
        3,
        ep_a2,
        a2_kf.tick,
        action_intent(7, 1.0, 0.0),
    );
    let (_, a2_delta) = wait_for_world_state(&sock_a2, Duration::from_secs(2), |_, ws| {
        ws.is_delta
            && ws.entities.iter().any(|e| {
                e.id == oracle_a2
                    && e.properties
                        .iter()
                        .any(|p| p.key == "stance" && p.value == "cast_7")
            })
    })
    .expect("nameless delta for sock_a2");
    let delta_ent = a2_delta.entities.iter().find(|e| e.id == oracle_a2).unwrap();
    assert!(
        delta_ent.name.is_empty(),
        "delta snapshot must omit unchanged player name"
    );

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_b2_01_s7_live_server_responses_decode_with_independent_legacy_shapes() {
    #[derive(Clone, PartialEq, prost::Message)]
    struct FrozenV070Response {
        #[prost(uint64, tag = "1")]
        sequence_id: u64,
        #[prost(string, tag = "2")]
        status: String,
        #[prost(string, tag = "3")]
        session_token: String,
        #[prost(uint64, tag = "4")]
        room_id: u64,
        #[prost(uint32, tag = "5")]
        session_epoch: u32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct FrozenV070Packet {
        #[prost(uint64, tag = "1")]
        sequence_id: u64,
        #[prost(message, optional, tag = "3")]
        response: Option<FrozenV070Response>,
        #[prost(uint64, tag = "4")]
        ack_movement_sequence_id: u64,
        #[prost(uint64, tag = "8")]
        room_id: u64,
        #[prost(uint32, tag = "9")]
        session_epoch: u32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct FrozenV06Response {
        #[prost(uint64, tag = "1")]
        sequence_id: u64,
        #[prost(string, tag = "2")]
        status: String,
        #[prost(string, tag = "3")]
        session_token: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct FrozenV06Packet {
        #[prost(uint64, tag = "1")]
        sequence_id: u64,
        #[prost(message, optional, tag = "3")]
        response: Option<FrozenV06Response>,
    }

    let recv_raw_response = |sock: &UdpSocket| -> Vec<u8> {
        let orig = sock.read_timeout().ok().flatten();
        sock.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; 65535];
        let result = loop {
            assert!(Instant::now() < deadline, "timed out waiting for raw ServerResponse");
            if let Ok((n, _)) = sock.recv_from(&mut buf)
                && let Ok(pkt) = ServerPacket::decode(&buf[..n])
                && matches!(pkt.payload, Some(server_packet::Payload::Response(_)))
            {
                break buf[..n].to_vec();
            }
        };
        let _ = sock.set_read_timeout(orig);
        result
    };

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let instance = Instance::new(4, 60, 10, 42);
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    send_packet(&sock, server_addr, 7, 0, 0, 0, join_intent("WireCompat", "", 0, ""));
    let join_bytes = recv_raw_response(&sock);

    let join_new = ServerPacket::decode(&join_bytes[..]).unwrap();
    let join_r_new = assert_envelope_matches_response(&join_new);
    assert_eq!(join_r_new.status, "joined");
    assert!(join_r_new.entity_id > 0);
    let tok = join_r_new.session_token.clone();
    let eid = join_r_new.entity_id;
    let ep = join_r_new.session_epoch;

    let join_v070 = FrozenV070Packet::decode(&join_bytes[..]).unwrap();
    let jr70 = join_v070.response.unwrap();
    assert_eq!(jr70.sequence_id, 7);
    assert_eq!(jr70.status, "joined");
    assert_eq!(jr70.room_id, 4);
    assert_eq!(jr70.session_epoch, ep);
    assert_eq!(join_v070.room_id, 4);
    assert_eq!(join_v070.session_epoch, ep);
    assert_eq!(join_v070.ack_movement_sequence_id, 0);

    let join_v06 = FrozenV06Packet::decode(&join_bytes[..]).unwrap();
    let jr6 = join_v06.response.unwrap();
    assert_eq!(jr6.sequence_id, 7);
    assert_eq!(jr6.status, "joined");
    assert!(jr6.session_token == tok, "legacy v0.6 token mismatch");

    // Rejoin to capture raw "resumed" bytes and decode with both old shapes.
    send_packet(&sock, server_addr, 8, 4, ep, 0, join_intent("WireCompat", &tok, 0, ""));
    let resumed_bytes = recv_raw_response(&sock);
    let res_new = ServerPacket::decode(&resumed_bytes[..]).unwrap();
    let res_r_new = assert_envelope_matches_response(&res_new);
    assert_eq!(res_r_new.status, "resumed");
    assert_eq!(res_r_new.entity_id, eid);

    let res_v070 = FrozenV070Packet::decode(&resumed_bytes[..]).unwrap();
    let rr70 = res_v070.response.unwrap();
    assert_eq!(rr70.sequence_id, 8);
    assert_eq!(rr70.status, "resumed");
    assert_eq!(rr70.room_id, 4);
    assert_eq!(rr70.session_epoch, ep);

    let res_v06 = FrozenV06Packet::decode(&resumed_bytes[..]).unwrap();
    let rr6 = res_v06.response.unwrap();
    assert_eq!(rr6.sequence_id, 8);
    assert_eq!(rr6.status, "resumed");
    assert!(rr6.session_token == tok, "legacy v0.6 resume token mismatch");

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_b2_01_s8_single_room_live_udp_both_capabilities_and_hash_parity() {
    use loci2d::replay::compute_canonical_state_hash;

    let template_main =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/lua-template/main.lua");

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_template = template_main.clone();
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 60, 10, 42);
        instance.load_script_from_file(&loop_template).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let legacy = UdpSocket::bind("127.0.0.1:0").unwrap();
    let wan = UdpSocket::bind("127.0.0.1:0").unwrap();

    send_packet(&legacy, server_addr, 1, 0, 0, 0, join_intent("LegacyCap", "", 0, ""));
    let legacy_pkt = wait_for_response_packet(&legacy, Duration::from_secs(2)).unwrap();
    let legacy_resp = assert_envelope_matches_response(&legacy_pkt);
    assert_eq!(legacy_resp.status, "joined");
    assert!(legacy_resp.entity_id > 0);
    let legacy_eid = legacy_resp.entity_id;
    let legacy_ep = legacy_resp.session_epoch;
    let legacy_tok = legacy_resp.session_token.clone();

    send_packet(
        &wan,
        server_addr,
        2,
        0,
        0,
        0,
        join_intent("WanCap", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    );
    let wan_pkt = wait_for_response_packet(&wan, Duration::from_secs(2)).unwrap();
    let wan_resp = assert_envelope_matches_response(&wan_pkt);
    assert_eq!(wan_resp.status, "joined");
    assert!(wan_resp.entity_id > 0);
    assert_ne!(wan_resp.entity_id, legacy_eid);
    let wan_eid = wan_resp.entity_id;
    let wan_ep = wan_resp.session_epoch;

    let (_, legacy_ws) = wait_for_world_state(&legacy, Duration::from_secs(2), |_, ws| {
        !ws.is_delta && !ws.obstacles.is_empty() && ws.entities.len() == 2
    })
    .unwrap();
    assert_eq!(legacy_ws.obstacles.len(), 2);

    let (_, wan_kf) = wait_for_world_state(&wan, Duration::from_secs(2), |_, ws| {
        !ws.is_delta && ws.obstacles.is_empty() && ws.entities.len() == 2
    })
    .unwrap();
    send_packet(&wan, server_addr, 3, 1, wan_ep, wan_kf.tick, obstacle_sync_intent(0, vec![]));
    let (_, assembled) =
        collect_obstacle_chunks(&wan, legacy_ws.obstacles_version, Duration::from_secs(2));
    assert_eq!(assembled.len(), 2);

    // Same-address rejoin for legacy preserves entity_id and epoch.
    send_packet(&legacy, server_addr, 4, 1, legacy_ep, 0, join_intent("LegacyCap", &legacy_tok, 0, ""));
    let rejoin_pkt = wait_for_response_packet(&legacy, Duration::from_secs(2)).unwrap();
    let rejoin_resp = assert_envelope_matches_response(&rejoin_pkt);
    assert_eq!(rejoin_resp.status, "resumed");
    assert_eq!(rejoin_resp.entity_id, legacy_eid);
    assert_eq!(rejoin_resp.session_epoch, legacy_ep);

    // Confirm WAN delta arrives after ACK.
    send_packet(&wan, server_addr, 5, 1, wan_ep, wan_kf.tick, move_intent(1.0, 0.0));
    let (_, wan_delta) = wait_for_world_state(&wan, Duration::from_secs(2), |ack, ws| {
        ws.is_delta && ack == 5 && ws.entities.iter().any(|e| e.id == wan_eid)
    })
    .expect("WAN delta snapshot");
    assert!(wan_delta.obstacles.is_empty());

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    // Deterministic canonical hash parity across both capability settings (caps=0 vs both enabled).
    let mut inst_leg = Instance::new(1, 30, 60, 42);
    let mut inst_wan = Instance::new(1, 30, 60, 42);
    inst_leg.load_script(SYNC_SCRIPT).unwrap();
    inst_wan.load_script(SYNC_SCRIPT).unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:41990".parse().unwrap();
    inst_leg.apply_intent_with_seq(addr, 1, join_intent("DetUser", "", 0, ""));
    inst_wan.apply_intent_with_seq(
        addr,
        1,
        join_intent("DetUser", "", CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE, ""),
    );
    assert_eq!(
        inst_leg.drain_pending_responses()[0].2.entity_id,
        inst_wan.drain_pending_responses()[0].2.entity_id
    );
    let ep_wan = inst_wan.get_session(&addr).unwrap().session_epoch;
    for t in 1..=15u64 {
        if t == 3 {
            inst_leg.apply_intent_with_seq(addr, 10, move_intent(1.0, 0.0));
            inst_wan.apply_inbound_packet(InboundClientPacket {
                addr,
                sequence_id: 10,
                timestamp: 100,
                room_id: 1,
                session_epoch: ep_wan,
                ack_snapshot_tick: t - 1,
                request_keyframe: false,
                received_at: Instant::now(),
                intent: move_intent(1.0, 0.0),
            });
        }
        inst_leg.tick(t).unwrap();
        inst_wan.tick(t).unwrap();
        assert_eq!(
            compute_canonical_state_hash(&inst_leg, t),
            compute_canonical_state_hash(&inst_wan, t),
            "canonical hash diverged at tick {t}"
        );
    }
}
