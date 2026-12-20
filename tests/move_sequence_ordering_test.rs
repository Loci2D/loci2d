use fixed::types::I16F16;
use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ActionIntent, ClientIntent, GamePacket, JoinIntent, MoveIntent, MoveToPositionIntent,
    PingIntent, ServerPacket, ServerResponse, client_intent, run_server, server_packet,
};
use loci2d::replay::player::ReplayPlayer;
use loci2d::replay::recorder::ReplayRecorder;
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use prost::Message;
use sha2::{Digest, Sha256};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn addr(port: u16) -> SocketAddr {
    format!("127.0.0.1:{}", port).parse().unwrap()
}

fn join_pkt(name: &str, token: &str) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: token.to_string(),
                client_capabilities: 0,
                access_token: String::new(),
        })),
    }
}

fn move_pkt(dx: f32, dy: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(DeterministicVector2::from_f32(dx, dy).to_proto()),
        })),
    }
}

fn moveto_pkt(tx: f32, ty: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(DeterministicVector2::from_f32(tx, ty).to_proto()),
        })),
    }
}

fn action_pkt(ability_id: u32, dx: f32, dy: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Action(ActionIntent {
            ability_id,
            target_direction: Some(DeterministicVector2::from_f32(dx, dy).to_proto()),
        })),
    }
}

fn ping_pkt() -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
    }
}

fn recv_server_packet(sock: &UdpSocket, timeout: Duration) -> Option<(ServerPacket, usize)> {
    let orig = sock.read_timeout().ok().flatten();
    sock.set_read_timeout(Some(timeout)).ok()?;
    let mut buf = [0u8; 65535];
    let res = match sock.recv_from(&mut buf) {
        Ok((n, _)) => ServerPacket::decode(&buf[..n]).ok().map(|pkt| (pkt, n)),
        Err(_) => None,
    };
    let _ = sock.set_read_timeout(orig);
    res
}

fn wait_for_response(sock: &UdpSocket, timeout: Duration) -> Option<(u64, ServerResponse)> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some((
            ServerPacket {
                sequence_id,
                payload: Some(server_packet::Payload::Response(resp)),
                ..
            },
            _,
        )) = recv_server_packet(sock, Duration::from_millis(50))
        {
            return Some((sequence_id, resp));
        }
    }
    None
}

#[test]
fn test_move_intent_drops_stale_and_duplicate_sequence_ids() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            local count = tonumber(Loci.get_global("move_count") or "0") + 1
            Loci.Commands.set_global("move_count", tostring(count))
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10001);
    assert!(matches!(
        instance.apply_intent_with_seq(client, 1, join_pkt("Alice", "")),
        ApplyIntentResult::Ok(Some(_))
    ));
    let eid = instance.get_session(&client).unwrap().entity_id;

    // 1. Valid Move(1, 0) with seq=10
    assert!(matches!(
        instance.apply_intent_with_seq(client, 10, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity.x, I16F16::from_num(3));

    // 2. Valid Stop Move(0, 0) with seq=11
    assert!(matches!(
        instance.apply_intent_with_seq(client, 11, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);

    // 3. Delayed Move(1, 0) with seq=10 must be dropped
    assert!(matches!(
        instance.apply_intent_with_seq(client, 10, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    // 4. Duplicate Stop Move(0, 0) with seq=11 must be dropped
    assert!(matches!(
        instance.apply_intent_with_seq(client, 11, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    // 5. Much older Move(-1, 0) with seq=5 must be dropped
    assert!(matches!(
        instance.apply_intent_with_seq(client, 5, move_pkt(-1.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));

    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);
    assert_eq!(
        instance.globals.get("move_count").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(11)
    );
    let diag = instance.network_diagnostics();
    assert_eq!(diag.movement_intents_received, 5);
    assert_eq!(diag.stale_movement_dropped, 2);
    assert_eq!(diag.duplicate_movement_dropped, 1);
}

#[test]
fn test_non_movement_intents_do_not_advance_last_movement_sequence_id() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10002);
    assert!(matches!(
        instance.apply_intent_with_seq(client, 1, join_pkt("Bob", "")),
        ApplyIntentResult::Ok(Some(_))
    ));
    let eid = instance.get_session(&client).unwrap().entity_id;

    assert!(matches!(
        instance.apply_intent_with_seq(client, 10, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity.x, I16F16::from_num(3));

    // Interleaved higher-sequence Ping and Action must NOT advance last_movement_sequence_id
    assert!(matches!(
        instance.apply_intent_with_seq(client, 15, ping_pkt()),
        ApplyIntentResult::Ok(None)
    ));
    assert!(matches!(
        instance.apply_intent_with_seq(client, 16, action_pkt(1, 1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(10)
    );

    // Move(0, 0) at seq=11 (< 16, > 10) MUST still be accepted
    assert!(matches!(
        instance.apply_intent_with_seq(client, 11, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(11)
    );
}

#[test]
fn test_delayed_move_does_not_cancel_newer_move_to_pos() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
        function on_nav_intent(entity_id, tx, ty)
            Loci.Commands.set_navigation_target(entity_id, { x = tx, y = ty })
            Loci.Commands.set_move_speed(entity_id, 3.0)
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10010);
    instance.apply_intent_with_seq(client, 1, join_pkt("NavA", ""));
    let eid = instance.get_session(&client).unwrap().entity_id;

    // 1. Move(1, 0, seq=10)
    assert!(matches!(
        instance.apply_intent_with_seq(client, 10, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    // 2. MoveToPos(50, 0, seq=12) starts destination steering
    assert!(matches!(
        instance.apply_intent_with_seq(client, 12, moveto_pkt(50.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(12)
    );
    assert_eq!(
        instance.entities[&eid]
            .navigation
            .as_ref()
            .and_then(|n| n.target),
        Some(DeterministicVector2::from_f32(50.0, 0.0))
    );

    // 3. Delayed Move(0, 0, seq=11) must be dropped and MUST NOT clear navigation target
    assert!(matches!(
        instance.apply_intent_with_seq(client, 11, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    assert_eq!(instance.network_diagnostics().stale_movement_dropped, 1);
    assert_eq!(
        instance.entities[&eid]
            .navigation
            .as_ref()
            .and_then(|n| n.target),
        Some(DeterministicVector2::from_f32(50.0, 0.0))
    );

    instance.tick(1).unwrap();
    assert!(instance.entities[&eid].velocity.x > I16F16::ZERO);
    assert!(instance.entities[&eid].position.x > I16F16::ZERO);
}

#[test]
fn test_delayed_move_to_pos_does_not_override_newer_stop() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
        function on_nav_intent(entity_id, tx, ty)
            Loci.Commands.set_navigation_target(entity_id, { x = tx, y = ty })
            Loci.Commands.set_move_speed(entity_id, 3.0)
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10011);
    instance.apply_intent_with_seq(client, 1, join_pkt("NavB", ""));
    let eid = instance.get_session(&client).unwrap().entity_id;

    // 1. MoveToPos(50, 0, seq=20) starts navigation
    assert!(matches!(
        instance.apply_intent_with_seq(client, 20, moveto_pkt(50.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert!(
        instance.entities[&eid]
            .navigation
            .as_ref()
            .and_then(|n| n.target)
            .is_some()
    );

    // 2. Move(0, 0, seq=22) stops player and clears navigation
    assert!(matches!(
        instance.apply_intent_with_seq(client, 22, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance.entities[&eid]
            .navigation
            .as_ref()
            .and_then(|n| n.target),
        None
    );
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);
    let stopped_pos = instance.entities[&eid].position;

    // 3. Delayed MoveToPos(50, 0, seq=21) must be dropped and MUST NOT restart navigation
    assert!(matches!(
        instance.apply_intent_with_seq(client, 21, moveto_pkt(50.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    assert_eq!(instance.network_diagnostics().stale_movement_dropped, 1);
    assert_eq!(
        instance.entities[&eid]
            .navigation
            .as_ref()
            .and_then(|n| n.target),
        None
    );
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);

    instance.tick(1).unwrap();
    assert_eq!(instance.entities[&eid].position, stopped_pos);
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);
}

#[test]
fn test_rejected_move_still_advances_last_movement_sequence_id() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            if Loci.get_global("stunned") == "true" then
                return false, "Stunned"
            end
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10003);
    assert!(matches!(
        instance.apply_intent_with_seq(client, 1, join_pkt("Carol", "")),
        ApplyIntentResult::Ok(Some(_))
    ));
    let eid = instance.get_session(&client).unwrap().entity_id;

    instance
        .globals
        .insert("stunned".to_string(), "true".to_string());
    assert!(matches!(
        instance.apply_intent_with_seq(client, 20, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Rejected { .. }
    ));
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(20)
    );

    // Clear stun and verify older delayed seq=19 is dropped
    instance
        .globals
        .insert("stunned".to_string(), "false".to_string());
    assert!(matches!(
        instance.apply_intent_with_seq(client, 19, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    assert_eq!(instance.entities[&eid].velocity, DeterministicVector2::ZERO);

    // Newer seq=21 is accepted
    assert!(matches!(
        instance.apply_intent_with_seq(client, 21, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity.x, I16F16::from_num(3));
}

#[test]
fn test_unsequenced_move_zero_bypasses_and_preserves_last_movement_sequence_id() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let client = addr(10004);
    instance.apply_intent_with_seq(client, 1, join_pkt("Dave", ""));
    let eid = instance.get_session(&client).unwrap().entity_id;

    assert!(matches!(
        instance.apply_intent_with_seq(client, 10, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(10)
    );

    // Unsequenced apply_intent (sequence_id = 0) must bypass filter and preserve Some(10)
    assert!(matches!(
        instance.apply_intent(client, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert!(matches!(
        instance.apply_intent(client, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(instance.entities[&eid].velocity.x, I16F16::from_num(3));
    assert_eq!(
        instance
            .get_session(&client)
            .unwrap()
            .last_movement_sequence_id,
        Some(10)
    );

    // Stale sequenced move seq=9 is still dropped
    assert!(matches!(
        instance.apply_intent_with_seq(client, 9, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
    assert_eq!(instance.entities[&eid].velocity.x, I16F16::from_num(3));
}

#[test]
fn test_grace_period_resume_resets_last_movement_sequence_id() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    // client_timeout_secs = 0 so sweep_timeouts_for_loop immediately moves active session into grace period
    let mut instance = Instance::new(1, 30, 0, 42).with_grace_period_secs(30);
    instance.load_script(script).unwrap();

    let old_addr = addr(10005);
    instance.apply_intent_with_seq(old_addr, 1, join_pkt("Eve", ""));
    let token = instance
        .get_session(&old_addr)
        .unwrap()
        .session_token
        .clone();

    assert!(matches!(
        instance.apply_intent_with_seq(old_addr, 50, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&old_addr)
            .unwrap()
            .last_movement_sequence_id,
        Some(50)
    );

    instance.sweep_timeouts_for_loop().unwrap();
    assert!(instance.get_session(&old_addr).is_none());
    assert_eq!(instance.disconnected_sessions.len(), 1);

    // Restarted client resumes via session_token from new socket with seq=1
    let new_addr = addr(10006);
    assert!(matches!(
        instance.apply_intent_with_seq(new_addr, 1, join_pkt("Eve", &token)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&new_addr)
            .unwrap()
            .last_movement_sequence_id,
        None
    );

    assert!(matches!(
        instance.apply_intent_with_seq(new_addr, 1, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&new_addr)
            .unwrap()
            .last_movement_sequence_id,
        Some(1)
    );
}

#[test]
fn test_active_rebind_resets_but_same_addr_rejoin_preserves_last_movement_sequence_id() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let mut instance = Instance::new(1, 30, 60, 42);
    instance.load_script(script).unwrap();

    let addr1 = addr(10007);
    instance.apply_intent_with_seq(addr1, 1, join_pkt("Frank", ""));
    let token = instance.get_session(&addr1).unwrap().session_token.clone();

    assert!(matches!(
        instance.apply_intent_with_seq(addr1, 50, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&addr1)
            .unwrap()
            .last_movement_sequence_id,
        Some(50)
    );

    // Duplicate Join WITH token from same addr1 must preserve last_movement_sequence_id
    instance.apply_intent_with_seq(addr1, 2, join_pkt("Frank", &token));
    assert_eq!(
        instance
            .get_session(&addr1)
            .unwrap()
            .last_movement_sequence_id,
        Some(50)
    );

    // Same-addr re-join WITHOUT token must preserve last_movement_sequence_id
    instance.apply_intent_with_seq(addr1, 3, join_pkt("Frank", ""));
    assert_eq!(
        instance
            .get_session(&addr1)
            .unwrap()
            .last_movement_sequence_id,
        Some(50)
    );

    // Stale move seq=49 from addr1 is still dropped
    assert!(matches!(
        instance.apply_intent_with_seq(addr1, 49, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));

    // Rebind active session to new SocketAddr addr2 WITH token must reset last_movement_sequence_id
    let addr2 = addr(10008);
    instance.apply_intent_with_seq(addr2, 1, join_pkt("Frank", &token));
    assert_eq!(
        instance
            .get_session(&addr2)
            .unwrap()
            .last_movement_sequence_id,
        None
    );

    // Fresh seq=1 from addr2 is accepted
    assert!(matches!(
        instance.apply_intent_with_seq(addr2, 1, move_pkt(1.0, 0.0)),
        ApplyIntentResult::Ok(Some(_))
    ));
    assert_eq!(
        instance
            .get_session(&addr2)
            .unwrap()
            .last_movement_sequence_id,
        Some(1)
    );

    // Stale packet from old addr1 is ignored (no active session at addr1)
    assert!(matches!(
        instance.apply_intent_with_seq(addr1, 99, move_pkt(0.0, 0.0)),
        ApplyIntentResult::Ok(None)
    ));
}

#[test]
fn test_replay_determinism_preserved_when_stale_moves_dropped() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            local count = tonumber(Loci.get_global("moves") or "0") + 1
            Loci.Commands.set_global("moves", tostring(count))
            Loci.Commands.set_velocity(entity_id, { x = dx * 4.0, y = dy * 4.0 })
            return true
        end
    "#;

    let mut hasher = Sha256::new();
    hasher.update(script.as_bytes());
    let script_hash = format!("{:x}", hasher.finalize());

    let mut author = Instance::new(1, 30, 60, 42);
    author.load_script(script).unwrap();
    let mut recorder =
        ReplayRecorder::new(1, 30, 42, "seq_test".to_string(), 10, script_hash, script.to_string());

    let client = addr(10009);
    let mut dropped_count = 0usize;

    for tick in 1..=30u64 {
        let mut tick_entries = Vec::new();
        let mut apply_and_record = |seq: u64, intent: ClientIntent| {
            if let ApplyIntentResult::Ok(Some(entry)) =
                author.apply_intent_with_seq(client, seq, intent)
            {
                tick_entries.push(entry);
            } else {
                dropped_count += 1;
            }
        };

        match tick {
            1 => apply_and_record(1, join_pkt("Alice", "")),
            2 => apply_and_record(10, move_pkt(1.0, 0.0)),
            3 => {
                apply_and_record(11, move_pkt(0.0, 0.0));
                // Delayed stale MoveIntent arriving in same tick after stop
                apply_and_record(10, move_pkt(1.0, 0.0));
                apply_and_record(8, move_pkt(-1.0, 0.0));
            }
            10 => apply_and_record(12, move_pkt(0.0, 1.0)),
            12 => {
                apply_and_record(11, move_pkt(1.0, 0.0)); // stale
                apply_and_record(13, move_pkt(0.0, 0.0));
            }
            _ => {}
        }

        recorder.record_tick(tick, tick_entries);
        author.tick(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &author);
    }

    assert_eq!(dropped_count, 3);
    assert_eq!(author.globals.get("moves").map(String::as_str), Some("4"));

    let bytes = recorder.to_bytes().unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    let replay_path = temp_dir.path().join("stale_move_filter.loci");
    std::fs::write(&replay_path, &bytes).unwrap();

    let mut player = ReplayPlayer::load_from_file(&replay_path).unwrap();
    let mut verify_instance = Instance::new(1, 30, 60, 42);
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("replay must match live instance bit-exactly");
    assert_eq!(report.total_ticks, 30);
    assert_eq!(
        verify_instance.globals.get("moves").map(String::as_str),
        Some("4")
    );
}

#[test]
fn test_udp_live_reordered_move_does_not_overwrite_stop() {
    let script = r#"
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 3.0, y = dy * 3.0 })
            return true
        end
    "#;

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").expect("bind UDP"));
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();

    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let (diag_tx, diag_rx) = mpsc::channel();
    let mut game_loop = GameLoop::new(60);
    let running = game_loop.running_handle();
    let loop_socket = Arc::clone(&socket);
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 60, 10, 42);
        instance.load_script(script).unwrap();
        diag_tx.send(instance.network_diagnostics_handle()).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });
    let diag = diag_rx.recv().unwrap();

    let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send_seq = |seq: u64, intent: ClientIntent| {
        let pkt = GamePacket {
            sequence_id: seq,
            timestamp: seq,
            intent: Some(intent),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        };
        client_sock
            .send_to(&pkt.encode_to_vec(), server_addr)
            .unwrap();
    };

    // 1. Confirm Join
    send_seq(1, join_pkt("Alice", ""));
    let (_, resp) = wait_for_response(&client_sock, Duration::from_secs(2)).expect("join ack");
    assert_eq!(resp.status, "joined");

    // 2. Send Move(1, 0, seq=2) and observe non-zero authoritative velocity
    send_seq(2, move_pkt(1.0, 0.0));
    let mut started_moving = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((
            ServerPacket {
                payload: Some(server_packet::Payload::WorldState(ws)),
                ..
            },
            _,
        )) = recv_server_packet(&client_sock, Duration::from_millis(50))
            && let Some(ent) = ws.entities.first()
            && let Some(vel) = &ent.velocity
            && vel.x_bits > 0
        {
            started_moving = true;
            break;
        }
    }
    assert!(
        started_moving,
        "entity must reach non-zero velocity after Move(1, 0, seq=2)"
    );

    // 3. Send Stop Move(0, 0, seq=4) and confirm rest position/tick
    send_seq(4, move_pkt(0.0, 0.0));
    let mut stop_snapshot: Option<(u64, i32, i32)> = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((
            ServerPacket {
                payload: Some(server_packet::Payload::WorldState(ws)),
                ..
            },
            _,
        )) = recv_server_packet(&client_sock, Duration::from_millis(50))
            && let Some(ent) = ws.entities.first()
            && let Some(vel) = &ent.velocity
            && vel.x_bits == 0
            && vel.y_bits == 0
        {
            let pos = ent.position.as_ref().expect("entity position");
            stop_snapshot = Some((ws.tick, pos.x_bits, pos.y_bits));
            break;
        }
    }
    let (stop_tick, stop_x, stop_y) =
        stop_snapshot.expect("entity must reach rest after Move(0, 0, seq=4)");

    // 4. Send delayed stale Move(1, 0, seq=3) and verify server dropped it and kept rest across >= 6 ticks
    send_seq(3, move_pkt(1.0, 0.0));
    let mut post_stop_ticks_observed = 0u32;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((
            ServerPacket {
                payload: Some(server_packet::Payload::WorldState(ws)),
                ..
            },
            _,
        )) = recv_server_packet(&client_sock, Duration::from_millis(50))
            && ws.tick > stop_tick
            && let Some(ent) = ws.entities.first()
        {
            let vel = ent.velocity.as_ref().expect("velocity");
            let pos = ent.position.as_ref().expect("position");
            assert_eq!(
                (vel.x_bits, vel.y_bits),
                (0, 0),
                "velocity changed after stale seq=3 at tick {}",
                ws.tick
            );
            assert_eq!(
                (pos.x_bits, pos.y_bits),
                (stop_x, stop_y),
                "position drifted after stale seq=3 at tick {}",
                ws.tick
            );
            post_stop_ticks_observed += 1;
            if diag.snapshot().stale_movement_dropped >= 1 && ws.tick >= stop_tick + 6 {
                break;
            }
        }
    }

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    let final_diag = diag.snapshot();
    assert!(
        post_stop_ticks_observed >= 6,
        "expected >= 6 post-stop ticks, observed {}",
        post_stop_ticks_observed
    );
    assert_eq!(final_diag.stale_movement_dropped, 1);
    assert_eq!(final_diag.duplicate_movement_dropped, 0);
}

#[cfg(target_os = "linux")]
fn read_process_rss_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn read_process_rss_mb() -> Option<f64> {
    None
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
#[ignore]
fn measure_30hz_6p_udp_tick_stability_and_replay() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let template_main = manifest_dir.join("examples/lua-template/main.lua");
    let replay_path = std::env::temp_dir().join(format!(
        "loci2d_6p_30hz_bench_{}.loci",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&replay_path);

    let mut probe_instance = Instance::new(1, 30, 60, 42);
    probe_instance
        .load_script_from_file(&template_main)
        .expect("load examples/lua-template/main.lua");
    let script_hash = probe_instance.script_hash.clone();
    let script_payload = probe_instance.script_payload.clone();

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").expect("bind 127.0.0.1:0"));
    let server_addr = socket.local_addr().unwrap();
    let (intent_tx, intent_rx) = mpsc::channel();

    let net_socket = Arc::clone(&socket);
    thread::spawn(move || run_server(net_socket, intent_tx));

    let mut game_loop = GameLoop::new(30);
    game_loop.enable_recording(
        1,
        42,
        "lua_template".to_string(),
        60,
        replay_path.to_string_lossy().into_owned(),
        script_hash,
        script_payload.clone(),
    );
    let running = game_loop.running_handle();

    let (diag_tx, diag_rx) = mpsc::channel();
    let loop_socket = Arc::clone(&socket);
    let loop_payload = script_payload;
    let loop_handle = thread::spawn(move || {
        let mut live_instance = Instance::new(1, 30, 60, 42);
        live_instance.load_script(&loop_payload).unwrap();
        diag_tx
            .send(live_instance.network_diagnostics_handle())
            .unwrap();
        game_loop.start(live_instance, intent_rx, loop_socket);
    });
    let diag = diag_rx.recv().unwrap();

    let mut clients = Vec::with_capacity(6);
    let mut seqs = [0u64; 6];
    let mut join_rtts_ms = Vec::with_capacity(6);

    for (i, seq) in seqs.iter_mut().enumerate() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_nonblocking(true).unwrap();
        *seq += 1;
        let t0 = Instant::now();
        let pkt = GamePacket {
            sequence_id: *seq,
            timestamp: 0,
            intent: Some(join_pkt(&format!("Player_{}", i + 1), "")),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        };
        sock.send_to(&pkt.encode_to_vec(), server_addr).unwrap();

        let mut acked = false;
        while t0.elapsed() < Duration::from_secs(2) {
            let mut buf = [0u8; 65535];
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Ok(ServerPacket {
                        payload: Some(server_packet::Payload::Response(resp)),
                        ..
                    }) = ServerPacket::decode(&buf[..n])
                        && resp.status == "joined"
                    {
                        join_rtts_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                        acked = true;
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("UDP recv error: {}", e),
            }
        }
        assert!(acked, "Client {} join timed out", i + 1);
        clients.push(sock);
    }

    // Warm-up and drain queued connection-phase snapshots before starting the 15s window
    thread::sleep(Duration::from_millis(150));
    let mut warmup_last_tick = 0u64;
    let mut buf = [0u8; 65535];
    for (idx, sock) in clients.iter().enumerate() {
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if idx == 0
                        && let Ok(ServerPacket {
                            payload: Some(server_packet::Payload::WorldState(ws)),
                            ..
                        }) = ServerPacket::decode(&buf[..n])
                    {
                        warmup_last_tick = warmup_last_tick.max(ws.tick);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("UDP warm-up drain error: {}", e),
            }
        }
    }

    let duration = Duration::from_secs(15);
    let start = Instant::now();
    let mut last_send = Instant::now();
    let mut step = 0u64;
    let mut total_moves_sent = 0u64;
    let mut stale_moves_sent = 0u64;

    let mut snap_times: Vec<Instant> = Vec::with_capacity(512);
    let mut snap_sizes: Vec<usize> = Vec::with_capacity(512);
    let mut first_measured_tick: Option<u64> = None;
    let mut last_measured_tick: Option<u64> = None;
    let mut missed_ticks = 0u64;
    let mut tick_gap_events = 0u64;

    while start.elapsed() < duration {
        // Drain all 6 sockets and record snapshot arrival timings on client 0
        for (idx, sock) in clients.iter().enumerate() {
            loop {
                match sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        if idx == 0
                            && let Ok(ServerPacket {
                                payload: Some(server_packet::Payload::WorldState(ws)),
                                ..
                            }) = ServerPacket::decode(&buf[..n])
                            && ws.tick > warmup_last_tick
                        {
                            if let Some(prev) = last_measured_tick {
                                if ws.tick > prev + 1 {
                                    missed_ticks += ws.tick - prev - 1;
                                    tick_gap_events += 1;
                                }
                            } else {
                                first_measured_tick = Some(ws.tick);
                            }
                            last_measured_tick = Some(ws.tick);
                            snap_times.push(Instant::now());
                            snap_sizes.push(n);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("UDP recv error: {}", e),
                }
            }
        }

        if last_send.elapsed() >= Duration::from_millis(100) {
            last_send = Instant::now();
            step += 1;
            for (i, sock) in clients.iter().enumerate() {
                seqs[i] += 1;
                let angle = ((step * 23 + i as u64 * 60) % 360) as f32;
                let dx = angle.to_radians().cos();
                let dy = angle.to_radians().sin();
                let move_packet = GamePacket {
                    sequence_id: seqs[i],
                    timestamp: step,
                    intent: Some(move_pkt(dx, dy)),
                    room_id: 0,
                    session_epoch: 0,
                    ack_snapshot_tick: 0,
                    request_keyframe: false,
                };
                sock.send_to(&move_packet.encode_to_vec(), server_addr)
                    .unwrap();
                total_moves_sent += 1;

                // Inject a deliberate out-of-order stale MoveIntent on every 5th cadence
                if step.is_multiple_of(5) && seqs[i] > 1 {
                    let stale_packet = GamePacket {
                        sequence_id: seqs[i] - 1,
                        timestamp: step,
                        intent: Some(move_pkt(-dx, -dy)),
                        room_id: 0,
                        session_epoch: 0,
                        ack_snapshot_tick: 0,
                        request_keyframe: false,
                    };
                    sock.send_to(&stale_packet.encode_to_vec(), server_addr)
                        .unwrap();
                    total_moves_sent += 1;
                    stale_moves_sent += 1;
                }

                if step.is_multiple_of(10) {
                    seqs[i] += 1;
                    let action_packet = GamePacket {
                        sequence_id: seqs[i],
                        timestamp: step,
                        intent: Some(action_pkt(1, dx, dy)),
                        room_id: 0,
                        session_epoch: 0,
                        ack_snapshot_tick: 0,
                        request_keyframe: false,
                    };
                    sock.send_to(&action_packet.encode_to_vec(), server_addr)
                        .unwrap();
                }
            }
        }

        thread::sleep(Duration::from_micros(500));
    }

    let elapsed_secs = start.elapsed().as_secs_f64();

    // Allow in-flight loopback movement packets to be processed before stopping the loop
    let flush_deadline = Instant::now() + Duration::from_millis(500);
    while diag.snapshot().movement_intents_received < total_moves_sent
        && Instant::now() < flush_deadline
    {
        thread::sleep(Duration::from_millis(5));
    }

    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    let diag_snap = diag.snapshot();
    let transport_lost_moves = total_moves_sent.saturating_sub(diag_snap.movement_intents_received);

    let mut tick_dts_ms: Vec<f64> = snap_times
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .collect();
    tick_dts_ms.sort_by(|a, b| a.total_cmp(b));

    let p50_dt = percentile(&tick_dts_ms, 0.50);
    let p95_dt = percentile(&tick_dts_ms, 0.95);
    let p99_dt = percentile(&tick_dts_ms, 0.99);
    let max_dt = tick_dts_ms.last().copied().unwrap_or(0.0);

    let min_rtt = join_rtts_ms.iter().copied().fold(f64::INFINITY, f64::min);
    let max_rtt = join_rtts_ms.iter().copied().fold(0.0f64, f64::max);
    let avg_rtt = join_rtts_ms.iter().sum::<f64>() / join_rtts_ms.len() as f64;

    let min_bytes = snap_sizes.iter().copied().min().unwrap_or(0);
    let max_bytes = snap_sizes.iter().copied().max().unwrap_or(0);
    let avg_bytes = if snap_sizes.is_empty() {
        0.0
    } else {
        snap_sizes.iter().sum::<usize>() as f64 / snap_sizes.len() as f64
    };

    let mut player = ReplayPlayer::load_from_file(&replay_path).expect("load recorded .loci");
    let mut verify_instance = Instance::new(1, 30, 60, 42);
    verify_instance
        .load_script_from_file(&template_main)
        .unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("recorded 6p 30Hz replay must verify deterministically");

    let rss_mb = read_process_rss_mb();
    let _ = std::fs::remove_file(&replay_path);

    println!("=== LOCI2D ISOLATED 30Hz 6-CLIENT UDP STABILITY BENCHMARK ===");
    println!("duration_secs={:.2}", elapsed_secs);
    println!("warmup_last_tick={}", warmup_last_tick);
    println!(
        "measured_ticks={}..{}",
        first_measured_tick.unwrap_or(0),
        last_measured_tick.unwrap_or(0)
    );
    println!("snapshots_received={}", snap_times.len());
    println!(
        "missed_ticks={} tick_gap_events={}",
        missed_ticks, tick_gap_events
    );
    println!(
        "tick_dt_ms: p50={:.3} p95={:.3} p99={:.3} max={:.3}",
        p50_dt, p95_dt, p99_dt, max_dt
    );
    println!(
        "join_ack_rtt_ms: min={:.3} avg={:.3} max={:.3}",
        min_rtt, avg_rtt, max_rtt
    );
    println!(
        "snapshot_bytes: min={} avg={:.1} max={}",
        min_bytes, avg_bytes, max_bytes
    );
    println!(
        "total_moves_sent={} stale_moves_sent={} transport_lost_moves={}",
        total_moves_sent, stale_moves_sent, transport_lost_moves
    );
    println!(
        "server_movement_intents_received={} server_stale_movement_dropped={} server_duplicate_movement_dropped={}",
        diag_snap.movement_intents_received,
        diag_snap.stale_movement_dropped,
        diag_snap.duplicate_movement_dropped
    );
    println!(
        "replay_verify: frames={} checkpoints={} verified_checkpoints={} hash={}",
        player.frames().len(),
        player.checkpoints().len(),
        report.verified_checkpoints,
        report.final_hash
    );
    if let Some(rss) = rss_mb {
        println!("process_vm_rss_mb={:.2}", rss);
    }

    assert!(
        diag_snap.stale_movement_dropped + transport_lost_moves >= stale_moves_sent,
        "expected server stale drops ({}) + transport loss ({}) >= stale moves sent ({})",
        diag_snap.stale_movement_dropped,
        transport_lost_moves,
        stale_moves_sent
    );
    assert_eq!(
        diag_snap.duplicate_movement_dropped, 0,
        "unexpected duplicate movement drops in benchmark"
    );
    assert!(
        snap_times.len() >= 300,
        "expected >= 300 snapshots in 15s at 30Hz, got {}",
        snap_times.len()
    );
    assert!(
        p99_dt < 45.0,
        "expected isolated 30Hz tick_dt p99 < 45.0 ms, got {:.3} ms",
        p99_dt
    );
}
