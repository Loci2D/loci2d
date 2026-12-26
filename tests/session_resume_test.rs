use fixed::types::I16F16;
use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ActionIntent, ClientIntent, DisconnectIntent, GamePacket, JoinIntent, MoveIntent,
    ServerPacket, Vector2, WorldState, client_intent, run_server, server_packet,
};
use loci2d::world::instance::{Instance, JoinResult};
use prost::Message;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn recv_packet(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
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

fn wait_for_response_packet(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(pkt) = recv_packet(sock, Duration::from_millis(50))
            && matches!(pkt.payload, Some(server_packet::Payload::Response(_)))
        {
            return Some(pkt);
        }
    }
    None
}

fn assert_response_envelope(
    pkt: &ServerPacket,
) -> &loci2d::network::ServerResponse {
    assert_eq!(pkt.ack_movement_sequence_id, 0);
    let Some(server_packet::Payload::Response(resp)) = pkt.payload.as_ref() else {
        panic!("expected ServerResponse payload");
    };
    assert_eq!(pkt.sequence_id, resp.sequence_id);
    assert_eq!(pkt.room_id, resp.room_id);
    assert_eq!(pkt.session_epoch, resp.session_epoch);
    resp
}

fn wait_for_world_state(sock: &UdpSocket, timeout: Duration) -> Option<WorldState> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(ServerPacket {
            payload: Some(server_packet::Payload::WorldState(ws)),
            ..
        }) = recv_packet(sock, Duration::from_millis(50))
        {
            return Some(ws);
        }
    }
    None
}

#[test]
fn test_session_resume_across_new_udp_socket_and_grace_period() {
    let script = r#"
        function on_init()
            Loci.Commands.set_global("join_count", "0")
            Loci.Commands.set_global("leave_count", "0")
        end

        function on_player_join(entity_id)
            local joins = tonumber(Loci.get_global("join_count")) or 0
            Loci.Commands.set_global("join_count", tostring(joins + 1))
            Loci.Commands.set_property(entity_id, "team", "Blue")
            Loci.Commands.set_property(entity_id, "score", "0")
        end

        function on_player_leave(entity_id)
            local leaves = tonumber(Loci.get_global("leave_count")) or 0
            Loci.Commands.set_global("leave_count", tostring(leaves + 1))
        end

        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
        end

        function on_action(entity_id, ability_id, dir_x, dir_y)
            local score = tonumber(Loci.get_entity_property(entity_id, "score")) or 0
            Loci.Commands.set_property(entity_id, "score", tostring(score + 10))
        end
    "#;

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").expect("bind server"));
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();

    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();

    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 60, 1, 42).with_grace_period_secs(30);
        instance.load_script(script).expect("load script");
        game_loop.start(instance, intent_rx, loop_socket);
    });

    // 1. Client joins over socket 1
    let sock1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let join_pkt = GamePacket {
        sequence_id: 1,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Arthur".to_string(),
                schema_version: 1,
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
    sock1
        .send_to(&join_pkt.encode_to_vec(), server_addr)
        .unwrap();

    let join_pkt_resp = wait_for_response_packet(&sock1, Duration::from_secs(2))
        .expect("must receive join ServerResponse");
    let join_resp = assert_response_envelope(&join_pkt_resp);
    let status = join_resp.status.clone();
    let token = join_resp.session_token.clone();
    let joined_entity_id = join_resp.entity_id;
    assert_eq!(status, "joined");
    assert!(joined_entity_id > 0);
    assert!(!token.is_empty(), "server must issue non-empty session_token");

    // Cast action (+10 score) and move right
    let action_pkt = GamePacket {
        sequence_id: 2,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: None,
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock1
        .send_to(&action_pkt.encode_to_vec(), server_addr)
        .unwrap();

    let move_pkt = GamePacket {
        sequence_id: 3,
        timestamp: 0,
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
    sock1
        .send_to(&move_pkt.encode_to_vec(), server_addr)
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    drop(sock1); // Abrupt drop (no DisconnectIntent)

    // 2. Wait past 1s inactivity timeout so session enters GracePeriod (30s)
    thread::sleep(Duration::from_millis(1200));

    // 3. Client reconnects from brand-new UDP socket on different ephemeral port with saved token
    let sock2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let resume_pkt = GamePacket {
        sequence_id: 4,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Arthur".to_string(),
                schema_version: 1,
                session_token: token.clone(),
                client_capabilities: 0,
                access_token: String::new(),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock2
        .send_to(&resume_pkt.encode_to_vec(), server_addr)
        .unwrap();

    let resume_pkt_resp = wait_for_response_packet(&sock2, Duration::from_secs(2))
        .expect("must receive resume ServerResponse on new socket");
    let resume_resp = assert_response_envelope(&resume_pkt_resp);
    assert_eq!(resume_resp.status, "resumed");
    assert_eq!(resume_resp.entity_id, joined_entity_id);
    assert!(
        resume_resp.session_token == token,
        "resumed session must preserve token"
    );

    let ws = wait_for_world_state(&sock2, Duration::from_secs(2))
        .expect("new socket must receive WorldState snapshots");
    assert_eq!(ws.entities.len(), 1, "must NOT spawn a duplicate clone");
    let ent = &ws.entities[0];
    assert_eq!(ent.id, joined_entity_id);
    assert_eq!(ent.name, "Arthur");
    assert!(
        ent.position.as_ref().unwrap().x_bits > 0,
        "previous avatar position must be preserved"
    );

    let team = ent.properties.iter().find(|p| p.key == "team").unwrap();
    let score = ent.properties.iter().find(|p| p.key == "score").unwrap();
    assert_eq!(team.value, "Blue");
    assert_eq!(score.value, "10");

    let join_count = ws.globals.iter().find(|g| g.key == "join_count").unwrap();
    let leave_count = ws.globals.iter().find(|g| g.key == "leave_count").unwrap();
    assert_eq!(
        join_count.value, "1",
        "on_player_join must NOT re-fire on Session Resume"
    );
    assert_eq!(
        leave_count.value, "0",
        "on_player_leave must NOT fire while inside GracePeriod"
    );

    // 4. Control resumed avatar on sock2
    sock2
        .send_to(&move_pkt.encode_to_vec(), server_addr)
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    let ws2 = wait_for_world_state(&sock2, Duration::from_secs(1)).unwrap();
    assert!(
        ws2.entities[0].position.as_ref().unwrap().x_bits > ent.position.as_ref().unwrap().x_bits
    );

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();
}

#[test]
fn test_session_resume_rebinds_active_session_without_timeout() {
    let mut instance = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
    let addr1: SocketAddr = "127.0.0.1:41001".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:41002".parse().unwrap();

    let res1 = instance
        .handle_join_with_token(addr1, "WiFiPlayer".to_string(), None)
        .unwrap();
    let (id1, tok1) = match res1 {
        JoinResult::Joined {
            entity_id,
            session_token,
        } => (entity_id, session_token),
        _ => panic!("Expected Joined"),
    };
    assert_eq!(id1, 1);
    assert_eq!(instance.sessions.len(), 1);

    // Simulate network switch (Wi-Fi -> 4G) sending token immediately from addr2
    let res2 = instance
        .handle_join_with_token(addr2, "WiFiPlayer".to_string(), Some(tok1.as_str()))
        .unwrap();
    assert_eq!(
        res2,
        JoinResult::Resumed {
            entity_id: 1,
            session_token: tok1.clone(),
        }
    );
    assert_eq!(instance.entities.len(), 1);
    assert_eq!(instance.sessions.len(), 1);
    assert!(!instance.sessions.contains_key(&addr1));
    assert!(instance.sessions.contains_key(&addr2));
    assert_eq!(instance.entity_to_addr.get(&1), Some(&addr2));
}

#[test]
fn test_grace_period_expiry_destroys_entity_and_invalidates_token() {
    let script = r#"
        LEAVE_COUNT = 0
        function on_player_leave(entity_id)
            LEAVE_COUNT = LEAVE_COUNT + 1
        end
    "#;
    let mut instance = Instance::new(1, 30, 0, 42).with_grace_period_secs(1);
    instance.load_script(script).unwrap();
    let addr1: SocketAddr = "127.0.0.1:42001".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:42002".parse().unwrap();

    let res = instance
        .handle_join_with_token(addr1, "Drifter".to_string(), None)
        .unwrap();
    let token = res.session_token().to_string();
    instance.entities.get_mut(&1).unwrap().velocity =
        loci2d::world::fixed_point::DeterministicVector2::new(I16F16::from_num(3), I16F16::ZERO);

    // Tick 1: 0s inactivity timeout -> enters 1s GracePeriod (entity preserved, velocity cleared)
    instance.tick(1).unwrap();
    assert_eq!(instance.sessions.len(), 0);
    assert_eq!(instance.disconnected_sessions.len(), 1);
    assert_eq!(instance.entities.len(), 1);
    assert_eq!(
        instance.get_entity(1).unwrap().velocity,
        loci2d::world::fixed_point::DeterministicVector2::ZERO
    );

    // Wait past 1s grace period and tick again -> expires & cleans up
    thread::sleep(Duration::from_millis(1100));
    instance.tick(2).unwrap();
    assert_eq!(instance.disconnected_sessions.len(), 0);
    assert_eq!(instance.entities.len(), 0);
    assert!(!instance.tokens.contains_key(&token));
    let leaves: i64 = instance
        .script_engine
        .lua()
        .globals()
        .get("LEAVE_COUNT")
        .unwrap();
    assert_eq!(leaves, 1);

    // Attempting to resume with expired token must allocate a fresh entity
    let fresh = instance
        .handle_join_with_token(addr2, "Drifter".to_string(), Some(&token))
        .unwrap();
    assert!(matches!(fresh, JoinResult::Joined { entity_id: 2, .. }));
}

#[test]
fn test_explicit_disconnect_invalidates_session_token() {
    let mut instance = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
    let addr1: SocketAddr = "127.0.0.1:43001".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:43002".parse().unwrap();

    let join_pkt = ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: "Quitter".to_string(),
            schema_version: 1,
            session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
        })),
    };
    instance.apply_intent(addr1, join_pkt);
    let token = instance
        .sessions
        .get(&addr1)
        .unwrap()
        .session_token
        .clone();
    assert!(instance.tokens.contains_key(&token));

    // Explicit disconnect invalidates resume token immediately
    let dc_pkt = ClientIntent {
        intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
            reason: "bye".to_string(),
        })),
    };
    instance.apply_intent(addr1, dc_pkt);
    assert!(!instance.tokens.contains_key(&token));
    assert_eq!(instance.disconnected_sessions.len(), 0);

    // Rejoining with old token starts a fresh session
    let fresh = instance
        .handle_join_with_token(addr2, "Quitter".to_string(), Some(&token))
        .unwrap();
    assert!(matches!(fresh, JoinResult::Joined { entity_id: 2, .. }));
}

#[test]
fn test_b2_01_s3_resume_changed_name_dropped_join_retry_and_post_expiry_fresh_credential() {
    use loci2d::network::InboundClientPacket;

    let make_pkt = |sock: &UdpSocket,
                    seq: u64,
                    room_id: u64,
                    epoch: u32,
                    now: Instant,
                    intent: ClientIntent| InboundClientPacket {
        addr: sock.local_addr().unwrap(),
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: now,
        intent,
    };
    let join_msg = |name: &str, tok: &str| ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: 1,
            session_token: tok.to_string(),
            client_capabilities: 0,
            access_token: String::new(),
        })),
    };

    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut game_loop = GameLoop::new(30);
    let mut inst = Instance::new(2, 30, 5, 42).with_grace_period_secs(10);
    let (tx, rx) = mpsc::channel();
    let mut out_buf = Vec::new();
    let mut t = Instant::now();
    let mut tick = 0u64;

    let sock1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock3 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock4 = UdpSocket::bind("127.0.0.1:0").unwrap();

    // 1. Initial join succeeds; simulate client dropping the first "joined" response.
    tx.send(make_pkt(&sock1, 1, 2, 0, t, join_msg("InitialName", "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let dropped_first_pkt = wait_for_response_packet(&sock1, Duration::from_secs(1)).unwrap();
    let dropped_first = assert_response_envelope(&dropped_first_pkt);
    assert_eq!(dropped_first.status, "joined");
    let admitted_eid = dropped_first.entity_id;
    let admitted_epoch = dropped_first.session_epoch;
    let admitted_tok = dropped_first.session_token.clone();
    assert!(admitted_eid > 0 && admitted_epoch > 0 && !admitted_tok.is_empty());

    // 2. Same-address retry (seq=2) returns "resumed" for the already-admitted session.
    tx.send(make_pkt(&sock1, 2, 2, 0, t, join_msg("InitialName", "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let retry_pkt = wait_for_response_packet(&sock1, Duration::from_secs(1)).unwrap();
    let retry = assert_response_envelope(&retry_pkt);
    assert_eq!(retry.sequence_id, 2);
    assert_eq!(retry.status, "resumed");
    assert_eq!(retry.entity_id, admitted_eid);
    assert_eq!(retry.session_epoch, admitted_epoch);
    assert!(
        retry.session_token == admitted_tok,
        "same-address retry must retain the admitted session credential"
    );

    // 3. Resume with a DIFFERENT requested name on a new socket (active rebind) retains entity and token.
    tx.send(make_pkt(
        &sock2,
        3,
        2,
        0,
        t,
        join_msg("DifferentNameRebind", &admitted_tok),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let rebind_pkt = wait_for_response_packet(&sock2, Duration::from_secs(1)).unwrap();
    let rebind = assert_response_envelope(&rebind_pkt);
    assert_eq!(rebind.status, "resumed");
    assert_eq!(rebind.entity_id, admitted_eid);
    assert_ne!(rebind.session_epoch, admitted_epoch);
    assert!(
        rebind.session_token == admitted_tok,
        "active rebind with different requested name must preserve session token"
    );
    let rebind_epoch = rebind.session_epoch;

    // 4. Advance into grace period, then resume with ANOTHER requested name on sock3.
    t += Duration::from_secs(6);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.disconnected_sessions.contains_key(&admitted_eid));

    tx.send(make_pkt(
        &sock3,
        4,
        2,
        0,
        t,
        join_msg("DifferentNameGrace", &admitted_tok),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let grace_pkt = wait_for_response_packet(&sock3, Duration::from_secs(1)).unwrap();
    let grace = assert_response_envelope(&grace_pkt);
    assert_eq!(grace.status, "resumed");
    assert_eq!(grace.entity_id, admitted_eid);
    assert_ne!(grace.session_epoch, rebind_epoch);
    assert!(
        grace.session_token == admitted_tok,
        "grace resume with different requested name must preserve session token"
    );
    let ws = wait_for_world_state(&sock3, Duration::from_secs(1)).unwrap();
    assert_eq!(ws.entities.len(), 1);
    assert_eq!(ws.entities[0].id, admitted_eid);

    // 5. Expire session completely (first sweep enters grace, second sweep expires grace).
    t += Duration::from_secs(6);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.disconnected_sessions.contains_key(&admitted_eid));
    t += Duration::from_secs(11);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.entities.is_empty());

    tx.send(make_pkt(
        &sock4,
        5,
        2,
        0,
        t,
        join_msg("InitialName", &admitted_tok),
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    let fresh_pkt = wait_for_response_packet(&sock4, Duration::from_secs(1)).unwrap();
    let fresh = assert_response_envelope(&fresh_pkt);
    assert_eq!(fresh.status, "joined");
    assert!(fresh.entity_id > 0);
    assert_ne!(fresh.entity_id, admitted_eid);
    assert_ne!(fresh.session_epoch, grace.session_epoch);
    assert!(!fresh.session_token.is_empty());
    assert!(
        fresh.session_token != admitted_tok,
        "fresh admission after expiry must issue a new opaque credential"
    );
}

#[test]
fn test_b2_01_s5_full_lifecycle_table_expiry_failures_and_disconnect() {
    use loci2d::network::InboundClientPacket;

    let make_pkt = |sock: &UdpSocket,
                    seq: u64,
                    room_id: u64,
                    epoch: u32,
                    now: Instant,
                    intent: ClientIntent| InboundClientPacket {
        addr: sock.local_addr().unwrap(),
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at: now,
        intent,
    };
    let join_msg = |name: &str, tok: &str, access: &str| ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: 1,
            session_token: tok.to_string(),
            client_capabilities: 0,
            access_token: access.to_string(),
        })),
    };
    let move_msg = |dx: f32| ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: (dx * 65536.0) as i32,
                y_bits: 0,
            }),
        })),
    };
    let wait_ws_with_ack = |sock: &UdpSocket, expected_ack: u64| -> WorldState {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Some(pkt) = recv_packet(sock, Duration::from_millis(50))
                && pkt.ack_movement_sequence_id == expected_ack
                && let Some(server_packet::Payload::WorldState(ws)) = pkt.payload
            {
                return ws;
            }
        }
        panic!("timed out waiting for WorldState with ack_movement_sequence_id={expected_ack}");
    };

    // Part A: Full lifecycle table on an open room.
    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut game_loop = GameLoop::new(30);
    let mut inst = Instance::new(3, 30, 5, 42).with_grace_period_secs(10);
    let (tx, rx) = mpsc::channel();
    let mut out_buf = Vec::new();
    let mut t = Instant::now();
    let mut tick = 0u64;

    let sock1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock3 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock4 = UdpSocket::bind("127.0.0.1:0").unwrap();

    // 1. Fresh join.
    tx.send(make_pkt(&sock1, 1, 3, 0, t, join_msg("Hero", "", "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let r1_pkt = wait_for_response_packet(&sock1, Duration::from_secs(1)).unwrap();
    let r1 = assert_response_envelope(&r1_pkt);
    assert_eq!(r1.status, "joined");
    let eid1 = r1.entity_id;
    let ep1 = r1.session_epoch;
    let tok1 = r1.session_token.clone();
    assert!(eid1 > 0 && ep1 > 0);
    let _ = wait_ws_with_ack(&sock1, 0);

    // Advance movement sequence to 25.
    tx.send(make_pkt(&sock1, 25, 3, ep1, t, move_msg(1.0)))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let _ = wait_ws_with_ack(&sock1, 25);

    // 2. Active same-address rejoin WITH rename: preserves entity_id, epoch, and movement ACK.
    tx.send(make_pkt(&sock1, 26, 3, ep1, t, join_msg("HeroRenamed", "", "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let r2_pkt = wait_for_response_packet(&sock1, Duration::from_secs(1)).unwrap();
    let r2 = assert_response_envelope(&r2_pkt);
    assert_eq!(r2.status, "resumed");
    assert_eq!(r2.entity_id, eid1);
    assert_eq!(r2.session_epoch, ep1);
    let ws_rejoin = wait_ws_with_ack(&sock1, 25);
    assert_eq!(ws_rejoin.entities[0].name, "HeroRenamed");

    // 3. Active rebind to free address: preserves entity_id, rotates epoch, resets movement ACK.
    tx.send(make_pkt(&sock2, 27, 3, 0, t, join_msg("HeroRenamed", &tok1, "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let r3_pkt = wait_for_response_packet(&sock2, Duration::from_secs(1)).unwrap();
    let r3 = assert_response_envelope(&r3_pkt);
    assert_eq!(r3.status, "resumed");
    assert_eq!(r3.entity_id, eid1);
    let ep2 = r3.session_epoch;
    assert_ne!(ep2, ep1);
    let _ = wait_ws_with_ack(&sock2, 0);

    // Advance movement sequence to 40 on sock2.
    tx.send(make_pkt(&sock2, 40, 3, ep2, t, move_msg(-1.0)))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let _ = wait_ws_with_ack(&sock2, 40);

    // 4. Grace resume: preserves entity_id, rotates epoch, resets movement ACK.
    t += Duration::from_secs(6);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.disconnected_sessions.contains_key(&eid1));

    tx.send(make_pkt(&sock3, 41, 3, 0, t, join_msg("HeroRenamed", &tok1, "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let r4_pkt = wait_for_response_packet(&sock3, Duration::from_secs(1)).unwrap();
    let r4 = assert_response_envelope(&r4_pkt);
    assert_eq!(r4.status, "resumed");
    assert_eq!(r4.entity_id, eid1);
    let ep3 = r4.session_epoch;
    assert_ne!(ep3, ep2);
    let _ = wait_ws_with_ack(&sock3, 0);

    // 5. Explicit disconnect invalidates session immediately; subsequent join with old token is fresh.
    tx.send(make_pkt(
        &sock3,
        42,
        3,
        ep3,
        t,
        ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                reason: "done".to_string(),
            })),
        },
    ))
    .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.sessions.is_empty());
    assert!(inst.disconnected_sessions.is_empty());

    tx.send(make_pkt(&sock3, 43, 3, 0, t, join_msg("HeroAgain", &tok1, "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    let r5_pkt = wait_for_response_packet(&sock3, Duration::from_secs(1)).unwrap();
    let r5 = assert_response_envelope(&r5_pkt);
    assert_eq!(r5.status, "joined");
    let eid2 = r5.entity_id;
    let ep4 = r5.session_epoch;
    let tok2 = r5.session_token.clone();
    assert_ne!(eid2, eid1);
    assert_ne!(ep4, ep3);
    assert!(tok2 != tok1, "post-disconnect join must allocate a new token");

    // 6. Expiry -> successful fresh admission (first sweep enters grace, second expires grace).
    t += Duration::from_secs(6);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.disconnected_sessions.contains_key(&eid2));
    t += Duration::from_secs(11);
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    tick += 1;
    assert!(inst.entities.is_empty());
    tx.send(make_pkt(&sock4, 44, 3, 0, t, join_msg("HeroFresh", &tok2, "")))
        .unwrap();
    game_loop
        .step_single_tick_at(&mut inst, &rx, &server_sock, tick, t, t, &mut out_buf)
        .unwrap();
    let r6_pkt = wait_for_response_packet(&sock4, Duration::from_secs(1)).unwrap();
    let r6 = assert_response_envelope(&r6_pkt);
    assert_eq!(r6.status, "joined");
    assert_ne!(r6.entity_id, eid2);
    assert_ne!(r6.session_epoch, ep4);
    assert!(
        r6.session_token != tok2,
        "post-expiry fresh join must allocate a new token"
    );

    // Part B: Expired session followed by admission failure (missing invite and full room).
    let srv_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut gl_b = GameLoop::new(30);
    let mut inst_b = Instance::new(4, 30, 5, 42)
        .with_grace_period_secs(10)
        .try_with_access_token("synthetic_s5_invite")
        .unwrap()
        .try_with_max_players(1)
        .unwrap();
    let (tx_b, rx_b) = mpsc::channel();
    let mut buf_b = Vec::new();
    let mut tb = Instant::now();
    let mut tick_b = 0u64;

    let sb1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sb2 = UdpSocket::bind("127.0.0.1:0").unwrap();

    tx_b.send(make_pkt(
        &sb1,
        1,
        4,
        0,
        tb,
        join_msg("Alpha", "", "synthetic_s5_invite"),
    ))
    .unwrap();
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    tick_b += 1;
    let alpha_pkt = wait_for_response_packet(&sb1, Duration::from_secs(1)).unwrap();
    let alpha_resp = assert_response_envelope(&alpha_pkt);
    let alpha_tok = alpha_resp.session_token.clone();

    // Expire Alpha completely (first sweep enters grace, second expires grace).
    tb += Duration::from_secs(6);
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    tick_b += 1;
    assert_eq!(inst_b.disconnected_sessions.len(), 1);
    tb += Duration::from_secs(11);
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    tick_b += 1;
    assert!(inst_b.entities.is_empty());

    // B1: Expired token without invite MUST fail with Unbound (0/0), entity_id=0, empty token.
    tx_b.send(make_pkt(&sb1, 2, 4, 0, tb, join_msg("Alpha", &alpha_tok, "")))
        .unwrap();
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    tick_b += 1;
    let no_inv_pkt = wait_for_response_packet(&sb1, Duration::from_secs(1)).unwrap();
    let no_inv = assert_response_envelope(&no_inv_pkt);
    assert!(no_inv.status.starts_with("rejected:"));
    assert_eq!(no_inv.room_id, 0);
    assert_eq!(no_inv.session_epoch, 0);
    assert_eq!(no_inv.entity_id, 0);
    assert!(no_inv.session_token.is_empty());

    // B2: Occupy the sole slot with Beta, then retry expired token WITH valid invite -> RoomFull.
    tx_b.send(make_pkt(
        &sb2,
        3,
        4,
        0,
        tb,
        join_msg("Beta", "", "synthetic_s5_invite"),
    ))
    .unwrap();
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    tick_b += 1;
    let beta_pkt = wait_for_response_packet(&sb2, Duration::from_secs(1)).unwrap();
    let beta_resp = assert_response_envelope(&beta_pkt);
    assert_eq!(beta_resp.status, "joined");

    tx_b.send(make_pkt(
        &sb1,
        4,
        4,
        0,
        tb,
        join_msg("Alpha", &alpha_tok, "synthetic_s5_invite"),
    ))
    .unwrap();
    gl_b.step_single_tick_at(&mut inst_b, &rx_b, &srv_b, tick_b, tb, tb, &mut buf_b)
        .unwrap();
    let full_pkt = wait_for_response_packet(&sb1, Duration::from_secs(1)).unwrap();
    let full = assert_response_envelope(&full_pkt);
    assert!(full.status.starts_with("rejected:"));
    assert_eq!(full.room_id, 0);
    assert_eq!(full.session_epoch, 0);
    assert_eq!(full.entity_id, 0);
    assert!(full.session_token.is_empty());
}
