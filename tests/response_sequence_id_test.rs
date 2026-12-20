use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ActionIntent, ClientIntent, GamePacket, JoinIntent, MoveIntent, MoveToPositionIntent,
    ServerPacket, ServerResponse, Vector2, client_intent, run_server, server_packet,
};
use loci2d::world::instance::{Instance, SCHEMA_VERSION};
use prost::Message;
use std::net::UdpSocket;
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

fn wait_for_response(sock: &UdpSocket, timeout: Duration) -> Option<(u64, ServerResponse)> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(ServerPacket {
            sequence_id,
            payload: Some(server_packet::Payload::Response(resp)),
            ..
        }) = recv_packet(sock, Duration::from_millis(50))
        {
            return Some((sequence_id, resp));
        }
    }
    None
}

#[test]
fn test_udp_server_response_preserves_intent_sequence_id() {
    let script = r#"
        function on_player_join(entity_id)
            if Loci.get_entity_name(entity_id) == "Banned" then
                return false, "Banned player"
            end
        end

        function on_move_intent(entity_id, dx, dy)
            if dx < 0 then
                return false, "Stunned"
            end
        end

        function on_nav_intent(entity_id, tx, ty)
            return false, "Rooted"
        end

        function on_action(entity_id, ability_id, dx, dy)
            if ability_id == 99 then
                return false, "On cooldown"
            end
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
        let mut instance = Instance::new(1, 60, 10, 42).with_grace_period_secs(30);
        instance.load_script(script).expect("load script");
        game_loop.start(instance, intent_rx, loop_socket);
    });

    // 1. Accepted Join
    let sock_alice = UdpSocket::bind("127.0.0.1:0").unwrap();
    let join_alice = GamePacket {
        sequence_id: 42,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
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
    sock_alice
        .send_to(&join_alice.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) =
        wait_for_response(&sock_alice, Duration::from_secs(2)).expect("join response");
    assert_eq!(outer_seq, 42);
    assert_eq!(resp.sequence_id, 42);
    assert_eq!(resp.status, "joined");
    let alice_token = resp.session_token;
    assert!(!alice_token.is_empty());

    // 2. Rejected Move
    let move_pkt = GamePacket {
        sequence_id: 101,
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
    sock_alice
        .send_to(&move_pkt.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) =
        wait_for_response(&sock_alice, Duration::from_secs(2)).expect("move rejection response");
    assert_eq!(outer_seq, 101);
    assert_eq!(resp.sequence_id, 101);
    assert_eq!(resp.status, "rejected: Stunned");

    // 3. Rejected MoveToPos
    let nav_pkt = GamePacket {
        sequence_id: 102,
        timestamp: 2,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
                target_position: Some(Vector2 {
                    x_bits: 5 * 65536,
                    y_bits: 5 * 65536,
                }),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_alice
        .send_to(&nav_pkt.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) =
        wait_for_response(&sock_alice, Duration::from_secs(2)).expect("nav rejection response");
    assert_eq!(outer_seq, 102);
    assert_eq!(resp.sequence_id, 102);
    assert_eq!(resp.status, "rejected: Rooted");

    // 4. Rejected Action
    let action_pkt = GamePacket {
        sequence_id: 103,
        timestamp: 3,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 99,
                target_direction: None,
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_alice
        .send_to(&action_pkt.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) =
        wait_for_response(&sock_alice, Duration::from_secs(2)).expect("action rejection response");
    assert_eq!(outer_seq, 103);
    assert_eq!(resp.sequence_id, 103);
    assert_eq!(resp.status, "rejected: On cooldown");

    // 5a. Rejected Join (Lua)
    let sock_banned = UdpSocket::bind("127.0.0.1:0").unwrap();
    let join_banned = GamePacket {
        sequence_id: 204,
        timestamp: 4,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Banned".to_string(),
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
    sock_banned
        .send_to(&join_banned.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) = wait_for_response(&sock_banned, Duration::from_secs(2))
        .expect("lua join rejection response");
    assert_eq!(outer_seq, 204);
    assert_eq!(resp.sequence_id, 204);
    assert_eq!(resp.status, "rejected: Banned player");

    // 5b. Rejected Join (Schema mismatch)
    let sock_old = UdpSocket::bind("127.0.0.1:0").unwrap();
    let join_old = GamePacket {
        sequence_id: 205,
        timestamp: 5,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "OldClient".to_string(),
                schema_version: 999,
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
    sock_old
        .send_to(&join_old.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) = wait_for_response(&sock_old, Duration::from_secs(2))
        .expect("schema mismatch rejection response");
    assert_eq!(outer_seq, 205);
    assert_eq!(resp.sequence_id, 205);
    assert!(resp.status.starts_with("rejected: Version mismatch"));

    // 6. Session Resume from a new socket
    let sock_resume = UdpSocket::bind("127.0.0.1:0").unwrap();
    let resume_pkt = GamePacket {
        sequence_id: 306,
        timestamp: 6,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "Alice".to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: alice_token,
                client_capabilities: 0,
                access_token: String::new(),
            })),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    sock_resume
        .send_to(&resume_pkt.encode_to_vec(), server_addr)
        .unwrap();
    let (outer_seq, resp) =
        wait_for_response(&sock_resume, Duration::from_secs(2)).expect("resume response");
    assert_eq!(outer_seq, 306);
    assert_eq!(resp.sequence_id, 306);
    assert_eq!(resp.status, "resumed");

    running.store(false, Ordering::Relaxed);
    loop_handle.join().expect("game loop exits cleanly");
}
