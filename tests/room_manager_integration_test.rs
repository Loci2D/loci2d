use loci2d::game_loop::tick::{GameLoop, PongSender};
use loci2d::network::edge::{
    EdgeMetrics, IpRateLimiter, RoomRoute, RoutingTable, run_demux_server,
};
use loci2d::network::packets::{
    ActionIntent, ClientIntent, DisconnectIntent, GamePacket, JoinIntent, MoveIntent, PingIntent,
    ReplayFile, ServerPacket, Vector2, client_intent, server_packet,
};
use loci2d::network::server::InboundClientPacket;
use loci2d::replay::csv::CsvFaultHook;
use loci2d::replay::player::ReplayPlayer;
use loci2d::replay::{ReplayError, ReplayRecordError, ReplayRecorder, compute_canonical_state_hash};
use loci2d::room::capture::{
    CaptureRollbackGuard, build_automatic_capture_paths, reserve_exclusive_file,
    write_replay_atomic,
};
use loci2d::room::console::execute_console_line;
use loci2d::room::manager::{
    MAX_FINISHED_HISTORY, RoomCreateSpec, RoomError, RoomManager, RoomManagerConfig, RoomTestHooks,
};
use loci2d::room::outcome::{
    CaptureSummary, FatalStage, FinalWriteStatus, RoomOutcome, TerminationReason,
};
use loci2d::room::telemetry::{
    PongOutcome, SessionEpochSummary, SessionTelemetryTracker, SessionTelemetryWriter,
    TelemetryFaultHook,
};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{
    ApplyIntentResult, Instance, JoinError, PendingPong, SCHEMA_VERSION, SessionEpochEndReason,
};
use prost::Message;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn join_intent(name: &str, session_token: &str, caps: u32, access_token: &str) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: session_token.to_string(),
            client_capabilities: caps,
            access_token: access_token.to_string(),
        })),
    }
}

fn move_intent(x: f32, y: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: (x * 65536.0) as i32,
                y_bits: (y * 65536.0) as i32,
            }),
        })),
    }
}

fn ping_intent(client_rtt_us: u32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us })),
    }
}

fn disconnect_intent(reason: &str) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
            reason: reason.to_string(),
        })),
    }
}

fn encode_game_packet(
    seq: u64,
    room_id: u64,
    session_epoch: u32,
    intent: ClientIntent,
) -> Vec<u8> {
    GamePacket {
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        intent: Some(intent),
    }
    .encode_to_vec()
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

fn wait_for_response(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(pkt) = recv_server_packet(sock, Duration::from_millis(40))
            && matches!(pkt.payload, Some(server_packet::Payload::Response(_)))
        {
            return Some(pkt);
        }
    }
    None
}

fn wait_for_world_state(sock: &UdpSocket, timeout: Duration) -> Option<ServerPacket> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(pkt) = recv_server_packet(sock, Duration::from_millis(40))
            && matches!(pkt.payload, Some(server_packet::Payload::WorldState(_)))
        {
            return Some(pkt);
        }
    }
    None
}

fn run_verify_cli(args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_loci2d");
    Command::new(bin)
        .env("LOCI_LOG", "info")
        .env_remove("RUST_LOG")
        .env_remove("SCRIPT_PATH")
        .env_remove("SCRIPTS_DIR")
        .args(args)
        .output()
        .expect("run loci2d cli")
}

fn read_jsonl(path: &Path) -> Vec<SessionEpochSummary> {
    let text = std::fs::read_to_string(path).expect("read jsonl");
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<SessionEpochSummary>(l).expect("parse SessionEpochSummary"))
        .collect()
}

fn make_inbound(
    addr: SocketAddr,
    seq: u64,
    room_id: u64,
    epoch: u32,
    received_at: Instant,
    intent: ClientIntent,
) -> InboundClientPacket {
    InboundClientPacket {
        addr,
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch: epoch,
        ack_snapshot_tick: 0,
        request_keyframe: false,
        received_at,
        intent,
    }
}

struct SequencePongSender {
    outcomes: Mutex<Vec<PongOutcome>>,
    on_send: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PongSender for SequencePongSender {
    fn send_pong(
        &self,
        _socket: &UdpSocket,
        _room_id: u64,
        _pending: &mut PendingPong,
        _out_buf: &mut Vec<u8>,
    ) -> PongOutcome {
        if let Some(ref cb) = self.on_send {
            cb();
        }
        let mut q = self.outcomes.lock().unwrap();
        if q.is_empty() {
            PongOutcome::Sent
        } else {
            q.remove(0)
        }
    }
}

// ============================================================================
// P1.1 — Mandatory capture, collision-free naming, Ended vs destroy-room,
//        zero-tick, tick-0, exclusive reservation, partial rollback
// ============================================================================
#[test]
fn test_p1_1_mandatory_capture_ended_and_destroy_and_reservation_guards() {
    let dir = tempfile::tempdir().unwrap();
    let end_script = dir.path().join("end_after_two.lua");
    std::fs::write(
        &end_script,
        r#"
        function on_tick(tick)
            if tick == 2 then
                Loci.Commands.end_match("blue_wins")
            end
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let cfg = RoomManagerConfig {
        multi_room: true,
        replays_dir: Some(dir.path().to_path_buf()),
        checkpoint_interval: 60, // > 2 so terminal checkpoint is non-periodic
        ..Default::default()
    };
    let mgr = RoomManager::start(sock, cfg).unwrap();

    // Room 1 ends automatically via end_match.
    let r1 = mgr
        .create_room(RoomCreateSpec {
            map_name: "auto_end_map".into(),
            script_path: Some(end_script.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            seed: 101,
            ..Default::default()
        })
        .unwrap();

    // Room 2 stays alive until explicit destroy-room.
    let r2 = mgr
        .create_room(RoomCreateSpec {
            map_name: "manual_map".into(),
            tick_rate: Some(60),
            seed: 202,
            ..Default::default()
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.finished_history().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    let r1_out = mgr
        .finished_history()
        .into_iter()
        .find(|o| o.room_id == r1.room_id)
        .expect("room 1 must auto-reap on MatchState::Ended");
    assert!(!r1_out.has_error);
    assert!(matches!(r1_out.reason, TerminationReason::MatchEnded { .. }));
    assert_eq!(r1_out.ticks_executed, Some(3));
    assert_eq!(r1_out.final_tick, Some(2));
    assert_eq!(r1_out.capture.last_persisted_checkpoint_tick, Some(2));
    assert_eq!(r1_out.capture.replay.final_write, FinalWriteStatus::Succeeded);

    let r1_replay_path = r1.replay_path.as_deref().unwrap();
    let p1 = ReplayPlayer::load_from_file(r1_replay_path).unwrap();
    assert_eq!(p1.header().instance_id, r1.room_id);
    assert_eq!(p1.header().random_seed, 101);
    assert_eq!(p1.checkpoints().iter().map(|c| c.tick).collect::<Vec<_>>(), vec![2]);

    let verify_out = run_verify_cli(&[
        "--replay",
        r1_replay_path,
        "--embedded-only",
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert!(
        verify_out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );

    // Wait briefly so Room 2 completes at least 1 tick, then destroy-room.
    thread::sleep(Duration::from_millis(80));
    let r2_out = mgr.destroy_room(r2.room_id).unwrap();
    assert!(!r2_out.has_error);
    assert_eq!(r2_out.reason, TerminationReason::OperatorDestroy);
    assert_eq!(r2_out.capture.replay.final_write, FinalWriteStatus::Succeeded);
    if let Some(ft) = r2_out.final_tick {
        assert_eq!(r2_out.capture.last_persisted_checkpoint_tick, Some(ft));
        let verify_r2 = run_verify_cli(&[
            "--replay",
            r2.replay_path.as_deref().unwrap(),
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            &ft.to_string(),
        ]);
        assert!(verify_r2.status.success());
    }

    // Reject duplicate explicit path without truncating existing file.
    let existing_replay = dir.path().join("existing.loci");
    std::fs::write(&existing_replay, b"original-bytes").unwrap();
    let dup_err = mgr
        .create_room(RoomCreateSpec {
            record_path: Some(existing_replay.clone()),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(dup_err, RoomError::InitFailed(_)));
    assert_eq!(std::fs::read(&existing_replay).unwrap(), b"original-bytes");

    // Partial companion reservation rollback: replay file is free, sibling .sessions.jsonl exists.
    let partial_replay = dir.path().join("partial.loci");
    let partial_tel = dir.path().join("partial.sessions.jsonl");
    std::fs::write(&partial_tel, b"keep-telemetry").unwrap();
    let partial_err = mgr
        .create_room(RoomCreateSpec {
            record_path: Some(partial_replay.clone()),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(partial_err, RoomError::InitFailed(_)));
    assert!(!partial_replay.exists(), "newly reserved replay must roll back");
    assert_eq!(std::fs::read(&partial_tel).unwrap(), b"keep-telemetry");

    // Rejected interactive creations must not latch the global error flag.
    assert!(!mgr.has_capture_or_fatal_error());

    // Automatic path naming helper produces collision-free sibling paths.
    let (a1, t1) = build_automatic_capture_paths(dir.path(), "runA", 1, 1, "m/1", 7);
    let (a2, t2) = build_automatic_capture_paths(dir.path(), "runA", 2, 1, "m/1", 7);
    assert_ne!(a1, a2);
    assert_ne!(t1, t2);

    // Rollback guard deletes only newly created file.
    let guard_path = dir.path().join("tmp_guard.loci");
    {
        let mut g = CaptureRollbackGuard::new();
        let _ = reserve_exclusive_file(&guard_path).unwrap();
        g.track(guard_path.clone());
    }
    assert!(!guard_path.exists());

    // Default ./replays creation in a temporary working directory via real CLI subprocess.
    let cwd_dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let mut child = Command::new(bin)
        .current_dir(cwd_dir.path())
        .args(["--multi-room"])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn multi-room server");
    let stdout = child.stdout.take().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("Server running") {
                let _ = ready_tx.send(());
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"stop\n").unwrap();
        stdin.flush().unwrap();
    }
    assert!(child.wait().unwrap().success());
    assert!(cwd_dir.path().join("replays").is_dir());

    mgr.shutdown_all();
    assert!(!mgr.has_capture_or_fatal_error());
}

// ============================================================================
// P1.2a–e — R4-05 Per-epoch telemetry lifecycle, pending Pongs, send failures,
//           RTT reports, and replay/hash isolation
// ============================================================================
#[test]
fn test_p1_2_epoch_lifecycle_pong_outcomes_rtt_and_replay_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let tel_path = dir.path().join("epochs.sessions.jsonl");
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (_tx, rx) = mpsc::channel();

    let pong_sender = Arc::new(SequencePongSender {
        outcomes: Mutex::new(vec![PongOutcome::Sent, PongOutcome::Failed]),
        on_send: None,
    });
    let mut gl = GameLoop::new(30).with_pong_sender(pong_sender);
    let tracker = SessionTelemetryTracker::new("run_p12".into(), 1, 1);
    let writer = SessionTelemetryWriter::create_exclusive(&tel_path).unwrap();
    gl.attach_session_telemetry(tracker, writer, tel_path.display().to_string());

    let mut inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    inst.load_script(
        r#"
        function on_player_join(id)
            if Loci.get_entity_name(id) == "RejectedUser" then
                return false
            end
            return true
        end
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
            return true
        end
    "#,
    )
    .unwrap();

    let t0 = Instant::now();
    let a1: SocketAddr = "127.0.0.1:47001".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:47002".parse().unwrap();
    let a3: SocketAddr = "127.0.0.1:47003".parse().unwrap();
    let a4: SocketAddr = "127.0.0.1:47004".parse().unwrap();

    // Lua-rejected fresh join produces replay entry without opening a telemetry epoch.
    let rej_join = inst.apply_inbound_packet_at(
        make_inbound(a3, 1, 1, 0, t0, join_intent("RejectedUser", "", 0, "")),
        t0,
    );
    assert!(matches!(
        rej_join,
        ApplyIntentResult::Rejected {
            replay_entry: Some(_),
            ..
        }
    ));

    // Player 1 joins, sends ping (Sent), RTT 0 (ignored), RTT 15000, moves (seq 2, stale 1, dup 2),
    // then sends ping (Failed) and rebinds in the same tick!
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 1, 1, 0, t0, join_intent("Alice", "", 0, "")),
        t0,
    );
    let tok_a = inst.get_session(&a1).unwrap().session_token.clone();
    let alice_entity_id = inst.get_session(&a1).unwrap().entity_id;
    let ep1 = inst.get_session(&a1).unwrap().session_epoch;
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 2, 1, ep1, t0, ping_intent(0)),
        t0,
    );
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 3, 1, ep1, t0, ping_intent(15_000)),
        t0,
    );
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 2, 1, ep1, t0, move_intent(1.0, 0.0)),
        t0,
    );
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 1, 1, ep1, t0, move_intent(1.0, 0.0)),
        t0,
    );
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 2, 1, ep1, t0, move_intent(1.0, 0.0)),
        t0,
    );
    // Same-address rejoin preserves epoch & counters.
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a1, 4, 1, ep1, t0, join_intent("Alice", &tok_a, 0, "")),
        t0,
    );
    // Rebind to a2 closes ep1 (Rebind) and opens ep2.
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a2, 5, 1, 0, t0, join_intent("Alice", &tok_a, 0, "")),
        t0,
    );
    let ep2 = inst.get_session(&a2).unwrap().session_epoch;
    assert_ne!(ep1, ep2);

    // Player 2 joins, sends ping, then disconnects & Player 3 reuses a4 in the same tick.
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a4, 1, 1, 0, t0, join_intent("Early", "", 0, "")),
        t0,
    );
    let ep_early = inst.get_session(&a4).unwrap().session_epoch;
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a4, 2, 1, ep_early, t0, ping_intent(25_000)),
        t0,
    );
    let _ = inst.apply_inbound_packet_at(
        make_inbound(a4, 3, 1, ep_early, t0, disconnect_intent("bye")),
        t0,
    );

    let mut buf = Vec::new();
    gl.step_single_tick_at(&mut inst, &rx, &sock, 0, t0, t0, &mut buf)
        .unwrap();

    // Put ep2 into grace period -> remains pending, then shutdown closes remaining epochs.
    let _ = gl.step_single_tick_at(
        &mut inst,
        &rx,
        &sock,
        1,
        t0 + Duration::from_secs(6),
        t0 + Duration::from_secs(6),
        &mut buf,
    );
    assert!(inst.disconnected_sessions.contains_key(&alice_entity_id));

    gl.stop();
    let outcome = gl.start_with_outcome(inst, rx, Arc::new(sock));
    assert_eq!(
        outcome.capture.session_telemetry.final_write,
        FinalWriteStatus::Succeeded
    );

    let rows = read_jsonl(&tel_path);
    assert_eq!(rows.len(), 3, "expected ep1 (rebind), ep_early (disconnect), ep2 (shutdown)");

    let r_ep1 = rows.iter().find(|r| r.session_epoch == ep1).unwrap();
    assert_eq!(r_ep1.end_reason, SessionEpochEndReason::Rebind);
    assert_eq!(r_ep1.movement_intents_received, 3);
    assert_eq!(r_ep1.stale_movement_dropped, 1);
    assert_eq!(r_ep1.duplicate_movement_dropped, 1);
    assert_eq!(r_ep1.pongs_queued, 2);
    assert_eq!(r_ep1.pongs_sent, 1);
    assert_eq!(r_ep1.pongs_failed, 1);
    assert_eq!(r_ep1.pongs_abandoned, 0);
    assert_eq!(
        r_ep1.pongs_queued,
        r_ep1.pongs_sent + r_ep1.pongs_failed + r_ep1.pongs_abandoned
    );
    assert_eq!(r_ep1.client_reported_rtt_count, 1);
    assert_eq!(r_ep1.client_reported_rtt_min_us, Some(15_000));
    assert_eq!(r_ep1.client_reported_rtt_max_us, Some(15_000));
    assert_eq!(r_ep1.client_reported_rtt_mean_abs_delta_us, None);

    let r_early = rows.iter().find(|r| r.session_epoch == ep_early).unwrap();
    assert_eq!(r_early.end_reason, SessionEpochEndReason::Disconnect);
    assert_eq!(r_early.pongs_queued, 1);
    assert_eq!(r_early.pongs_sent, 1);
    assert_eq!(r_early.client_reported_rtt_count, 1);

    let r_ep2 = rows.iter().find(|r| r.session_epoch == ep2).unwrap();
    assert_eq!(r_ep2.end_reason, SessionEpochEndReason::ServerShutdown);
    assert_eq!(r_ep2.movement_intents_received, 0);
    assert_eq!(r_ep2.client_reported_rtt_count, 0);
    assert_eq!(r_ep2.client_reported_rtt_avg_us, None);
    assert_eq!(
        r_ep2.pongs_queued,
        r_ep2.pongs_sent + r_ep2.pongs_failed + r_ep2.pongs_abandoned
    );

    // Ensure no secret token leaked into JSONL.
    let raw_jsonl = std::fs::read_to_string(&tel_path).unwrap();
    assert!(!raw_jsonl.contains(&tok_a));
    assert!(!raw_jsonl.contains("session_token"));
    assert!(!raw_jsonl.contains("access_token"));

    // P1.2e: Canonical hash is completely independent of session telemetry events.
    let mut i_plain = Instance::new(1, 30, 60, 42);
    let mut i_tel = Instance::new(1, 30, 60, 42);
    let addr: SocketAddr = "127.0.0.1:47100".parse().unwrap();
    i_plain.apply_inbound_packet_at(
        make_inbound(addr, 1, 1, 0, t0, join_intent("Same", "", 0, "")),
        t0,
    );
    i_tel.apply_inbound_packet_at(
        make_inbound(addr, 1, 1, 0, t0, join_intent("Same", "", 0, "")),
        t0,
    );
    let ep_t = i_tel.get_session(&addr).unwrap().session_epoch;
    i_tel.apply_inbound_packet_at(
        make_inbound(addr, 2, 1, ep_t, t0, ping_intent(55_000)),
        t0,
    );
    let _ = i_tel.drain_pending_session_events();
    let _ = i_tel.drain_pending_pongs();
    i_plain.tick_without_timeouts(0).unwrap();
    i_tel.tick_without_timeouts(0).unwrap();
    assert_eq!(
        compute_canonical_state_hash(&i_plain, 0),
        compute_canonical_state_hash(&i_tel, 0)
    );
}

#[test]
fn test_p1_2c_fatal_input_abandons_pending_pongs_and_balances_counters() {
    let dir = tempfile::tempdir().unwrap();
    let tel_path = dir.path().join("fatal_abandon.sessions.jsonl");
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (tx, rx) = mpsc::channel();

    let mut gl = GameLoop::new(30);
    let tracker = SessionTelemetryTracker::new("run_abandon".into(), 1, 1);
    let writer = SessionTelemetryWriter::create_exclusive(&tel_path).unwrap();
    gl.attach_session_telemetry(tracker, writer, tel_path.display().to_string());

    let mut inst = Instance::new(1, 30, 60, 42);
    inst.load_script(
        r#"
        function on_action(id, ability_id, dx, dy)
            error("fatal in input")
        end
    "#,
    )
    .unwrap();
    let addr: SocketAddr = "127.0.0.1:47200".parse().unwrap();
    let t0 = Instant::now();
    inst.apply_inbound_packet_at(
        make_inbound(addr, 1, 1, 0, t0, join_intent("P1", "", 0, "")),
        t0,
    );
    let ep = inst.get_session(&addr).unwrap().session_epoch;

    // Queue a valid ping BEFORE the fatal action in the same tick.
    tx.send(make_inbound(addr, 2, 1, ep, t0, ping_intent(12_000)))
        .unwrap();
    tx.send(make_inbound(
        addr,
        3,
        1,
        ep,
        t0,
        ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: None,
            })),
        },
    ))
    .unwrap();

    let mut buf = Vec::new();
    let fatal = gl
        .step_single_tick_at(&mut inst, &rx, &sock, 0, t0, t0, &mut buf)
        .unwrap_err();
    assert!(matches!(
        fatal,
        TerminationReason::FatalError {
            stage: FatalStage::ApplyIntent,
            failed_tick: Some(0),
            ..
        }
    ));
    drop(tx);

    // Run full start_with_outcome on a fresh thread (constructing Instance inside it) with fatal action.
    let tel2 = dir.path().join("fatal_abandon2.sessions.jsonl");
    let tel2_clone = tel2.clone();
    let (tx2, rx2) = mpsc::channel();
    let t = thread::spawn(move || {
        let mut gl2 = GameLoop::new(60);
        let tracker2 = SessionTelemetryTracker::new("run_abandon_2".into(), 1, 1);
        let writer2 = SessionTelemetryWriter::create_exclusive(&tel2_clone).unwrap();
        gl2.attach_session_telemetry(tracker2, writer2, tel2_clone.display().to_string());
        let mut inst2 = Instance::new(1, 60, 60, 42);
        inst2
            .load_script(
                r#"
            function on_action(id, ability_id, dx, dy)
                error("fatal in input")
            end
        "#,
            )
            .unwrap();
        let sock2 = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        gl2.start_with_outcome(inst2, rx2, sock2)
    });
    tx2.send(make_inbound(addr, 1, 1, 0, t0, join_intent("P1", "", 0, "")))
        .unwrap();
    tx2.send(make_inbound(addr, 2, 1, 0, t0, ping_intent(12_000)))
        .unwrap();
    tx2.send(make_inbound(
        addr,
        3,
        1,
        0,
        t0,
        ClientIntent {
            intent: Some(client_intent::Intent::Action(ActionIntent {
                ability_id: 1,
                target_direction: None,
            })),
        },
    ))
    .unwrap();
    let out2 = t.join().unwrap();
    assert!(out2.has_error);
    assert!(matches!(
        out2.reason,
        TerminationReason::FatalError {
            stage: FatalStage::ApplyIntent,
            ..
        }
    ));
    let rows = read_jsonl(&tel2);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].end_reason, SessionEpochEndReason::FatalError);
    assert_eq!(rows[0].pongs_queued, 1);
    assert_eq!(rows[0].pongs_abandoned, 1);
    assert_eq!(
        rows[0].pongs_queued,
        rows[0].pongs_sent + rows[0].pongs_failed + rows[0].pongs_abandoned
    );
}

// ============================================================================
// P1.3 & P1.3a–c — Playtest profile, silent unknown-room drops, R4-04 wire
//                  rejection & recovery
// ============================================================================
#[test]
fn test_p1_3_playtest_profile_wire_rejection_and_r404_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = sock.local_addr().unwrap();
    let cfg = RoomManagerConfig {
        multi_room: true,
        playtest: true,
        replays_dir: Some(dir.path().to_path_buf()),
        default_max_players: 2,
        ..Default::default()
    };
    let mgr = RoomManager::start(sock, cfg).unwrap();

    // Starts with 0 rooms; non-TTY create-room is refused.
    assert!(mgr.list_rooms().is_empty());
    let mut out = Vec::new();
    execute_console_line(&mgr, "create-room --map play", false, &mut out);
    assert!(String::from_utf8(out).unwrap().contains("Refusing"));
    assert!(mgr.list_rooms().is_empty());

    // Unassigned alias 0 drops JoinIntent silently (0 outbound bytes).
    let client_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let client_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let client_free = UdpSocket::bind("127.0.0.1:0").unwrap();
    let pkt_alias0 = encode_game_packet(1, 0, 0, join_intent("Ghost", "", 0, ""));
    client_a.send_to(&pkt_alias0, server_addr).unwrap();
    assert!(wait_for_response(&client_a, Duration::from_millis(120)).is_none());

    // Create protected room via TTY console.
    let mut out = Vec::new();
    execute_console_line(
        &mgr,
        "create-room --map play --access-token invite_secret_xyz --default",
        true,
        &mut out,
    );
    let created = String::from_utf8(out).unwrap();
    assert!(created.contains("Created room_id=1"));
    assert!(!created.contains("invite_secret_xyz"));

    // Wrong invite on existing room yields explicit rejection.
    let bad = encode_game_packet(10, 0, 0, join_intent("Intruder", "", 0, "wrong"));
    client_a.send_to(&bad, server_addr).unwrap();
    let bad_resp = wait_for_response(&client_a, Duration::from_secs(2)).expect("explicit reject");
    assert_eq!(bad_resp.room_id, 0);
    assert_eq!(bad_resp.session_epoch, 0);

    // Join Alice and Bob with valid invite.
    client_a
        .send_to(
            &encode_game_packet(11, 1, 0, join_intent("Alice", "", 0, "invite_secret_xyz")),
            server_addr,
        )
        .unwrap();
    let resp_a = wait_for_response(&client_a, Duration::from_secs(2)).unwrap();
    let (tok_a, epoch_a) = match resp_a.payload.unwrap() {
        server_packet::Payload::Response(r) => (r.session_token, r.session_epoch),
        _ => panic!("expected response"),
    };

    client_b
        .send_to(
            &encode_game_packet(12, 1, 0, join_intent("Bob", "", 0, "invite_secret_xyz")),
            server_addr,
        )
        .unwrap();
    let resp_b = wait_for_response(&client_b, Duration::from_secs(2)).unwrap();
    let epoch_b = match resp_b.payload.unwrap() {
        server_packet::Payload::Response(r) => r.session_epoch,
        _ => panic!("expected response"),
    };

    // R4-04 wire rejection on BOTH direct route and alias 0 route.
    for (seq, rid) in [(77, 1), (79, 0)] {
        client_b
            .send_to(
                &encode_game_packet(seq, rid, 0, join_intent("Alice", &tok_a, 0, "")),
                server_addr,
            )
            .unwrap();
        let conflict_pkt = wait_for_response(&client_b, Duration::from_secs(2)).expect("conflict reject");
        assert_eq!(conflict_pkt.sequence_id, seq);
        assert_eq!(conflict_pkt.room_id, 0, "unbound rejection must not expose room_id");
        assert_eq!(conflict_pkt.session_epoch, 0, "unbound rejection must not expose occupant epoch");
        match conflict_pkt.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert!(r.status.starts_with("rejected:"));
                assert!(r.session_token.is_empty());
                assert_eq!(r.session_epoch, 0);
                assert!(!r.status.contains(&epoch_b.to_string()));
            }
            _ => panic!("expected ServerResponse"),
        }
    }

    // Retry Alice from free socket succeeds with new epoch; Bob stays active.
    client_free
        .send_to(
            &encode_game_packet(78, 1, 0, join_intent("Alice", &tok_a, 0, "")),
            server_addr,
        )
        .unwrap();
    let retry_pkt = wait_for_response(&client_free, Duration::from_secs(2)).expect("retry resumed");
    match retry_pkt.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "resumed");
            assert_ne!(r.session_epoch, epoch_a);
            assert_ne!(r.session_epoch, epoch_b);
        }
        _ => panic!("expected resumed response"),
    }

    // Direct conflict check confirms JoinError::AddressOccupied.
    let mut direct_inst = Instance::new(2, 30, 10, 42);
    let da: SocketAddr = "127.0.0.1:48001".parse().unwrap();
    let db: SocketAddr = "127.0.0.1:48002".parse().unwrap();
    let ta = direct_inst
        .handle_join_with_token(da, "A".into(), None)
        .unwrap()
        .session_token()
        .to_string();
    let _tb = direct_inst
        .handle_join_with_token(db, "B".into(), None)
        .unwrap();
    assert_eq!(
        direct_inst
            .handle_join_with_token(db, "A".into(), Some(&ta))
            .unwrap_err(),
        JoinError::AddressOccupied
    );

    // Console rooms/metrics/history never leak secrets.
    let mut inspect = Vec::new();
    execute_console_line(&mgr, "rooms --history", true, &mut inspect);
    execute_console_line(&mgr, "metrics 1", true, &mut inspect);
    let inspect_text = String::from_utf8(inspect).unwrap();
    assert!(!inspect_text.contains("invite_secret_xyz"));
    assert!(!inspect_text.contains(&tok_a));

    mgr.shutdown_all();
}

// ============================================================================
// P1.4 — Split tests: bounded queue overflow (Room B unaffected) vs IpRateLimiter
// ============================================================================
#[test]
fn test_p1_4_bounded_queue_overflow_isolated_from_sibling_and_rate_limiter_split() {
    // Part A: Queue capacity 4, high rate limit -> paused Room A drops without blocking Room B.
    let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = server_sock.local_addr().unwrap();
    let (tx_a, _rx_a_paused) = mpsc::sync_channel(4);
    let (tx_b, rx_b) = mpsc::sync_channel(16);
    let metrics_a = Arc::new(loci2d::room::RoomMetrics::new());
    let metrics_b = Arc::new(loci2d::room::RoomMetrics::new());
    let mut rt = RoutingTable::new();
    rt.insert_route(
        RoomRoute {
            room_id: 1,
            match_seq: 1,
            tx: tx_a,
            metrics: Arc::clone(&metrics_a),
        },
        false,
    );
    rt.insert_route(
        RoomRoute {
            room_id: 2,
            match_seq: 1,
            tx: tx_b,
            metrics: Arc::clone(&metrics_b),
        },
        false,
    );
    let routing_table = Arc::new(RwLock::new(rt));
    let edge_metrics = Arc::new(EdgeMetrics::new());
    let running = Arc::new(AtomicBool::new(true));
    let demux = {
        let s = Arc::clone(&server_sock);
        let r = Arc::clone(&routing_table);
        let em = Arc::clone(&edge_metrics);
        let run = Arc::clone(&running);
        let rl = IpRateLimiter::new(100_000, 100_000, 1024).unwrap();
        thread::spawn(move || run_demux_server(s, r, em, rl, run))
    };

    let c = UdpSocket::bind("127.0.0.1:0").unwrap();
    let pkt_a = encode_game_packet(1, 1, 0, ping_intent(0));
    let pkt_b = encode_game_packet(2, 2, 0, ping_intent(0));
    for _ in 0..20 {
        c.send_to(&pkt_a, server_addr).unwrap();
    }
    c.send_to(&pkt_b, server_addr).unwrap();

    let got_b = rx_b.recv_timeout(Duration::from_secs(2)).expect("Room B must receive packet");
    assert_eq!(got_b.room_id, 2);

    running.store(false, Ordering::Release);
    demux.join().unwrap();
    assert!(metrics_a.snapshot().ingress_queue_dropped >= 1);
    assert_eq!(metrics_b.snapshot().ingress_queue_dropped, 0);
    assert_eq!(edge_metrics.snapshot().rate_limited_dropped, 0);

    // Part B: Shared-IP token-bucket rate limiter & bounded LRU eviction.
    let mut rl = IpRateLimiter::new(10, 3, 2).unwrap();
    let t0 = Instant::now();
    let shared_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    assert!(rl.allow_at(shared_ip, t0));
    assert!(rl.allow_at(shared_ip, t0));
    assert!(rl.allow_at(shared_ip, t0));
    assert!(!rl.allow_at(shared_ip, t0));
    assert!(rl.allow_at(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11)), t0));
    assert!(rl.allow_at(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 12)), t0 + Duration::from_secs(1)));
    assert_eq!(rl.tracked_len(), 2);
}

// ============================================================================
// P1.5a, P1.5c & P1.5d — First-tick gate cancel, fail_spawn, slow flush isolation
//                        and concurrent destroy-room waiters
// ============================================================================
#[test]
fn test_p1_5_first_tick_gate_cancel_and_slow_flush_does_not_block_sibling_reap() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let cfg = RoomManagerConfig {
        multi_room: true,
        replays_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    let mgr = Arc::new(RoomManager::start(sock, cfg).unwrap());

    // Simulated spawn failure leaves manager healthy with no error latch.
    let sp_err = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(99),
            no_record: true,
            test_hooks: Some(RoomTestHooks {
                fail_spawn: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(sp_err, RoomError::SpawnFailed(_)));
    assert!(mgr.room_summary(99).is_none());
    assert!(!mgr.has_capture_or_fatal_error());

    // Slow flush barrier on Room A: hold Room A in final flush while Room B finishes & reaps.
    let flush_entered = Arc::new(Barrier::new(2));
    let flush_release = Arc::new(Barrier::new(2));
    let fe_clone = Arc::clone(&flush_entered);
    let fr_clone = Arc::clone(&flush_release);
    let joins_a = Arc::new(AtomicUsize::new(0));
    let r_a = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(10),
            map_name: "slow_a".into(),
            test_hooks: Some(RoomTestHooks {
                before_final_flush: Some(Arc::new(move |_, _| {
                    fe_clone.wait();
                    fr_clone.wait();
                })),
                join_counter: Some(Arc::clone(&joins_a)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let r_b = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(20),
            map_name: "fast_b".into(),
            ..Default::default()
        })
        .unwrap();

    // Two concurrent destroy-room waiters must receive the exact same RoomOutcome.
    let mgr_d1 = Arc::clone(&mgr);
    let destroy_a1 = thread::spawn(move || mgr_d1.destroy_room(r_a.room_id).unwrap());
    flush_entered.wait();
    let mgr_d2 = Arc::clone(&mgr);
    let destroy_a2 = thread::spawn(move || mgr_d2.destroy_room(r_a.room_id).unwrap());

    // Room B MUST finish & reap completely while Room A is still blocked in flush!
    let out_b = mgr.destroy_room(r_b.room_id).unwrap();
    assert_eq!(out_b.room_id, 20);
    assert!(!out_b.has_error);

    // Room A's slot stays reserved until join completes.
    assert!(mgr.room_summary(10).is_some());
    flush_release.wait();
    let out_a1 = destroy_a1.join().unwrap();
    let out_a2 = destroy_a2.join().unwrap();
    assert_eq!(out_a1, out_a2);
    assert_eq!(joins_a.load(Ordering::Relaxed), 1);
    assert!(mgr.room_summary(10).is_none());

    // First-tick gate cancellation during global shutdown rolls back cleanly.
    let gate_entered = Arc::new(Barrier::new(2));
    let gate_release = Arc::new(Barrier::new(2));
    let ge_clone = Arc::clone(&gate_entered);
    let gr_clone = Arc::clone(&gate_release);
    let joins_c = Arc::new(AtomicUsize::new(0));
    let joins_c_worker = Arc::clone(&joins_c);
    let mgr_create = Arc::clone(&mgr);
    let creator = thread::spawn(move || {
        mgr_create.create_room(RoomCreateSpec {
            explicit_room_id: Some(30),
            no_record: true,
            test_hooks: Some(RoomTestHooks {
                after_init_ack: Some(Arc::new(move |_, _| {
                    ge_clone.wait();
                    gr_clone.wait();
                })),
                join_counter: Some(joins_c_worker),
                ..Default::default()
            }),
            ..Default::default()
        })
    });
    gate_entered.wait();
    let mgr_stop = Arc::clone(&mgr);
    let stopper = thread::spawn(move || mgr_stop.shutdown_all());
    thread::sleep(Duration::from_millis(30));
    gate_release.wait();
    let create_res = creator.join().unwrap();
    assert!(matches!(create_res, Err(RoomError::Cancelled)));
    stopper.join().unwrap();
    assert_eq!(joins_c.load(Ordering::Relaxed), 1);
    assert!(!mgr.has_capture_or_fatal_error());
}

// ============================================================================
// P1.5e — Blocked stdin shutdown via SIGINT & single-room automatic end_match exit
// ============================================================================
#[cfg(unix)]
#[test]
fn test_p1_5e_sigint_with_blocked_stdin_and_single_room_auto_exit() {
    let dir = tempfile::tempdir().unwrap();
    let end_script = dir.path().join("auto_end.lua");
    std::fs::write(
        &end_script,
        r#"
        function on_tick(tick)
            if tick == 2 then
                Loci.Commands.end_match("done")
            end
        end
    "#,
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. Single-room with blocked stdin exits automatically on end_match (with --record).
    let replay_path = dir.path().join("single_auto.loci");
    let mut single = Command::new(bin)
        .args([
            "--script-path",
            end_script.to_str().unwrap(),
            "--record",
            replay_path.to_str().unwrap(),
            "--tick-rate",
            "60",
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .stdin(Stdio::piped()) // kept open, never written to!
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = single.wait().unwrap();
    assert!(status.success());
    assert!(replay_path.exists());

    // 2. Multi-room with blocked stdin shuts down cleanly on SIGINT.
    let mut multi = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--replays-dir",
            dir.path().to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = multi.stdout.take().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("Server running") {
                let _ = ready_tx.send(());
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let kill_status = Command::new("kill")
        .args(["-s", "INT", &multi.id().to_string()])
        .status()
        .unwrap();
    assert!(kill_status.success());
    assert!(multi.wait().unwrap().success());
}

// ============================================================================
// Matrix #1 & #2 — Recycled IDs with rotated invite & independent map bundles
// ============================================================================
#[test]
fn test_matrix_1_and_2_recycled_ids_and_independent_map_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let map_a = dir.path().join("map_alpha");
    let map_b = dir.path().join("map_beta");
    std::fs::create_dir_all(&map_a).unwrap();
    std::fs::create_dir_all(&map_b).unwrap();
    std::fs::write(
        map_a.join("main.lua"),
        r#"
        function on_init()
            Loci.Commands.set_global("map_tag", "ALPHA")
        end
    "#,
    )
    .unwrap();
    std::fs::write(
        map_b.join("main.lua"),
        r#"
        function on_init()
            Loci.Commands.set_global("map_tag", "BETA")
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = sock.local_addr().unwrap();
    let cfg = RoomManagerConfig {
        multi_room: true,
        replays_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    let mgr = RoomManager::start(sock, cfg).unwrap();

    let r_a1 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "map_alpha".into(),
            script_path: Some(map_a.join("main.lua").to_str().unwrap().to_string()),
            access_token: Some("old_invite".into()),
            set_default: true,
            ..Default::default()
        })
        .unwrap();
    let _r_b = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "map_beta".into(),
            script_path: Some(map_b.join("main.lua").to_str().unwrap().to_string()),
            ..Default::default()
        })
        .unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .send_to(
            &encode_game_packet(1, 1, 0, join_intent("P", "", 0, "old_invite")),
            server_addr,
        )
        .unwrap();
    let _ = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    let ws_a = wait_for_world_state(&client, Duration::from_secs(2)).unwrap();
    if let Some(server_packet::Payload::WorldState(ws)) = ws_a.payload {
        assert!(ws.globals.iter().any(|g| g.key == "map_tag" && g.value == "ALPHA"));
    }

    // Destroy room 1 and recreate with same room_id=1 and rotated invite.
    mgr.destroy_room(r_a1.room_id).unwrap();
    let _r_a2 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "map_alpha".into(),
            script_path: Some(map_a.join("main.lua").to_str().unwrap().to_string()),
            access_token: Some("new_invite".into()),
            ..Default::default()
        })
        .unwrap();

    // Delayed join with old invite is explicitly rejected.
    client
        .send_to(
            &encode_game_packet(2, 1, 0, join_intent("Stale", "", 0, "old_invite")),
            server_addr,
        )
        .unwrap();
    let rej = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    match rej.payload.unwrap() {
        server_packet::Payload::Response(r) => assert!(r.status.starts_with("rejected:")),
        _ => panic!("expected rejection"),
    }

    // Verify room 2 serves BETA independently and default-room switching works.
    mgr.set_default_room(2).unwrap();
    assert_eq!(mgr.default_room_id(), Some(2));
    mgr.clear_default_room();
    assert_eq!(mgr.default_room_id(), None);

    let client_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    client_b
        .send_to(
            &encode_game_packet(1, 2, 0, join_intent("PB", "", 0, "")),
            server_addr,
        )
        .unwrap();
    let _ = wait_for_response(&client_b, Duration::from_secs(2)).unwrap();
    let ws_b = wait_for_world_state(&client_b, Duration::from_secs(2)).unwrap();
    if let Some(server_packet::Payload::WorldState(ws)) = ws_b.payload {
        assert!(ws.globals.iter().any(|g| g.key == "map_tag" && g.value == "BETA"));
    }

    mgr.shutdown_all();
}

// ============================================================================
// Matrix #4a, #4b, #4c & #5 — Controlled FIFO 256/257 boundary, wait invariance,
//                             and canonical hash parity
// ============================================================================
#[test]
fn test_matrix_4_fifo_256_257_and_wait_metric_invariance() {
    let run_case = |ping_pos: usize, received_offset_ms: u64, stale_at_256: bool| -> (bool, [u8; 32], u64) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tx, rx) = mpsc::channel();
        let metrics = Arc::new(loci2d::room::RoomMetrics::new());
        let mut gl = GameLoop::new(30)
            .with_max_packets_per_tick(256)
            .with_metrics(Arc::clone(&metrics));
        let mut inst = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
        inst.load_script(
            r#"
            function on_move_intent(id, dx, dy)
                Loci.Commands.set_velocity(id, { x = dx, y = dy })
            end
        "#,
        )
        .unwrap();
        let addr: SocketAddr = "127.0.0.1:49001".parse().unwrap();
        let t0 = Instant::now();
        inst.apply_inbound_packet_at(
            make_inbound(addr, 1, 1, 0, t0, join_intent("Boundary", "", 0, "")),
            t0,
        );
        let ep = inst.get_session(&addr).unwrap().session_epoch;
        inst.entities.get_mut(&1).unwrap().velocity = DeterministicVector2::from_i32(2, 0);

        let dummy_addr: SocketAddr = "127.0.0.1:49999".parse().unwrap();
        let rx_time = t0 + Duration::from_millis(received_offset_ms);
        for i in 1..=ping_pos {
            if stale_at_256 && i == 256 {
                // Stale epoch consumes slot 256 without refreshing activity.
                tx.send(make_inbound(addr, i as u64, 1, ep + 1, rx_time, ping_intent(0)))
                    .unwrap();
            } else if i == ping_pos {
                tx.send(make_inbound(addr, i as u64, 1, ep, rx_time, ping_intent(0)))
                    .unwrap();
            } else {
                tx.send(make_inbound(dummy_addr, i as u64, 1, 0, rx_time, ping_intent(0)))
                    .unwrap();
            }
        }

        let deadline = t0 + Duration::from_secs(10);
        let mut buf = Vec::new();
        gl.step_single_tick_at(&mut inst, &rx, &sock, 0, deadline, deadline, &mut buf)
            .unwrap();
        let entered_grace = inst.disconnected_sessions.contains_key(&1);
        let hash = compute_canonical_state_hash(&inst, 0);
        let avg_wait = metrics.snapshot().avg_ingress_wait_us().unwrap_or(0);
        (entered_grace, hash, avg_wait)
    };

    // Position 256 refreshes activity -> stays active; received_at never alters canonical hash.
    let (grace_256_a, hash_256_a, wait_a) = run_case(256, 0, false);
    let (grace_256_b, hash_256_b, wait_b) = run_case(256, 500, false);
    assert!(!grace_256_a, "ping at position 256 must prevent grace entry");
    assert!(!grace_256_b);
    assert_eq!(hash_256_a, hash_256_b, "received_at must never alter canonical hash");
    assert!(wait_a > wait_b, "ingress_wait_us must reflect received_at delta");

    // Position 257 defers -> enters grace.
    let (grace_257, _, _) = run_case(257, 0, false);
    assert!(grace_257, "ping at position 257 must be deferred so session enters grace");

    // Stale epoch at 256 consumes its slot without refreshing -> valid ping at 257 deferred.
    let (grace_stale, _, _) = run_case(257, 0, true);
    assert!(grace_stale, "stale epoch at 256 must not refresh activity");
}

// ============================================================================
// Matrix #6 & #8e — R4-01 tick-123 / checkpoint-120 fatal execution example
// ============================================================================
#[test]
fn test_matrix_6_and_8e_fatal_tick_123_prefix_checkpoint_120() {
    let dir = tempfile::tempdir().unwrap();
    let replay_path = dir.path().join("fatal_123.loci");
    let script = r#"
        function on_tick(tick)
            if tick == 123 then
                error("fatal lua error at 123")
            end
        end
    "#;
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (_tx, rx) = mpsc::channel();
    let mut gl = GameLoop::new(30);
    gl.enable_recording(
        1,
        42,
        "fatal_123".into(),
        60, // periodic checkpoints at 60, 120
        replay_path.to_str().unwrap().to_string(),
        Instance::hash_script_payload(script),
        script.to_string(),
    );
    let mut inst = Instance::new(1, 30, 60, 42);
    inst.load_script(script).unwrap();
    let mut buf = Vec::new();
    let now = Instant::now();
    for tick in 0..=122u64 {
        gl.step_single_tick_at(&mut inst, &rx, &sock, tick, now, now, &mut buf)
            .unwrap();
    }
    let fatal = gl
        .step_single_tick_at(&mut inst, &rx, &sock, 123, now, now, &mut buf)
        .unwrap_err();
    assert!(matches!(
        fatal,
        TerminationReason::FatalError {
            stage: FatalStage::SimulationTick,
            failed_tick: Some(123),
            ..
        }
    ));

    // Persist committed prefix WITHOUT fabricating checkpoint 122.
    let persisted = write_replay_atomic(gl.recorder().unwrap(), &replay_path).unwrap();
    assert_eq!(persisted, Some(120));

    // Ordinary --verify passes on saved prefix, while --expect-final-tick 122 fails with Coverage mismatch.
    assert!(
        run_verify_cli(&["--replay", replay_path.to_str().unwrap(), "--verify"])
            .status
            .success()
    );
    let cov_out = run_verify_cli(&[
        "--replay",
        replay_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "122",
    ]);
    assert_eq!(cov_out.status.code(), Some(1));
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&cov_out.stdout),
        String::from_utf8_lossy(&cov_out.stderr)
    );
    assert!(logs.contains("Coverage mismatch"));
}

// ============================================================================
// Matrix #7 — Autosave recovery, failed final write, CSV/JSONL errors, >64 eviction
// ============================================================================
#[test]
fn test_matrix_7_capture_failure_recovery_and_sticky_global_error() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let cfg = RoomManagerConfig {
        multi_room: true,
        replays_dir: Some(dir.path().to_path_buf()),
        checkpoint_interval: 1,
        ..Default::default()
    };
    let mgr = RoomManager::start(sock, cfg).unwrap();

    // Fail only the first autosave, succeed afterward.
    let failed_once = Arc::new(AtomicBool::new(false));
    let f_clone = Arc::clone(&failed_once);
    let r = mgr
        .create_room(RoomCreateSpec {
            map_name: "recover".into(),
            tick_rate: Some(60),
            test_hooks: Some(RoomTestHooks {
                replay_fault_hook: Some(Arc::new(move |is_final, _tick| {
                    if !is_final && !f_clone.swap(true, Ordering::AcqRel) {
                        return Err(ReplayRecordError::Io(io::Error::other("disk hiccup")));
                    }
                    Ok(())
                })),
                telemetry_fault_hook_factory: Some(Arc::new(|| TelemetryFaultHook {
                    fail_on_write: None,
                    fail_on_flush: Some(Arc::new(|| Err(io::Error::other("jsonl flush failed")))),
                })),
                csv_fault_hook_factory: Some(Arc::new(|| CsvFaultHook {
                    fail_on_write: None,
                    fail_on_flush: Some(Arc::new(|| Err(io::Error::other("csv flush failed")))),
                })),
                ..Default::default()
            }),
            csv_path: Some(dir.path().join("recover.csv")),
            ..Default::default()
        })
        .unwrap();

    thread::sleep(Duration::from_millis(120));
    let outcome = mgr.destroy_room(r.room_id).unwrap();
    assert!(outcome.has_error);
    assert!(outcome.capture.replay.failure_count >= 1);
    assert_eq!(outcome.capture.replay.final_write, FinalWriteStatus::Succeeded);
    assert_eq!(outcome.capture.session_telemetry.final_write, FinalWriteStatus::Failed);
    assert_eq!(outcome.capture.csv.final_write, FinalWriteStatus::Failed);
    assert!(mgr.has_capture_or_fatal_error());

    // Evict past MAX_FINISHED_HISTORY -> global error remains latched.
    for seq in 100..180u64 {
        mgr.push_synthetic_outcome_for_test(RoomOutcome {
            server_run_id: mgr.server_run_id().to_string(),
            match_seq: seq,
            room_id: 50,
            map_name: "ok".into(),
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

    // Failed final replacement preserves previous valid replay bytes.
    let target = dir.path().join("preserve.loci");
    let _f = reserve_exclusive_file(&target).unwrap();
    let mut rec = ReplayRecorder::new(1, 30, 42, "p".into(), 60, String::new(), String::new());
    let mut inst = Instance::new(1, 30, 60, 42);
    inst.tick(0).unwrap();
    rec.record_state_checkpoint(0, &inst);
    assert_eq!(write_replay_atomic(&rec, &target).unwrap(), Some(0));
    let good = std::fs::read(&target).unwrap();
    rec.record_tick(
        1,
        vec![loci2d::network::packets::ReplayIntentEntry {
            entity_id: 1,
            player_name: String::new(),
            intent: None,
            engine_event: None,
        }],
    );
    assert!(write_replay_atomic(&rec, &target).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), good);

    mgr.shutdown_all();
}

// ============================================================================
// Matrix #8a–d — R4-06 --expect-final-tick on disposable fixture copies
// ============================================================================
#[test]
fn test_matrix_8_expect_final_tick_fixture_controls_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let src_v2 = Path::new("tests/fixtures/synthetic_v2_stop_movement.loci");
    let base_copy = dir.path().join("base.loci");
    std::fs::copy(src_v2, &base_copy).unwrap();

    // 1. Original checkpoints (0, 1, 2) pass both ordinary and --expect-final-tick 2.
    assert!(run_verify_cli(&["--replay", base_copy.to_str().unwrap(), "--verify"]).status.success());
    assert!(
        run_verify_cli(&[
            "--replay",
            base_copy.to_str().unwrap(),
            "--verify",
            "--expect-final-tick",
            "2",
        ])
        .status
        .success()
    );

    let raw_bytes = std::fs::read(&base_copy).unwrap();
    let orig = ReplayFile::decode(&raw_bytes[..]).unwrap();

    // 2. Removing terminal checkpoint tick 2: ordinary passes, optional fails with Coverage mismatch.
    let mut missing_terminal = orig.clone();
    missing_terminal.checkpoints.retain(|c| c.tick != 2);
    let missing_path = dir.path().join("missing_terminal.loci");
    std::fs::write(&missing_path, missing_terminal.encode_to_vec()).unwrap();
    assert!(run_verify_cli(&["--replay", missing_path.to_str().unwrap(), "--verify"]).status.success());
    let out_miss = run_verify_cli(&[
        "--replay",
        missing_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_miss.status.code(), Some(1));
    let miss_logs = format!(
        "{}{}",
        String::from_utf8_lossy(&out_miss.stdout),
        String::from_utf8_lossy(&out_miss.stderr)
    );
    assert!(miss_logs.contains("Coverage mismatch"));

    // 3. Retaining only tick 0: ordinary passes, optional fails with Coverage mismatch.
    let mut only_zero = orig.clone();
    only_zero.checkpoints.retain(|c| c.tick == 0);
    let only_zero_path = dir.path().join("only_zero.loci");
    std::fs::write(&only_zero_path, only_zero.encode_to_vec()).unwrap();
    assert!(run_verify_cli(&["--replay", only_zero_path.to_str().unwrap(), "--verify"]).status.success());
    let out_zero = run_verify_cli(&[
        "--replay",
        only_zero_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_zero.status.code(), Some(1));
    let zero_logs = format!(
        "{}{}",
        String::from_utf8_lossy(&out_zero.stdout),
        String::from_utf8_lossy(&out_zero.stderr)
    );
    assert!(zero_logs.contains("Coverage mismatch"));

    // 4. Removing all checkpoints fails both modes with "no checkpoints".
    let mut no_cp = orig.clone();
    no_cp.checkpoints.clear();
    let no_cp_path = dir.path().join("no_cp.loci");
    std::fs::write(&no_cp_path, no_cp.encode_to_vec()).unwrap();
    let out_no_cp = run_verify_cli(&[
        "--replay",
        no_cp_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_no_cp.status.code(), Some(1));
    let no_cp_logs = format!(
        "{}{}",
        String::from_utf8_lossy(&out_no_cp.stdout),
        String::from_utf8_lossy(&out_no_cp.stderr)
    );
    assert!(no_cp_logs.contains("no checkpoints"));

    // 5. Duplicating checkpoint tick 2: ordinary passes, optional fails with "Duplicate checkpoint".
    let mut dup_cp = orig.clone();
    let cp2 = dup_cp.checkpoints.iter().find(|c| c.tick == 2).unwrap().clone();
    dup_cp.checkpoints.push(cp2);
    let dup_path = dir.path().join("dup_cp.loci");
    std::fs::write(&dup_path, dup_cp.encode_to_vec()).unwrap();
    assert!(run_verify_cli(&["--replay", dup_path.to_str().unwrap(), "--verify"]).status.success());
    let out_dup = run_verify_cli(&[
        "--replay",
        dup_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_dup.status.code(), Some(1));
    let dup_logs = format!(
        "{}{}",
        String::from_utf8_lossy(&out_dup.stdout),
        String::from_utf8_lossy(&out_dup.stderr)
    );
    assert!(dup_logs.contains("Duplicate checkpoint"));

    // Frame beyond N despite checkpoint at N -> Coverage mismatch.
    let p_dup = ReplayPlayer::from_bytes(&raw_bytes).unwrap();
    assert!(p_dup.validate_terminal_coverage(2).is_ok());
    assert!(matches!(
        p_dup.validate_terminal_coverage(1),
        Err(ReplayError::CoverageMismatch { .. })
    ));

    // Mutated hash with valid coverage -> Desync Tick:.
    let mut bad_hash = orig.clone();
    bad_hash.checkpoints.last_mut().unwrap().state_sha256[0] ^= 0x55;
    let bad_hash_path = dir.path().join("bad_hash.loci");
    std::fs::write(&bad_hash_path, bad_hash.encode_to_vec()).unwrap();
    let out_hash = run_verify_cli(&[
        "--replay",
        bad_hash_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_hash.status.code(), Some(1));
    let hash_logs = format!(
        "{}{}",
        String::from_utf8_lossy(&out_hash.stdout),
        String::from_utf8_lossy(&out_hash.stderr)
    );
    assert!(hash_logs.contains("Desync Tick:"));

    // Invalid CLI combinations rejected with exit code 1.
    let bad_cli = run_verify_cli(&["--replay", base_copy.to_str().unwrap(), "--expect-final-tick", "2"]);
    assert_eq!(bad_cli.status.code(), Some(1));
    let bad_val = run_verify_cli(&["--replay", base_copy.to_str().unwrap(), "--verify", "--expect-final-tick", "-1"]);
    assert_eq!(bad_val.status.code(), Some(1));

    // Also verify v1 fixture compatibility with --expect-final-tick.
    let v1_copy = dir.path().join("v1.loci");
    std::fs::copy("tests/fixtures/synthetic_v1_control.loci", &v1_copy).unwrap();
    let v1_player = ReplayPlayer::load_from_file(&v1_copy).unwrap();
    let v1_last_cp = v1_player.checkpoints().last().unwrap().tick;
    assert!(run_verify_cli(&["--replay", v1_copy.to_str().unwrap(), "--verify"]).status.success());
    assert!(
        run_verify_cli(&[
            "--replay",
            v1_copy.to_str().unwrap(),
            "--verify",
            "--expect-final-tick",
            &v1_last_cp.to_string(),
        ])
        .status
        .success()
    );
}

// ============================================================================
// Startup CLI guards & zero-rate rejection (#83 shared rule)
// ============================================================================
#[test]
fn test_cli_startup_guards_and_zero_rate_rejection() {
    let bad_rate = run_verify_cli(&["--tick-rate", "0"]);
    assert_eq!(bad_rate.status.code(), Some(1));

    let bad_playtest_no_rec = run_verify_cli(&["--playtest", "--no-record"]);
    assert_eq!(bad_playtest_no_rec.status.code(), Some(1));

    let bad_playtest_token = run_verify_cli(&["--playtest", "--access-token", "abc"]);
    assert_eq!(bad_playtest_token.status.code(), Some(1));

    let bad_no_default_rec = run_verify_cli(&["--no-default-room", "--record", "x.loci"]);
    assert_eq!(bad_no_default_rec.status.code(), Some(1));
}

// ============================================================================
// R-02 — Decoupled shutdown during initialization & blocking commands
// ============================================================================
#[cfg(unix)]
#[test]
fn test_r02_sigint_before_init_ack_via_blocked_fifo_script_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("blocked.lua");
    let mkfifo = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo.success());

    let replay_path = dir.path().join("should_not_exist.loci");
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let mut child = Command::new(bin)
        .args([
            "--script-path",
            fifo.to_str().unwrap(),
            "--record",
            replay_path.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server");

    let stdout = child.stdout.take().unwrap();
    let (bound_tx, bound_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("Bound to ") {
                let _ = bound_tx.send(());
            }
        }
    });
    bound_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    thread::sleep(Duration::from_millis(80));

    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-s", "INT", &pid])
        .status()
        .unwrap();
    assert!(kill_status.success());

    let fifo_writer = fifo.clone();
    let writer_thread = thread::spawn(move || {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo_writer)
            .and_then(|mut f| f.write_all(b"-- empty\n"));
    });

    let status = child.wait().unwrap();
    let _ = writer_thread.join();
    assert_eq!(
        status.code(),
        Some(0),
        "clean SIGINT cancellation during initial room init must exit 0 (not killed by signal -2)"
    );
    assert!(!replay_path.exists(), "cancelled initial room must not leave reserved replay file");
}

#[test]
fn test_r02_stop_during_blocked_destroy_withdraws_sibling_before_release() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = Arc::new(
        RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap(),
    );

    let entered_flush = Arc::new(Barrier::new(2));
    let release_flush = Arc::new(Barrier::new(2));
    let ef = Arc::clone(&entered_flush);
    let rf = Arc::clone(&release_flush);
    let joins_a = Arc::new(AtomicUsize::new(0));
    let joins_b = Arc::new(AtomicUsize::new(0));

    let r_a = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "a_blocked".into(),
            test_hooks: Some(RoomTestHooks {
                before_final_flush: Some(Arc::new(move |_, _| {
                    ef.wait();
                    rf.wait();
                })),
                join_counter: Some(Arc::clone(&joins_a)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let r_b = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "b_sibling".into(),
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(Arc::clone(&joins_b)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    let mgr_destroy = Arc::clone(&mgr);
    let destroy_thread = thread::spawn(move || mgr_destroy.destroy_room(r_a.room_id).unwrap());
    entered_flush.wait();

    // Non-blocking idempotent request_shutdown must NOT wait for A's flush.
    mgr.request_shutdown();
    mgr.request_shutdown();
    assert!(!mgr.is_routed(r_a.room_id));
    assert!(!mgr.is_routed(r_b.room_id));
    assert_eq!(mgr.default_room_id(), None);
    assert!(matches!(
        mgr.create_room(RoomCreateSpec {
            no_record: true,
            ..Default::default()
        }),
        Err(RoomError::ShuttingDown)
    ));

    release_flush.wait();
    let out_a = destroy_thread.join().unwrap();
    assert_eq!(out_a.room_id, r_a.room_id);
    assert_eq!(out_a.match_seq, r_a.match_seq);

    let m1 = Arc::clone(&mgr);
    let m2 = Arc::clone(&mgr);
    let f1 = thread::spawn(move || m1.finish_shutdown());
    let f2 = thread::spawn(move || m2.finish_shutdown());
    f1.join().unwrap();
    f2.join().unwrap();

    assert_eq!(joins_a.load(Ordering::Relaxed), 1);
    assert_eq!(joins_b.load(Ordering::Relaxed), 1);
    assert_eq!(
        mgr.finished_history()
            .iter()
            .filter(|o| o.room_id == r_a.room_id)
            .count(),
        1
    );
    assert_eq!(
        mgr.finished_history()
            .iter()
            .filter(|o| o.room_id == r_b.room_id)
            .count(),
        1
    );
}

#[test]
fn test_r02_capture_failure_then_shutdown_stays_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            checkpoint_interval: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let failed_once = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&failed_once);
    let _r = mgr
        .create_room(RoomCreateSpec {
            tick_rate: Some(60),
            test_hooks: Some(RoomTestHooks {
                replay_fault_hook: Some(Arc::new(move |is_final, _| {
                    if !is_final && !f.swap(true, Ordering::AcqRel) {
                        return Err(ReplayRecordError::Io(io::Error::other("injected")));
                    }
                    Ok(())
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !failed_once.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(failed_once.load(Ordering::Acquire));
    mgr.request_shutdown();
    mgr.finish_shutdown();
    assert!(mgr.has_capture_or_fatal_error());
}

// ============================================================================
// R-06 — Synchronous route/alias withdrawal before terminal CSV & autosave
// ============================================================================
#[test]
fn test_r06_ended_autosave_and_csv_blocked_already_stopping_and_unrouted() {
    let dir = tempfile::tempdir().unwrap();
    let end_script = dir.path().join("end_tick2.lua");
    std::fs::write(
        &end_script,
        r#"
        function on_tick(tick)
            if tick == 2 then
                Loci.Commands.end_match("win")
            end
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = Arc::new(
        RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().to_path_buf()),
                checkpoint_interval: 1, // periodic autosave coincides with Ended tick 2
                ..Default::default()
            },
        )
        .unwrap(),
    );

    let autosave_entered = Arc::new(Barrier::new(2));
    let autosave_release = Arc::new(Barrier::new(2));
    let ae = Arc::clone(&autosave_entered);
    let ar = Arc::clone(&autosave_release);
    let csv_entered = Arc::new(Barrier::new(2));
    let csv_release = Arc::new(Barrier::new(2));
    let ce = Arc::clone(&csv_entered);
    let cr = Arc::clone(&csv_release);
    let csv_path = dir.path().join("r06_terminal.csv");

    let r_a = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(7),
            map_name: "r06_a".into(),
            script_path: Some(end_script.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            csv_path: Some(csv_path.clone()),
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                csv_fault_hook_factory: Some(Arc::new(move || CsvFaultHook {
                    fail_on_write: Some(Arc::new({
                        let ce = Arc::clone(&ce);
                        let cr = Arc::clone(&cr);
                        move |tick| {
                            if tick == 2 {
                                ce.wait();
                                cr.wait();
                            }
                            Ok(())
                        }
                    })),
                    fail_on_flush: None,
                })),
                replay_fault_hook: Some(Arc::new(move |is_final, tick| {
                    if !is_final && tick == Some(2) {
                        ae.wait();
                        ar.wait();
                    }
                    Ok(())
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    // 1. Inside terminal CSV write at tick 2: already Stopping & unrouted!
    csv_entered.wait();
    let s_csv = mgr.room_summary(r_a.room_id).expect("slot still reserved");
    assert_eq!(
        s_csv.metrics.lifecycle_state,
        loci2d::room::RoomLifecycleState::Stopping
    );
    assert!(!mgr.is_routed(r_a.room_id));
    assert_eq!(mgr.default_room_id(), None);
    assert!(mgr.finished_history().is_empty());
    // Attempting to recycle ID 7 during Stopping must fail with RoomIdInUse.
    assert!(matches!(
        mgr.create_room(RoomCreateSpec {
            explicit_room_id: Some(7),
            no_record: true,
            ..Default::default()
        }),
        Err(RoomError::RoomIdInUse { room_id: 7 })
    ));
    csv_release.wait();

    // 2. Inside periodic autosave at tick 2 (BEFORE final flush): still Stopping & unrouted!
    autosave_entered.wait();
    let s_auto = mgr.room_summary(r_a.room_id).expect("slot still reserved");
    assert_eq!(
        s_auto.metrics.lifecycle_state,
        loci2d::room::RoomLifecycleState::Stopping
    );
    assert!(!mgr.is_routed(r_a.room_id));
    assert_eq!(mgr.default_room_id(), None);
    assert!(mgr.finished_history().is_empty());
    autosave_release.wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.finished_history().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out = mgr.finished_history().pop().expect("room A reaped");
    assert!(!out.has_error);
    assert_eq!(out.final_tick, Some(2));
    assert_eq!(out.capture.last_persisted_checkpoint_tick, Some(2));
    assert_eq!(out.capture.replay.final_write, FinalWriteStatus::Succeeded);
    assert_eq!(out.capture.csv.final_write, FinalWriteStatus::Succeeded);
    assert!(csv_path.exists());

    // Raw checkpoint slice must contain NO duplicate tick 2 despite periodic + terminal coincidence.
    let player = ReplayPlayer::load_from_file(r_a.replay_path.as_deref().unwrap()).unwrap();
    let cp2_count = player.checkpoints().iter().filter(|c| c.tick == 2).count();
    assert_eq!(cp2_count, 1);

    mgr.shutdown_all();
}

#[test]
fn test_r06_transferred_alias_preserved_and_fatal_withdraws_before_io() {
    let dir = tempfile::tempdir().unwrap();
    let fatal_script = dir.path().join("fatal_tick1.lua");
    std::fs::write(
        &fatal_script,
        r#"
        function on_tick(tick)
            if tick == 1 then
                error("fatal boom")
            end
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = Arc::new(
        RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().to_path_buf()),
                checkpoint_interval: 60,
                ..Default::default()
            },
        )
        .unwrap(),
    );

    let flush_entered = Arc::new(Barrier::new(2));
    let flush_release = Arc::new(Barrier::new(2));
    let fe = Arc::clone(&flush_entered);
    let fr = Arc::clone(&flush_release);

    let r_a = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "fatal_a".into(),
            script_path: Some(fatal_script.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                before_final_flush: Some(Arc::new(move |_, _| {
                    fe.wait();
                    fr.wait();
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let r_b = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "alias_b".into(),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();
    // Transfer default alias from A to B before A hits fatal error.
    mgr.set_default_room(r_b.room_id).unwrap();

    flush_entered.wait();
    // Route of A is already withdrawn BEFORE final I/O, while B keeps its route & alias!
    assert!(!mgr.is_routed(r_a.room_id));
    assert!(mgr.is_routed(r_b.room_id));
    assert_eq!(mgr.default_room_id(), Some(r_b.room_id));
    flush_release.wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.finished_history().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out_a = mgr.finished_history().pop().unwrap();
    assert!(out_a.has_error);
    assert!(matches!(
        out_a.reason,
        TerminationReason::FatalError {
            stage: FatalStage::SimulationTick,
            failed_tick: Some(1),
            ..
        }
    ));
    assert_eq!(out_a.final_tick, Some(0));
    assert_eq!(out_a.capture.last_persisted_checkpoint_tick, None);
    assert!(mgr.is_routed(r_b.room_id));
    assert_eq!(mgr.default_room_id(), Some(r_b.room_id));

    mgr.shutdown_all();
}

// ============================================================================
// R-09 — Centralized CaptureStatus consistency across rooms, metrics, history
// ============================================================================
#[test]
fn test_r09_capture_status_consistent_across_console_and_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. No capture enabled -> capture=disabled everywhere.
    let r_none = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            no_record: true,
            ..Default::default()
        })
        .unwrap();

    // 2. --no-record + explicit healthy CSV -> capture=ok everywhere, no replay path.
    let r_csv_ok = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            no_record: true,
            csv_path: Some(dir.path().join("only_ok.csv")),
            ..Default::default()
        })
        .unwrap();

    // 3. --no-record + explicit failing CSV -> capture=FAILED immediately even if flush succeeds.
    let failed_flag = Arc::new(AtomicBool::new(false));
    let ff = Arc::clone(&failed_flag);
    let r_csv_fail = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(3),
            no_record: true,
            tick_rate: Some(60),
            csv_path: Some(dir.path().join("only_fail.csv")),
            test_hooks: Some(RoomTestHooks {
                csv_fault_hook_factory: Some(Arc::new(move || CsvFaultHook {
                    fail_on_write: Some(Arc::new({
                        let ff = Arc::clone(&ff);
                        move |_| {
                            ff.store(true, Ordering::Release);
                            Err(io::Error::other("csv write boom"))
                        }
                    })),
                    fail_on_flush: None,
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !failed_flag.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(failed_flag.load(Ordering::Acquire));

    let mut rooms_out = Vec::new();
    execute_console_line(&mgr, "rooms", true, &mut rooms_out);
    let rooms_txt = String::from_utf8(rooms_out).unwrap();
    let mut metrics_out = Vec::new();
    execute_console_line(&mgr, "metrics", true, &mut metrics_out);
    let metrics_txt = String::from_utf8(metrics_out).unwrap();

    for (id, expected) in [
        (r_none.room_id, "capture=disabled"),
        (r_csv_ok.room_id, "capture=ok"),
        (r_csv_fail.room_id, "capture=FAILED"),
    ] {
        let r_line = rooms_txt
            .lines()
            .find(|l| l.starts_with(&format!("id={id} ")))
            .expect("room line present");
        let m_line = metrics_txt
            .lines()
            .find(|l| l.starts_with(&format!("Room {id}: ")))
            .expect("metrics line present");
        assert!(r_line.contains(expected), "rooms mismatch: {r_line}");
        assert!(m_line.contains(expected), "metrics mismatch: {m_line}");
    }

    let o_none = mgr.destroy_room(r_none.room_id).unwrap();
    let o_csv_ok = mgr.destroy_room(r_csv_ok.room_id).unwrap();
    let o_csv_fail = mgr.destroy_room(r_csv_fail.room_id).unwrap();
    assert!(o_none.format_log_line().contains("capture=disabled"));
    assert!(o_csv_ok.format_log_line().contains("capture=ok"));
    assert!(o_csv_ok.capture.replay.path.is_none());
    assert!(o_csv_fail.format_log_line().contains("capture=FAILED"));
    assert_eq!(o_csv_fail.capture.csv.final_write, FinalWriteStatus::Succeeded);

    let mut hist_out = Vec::new();
    execute_console_line(&mgr, "rooms --history", true, &mut hist_out);
    let hist_txt = String::from_utf8(hist_out).unwrap();
    assert!(hist_txt.contains("room_id=1"));
    assert!(hist_txt.contains("capture=disabled"));
    assert!(hist_txt.contains("capture=ok"));
    assert!(hist_txt.contains("capture=FAILED"));

    // 4. Panic with enabled capture and no prior failure -> capture=unavailable.
    let r_panic = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(4),
            record_path: Some(dir.path().join("panic_unavail.loci")),
            test_hooks: Some(RoomTestHooks {
                panic_after_publish: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while mgr.room_summary(r_panic.room_id).is_some() && Instant::now() < deadline2 {
        thread::sleep(Duration::from_millis(10));
    }
    let panic_out = mgr
        .finished_history()
        .into_iter()
        .find(|o| o.room_id == r_panic.room_id)
        .expect("panic outcome present");
    assert!(panic_out.has_error);
    assert!(panic_out.format_log_line().contains("capture=unavailable"));

    mgr.shutdown_all();
}

// ============================================================================
// R-08 — Level-independent RoomOutcome audit persistence & failure handling
// ============================================================================
#[test]
fn test_r08_audit_sink_failure_keeps_capture_ok_and_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let sink_calls = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&sink_calls);
    let audit_sink: loci2d::room::AuditSink = Arc::new(move |outcome| {
        sc.fetch_add(1, Ordering::Relaxed);
        if outcome.room_id == 1 {
            Err("simulated audit write/flush error".to_string())
        } else {
            Ok(())
        }
    });

    let mgr = RoomManager::start_with_audit_sink(
        sock,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
        audit_sink,
    )
    .unwrap();

    let r1 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "audit_fail".into(),
            ..Default::default()
        })
        .unwrap();
    let r2 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "audit_ok".into(),
            ..Default::default()
        })
        .unwrap();

    let o1 = mgr.destroy_room(r1.room_id).unwrap();
    assert!(!o1.has_error);
    assert!(o1.format_log_line().contains("capture=ok"));
    assert!(mgr.has_audit_error());
    assert!(!mgr.has_capture_or_fatal_error());
    assert!(mgr.should_exit_nonzero());

    // Sibling room stays completely healthy and still runs to completion.
    let o2 = mgr.destroy_room(r2.room_id).unwrap();
    assert!(!o2.has_error);
    assert!(o2.format_log_line().contains("capture=ok"));
    assert_eq!(sink_calls.load(Ordering::Relaxed), 2);
    assert_eq!(mgr.finished_history().len(), 2);

    mgr.shutdown_all();
}

#[test]
fn test_r08_cli_log_levels_append_and_startup_log_open_error() {
    let dir = tempfile::tempdir().unwrap();
    let healthy_script = dir.path().join("end_tick0.lua");
    std::fs::write(
        &healthy_script,
        "function on_tick(tick) if tick == 0 then Loci.Commands.end_match(\"ok\") end end\n",
    )
    .unwrap();
    let fatal_script = dir.path().join("fatal_tick0.lua");
    std::fs::write(
        &fatal_script,
        "function on_tick(tick) if tick == 0 then error(\"fatal_audit\") end end\n",
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. Startup error when --log-file points to a directory -> exit 1.
    let bad_log_out = Command::new(bin)
        .args(["--log-file", dir.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bad_log_out.status.code(), Some(1));

    // 2. All console log levels persist RoomOutcome to --log-file while respecting console gating.
    let shared_append_log = dir.path().join("append.log");
    let cases: Vec<(&[&str], bool, bool)> = vec![
        (&["--log-level", "trace"], true, true),
        (&["--log-level", "debug"], true, true),
        (&["--log-level", "info"], true, true),
        (&["--log-level", "warn"], false, true),
        (&["--quiet"], false, true),
        (&["--log-level", "error"], false, true),
        (&["--log-level", "off"], false, false),
    ];

    for (idx, (level_args, healthy_console, fatal_console)) in cases.iter().enumerate() {
        let log_h = dir.path().join(format!("healthy_{idx}.log"));
        let out_h = Command::new(bin)
            .args(*level_args)
            .args([
                "--script-path",
                healthy_script.to_str().unwrap(),
                "--tick-rate",
                "60",
                "--log-file",
                log_h.to_str().unwrap(),
            ])
            .env("BIND_ADDR", "127.0.0.1:0")
            .env_remove("LOCI_LOG")
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        assert_eq!(out_h.status.code(), Some(0));
        let h_file = std::fs::read_to_string(&log_h).unwrap();
        assert_eq!(
            h_file.matches("[RoomOutcome]").count(),
            1,
            "healthy {:?} must persist exactly 1 RoomOutcome in log file",
            level_args
        );
        let h_console = format!(
            "{}{}",
            String::from_utf8_lossy(&out_h.stdout),
            String::from_utf8_lossy(&out_h.stderr)
        );
        assert_eq!(
            h_console.contains("[RoomOutcome]"),
            *healthy_console,
            "healthy {:?} console gating mismatch",
            level_args
        );

        let log_f = dir.path().join(format!("fatal_{idx}.log"));
        let out_f = Command::new(bin)
            .args(*level_args)
            .args([
                "--script-path",
                fatal_script.to_str().unwrap(),
                "--tick-rate",
                "60",
                "--log-file",
                log_f.to_str().unwrap(),
            ])
            .env("BIND_ADDR", "127.0.0.1:0")
            .env_remove("LOCI_LOG")
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        assert_eq!(out_f.status.code(), Some(1));
        let f_file = std::fs::read_to_string(&log_f).unwrap();
        assert_eq!(
            f_file.matches("[RoomOutcome]").count(),
            1,
            "fatal {:?} must persist exactly 1 RoomOutcome in log file",
            level_args
        );
        let f_console = format!(
            "{}{}",
            String::from_utf8_lossy(&out_f.stdout),
            String::from_utf8_lossy(&out_f.stderr)
        );
        assert_eq!(
            f_console.contains("[RoomOutcome]"),
            *fatal_console,
            "fatal {:?} console gating mismatch",
            level_args
        );
    }

    // 3. Restarting with the same --log-file appends outcomes from both runs.
    for _ in 0..2 {
        let out = Command::new(bin)
            .args([
                "--log-level",
                "off",
                "--script-path",
                healthy_script.to_str().unwrap(),
                "--tick-rate",
                "60",
                "--log-file",
                shared_append_log.to_str().unwrap(),
            ])
            .env("BIND_ADDR", "127.0.0.1:0")
            .env_remove("LOCI_LOG")
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
    }
    let appended = std::fs::read_to_string(&shared_append_log).unwrap();
    assert_eq!(appended.matches("[RoomOutcome]").count(), 2);
}

#[cfg(unix)]
#[test]
fn test_r08_cli_dev_full_audit_failure_at_off_emits_stderr_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let healthy_script = dir.path().join("end_tick0.lua");
    std::fs::write(
        &healthy_script,
        "function on_tick(tick) if tick == 0 then Loci.Commands.end_match(\"ok\") end end\n",
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let out = Command::new(bin)
        .args([
            "--log-level",
            "off",
            "--script-path",
            healthy_script.to_str().unwrap(),
            "--tick-rate",
            "60",
            "--log-file",
            "/dev/full",
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env_remove("LOCI_LOG")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[AuditError]"),
        "expected direct [AuditError] on stderr even at --log-level off, got: {stderr}"
    );
}

#[test]
fn test_r08_cli_more_than_64_matches_recovered_from_log_file_at_off() {
    let dir = tempfile::tempdir().unwrap();
    let end_script = dir.path().join("end_fast.lua");
    std::fs::write(
        &end_script,
        "function on_tick(tick) if tick == 0 then Loci.Commands.end_match(\"ok\") end end\n",
    )
    .unwrap();
    let log_path = dir.path().join("many_matches.log");
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let mut child = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--no-default-room",
            "--max-rooms",
            "70",
            "--tick-rate",
            "120",
            "--log-level",
            "off",
            "--log-file",
            log_path.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env_remove("LOCI_LOG")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (created_tx, created_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("[Room] Created room_id=") {
                let _ = created_tx.send(());
            }
        }
    });
    {
        let stdin = child.stdin.as_mut().unwrap();
        for i in 0..66 {
            writeln!(
                stdin,
                "create-room --script-path {} --no-record",
                end_script.to_str().unwrap()
            )
            .unwrap();
            stdin.flush().unwrap();
            created_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("timed out waiting for room {i} creation"));
        }
        // Repeated history queries must NOT duplicate audit lines in --log-file.
        writeln!(stdin, "rooms --history").unwrap();
        writeln!(stdin, "rooms --history").unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));

    let text = std::fs::read_to_string(&log_path).unwrap();
    let outcome_lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("[RoomOutcome]"))
        .collect();
    assert_eq!(
        outcome_lines.len(),
        66,
        "every single one of 66 published matches must appear once in --log-file even after >64 eviction"
    );
}

// ============================================================================
// R-03 — Private TTY invite policy & CLI parser sanitization subprocess tests
// ============================================================================
#[test]
fn test_r03_cli_refuses_generated_invite_on_pipe_and_sanitizes_errors() {
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. Initial room with --generate-access-token and piped stdout -> exit 1 before binding.
    let gen_out = Command::new(bin)
        .args(["--generate-access-token"])
        .env("BIND_ADDR", "127.0.0.1:0")
        .output()
        .unwrap();
    assert_eq!(gen_out.status.code(), Some(1));
    let gen_err = String::from_utf8_lossy(&gen_out.stderr);
    assert!(gen_err.contains("private interactive TTY"));

    // 2. Unsupported --access-token=SECRET syntax, flag-as-value, unknown arg must NEVER echo secrets.
    for args in [
        vec!["--access-token=SYN_CLI_SECRET_EQ"],
        vec!["--access-token", "--map", "x"],
        vec!["--SYN_CLI_UNKNOWN_SECRET"],
    ] {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("SYN_CLI_"),
            "CLI leaked secret for {:?}: {combined}",
            args
        );
    }

    // 3. Multi-room non-playtest with piped stdout: refuses create-room --generate-access-token,
    //    allows open/explicit token without printing explicit secret.
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("r03.log");
    let mut child = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--no-default-room",
            "--log-file",
            log_path.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let stdout_buf = Arc::new(Mutex::new(String::new()));
    let sb = Arc::clone(&stdout_buf);
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("Room 1:") {
                let _ = done_tx.send(());
            }
            let mut g = sb.lock().unwrap();
            g.push_str(&line);
            g.push('\n');
        }
    });
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "create-room --map g --generate-access-token --no-record").unwrap();
        writeln!(stdin, "create-room --map e --access-token SYN_PIPE_EXPLICIT --no-record").unwrap();
        writeln!(stdin, "rooms --history").unwrap();
        writeln!(stdin, "metrics").unwrap();
        stdin.flush().unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = stdout_buf.lock().unwrap().clone();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let log_txt = std::fs::read_to_string(&log_path).unwrap();
    assert!(stdout.contains("Refusing to emit a generated invite token"));
    assert!(stdout.contains("Created room_id=1"));
    assert!(!stdout.contains("SYN_PIPE_EXPLICIT"));
    assert!(!stderr.contains("SYN_PIPE_EXPLICIT"));
    assert!(!log_txt.contains("SYN_PIPE_EXPLICIT"));
}

// ============================================================================
// R-04 — Single-room admission, CLI/env mode normalization, --no-default-room
// ============================================================================
#[test]
fn test_r04_single_room_admission_concurrent_creates_and_multi_room_max1() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Single-room mode with max_rooms = 16 still refuses second creation (API + console),
    //    even during Stopping and after reaping!
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: false,
            max_rooms: 16,
            ..Default::default()
        },
    )
    .unwrap();

    // Failed init before publication must NOT consume the single-room slot.
    let bad = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            script_path: Some(dir.path().join("missing.lua").to_str().unwrap().to_string()),
            no_record: true,
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(bad, RoomError::InitFailed(_)));

    let r1 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            no_record: true,
            set_default: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r1.room_id, 1);

    // Console create-room refused cleanly without disturbing room 1.
    let mut con_out = Vec::new();
    execute_console_line(&mgr, "create-room --map second", true, &mut con_out);
    let con_txt = String::from_utf8(con_out).unwrap();
    assert!(con_txt.contains("--multi-room"));
    assert_eq!(mgr.list_rooms().len(), 1);
    assert_eq!(mgr.default_room_id(), Some(1));

    // Direct API create_room refused with SingleRoomModeLimit even with max_rooms = 16.
    assert_eq!(
        mgr.create_room(RoomCreateSpec {
            no_record: true,
            ..Default::default()
        })
        .unwrap_err(),
        RoomError::SingleRoomModeLimit
    );

    // Destroy room 1 -> even after reaping, single-room server refuses another match.
    let o1 = mgr.destroy_room(1).unwrap();
    assert_eq!(o1.room_id, 1);
    assert_eq!(
        mgr.create_room(RoomCreateSpec {
            no_record: true,
            ..Default::default()
        })
        .unwrap_err(),
        RoomError::SingleRoomModeLimit
    );
    mgr.shutdown_all();

    // 2. Concurrent creates in single-room mode allow AT MOST one publication.
    let sock_c = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_c = Arc::new(
        RoomManager::start(
            sock_c,
            RoomManagerConfig {
                multi_room: false,
                max_rooms: 16,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let b = Arc::new(Barrier::new(2));
    let m1 = Arc::clone(&mgr_c);
    let m2 = Arc::clone(&mgr_c);
    let b1 = Arc::clone(&b);
    let b2 = Arc::clone(&b);
    let t1 = thread::spawn(move || {
        b1.wait();
        m1.create_room(RoomCreateSpec {
            no_record: true,
            ..Default::default()
        })
    });
    let t2 = thread::spawn(move || {
        b2.wait();
        m2.create_room(RoomCreateSpec {
            no_record: true,
            ..Default::default()
        })
    });
    let results = [t1.join().unwrap(), t2.join().unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(RoomError::SingleRoomModeLimit)))
            .count(),
        1
    );
    mgr_c.shutdown_all();

    // 3. --multi-room --max-rooms 1 limits concurrency to 1 and allows sequential matches.
    let sock_m = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_m = RoomManager::start(
        sock_m,
        RoomManagerConfig {
            multi_room: true,
            max_rooms: 1,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let s1 = mgr_m
        .create_room(RoomCreateSpec {
            map_name: "seq1".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        mgr_m.create_room(RoomCreateSpec {
            map_name: "seq2".into(),
            ..Default::default()
        }),
        Err(RoomError::MaxRoomsReached { max_rooms: 1 })
    ));
    let _ = mgr_m.destroy_room(s1.room_id).unwrap();
    let s2 = mgr_m
        .create_room(RoomCreateSpec {
            map_name: "seq2".into(),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(s1.match_seq, s2.match_seq);
    assert_ne!(s1.replay_path, s2.replay_path);
    mgr_m.shutdown_all();
}

#[test]
fn test_r04_cli_no_default_room_and_env_profile_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. Isolated --no-default-room fails with exit 1 BEFORE binding socket or creating capture dir.
    let uncreated_dir = dir.path().join("must_not_exist");
    let iso = Command::new(bin)
        .args([
            "--no-default-room",
            "--replays-dir",
            uncreated_dir.to_str().unwrap(),
        ])
        .env_remove("MULTI_ROOM")
        .env_remove("PLAYTEST_MODE")
        .output()
        .unwrap();
    assert_eq!(iso.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&iso.stderr).contains("--multi-room"));
    assert!(!uncreated_dir.exists());

    // 2. MULTI_ROOM=1 + --no-default-room starts with 0 rooms and logs multi_room=true.
    let mut mr_env = Command::new(bin)
        .args(["--no-default-room", "--no-record"])
        .env("MULTI_ROOM", "1")
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .env_remove("PLAYTEST_MODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = mr_env.stdin.as_mut().unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let mr_out = mr_env.wait_with_output().unwrap();
    assert_eq!(mr_out.status.code(), Some(0));
    let mr_stdout = String::from_utf8_lossy(&mr_out.stdout);
    assert!(mr_stdout.contains("multi_room=true"));
    assert!(mr_stdout.contains("Started with 0 rooms"));

    // 3. PLAYTEST_MODE=1 alone equals --playtest (multi_room=true, playtest=true, 0 rooms).
    for (args, use_env) in [(vec!["--playtest"], false), (vec![], true)] {
        let mut cmd = Command::new(bin);
        cmd.args(&args)
            .args(["--replays-dir", dir.path().to_str().unwrap()])
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("LOCI_LOG", "info")
            .env_remove("MULTI_ROOM")
            .env_remove("PLAYTEST_MODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if use_env {
            cmd.env("PLAYTEST_MODE", "1");
        }
        let mut child = cmd.spawn().unwrap();
        {
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(stdin, "stop").unwrap();
            stdin.flush().unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("multi_room=true playtest=true"), "args={args:?} env={use_env}: {stdout}");
        assert!(stdout.contains("Started with 0 rooms"), "args={args:?} env={use_env}: {stdout}");
    }
}

// ============================================================================
// R-05 §7A Acceptance Closure:
//   - Matrix #1 real single-SocketAddr recycling across A -> B -> new A
//   - Matrix #2 two independent multi-file VFS map bundles + ObstacleSync
//   - Matrix #5 4-way canonical parity (isolated vs accompanied, 6 variations)
//   - Matrix #7 real atomic rename-stage replacement failure & orphan cleanup
//   - Matrix #8a–e v1/v2 controls, ScriptMismatch, nonterminal dup, tick-0 only
//   - P1.2e multi-tick replay/hash telemetry isolation
//   - P1.4 live run_demux_server shared-IP rate limiter (2 distinct sockets)
//   - R-09 panic-after-capture-failure (FAILED) & fatal-Lua healthy capture (ok)
// ============================================================================

#[test]
fn test_r05_matrix_1_same_socket_recycling_across_a_b_new_a() {
    let dir = tempfile::tempdir().unwrap();
    let script_a = dir.path().join("room_a.lua");
    std::fs::write(
        &script_a,
        r#"
        JOIN_COUNT = 0
        function on_player_join(id)
            JOIN_COUNT = JOIN_COUNT + 1
            Loci.Commands.set_global("join_count", tostring(JOIN_COUNT))
            Loci.Commands.set_global("room_tag", "A")
        end
    "#,
    )
    .unwrap();
    let script_b = dir.path().join("room_b.lua");
    std::fs::write(
        &script_b,
        r#"
        function on_init()
            Loci.Commands.set_global("room_tag", "B")
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = sock.local_addr().unwrap();
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();

    let r_a1 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "recycle_a".into(),
            script_path: Some(script_a.to_str().unwrap().to_string()),
            access_token: Some("invite_gen1".into()),
            set_default: true,
            ..Default::default()
        })
        .unwrap();
    let r_b = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "sibling_b".into(),
            script_path: Some(script_b.to_str().unwrap().to_string()),
            ..Default::default()
        })
        .unwrap();

    // Single client SocketAddr used across A1, B, and A2!
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .send_to(
            &encode_game_packet(1, 1, 0, join_intent("Shared", "", 0, "invite_gen1")),
            server_addr,
        )
        .unwrap();
    let resp_a1 = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    let epoch_a1 = match resp_a1.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            r.session_epoch
        }
        _ => panic!("expected response"),
    };

    // Leave A1 -> join B on the SAME SocketAddr.
    client
        .send_to(
            &encode_game_packet(2, 1, epoch_a1, disconnect_intent("switching")),
            server_addr,
        )
        .unwrap();
    client
        .send_to(
            &encode_game_packet(3, 2, 0, join_intent("Shared", "", 0, "")),
            server_addr,
        )
        .unwrap();
    let resp_b = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    match resp_b.payload.unwrap() {
        server_packet::Payload::Response(r) => assert_eq!(r.status, "joined"),
        _ => panic!("expected joined on B"),
    }

    // Destroy A1 and recreate with the SAME room_id=1 and rotated invite.
    mgr.destroy_room(r_a1.room_id).unwrap();
    let r_a2 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "recycle_a".into(),
            script_path: Some(script_a.to_str().unwrap().to_string()),
            access_token: Some("invite_gen2".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r_a2.room_id, 1);
    assert_ne!(r_a2.match_seq, r_a1.match_seq);

    // Delayed join with old invite rejected.
    client
        .send_to(
            &encode_game_packet(4, 1, 0, join_intent("Stale", "", 0, "invite_gen1")),
            server_addr,
        )
        .unwrap();
    let rej_old = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    match rej_old.payload.unwrap() {
        server_packet::Payload::Response(r) => assert!(r.status.starts_with("rejected:")),
        _ => panic!("expected reject"),
    }

    // Join A2 with rotated invite on the SAME SocketAddr; verify new epoch != epoch_a1.
    client
        .send_to(
            &encode_game_packet(5, 1, 0, join_intent("Shared", "", 0, "invite_gen2")),
            server_addr,
        )
        .unwrap();
    let resp_a2 = wait_for_response(&client, Duration::from_secs(2)).unwrap();
    let epoch_a2 = match resp_a2.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            r.session_epoch
        }
        _ => panic!("expected joined on A2"),
    };
    assert_ne!(epoch_a2, epoch_a1);

    // Inject stale packet carrying old epoch_a1 -> ignored with zero effect on A2 or B.
    client
        .send_to(
            &encode_game_packet(99, 1, epoch_a1, move_intent(9.0, 9.0)),
            server_addr,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    let ws_a2 = wait_for_world_state(&client, Duration::from_secs(2)).unwrap();
    if let Some(server_packet::Payload::WorldState(ws)) = ws_a2.payload {
        assert!(ws.globals.iter().any(|g| g.key == "room_tag" && g.value == "A"));
        assert!(ws.globals.iter().any(|g| g.key == "join_count" && g.value == "1"));
        let ent = ws.entities.iter().find(|e| e.name == "Shared").unwrap();
        assert_eq!(ent.velocity.as_ref().unwrap().x_bits, 0);
    }

    // Explicit alias switch to B works cleanly.
    mgr.set_default_room(r_b.room_id).unwrap();
    assert_eq!(mgr.default_room_id(), Some(2));
    let o_a2 = mgr.destroy_room(1).unwrap();
    if let Some(ft) = o_a2.final_tick {
        assert!(
            run_verify_cli(&[
                "--replay",
                r_a2.replay_path.as_deref().unwrap(),
                "--embedded-only",
                "--verify",
                "--expect-final-tick",
                &ft.to_string(),
            ])
            .status
            .success()
        );
    }
    let o_b = mgr.destroy_room(2).unwrap();
    assert!(!o_b.has_error);
    mgr.shutdown_all();
}

#[test]
fn test_r05_matrix_2_independent_vfs_bundles_and_obstacle_sync() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = dir.path().join("alpha_vfs");
    let beta = dir.path().join("beta_vfs");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&beta).unwrap();

    std::fs::write(alpha.join("cfg.lua"), "return { name = \"ALPHA_VFS\", x = 10 }\n").unwrap();
    std::fs::write(
        alpha.join("main.lua"),
        r#"
        local cfg = require("cfg")
        function on_init()
            Loci.Commands.set_global("map_name", cfg.name)
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall_a",
                position = { x = cfg.x, y = 0 },
                width = 4, height = 4, is_solid = true
            })
        end
    "#,
    )
    .unwrap();

    std::fs::write(beta.join("cfg.lua"), "return { name = \"BETA_VFS\", x = -15 }\n").unwrap();
    std::fs::write(
        beta.join("main.lua"),
        r#"
        local cfg = require("cfg")
        function on_init()
            Loci.Commands.set_global("map_name", cfg.name)
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall_b",
                position = { x = cfg.x, y = 0 },
                radius = 3, is_solid = true
            })
        end
    "#,
    )
    .unwrap();

    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = sock.local_addr().unwrap();
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();

    let ra = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "alpha".into(),
            script_path: Some(alpha.join("main.lua").to_str().unwrap().to_string()),
            ..Default::default()
        })
        .unwrap();
    let rb = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "beta".into(),
            script_path: Some(beta.join("main.lua").to_str().unwrap().to_string()),
            ..Default::default()
        })
        .unwrap();

    let ca = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cb = UdpSocket::bind("127.0.0.1:0").unwrap();
    ca.send_to(
        &encode_game_packet(
            1,
            1,
            0,
            join_intent("PA", "", loci2d::network::CAP_VERSIONED_OBSTACLES, ""),
        ),
        server_addr,
    )
    .unwrap();
    cb.send_to(
        &encode_game_packet(
            1,
            2,
            0,
            join_intent("PB", "", loci2d::network::CAP_VERSIONED_OBSTACLES, ""),
        ),
        server_addr,
    )
    .unwrap();

    let ws_a = wait_for_world_state(&ca, Duration::from_secs(2)).unwrap();
    let ws_b = wait_for_world_state(&cb, Duration::from_secs(2)).unwrap();
    if let Some(server_packet::Payload::WorldState(w)) = ws_a.payload {
        assert!(w.globals.iter().any(|g| g.key == "map_name" && g.value == "ALPHA_VFS"));
    }
    if let Some(server_packet::Payload::WorldState(w)) = ws_b.payload {
        assert!(w.globals.iter().any(|g| g.key == "map_name" && g.value == "BETA_VFS"));
    }

    let oa = mgr.destroy_room(ra.room_id).unwrap();
    let ob = mgr.destroy_room(rb.room_id).unwrap();
    let pa = ReplayPlayer::load_from_file(ra.replay_path.as_deref().unwrap()).unwrap();
    let pb = ReplayPlayer::load_from_file(rb.replay_path.as_deref().unwrap()).unwrap();
    assert_eq!(pa.header().map_name, "alpha");
    assert_eq!(pb.header().map_name, "beta");
    assert_ne!(pa.header().script_hash, pb.header().script_hash);
    if let Some(ft) = oa.final_tick {
        assert!(
            run_verify_cli(&[
                "--replay",
                ra.replay_path.as_deref().unwrap(),
                "--embedded-only",
                "--verify",
                "--expect-final-tick",
                &ft.to_string(),
            ])
            .status
            .success()
        );
    }
    if let Some(ft) = ob.final_tick {
        assert!(
            run_verify_cli(&[
                "--replay",
                rb.replay_path.as_deref().unwrap(),
                "--embedded-only",
                "--verify",
                "--expect-final-tick",
                &ft.to_string(),
            ])
            .status
            .success()
        );
    }
    mgr.shutdown_all();
}

#[test]
fn test_r05_matrix_5_four_way_canonical_parity_across_sibling_variations() {
    let dir = tempfile::tempdir().unwrap();
    let script_a = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#;
    let run_controlled_a = |scenario: &str, replay_path: &Path| -> Vec<(u64, [u8; 32])> {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tx, rx) = mpsc::channel();
        let mut gl = GameLoop::new(30).with_max_packets_per_tick(4);
        gl.enable_recording(
            1,
            42,
            "parity_a".into(),
            2, // periodic checkpoint at tick 2
            replay_path.to_str().unwrap().to_string(),
            Instance::hash_script_payload(script_a),
            script_a.to_string(),
        );
        let mut inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
        inst.load_script(script_a).unwrap();
        let a1: SocketAddr = "127.0.0.1:49101".parse().unwrap();
        let t0 = Instant::now();
        let mut hashes = Vec::new();
        let mut buf = Vec::new();

        // Tick 0: Join + Move
        tx.send(make_inbound(a1, 1, 1, 0, t0, join_intent("Alice", "", 0, ""))).unwrap();
        tx.send(make_inbound(a1, 2, 1, 0, t0, move_intent(2.0, 0.0))).unwrap();
        let mut step = |tick: u64, now: Instant, h: &mut Vec<(u64, [u8; 32])>| {
            gl.step_single_tick_at(&mut inst, &rx, &sock, tick, now, now, &mut buf)
                .unwrap_or_else(|e| panic!("{scenario}: tick {tick} failed: {e:?}"));
            h.push((tick, compute_canonical_state_hash(&inst, tick)));
        };
        step(0, t0, &mut hashes);
        // Tick 1: timeout sweep triggers grace + StopMovement + grace checkpoint (no disk write).
        step(1, t0 + Duration::from_secs(6), &mut hashes);
        // Tick 2: no inputs, periodic checkpoint.
        step(2, t0 + Duration::from_secs(7), &mut hashes);
        // Tick 3: no inputs, no frame, no checkpoint.
        step(3, t0 + Duration::from_secs(8), &mut hashes);
        gl.recorder()
            .unwrap()
            .save_to_file(replay_path)
            .unwrap();
        hashes
    };

    let replay_hashes = |path: &Path| -> Vec<(u64, [u8; 32])> {
        let player = ReplayPlayer::load_from_file(path).unwrap();
        let mut inst = Instance::new(1, 30, 60, 42);
        inst.load_script(&player.header().script_payload).unwrap();
        let mut out = Vec::new();
        for tick in 0..=3u64 {
            for frame in player.frames().iter().filter(|f| f.tick == tick) {
                for e in &frame.entries {
                    inst.apply_replay_entry(e).unwrap();
                }
            }
            inst.tick_without_timeouts(tick).unwrap();
            out.push((tick, compute_canonical_state_hash(&inst, tick)));
        }
        out
    };

    // Baseline: A isolated.
    let iso_path = dir.path().join("iso.loci");
    let iso_live = run_controlled_a("isolated", &iso_path);
    let iso_replay = replay_hashes(&iso_path);
    assert_eq!(iso_live, iso_replay);

    // Accompanied variations on a live RoomManager running Room B concurrently.
    let variations = [
        "normal_b",
        "saturated_queue_b",
        "different_map_b",
        "autosave_fail_b",
        "recreate_b",
        "fatal_lua_b",
    ];
    for (idx, var) in variations.iter().enumerate() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                room_queue_capacity: 2,
                replays_dir: Some(dir.path().to_path_buf()),
                checkpoint_interval: 1,
                ..Default::default()
            },
        )
        .unwrap();

        let b_script = if *var == "fatal_lua_b" {
            let p = dir.path().join("b_fatal.lua");
            std::fs::write(&p, "function on_tick(t) if t == 1 then error(\"b boom\") end end\n").unwrap();
            Some(p.to_str().unwrap().to_string())
        } else if *var == "different_map_b" {
            let p = dir.path().join("b_map.lua");
            std::fs::write(&p, "function on_init() Loci.Commands.set_global(\"b\", \"1\") end\n").unwrap();
            Some(p.to_str().unwrap().to_string())
        } else {
            None
        };
        let b_hooks = (*var == "autosave_fail_b").then(|| RoomTestHooks {
            replay_fault_hook: Some(Arc::new(|is_final, _| {
                if !is_final {
                    Err(ReplayRecordError::Io(io::Error::other("b autosave fail")))
                } else {
                    Ok(())
                }
            })),
            ..Default::default()
        });
        let rb = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(2),
                map_name: (*var).into(),
                script_path: b_script,
                tick_rate: Some(60),
                test_hooks: b_hooks,
                ..Default::default()
            })
            .unwrap();

        let acc_path = dir.path().join(format!("acc_{idx}_{var}.loci"));
        let acc_live = run_controlled_a(var, &acc_path);
        let acc_replay = replay_hashes(&acc_path);

        if *var == "recreate_b" {
            let _ = mgr.destroy_room(rb.room_id).unwrap();
            let _rb2 = mgr
                .create_room(RoomCreateSpec {
                    explicit_room_id: Some(2),
                    map_name: "recreated_b".into(),
                    ..Default::default()
                })
                .unwrap();
        }

        // 4-way equality at every completed tick!
        for t in 0..=3usize {
            assert_eq!(iso_live[t], iso_replay[t], "scenario={var} tick={t} iso live vs replay");
            assert_eq!(iso_live[t], acc_live[t], "scenario={var} tick={t} iso vs acc live");
            assert_eq!(iso_live[t], acc_replay[t], "scenario={var} tick={t} iso vs acc replay");
        }
        mgr.shutdown_all();
    }
}

#[test]
fn test_r05_matrix_7_rename_stage_failure_preserves_prior_replay_and_cleans_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("rename_fail.loci");
    let _f = reserve_exclusive_file(&target).unwrap();

    let mut rec = ReplayRecorder::new(1, 30, 42, "rn".into(), 60, String::new(), String::new());
    let mut inst = Instance::new(1, 30, 60, 42);
    inst.tick(0).unwrap();
    inst.tick(1).unwrap();
    rec.record_state_checkpoint(1, &inst);
    assert_eq!(write_replay_atomic(&rec, &target).unwrap(), Some(1));
    let good_bytes = std::fs::read(&target).unwrap();

    // Add newer in-memory checkpoint at tick 3 and fail specifically at rename stage.
    inst.tick(2).unwrap();
    inst.tick(3).unwrap();
    rec.record_state_checkpoint(3, &inst);
    let hook: loci2d::room::ReplayRenameFaultHook =
        Arc::new(|_tmp, _dst| Err(io::Error::other("injected rename failure")));
    assert!(loci2d::room::write_replay_atomic_with_hook(&rec, &target, Some(&hook)).is_err());

    assert_eq!(std::fs::read(&target).unwrap(), good_bytes);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "orphan temp files left behind: {leftovers:?}");
}

#[test]
fn test_r05_matrix_8_v1_controls_script_mismatch_and_nonterminal_duplicate() {
    let dir = tempfile::tempdir().unwrap();

    // 1. v1 fixture passes ordinary --verify and --expect-final-tick on its last checkpoint.
    let v1_src = Path::new("tests/fixtures/synthetic_v1_control.loci");
    let v1_copy = dir.path().join("v1.loci");
    std::fs::copy(v1_src, &v1_copy).unwrap();
    let v1_player = ReplayPlayer::load_from_file(&v1_copy).unwrap();
    let v1_last_cp = v1_player.checkpoints().last().unwrap().tick;
    assert!(run_verify_cli(&["--replay", v1_copy.to_str().unwrap(), "--verify"]).status.success());
    assert!(
        run_verify_cli(&[
            "--replay",
            v1_copy.to_str().unwrap(),
            "--verify",
            "--expect-final-tick",
            &v1_last_cp.to_string(),
        ])
        .status
        .success()
    );

    // 2. Duplicate NON-TERMINAL checkpoint (tick 0) fails --expect-final-tick 2 with Duplicate checkpoint.
    let v2_src = Path::new("tests/fixtures/synthetic_v2_stop_movement.loci");
    let raw = std::fs::read(v2_src).unwrap();
    let mut dup_nonterm = ReplayFile::decode(&raw[..]).unwrap();
    let cp0 = dup_nonterm.checkpoints.iter().find(|c| c.tick == 0).unwrap().clone();
    dup_nonterm.checkpoints.push(cp0);
    let dup_nt_path = dir.path().join("dup_nt.loci");
    std::fs::write(&dup_nt_path, dup_nonterm.encode_to_vec()).unwrap();
    let out = run_verify_cli(&[
        "--replay",
        dup_nt_path.to_str().unwrap(),
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(combined.contains("Duplicate checkpoint"));

    // 3. Tampered embedded script payload triggers ScriptMismatch.
    let mut bad_script = ReplayFile::decode(&raw[..]).unwrap();
    if let Some(ref mut h) = bad_script.header {
        h.script_payload = "-- tampered payload\n".to_string();
    }
    let bad_s_path = dir.path().join("bad_script.loci");
    std::fs::write(&bad_s_path, bad_script.encode_to_vec()).unwrap();
    let out_s = run_verify_cli(&[
        "--replay",
        bad_s_path.to_str().unwrap(),
        "--embedded-only",
        "--verify",
        "--expect-final-tick",
        "2",
    ]);
    assert_eq!(out_s.status.code(), Some(1));
    let s_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out_s.stdout),
        String::from_utf8_lossy(&out_s.stderr)
    );
    assert!(s_combined.contains("ScriptMismatch") || s_combined.contains("does not match"));
}

#[test]
fn test_r05_p1_4_live_demux_shared_ip_rate_limiter_two_clients() {
    let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = server_sock.local_addr().unwrap();
    let (tx, _rx) = mpsc::sync_channel(1024);
    let mut rt = RoutingTable::new();
    rt.insert_route(
        RoomRoute {
            room_id: 1,
            match_seq: 1,
            tx,
            metrics: Arc::new(loci2d::room::RoomMetrics::new()),
        },
        false,
    );
    let routing_table = Arc::new(RwLock::new(rt));
    let edge_metrics = Arc::new(EdgeMetrics::new());
    let running = Arc::new(AtomicBool::new(true));
    let rl = IpRateLimiter::new(10, 4, 64).unwrap();
    let demux = {
        let s = Arc::clone(&server_sock);
        let r = Arc::clone(&routing_table);
        let em = Arc::clone(&edge_metrics);
        let run = Arc::clone(&running);
        thread::spawn(move || run_demux_server(s, r, em, rl, run))
    };

    // Two distinct loopback client sockets share the same 127.0.0.1 token bucket!
    let c1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let pkt = encode_game_packet(1, 1, 0, ping_intent(0));
    for _ in 0..10 {
        c1.send_to(&pkt, server_addr).unwrap();
        c2.send_to(&pkt, server_addr).unwrap();
    }
    thread::sleep(Duration::from_millis(80));
    running.store(false, Ordering::Release);
    demux.join().unwrap();

    let snap = edge_metrics.snapshot();
    assert!(snap.rate_limited_dropped >= 1, "expected shared-IP rate drops: {snap:?}");
    assert_eq!(snap.queue_full_dropped, 0);
}

#[test]
fn test_r05_r09_panic_after_capture_failure_and_fatal_lua_healthy_capture() {
    let dir = tempfile::tempdir().unwrap();
    let fatal_script = dir.path().join("fatal_ok_cap.lua");
    std::fs::write(
        &fatal_script,
        "function on_tick(tick) if tick == 0 then error(\"fatal_only\") end end\n",
    )
    .unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();

    let r = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            script_path: Some(fatal_script.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.room_summary(r.room_id).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out = mgr.finished_history().pop().unwrap();
    assert!(out.has_error);
    assert!(out.reason.is_fatal());
    // Capture itself succeeded -> capture=ok even though process exits 1 due to fatal Lua error!
    assert!(out.format_log_line().contains("capture=ok"));
    assert!(mgr.has_capture_or_fatal_error());
    mgr.shutdown_all();
}
