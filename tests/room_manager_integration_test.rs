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

fn encode_game_packet_with_ack(
    seq: u64,
    room_id: u64,
    session_epoch: u32,
    ack_snapshot_tick: u64,
    request_keyframe: bool,
    intent: ClientIntent,
) -> Vec<u8> {
    GamePacket {
        sequence_id: seq,
        timestamp: 0,
        room_id,
        session_epoch,
        ack_snapshot_tick,
        request_keyframe,
        intent: Some(intent),
    }
    .encode_to_vec()
}

fn encode_game_packet(
    seq: u64,
    room_id: u64,
    session_epoch: u32,
    intent: ClientIntent,
) -> Vec<u8> {
    encode_game_packet_with_ack(seq, room_id, session_epoch, 0, false, intent)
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
        replays_dir: Some(dir.path().join("replays")),
        checkpoint_interval: 60, // > 2 so terminal checkpoint is non-periodic
        ..Default::default()
    };
    let mgr = Arc::new(RoomManager::start(sock, cfg).unwrap());
    let (live_tx, live_rx) = mpsc::channel();
    let observer: loci2d::room::manager::RoomAfterTickHashCallback =
        Arc::new(move |room, tick, hash| live_tx.send((room, tick, hash)).unwrap());
    let (manual_pause_tx, manual_pause_rx) = mpsc::channel();
    let (manual_resume_tx, manual_resume_rx) = mpsc::channel();
    let manual_resume_rx = Mutex::new(manual_resume_rx);

    // Room 1 ends automatically via end_match.
    let r1 = mgr
        .create_room(RoomCreateSpec {
            map_name: "auto_end_map".into(),
            script_path: Some(end_script.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            seed: 101,
            test_hooks: Some(RoomTestHooks {
                after_tick_hash: Some(Arc::clone(&observer)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    // Room 2 stays alive until explicit destroy-room.
    let r2 = mgr
        .create_room(RoomCreateSpec {
            map_name: "manual_map".into(),
            tick_rate: Some(60),
            seed: 202,
            test_hooks: Some(RoomTestHooks {
                after_tick_hash: Some(observer),
                before_tick: Some(Arc::new(move |_, tick| {
                    if tick == 1 {
                        manual_pause_tx.send(()).unwrap();
                        manual_resume_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    }
                })),
                ..Default::default()
            }),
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

    // Hold room 2 after completing tick 0 until destruction has withdrawn the route.
    r2_wait_recv(&manual_pause_rx, "P1.1 manual room paused after tick 0");
    let destroy = {
        let mgr = Arc::clone(&mgr);
        let room_id = r2.room_id;
        thread::spawn(move || mgr.destroy_room(room_id))
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.is_routed(r2.room_id) {
        assert!(
            Instant::now() < deadline,
            "P1.1 manual room route not withdrawn"
        );
        thread::sleep(Duration::from_millis(2));
    }
    manual_resume_tx.send(()).unwrap();
    let r2_out = destroy.join().unwrap().unwrap();
    assert!(!r2_out.has_error);
    assert_eq!(r2_out.reason, TerminationReason::OperatorDestroy);
    assert_eq!(r2_out.capture.replay.final_write, FinalWriteStatus::Succeeded);
    assert_eq!(r2_out.final_tick, Some(0));
    assert_eq!(r2_out.capture.last_persisted_checkpoint_tick, Some(0));
    assert_eq!(
        (r2_out.room_id, r2_out.match_seq),
        (r2.room_id, r2.match_seq)
    );
    assert_eq!(
        (r1_out.room_id, r1_out.match_seq),
        (r1.room_id, r1.match_seq)
    );

    let r2_path = r2.replay_path.as_deref().unwrap();
    let p2 = ReplayPlayer::load_from_file(r2_path).unwrap();
    assert_eq!(p2.header().instance_id, r2.room_id);
    assert_eq!(p2.header().random_seed, 202);
    assert_eq!(p2.header().map_name, "manual_map");
    assert_eq!(p1.header().map_name, "auto_end_map");
    assert!(
        run_verify_cli(&[
            "--replay",
            r2_path,
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            "0"
        ])
        .status
        .success()
    );
    let all_live: Vec<_> = live_rx.try_iter().collect();
    for (room, terminal, seed, player) in [(r1.room_id, 2, 101, &p1), (r2.room_id, 0, 202, &p2)] {
        let live = all_live
            .iter()
            .filter_map(|&(id, tick, hash)| (id == room).then_some((tick, hash)))
            .collect();
        let (played, _, checkpoints) = replay_ticks("P1.1", player, room, 60, seed, terminal);
        assert_tick_parity("P1.1", terminal, &[("live", &live), ("replay", &played)]);
        assert_eq!(checkpoints, vec![terminal]);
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

    let blocked = dir.path().join("capture_parent");
    std::fs::write(&blocked, b"keep").unwrap();
    let unwritable = mgr.create_room(RoomCreateSpec {
        record_path: Some(blocked.join("unreachable.loci")),
        ..Default::default()
    });
    assert!(matches!(unwritable, Err(RoomError::InitFailed(_))));
    assert_eq!(std::fs::read(&blocked).unwrap(), b"keep");
    assert!(mgr.list_rooms().is_empty());
    assert_eq!(mgr.finished_history().len(), 2);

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
    match bad_resp.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.entity_id, 0);
            assert!(r.session_token.is_empty());
        }
        _ => panic!("expected response"),
    }

    // Join Alice and Bob with valid invite.
    client_a
        .send_to(
            &encode_game_packet(11, 1, 0, join_intent("Alice", "", 0, "invite_secret_xyz")),
            server_addr,
        )
        .unwrap();
    let resp_a = wait_for_response(&client_a, Duration::from_secs(2)).unwrap();
    let (tok_a, epoch_a, eid_a) = match resp_a.payload.unwrap() {
        server_packet::Payload::Response(r) => (r.session_token, r.session_epoch, r.entity_id),
        _ => panic!("expected response"),
    };
    assert!(eid_a > 0);

    client_b
        .send_to(
            &encode_game_packet(12, 1, 0, join_intent("Bob", "", 0, "invite_secret_xyz")),
            server_addr,
        )
        .unwrap();
    let resp_b = wait_for_response(&client_b, Duration::from_secs(2)).unwrap();
    let (epoch_b, eid_b) = match resp_b.payload.unwrap() {
        server_packet::Payload::Response(r) => (r.session_epoch, r.entity_id),
        _ => panic!("expected response"),
    };
    assert!(eid_b > 0);
    assert_ne!(eid_b, eid_a);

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
                assert_eq!(r.entity_id, 0, "unbound rejection must not expose occupant entity_id");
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
            assert_eq!(r.entity_id, eid_a);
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

fn assert_r5_post_ack_cancelled(
    manager: &Arc<RoomManager>,
    root: &Path,
    room_id: u64,
    generation: u64,
) {
    let previous = manager.finished_history();
    let original_files = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<std::collections::BTreeSet<_>>();
    let replay = root.join(format!("cancel-{room_id}.loci"));
    let csv = root.join(format!("cancel-{room_id}.csv"));
    let joins = Arc::new(AtomicUsize::new(0));
    let ticks = Arc::new(AtomicUsize::new(0));
    let invites = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        let (hook_hit, hook_seen) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let (created, result) = mpsc::channel();
        let creator = {
            let (replay, csv) = (replay.clone(), csv.clone());
            let (joins, ticks, invites) =
                (Arc::clone(&joins), Arc::clone(&ticks), Arc::clone(&invites));
            scope.spawn(move || {
                let result = manager.create_room(RoomCreateSpec {
                    explicit_room_id: Some(room_id),
                    set_default: true,
                    generate_access_token: true,
                    record_path: Some(replay),
                    csv_path: Some(csv),
                    test_hooks: Some(RoomTestHooks {
                        after_init_ack: Some(Arc::new(move |id, seq| {
                            hook_hit
                                .send((id, seq))
                                .expect("announce InitAck generation");
                            resume
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(5))
                                .expect("release after confirmed request_shutdown");
                        })),
                        after_tick_hash: Some(Arc::new(move |_, _, _| {
                            ticks.fetch_add(1, Ordering::Relaxed);
                        })),
                        join_counter: Some(joins),
                        invite_generation_count: Some(invites),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                created.send(result).expect("return creator outcome");
            })
        };
        let key = (room_id, generation);
        assert_eq!(r2_wait_recv(&hook_seen, "R5-02 post-InitAck gate"), key);
        let room = manager.room_summary(room_id).expect("reserved generation");
        assert_eq!(room.match_seq, generation);
        assert_eq!(
            room.metrics.lifecycle_state,
            loci2d::room::metrics::RoomLifecycleState::Starting
        );
        assert!(!manager.is_routed(room_id));
        assert_ne!(manager.default_room_id(), Some(room_id));
        assert_eq!(ticks.load(Ordering::Acquire), 0);
        assert_eq!(joins.load(Ordering::Acquire), 0);
        assert_eq!(invites.load(Ordering::Acquire), 1);
        assert!(replay.is_file() && csv.is_file());

        let (requested, confirmation) = mpsc::channel();
        let (completed, stopped) = mpsc::channel();
        let stopper = scope.spawn(move || {
            manager.request_shutdown();
            let confirmation = requested.send(key);
            manager.finish_shutdown();
            confirmation.expect("confirm completed shutdown request");
            completed.send(key).expect("confirm shutdown collection");
        });
        assert_eq!(
            r2_wait_recv(&confirmation, "R5-02 request_shutdown returned"),
            key
        );
        assert!(!manager.is_routed(room_id));
        assert_eq!(manager.default_room_id(), None);
        release
            .send(())
            .expect("allow creator to attempt publication");
        assert!(matches!(
            r2_wait_recv(&result, "R5-02 creator cancelled"),
            Err(RoomError::Cancelled)
        ));
        assert_eq!(r2_wait_recv(&stopped, "R5-02 shutdown collected"), key);
        creator.join().unwrap();
        stopper.join().unwrap();
    });
    assert_eq!(joins.load(Ordering::Acquire), 1);
    assert_eq!(ticks.load(Ordering::Acquire), 0);
    assert_eq!(manager.finished_history(), previous);
    assert!(!manager.is_routed(room_id));
    assert!(manager.list_rooms().is_empty());
    assert_eq!(manager.default_room_id(), None);
    assert!(!manager.should_exit_nonzero());
    let remaining = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        remaining, original_files,
        "selective rollback of the cancelled generation"
    );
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

    assert_r5_post_ack_cancelled(&mgr, dir.path(), 30, 4);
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
    let ordinary_no_cp = run_verify_cli(&["--replay", no_cp_path.to_str().unwrap(), "--verify"]);
    assert_eq!(ordinary_no_cp.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&ordinary_no_cp.stderr).contains("no checkpoints")
            || String::from_utf8_lossy(&ordinary_no_cp.stdout).contains("no checkpoints")
    );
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
#[path = "support/room_shutdown_process.rs"]
mod room_shutdown_process;

#[cfg(unix)]
#[test]
fn test_r02_distributed_sigint_with_initial_room_waiting_on_fifo() {
    use room_shutdown_process::ServerProcess;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("blocked.lua");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let replay = dir.path().join("initial.loci");
    let mut child = ServerProcess::spawn(
        Command::new(env!("CARGO_BIN_EXE_loci2d"))
            .args([
                "--script-path",
                fifo.to_str().unwrap(),
                "--record",
                replay.to_str().unwrap(),
            ])
            .current_dir(dir.path())
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("LOCI_LOG", "info"),
    );
    child.stdin().flush().unwrap();
    let mut writer = child.fifo_writer(&fifo, "distributed SIGINT/worker entered FIFO");
    child.sigint();
    writer.write_all(b"function on_init() end\n").unwrap();
    drop(writer);

    let (status, stdout, _) = child.finish();
    assert_eq!(status.code(), Some(0));
    let cancelled = stdout.contains("Initial room creation cancelled by shutdown request");
    let outcomes: Vec<_> = stdout
        .lines()
        .filter(|line| line.contains("[RoomOutcome]"))
        .collect();
    if cancelled {
        assert!(outcomes.is_empty());
        assert!(!replay.exists());
        assert!(!dir.path().join("initial.sessions.jsonl").exists());
    } else {
        assert_eq!(outcomes.len(), 1, "publication requires one final outcome");
        assert!(outcomes[0].contains("reason=server_shutdown"));
        assert!(outcomes[0].contains("replay_final_write=succeeded"));
        assert!(replay.exists());
        let file = ReplayPlayer::load_from_file(&replay).expect("published replay readable");
        if let Some(checkpoint) = file.checkpoints().last() {
            assert!(outcomes[0].contains(&format!("final_tick={}", checkpoint.tick)));
        } else {
            assert!(outcomes[0].contains("ticks_executed=0 final_tick=none"));
        }
    }
}

#[test]
fn test_r3_07_before_init_ack_cancellation_via_trigger_immediate_shutdown() {
    use loci2d::room::console::{AdminCommandQueue, DEFAULT_ADMIN_QUEUE_CAPACITY, trigger_immediate_shutdown};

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
    let flag = Arc::new(AtomicBool::new(false));
    let queue = Arc::new(AdminCommandQueue::new(DEFAULT_ADMIN_QUEUE_CAPACITY));
    let join_ctr = Arc::new(AtomicUsize::new(0));
    let (pre_hit_tx, pre_hit_rx) = mpsc::channel();
    let (pre_rel_tx, pre_rel_rx) = mpsc::channel();
    let pre_rel_rx = Arc::new(Mutex::new(pre_rel_rx));
    let replay_path = dir.path().join("r307_must_rollback.loci");

    let mgr_c = Arc::clone(&mgr);
    let jc = Arc::clone(&join_ctr);
    let rp_c = replay_path.clone();
    let creator = thread::spawn(move || {
        mgr_c.create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "r307_pre_ack".into(),
            record_path: Some(rp_c),
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(jc),
                before_init_ack: Some(Arc::new(move |room_id, match_seq| {
                    pre_hit_tx
                        .send((room_id, match_seq))
                        .expect("before InitAck observer");
                    pre_rel_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .expect("before InitAck release");
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
    });

    // Worker is registered and genuinely paused BEFORE InitAck::Ok.
    let (room_id, match_seq) = r2_wait_recv(&pre_hit_rx, "r307:before_init_ack");
    assert!(!mgr.is_routed(1));
    assert_eq!(mgr.default_room_id(), None);

    // Trigger immediate shutdown (same path as SIGINT & console stop aliases).
    trigger_immediate_shutdown(&flag, &queue, &mgr);
    assert!(mgr.is_shutdown_requested());
    assert!(mgr.is_start_cancelled_for_test(room_id, match_seq));
    assert!(!mgr.is_routed(1));
    assert_eq!(mgr.default_room_id(), None);

    // Only NOW release the worker -> must cancel, rollback replay, join once, emit zero outcome.
    pre_rel_tx.send(()).unwrap();
    let res = creator.join().unwrap();
    assert!(
        matches!(res, Err(RoomError::Cancelled | RoomError::ShuttingDown)),
        "expected Cancelled/ShuttingDown, got: {res:?}"
    );
    mgr.finish_shutdown();
    assert_eq!(join_ctr.load(Ordering::Acquire), 1);
    assert!(!replay_path.exists(), "cancelled room replay must be rolled back");
    assert!(mgr.finished_history().is_empty(), "unpublished cancelled room must emit no outcome");
    assert!(mgr.list_rooms().is_empty());
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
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

#[cfg(unix)]
#[path = "support/room_audit_records.rs"]
mod room_audit_records;

#[cfg(unix)]
#[test]
fn test_r08_cli_more_than_64_matches_recovered_from_log_file_at_off() {
    use room_audit_records::{Record, audit_records, reconcile};
    use room_shutdown_process::ServerProcess;

    let dir = tempfile::tempdir().unwrap();
    let end_script = dir.path().join("end_fast.lua");
    std::fs::write(
        &end_script,
        "function on_tick() Loci.Commands.end_match('ok') end\n",
    )
    .unwrap();
    let log_path = dir.path().join("many_matches.log");
    let mut child = ServerProcess::spawn(
        Command::new(env!("CARGO_BIN_EXE_loci2d"))
            .args([
                "--multi-room",
                "--no-record",
                "--no-default-room",
                "--max-rooms",
                "70",
                "--log-level",
                "off",
                "--log-file",
                log_path.to_str().unwrap(),
            ])
            .env("BIND_ADDR", "127.0.0.1:0")
            .env_remove("LOCI_LOG")
            .env_remove("RUST_LOG"),
    );
    let mut from_creations = Vec::new();
    for index in 0..66 {
        writeln!(
            child.stdin(),
            "create-room --script-path {} --no-record --access-token SYN_R5_RETENTION",
            end_script.display()
        )
        .unwrap();
        child.stdin().flush().unwrap();
        let generation = child.await_stdout("independent created generation", |out| {
            let line = out
                .lines()
                .filter_map(|line| line.strip_prefix("[Room] Created room_id="))
                .nth(index)?;
            let (room, rest) = line.split_once(" match_seq=")?;
            let seq = rest.split_once(' ')?.0;
            Some((room.parse::<u64>().unwrap(), seq.parse::<u64>().unwrap()))
        });
        from_creations.push(generation);
        child.await_condition("audit persisted for completed creation", || {
            let text = std::fs::read_to_string(&log_path).ok()?;
            (text
                .lines()
                .filter(|line| line.contains("[RoomOutcome] "))
                .count()
                > index)
                .then_some(())
        });
    }
    let before_queries = std::fs::read_to_string(&log_path).unwrap();
    let mut history = Vec::new();
    for index in 0..2 {
        writeln!(child.stdin(), "rooms --history\nmetrics").unwrap();
        child.stdin().flush().unwrap();
        let ordered = child.await_stdout("full history response and executor barrier", |out| {
            out.lines()
                .filter(|line| line.starts_with("Edge: rx="))
                .nth(index)?;
            let group = out
                .split("--- Finished History (64) ---\n")
                .nth(index + 1)?;
            let (history, _) = group.split_once("Edge: rx=")?;
            Some(
                history
                    .lines()
                    .map(|line| Record::parse(line).unwrap().generation().unwrap())
                    .collect::<Vec<_>>(),
            )
        });
        assert_eq!(ordered.len(), 64);
        history.push(ordered);
    }
    assert_eq!(history[0], history[1]);
    let run = &history[0][0].0;
    let expected: std::collections::BTreeSet<_> = from_creations
        .iter()
        .map(|&(room, seq)| (run.clone(), seq, room))
        .collect();
    assert_eq!(expected.len(), 66);
    let expected_order: Vec<_> = from_creations[2..]
        .iter()
        .map(|&(room, seq)| (run.clone(), seq, room))
        .collect();
    assert_eq!(history[0], expected_order);

    writeln!(child.stdin(), "stop").unwrap();
    child.stdin().flush().unwrap();
    let (exit, stdout, stderr) = child.finish();
    assert_eq!(exit.code(), Some(0));
    let after_exit = std::fs::read_to_string(log_path).unwrap();
    assert_eq!(before_queries, after_exit);
    let observed: Vec<_> = audit_records(&after_exit)
        .unwrap()
        .iter()
        .map(|record| record.generation().unwrap())
        .collect();
    reconcile(&expected, observed.clone()).unwrap();
    assert_eq!(&observed[2..], history[0].as_slice());
    assert!(!stdout.contains("SYN_R5_RETENTION") && !stderr.contains("SYN_R5_RETENTION"));
    assert!(!after_exit.contains("SYN_R5_RETENTION"));
    assert_eq!(
        reconcile(&expected, observed[..65].iter().cloned()),
        Err("missing or unexpected generation")
    );
    let mut unexpected = observed.clone();
    unexpected[0].1 = u64::MAX;
    assert_eq!(
        reconcile(&expected, unexpected),
        Err("missing or unexpected generation")
    );
    assert!(audit_records("[00:00:00.000][INFO ][RoomOutcome]").is_err());
    assert!(audit_records("[00:00:00.000][INFO ][RoomOutcome] room_id=1").is_err());
    let mut counterexample = observed;
    counterexample[0] = counterexample[1].clone();
    assert_eq!(counterexample.len(), 66);
    assert_eq!(
        reconcile(&expected, counterexample),
        Err("duplicate generation")
    );
    eprintln!(
        "R5-04 retention: persisted=66 distinct=66 history=64/64 evicted=2 duplicate+missing detected"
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
    let (epoch_a1, eid_a1) = match resp_a1.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            assert!(r.entity_id > 0);
            (r.session_epoch, r.entity_id)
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
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            assert!(r.entity_id > 0);
        }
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
        server_packet::Payload::Response(r) => {
            assert!(r.status.starts_with("rejected:"));
            assert_eq!(r.entity_id, 0);
            assert!(r.session_token.is_empty());
        }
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
    let (epoch_a2, eid_a2) = match resp_a2.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            assert!(r.entity_id > 0);
            (r.session_epoch, r.entity_id)
        }
        _ => panic!("expected joined on A2"),
    };
    assert_eq!(eid_a2, eid_a1, "recycled room may reuse numeric entity_id");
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
    assert_eq!(
        ws_a2.ack_movement_sequence_id, 0,
        "stale-epoch MoveIntent must not advance ack_movement_sequence_id"
    );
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
    // Stale-epoch MoveIntent must not appear in A2's recorded replay frames.
    let pa2 = ReplayPlayer::load_from_file(r_a2.replay_path.as_deref().unwrap()).unwrap();
    assert!(
        pa2.frames()
            .iter()
            .flat_map(|f| &f.entries)
            .all(|e| !matches!(
                e.intent.as_ref().and_then(|i| i.intent.as_ref()),
                Some(client_intent::Intent::Move(_))
            )),
        "stale-epoch MoveIntent must not be recorded in A2 replay"
    );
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

    let drain_ws_and_obstacles = |sock: &UdpSocket, expected_global: &str, expected_bp: &str| {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_ws = false;
        let mut saw_obstacle = false;
        while Instant::now() < deadline && !(saw_ws && saw_obstacle) {
            if let Some(pkt) = recv_server_packet(sock, Duration::from_millis(40)) {
                match pkt.payload {
                    Some(server_packet::Payload::WorldState(w)) => {
                        if w.globals
                            .iter()
                            .any(|g| g.key == "map_name" && g.value == expected_global)
                        {
                            saw_ws = true;
                        }
                    }
                    Some(server_packet::Payload::ObstacleSync(chunk))
                        if chunk.obstacles.iter().any(|o| o.blueprint == expected_bp) =>
                    {
                        saw_obstacle = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_ws,
            "did not observe WorldState map_name={expected_global}"
        );
        assert!(
            saw_obstacle,
            "did not observe ObstacleSync blueprint={expected_bp}"
        );
    };
    drain_ws_and_obstacles(&ca, "ALPHA_VFS", "wall_a");
    drain_ws_and_obstacles(&cb, "BETA_VFS", "wall_b");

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
    let script_a_path = dir.path().join("parity_a.lua");
    std::fs::write(&script_a_path, script_a).unwrap();

    // Helper: drive Room A as a REAL RoomManager worker with deterministic clock,
    // FIFO boundaries (N=4, N+1=5, stale epoch at N, resume), and synchronous stop before tick 6.
    let run_real_room_a = |scenario: &str, with_sibling: Option<&str>| -> (Vec<(u64, [u8; 32])>, String) {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let server_addr = sock.local_addr().unwrap();
        let mgr = Arc::new(
            RoomManager::start(
                sock,
                RoomManagerConfig {
                    multi_room: true,
                    max_packets_per_tick: 4,
                    client_timeout_secs: 5,
                    grace_period_secs: 10,
                    checkpoint_interval: 2,
                    room_queue_capacity: 16,
                    rate_limit_pps: 10_000,
                    rate_limit_burst: 10_000,
                    replays_dir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            )
            .unwrap(),
        );

        // Optional concurrent sibling Room B.
        let b_pause_hit = Arc::new(AtomicBool::new(false));
        let (b_release_tx, b_release_rx) = mpsc::channel::<()>();
        let b_release_rx = Arc::new(Mutex::new(b_release_rx));
        let b_autosave_fails = Arc::new(AtomicUsize::new(0));
        let mut b_created = None;

        if let Some(var) = with_sibling {
            let b_script = match var {
                "fatal_lua_b" => {
                    let p = dir.path().join("b_fatal.lua");
                    std::fs::write(&p, "function on_tick(t) if t == 1 then error(\"b boom\") end end\n").unwrap();
                    Some(p.to_str().unwrap().to_string())
                }
                "different_map_b" => {
                    let p = dir.path().join("b_map.lua");
                    std::fs::write(
                        &p,
                        r#"
                        function on_init()
                            Loci.Commands.set_global("b", "1")
                            Loci.Commands.spawn_static_obstacle({
                                blueprint = "b_wall",
                                position = { x = 5, y = 5 },
                                width = 2, height = 2, is_solid = true
                            })
                        end
                        "#,
                    )
                    .unwrap();
                    Some(p.to_str().unwrap().to_string())
                }
                _ => None,
            };
            let b_hooks = RoomTestHooks {
                before_tick: (var == "saturated_queue_b").then(|| {
                    let hit = Arc::clone(&b_pause_hit);
                    let rx = Arc::clone(&b_release_rx);
                    Arc::new(move |_rid: u64, tick: u64| {
                        if tick == 0 && !hit.swap(true, Ordering::AcqRel) {
                            let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                        }
                    }) as loci2d::room::manager::RoomBeforeTickCallback
                }),
                replay_fault_hook: (var == "autosave_fail_b").then(|| {
                    let ctr = Arc::clone(&b_autosave_fails);
                    Arc::new(move |is_final: bool, _tick: Option<u64>| {
                        if !is_final {
                            ctr.fetch_add(1, Ordering::AcqRel);
                            Err(ReplayRecordError::Io(io::Error::other("b autosave fail")))
                        } else {
                            Ok(())
                        }
                    }) as loci2d::room::ReplayWriteFaultHook
                }),
                ..Default::default()
            };
            let rb = mgr
                .create_room(RoomCreateSpec {
                    explicit_room_id: Some(2),
                    map_name: var.into(),
                    script_path: b_script,
                    tick_rate: Some(60),
                    test_hooks: Some(b_hooks),
                    ..Default::default()
                })
                .unwrap();
            b_created = Some(rb);
        }

        // Room A deterministic clock & tick latches.
        let t0 = Instant::now();
        let tick_times = Arc::new(vec![
            t0,
            t0 + Duration::from_secs(1),
            t0 + Duration::from_secs(2),
            t0 + Duration::from_secs(9),  // > 5s timeout -> grace + StopMovement + grace cp
            t0 + Duration::from_secs(10), // resume JoinIntent
            t0 + Duration::from_secs(11), // idle tail tick (final_tick = 5)
        ]);
        let current_tick_idx = Arc::new(AtomicUsize::new(0));
        let hashes = Arc::new(Mutex::new(Vec::<(u64, [u8; 32])>::new()));

        let (at_tick_tx, at_tick_rx) = mpsc::channel::<u64>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));

        let a_hooks = RoomTestHooks {
            before_tick: Some({
                let idx = Arc::clone(&current_tick_idx);
                let tx = at_tick_tx.clone();
                let rx = Arc::clone(&go_rx);
                Arc::new(move |_rid: u64, tick: u64| {
                    idx.store(tick as usize, Ordering::Release);
                    if matches!(tick, 0..=6) {
                        let _ = tx.send(tick);
                        let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    }
                })
            }),
            after_tick_hash: Some({
                let h = Arc::clone(&hashes);
                Arc::new(move |_rid: u64, tick: u64, hash: [u8; 32]| {
                    h.lock().unwrap().push((tick, hash));
                })
            }),
            step_clock_factory: Some({
                let idx = Arc::clone(&current_tick_idx);
                let times = Arc::clone(&tick_times);
                Arc::new(move |_rid: u64, _seq: u64| {
                    let idx_c = Arc::clone(&idx);
                    let times_c = Arc::clone(&times);
                    Box::new(move || {
                        let i = idx_c.load(Ordering::Acquire).min(times_c.len() - 1);
                        times_c[i]
                    })
                })
            }),
            ..Default::default()
        };

        let alice_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let alice_addr = alice_sock.local_addr().unwrap();

        let ra = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                map_name: format!("parity_a_{scenario}"),
                script_path: Some(script_a_path.to_str().unwrap().to_string()),
                tick_rate: Some(60),
                test_hooks: Some(a_hooks),
                ..Default::default()
            })
            .unwrap();

        // Tick 0: Join Alice + Move(2.0, 0.0)
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
        mgr.send_inbound_for_test(
            1,
            make_inbound(alice_addr, 1, 1, 0, t0, join_intent("Alice", "", 0, "")),
        )
        .unwrap();
        mgr.send_inbound_for_test(
            1,
            make_inbound(alice_addr, 2, 1, 0, t0, move_intent(2.0, 0.0)),
        )
        .unwrap();
        go_tx.send(()).unwrap();

        // Tick 1: read Alice's join token + epoch_1, then enqueue N+1=5 packets (1 stale + 3 valid + 1 overflow).
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        let resp0 = wait_for_response(&alice_sock, Duration::from_secs(2)).unwrap();
        let (alice_token, epoch_1) = match resp0.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert_eq!(r.status, "joined");
                (r.session_token, r.session_epoch)
            }
            _ => panic!("{scenario}: expected joined response"),
        };
        let t1 = t0 + Duration::from_secs(1);
        for (seq, ep, x) in [
            (99, epoch_1.wrapping_add(999), 9.0), // stale epoch consumes budget #1
            (3, epoch_1, 1.0),                    // budget #2
            (4, epoch_1, 1.5),                    // budget #3
            (5, epoch_1, 2.5),                    // budget #4
            (6, epoch_1, 3.0),                    // packet #5 (N+1) -> deferred to tick 2!
        ] {
            mgr.send_inbound_for_test(1, make_inbound(alice_addr, seq, 1, ep, t1, move_intent(x, 0.0)))
                .unwrap();
        }
        go_tx.send(()).unwrap();

        // Tick 2: deferred packet #5 processed; periodic checkpoint fires at tick 2.
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        go_tx.send(()).unwrap();

        // Tick 3: timeout sweep triggers grace + StopMovement + grace checkpoint.
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        // For recreate_b, destroy and recreate Room B MID-MATCH while Room A is paused!
        if with_sibling == Some("recreate_b") {
            let old_b = b_created.as_ref().unwrap();
            let _ = mgr.destroy_room(2).unwrap();
            let new_b = mgr
                .create_room(RoomCreateSpec {
                    explicit_room_id: Some(2),
                    map_name: "recreated_b".into(),
                    tick_rate: Some(60),
                    ..Default::default()
                })
                .unwrap();
            assert_ne!(new_b.match_seq, old_b.match_seq);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if mgr.room_summary(2).map(|s| s.metrics.ticks_executed >= 2).unwrap_or(false) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(mgr.room_summary(2).unwrap().metrics.ticks_executed >= 2);
        }
        go_tx.send(()).unwrap();

        // Tick 4: valid resume JoinIntent renews epoch and exits grace.
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
        mgr.send_inbound_for_test(
            1,
            make_inbound(
                alice_addr,
                7,
                1,
                0,
                t0 + Duration::from_secs(10),
                join_intent("Alice", &alice_token, 0, ""),
            ),
        )
        .unwrap();
        go_tx.send(()).unwrap();

        // Tick 5: idle tail tick (final_tick = 5).
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 5);
        go_tx.send(()).unwrap();

        // Tick 6 latch: verify Room B reached its concurrent variation BEFORE destroying Room A!
        assert_eq!(at_tick_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 6);
        if let Some(var) = with_sibling {
            let deadline = Instant::now() + Duration::from_secs(4);
            match var {
                "normal_b" | "different_map_b" => {
                    while Instant::now() < deadline {
                        if mgr.room_summary(2).map(|s| s.metrics.ticks_executed >= 2).unwrap_or(false) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    assert!(
                        mgr.room_summary(2).unwrap().metrics.ticks_executed >= 2,
                        "{var}: Room B did not advance concurrently"
                    );
                }
                "saturated_queue_b" => {
                    while !b_pause_hit.load(Ordering::Acquire) && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert!(b_pause_hit.load(Ordering::Acquire), "Room B never hit pause latch");
                    let flood = UdpSocket::bind("127.0.0.1:0").unwrap();
                    let pkt = encode_game_packet(1, 2, 0, ping_intent(0));
                    for _ in 0..64 {
                        flood.send_to(&pkt, server_addr).unwrap();
                    }
                    while Instant::now() < deadline {
                        if mgr.edge_metrics_snapshot().queue_full_dropped > 0
                            && mgr
                                .room_summary(2)
                                .map(|s| s.metrics.ingress_queue_dropped > 0)
                                .unwrap_or(false)
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    assert!(
                        mgr.room_summary(2).unwrap().metrics.ingress_queue_dropped > 0,
                        "expected Room B queue saturation drops"
                    );
                    assert!(mgr.edge_metrics_snapshot().queue_full_dropped > 0);
                    assert_eq!(mgr.edge_metrics_snapshot().rate_limited_dropped, 0);
                }
                "autosave_fail_b" => {
                    while Instant::now() < deadline {
                        if b_autosave_fails.load(Ordering::Acquire) >= 1
                            && mgr
                                .room_summary(2)
                                .map(|s| s.metrics.capture_failed)
                                .unwrap_or(false)
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    assert!(b_autosave_fails.load(Ordering::Acquire) >= 1);
                    assert!(mgr.room_summary(2).unwrap().metrics.capture_failed);
                }
                "fatal_lua_b" => {
                    while Instant::now() < deadline {
                        if mgr
                            .finished_history()
                            .iter()
                            .any(|o| o.room_id == 2 && o.reason.is_fatal())
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    assert!(
                        mgr.finished_history()
                            .iter()
                            .any(|o| o.room_id == 2 && o.reason.is_fatal()),
                        "expected fatal Lua RoomOutcome for Room B"
                    );
                }
                "recreate_b" => {
                    // Already destroyed and recreated mid-match at tick 3.
                }
                _ => {}
            }
        }

        // Destroy Room A synchronously while paused at before_tick(6), then release so tick 6 never runs.
        let mgr_d = Arc::clone(&mgr);
        let destroy_th = thread::spawn(move || mgr_d.destroy_room(1));
        let w_deadline = Instant::now() + Duration::from_secs(3);
        while mgr.is_routed(1) && Instant::now() < w_deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!mgr.is_routed(1), "{scenario}: route must be withdrawn before release");
        let _ = go_tx.send(());
        let o_a = destroy_th.join().unwrap().unwrap();
        assert_eq!(o_a.final_tick, Some(5), "{scenario}: unexpected final_tick");
        assert!(!o_a.has_error, "{scenario}: Room A must remain error-free");

        let _ = b_release_tx.send(());
        mgr.shutdown_all();

        let replay_path = ra.replay_path.unwrap();
        let out = run_verify_cli(&[
            "--replay",
            &replay_path,
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            "5",
        ]);
        assert!(
            out.status.success(),
            "{scenario}: verify failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (hashes.lock().unwrap().clone(), replay_path)
    };

    let replay_hashes = |path: &str| -> Vec<(u64, [u8; 32])> {
        let player = ReplayPlayer::load_from_file(Path::new(path)).unwrap();
        let mut inst = Instance::new(1, 60, 60, 42);
        inst.load_script(&player.header().script_payload).unwrap();
        let mut out = Vec::new();
        for tick in 0..=5u64 {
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

    // Baseline: real RoomManager running ONLY Room A.
    let (iso_live, iso_path) = run_real_room_a("isolated", None);
    let iso_replay = replay_hashes(&iso_path);
    assert_eq!(iso_live.len(), 6);
    assert_eq!(iso_live, iso_replay);

    let variations = [
        "normal_b",
        "saturated_queue_b",
        "different_map_b",
        "autosave_fail_b",
        "recreate_b",
        "fatal_lua_b",
    ];
    for var in variations {
        let (acc_live, acc_path) = run_real_room_a(var, Some(var));
        let acc_replay = replay_hashes(&acc_path);
        assert_eq!(acc_live.len(), 6);
        for t in 0..=5usize {
            assert_eq!(iso_live[t], iso_replay[t], "scenario={var} tick={t} iso live vs replay");
            assert_eq!(iso_live[t], acc_live[t], "scenario={var} tick={t} iso vs acc live");
            assert_eq!(iso_live[t], acc_replay[t], "scenario={var} tick={t} iso vs acc replay");
        }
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

#[derive(Clone)]
struct FixedPongSender(PongOutcome);
impl PongSender for FixedPongSender {
    fn send_pong(
        &self,
        _socket: &UdpSocket,
        _room_id: u64,
        _pending: &mut PendingPong,
        _out_buf: &mut Vec<u8>,
    ) -> PongOutcome {
        self.0
    }
}

#[test]
fn test_r05_p1_2e_telemetry_isolation_and_key_separation() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#;
    let run_once = |tag: &str, pong_outcome: PongOutcome, rtt_us: u32| {
        let replay_path = dir.path().join(format!("{tag}.loci"));
        let tel_path = dir.path().join(format!("{tag}.sessions.jsonl"));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (tx, rx) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let run_cb = Arc::clone(&running);
        let hashes = Arc::new(Mutex::new(Vec::<(u64, [u8; 32])>::new()));
        let h_cb = Arc::clone(&hashes);
        let t0 = Instant::now();
        let addr: SocketAddr = "127.0.0.1:49201".parse().unwrap();
        let tick_now = Arc::new(Mutex::new(t0));
        let tn_cb = Arc::clone(&tick_now);
        let mut gl = GameLoop::new(60)
            .with_running_handle(running)
            .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
                loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
            )))
            .with_pong_sender(Arc::new(FixedPongSender(pong_outcome)))
            .with_after_tick_hash_callback(Arc::new(move |tick, hash| {
                h_cb.lock().unwrap().push((tick, hash));
            }))
            .with_before_tick_callback(Arc::new(move |tick| {
                *tn_cb.lock().unwrap() = t0 + Duration::from_millis(tick * 33);
                if tick == 5 {
                    run_cb.store(false, Ordering::Release);
                }
            }));
        gl.enable_recording(
            1,
            42,
            "iso_tel".into(),
            2,
            replay_path.to_str().unwrap().to_string(),
            Instance::hash_script_payload(script),
            script.to_string(),
        );
        let tracker = SessionTelemetryTracker::new("run_iso".into(), 1, 1);
        let writer = SessionTelemetryWriter::create_exclusive(&tel_path).unwrap();
        gl.attach_session_telemetry(tracker, writer, tel_path.to_str().unwrap().to_string());

        let mut inst = Instance::new(1, 60, 60, 42);
        inst.load_script(script).unwrap();
        tx.send(make_inbound(addr, 1, 1, 0, t0, join_intent("P1", "", 0, ""))).unwrap();
        tx.send(make_inbound(addr, 2, 1, 0, t0, move_intent(1.0, 0.0))).unwrap();
        tx.send(make_inbound(addr, 3, 1, 0, t0, ping_intent(rtt_us))).unwrap();
        let tn_clk = Arc::clone(&tick_now);
        let outcome = gl.start_with_outcome_and_clock(inst, rx, sock, move || *tn_clk.lock().unwrap());
        assert_eq!(outcome.capture.aggregate_status(), loci2d::room::CaptureStatus::Ok);

        let raw_loci = std::fs::read(&replay_path).unwrap();
        let decoded = ReplayFile::decode(&raw_loci[..]).unwrap();
        let tel_lines: Vec<SessionEpochSummary> = std::fs::read_to_string(&tel_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let h_out = hashes.lock().unwrap().clone();
        (h_out, decoded.frames, decoded.checkpoints, tel_lines)
    };

    let (h1, f1, cp1, t1) = run_once("tel_sent", PongOutcome::Sent, 1200);
    let (h2, f2, cp2, t2) = run_once("tel_fail", PongOutcome::Failed, 9800);

    // Canonical hashes and replay frames/checkpoints are strictly identical.
    assert_eq!(h1, h2);
    assert_eq!(f1, f2);
    assert_eq!(cp1, cp2);

    // Telemetry genuinely differed.
    assert_eq!(t1.len(), 1);
    assert_eq!(t2.len(), 1);
    assert_eq!(t1[0].pongs_sent, 1);
    assert_eq!(t1[0].pongs_failed, 0);
    assert_eq!(t2[0].pongs_sent, 0);
    assert_eq!(t2[0].pongs_failed, 1);
    assert_ne!(t1[0].client_reported_rtt_avg_us, t2[0].client_reported_rtt_avg_us);

    // Key separation across repeated room_id=1 on a live RoomManager.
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
    let mut keys = Vec::new();
    for _ in 0..2 {
        let r = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                map_name: "reuse_key".into(),
                ..Default::default()
            })
            .unwrap();
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.send_to(&encode_game_packet(1, 1, 0, join_intent("U", "", 0, "")), server_addr).unwrap();
        let _ = wait_for_response(&c, Duration::from_secs(2)).unwrap();
        let _ = mgr.destroy_room(1).unwrap();
        let rows: Vec<SessionEpochSummary> = std::fs::read_to_string(r.telemetry_path.unwrap())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1);
        keys.push((rows[0].server_run_id.clone(), rows[0].match_seq, rows[0].room_id));
    }
    assert_eq!(keys[0].0, keys[1].0);
    assert_eq!(keys[0].2, keys[1].2);
    assert_ne!(keys[0].1, keys[1].1, "reused room_id must have distinct match_seq in JSONL");
    mgr.shutdown_all();
}

#[test]
fn test_r05_p1_2a_d_epoch_close_reasons_pongs_and_rtt() {
    let dir = tempfile::tempdir().unwrap();

    // 1. All close reasons: ResumeReplace, GraceExpired, Timeout (zero grace), RoomDestroyed, MatchEnded.
    let run_reason_case = |name: &str, grace_secs: u64, mode: &str| -> Vec<SessionEpochSummary> {
        let tel_path = dir.path().join(format!("{name}.sessions.jsonl"));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (tx, rx) = mpsc::channel();
        let a1_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a1 = a1_sock.local_addr().unwrap();
        let a2_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a2 = a2_sock.local_addr().unwrap();
        let a3: SocketAddr = "127.0.0.1:49303".parse().unwrap();
        let t0 = Instant::now();
        let running = Arc::new(AtomicBool::new(true));
        let run_cb = Arc::clone(&running);
        let tick_now = Arc::new(Mutex::new(t0));
        let tn_cb = Arc::clone(&tick_now);
        let (at_tx, at_rx) = mpsc::channel::<u64>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let mode_s = mode.to_string();

        let mut gl = GameLoop::new(60)
            .with_running_handle(running)
            .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
                loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
            )))
            .with_before_tick_callback(Arc::new(move |tick| {
                let ts = match (mode_s.as_str(), tick) {
                    ("resume_replace", 1) => t0 + Duration::from_secs(1),  // active re-join refreshes last_seen
                    ("resume_replace", 2) => t0 + Duration::from_secs(8),  // > 5s timeout -> enters grace
                    ("resume_replace", 3) => t0 + Duration::from_secs(9),  // resume from grace -> ResumeReplace
                    ("grace_expired", 1) | ("zero_grace_timeout", 1) => t0 + Duration::from_secs(6),
                    ("grace_expired", 2) => t0 + Duration::from_secs(20),
                    _ => t0,
                };
                *tn_cb.lock().unwrap() = ts;
                if matches!(tick, 0..=4) {
                    let _ = at_tx.send(tick);
                    let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                }
            }));
        let tracker = SessionTelemetryTracker::new("run_reasons".into(), 1, 1);
        let writer = SessionTelemetryWriter::create_exclusive(&tel_path).unwrap();
        gl.attach_session_telemetry(tracker, writer, tel_path.to_str().unwrap().to_string());

        let tn_clk = Arc::clone(&tick_now);
        let is_match_ended = mode == "match_ended";
        let handle = thread::spawn(move || {
            let mut inst = Instance::new(1, 60, 5, 42).with_grace_period_secs(grace_secs);
            if is_match_ended {
                inst.load_script("function on_tick(t) if t == 1 then Loci.Commands.end_match(\"win\") end end\n").unwrap();
            }
            gl.start_with_outcome_and_clock(inst, rx, sock, move || *tn_clk.lock().unwrap())
        });

        // Tick 0: Join Alice on a1 (and Bob on a2 for true R4-04 occupied-address check in resume_replace).
        assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
        tx.send(make_inbound(a1, 1, 1, 0, t0, join_intent("Alice", "", 0, ""))).unwrap();
        if mode == "resume_replace" {
            tx.send(make_inbound(a2, 1, 1, 0, t0, join_intent("Bob", "", 0, ""))).unwrap();
        }
        go_tx.send(()).unwrap();

        assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
        let (tok, _ep1) = match wait_for_response(&a1_sock, Duration::from_secs(2)).unwrap().payload.unwrap() {
            server_packet::Payload::Response(r) => (r.session_token, r.session_epoch),
            _ => panic!("expected joined"),
        };
        if mode == "resume_replace" {
            let bob_tok = match wait_for_response(&a2_sock, Duration::from_secs(2)).unwrap().payload.unwrap() {
                server_packet::Payload::Response(r) => r.session_token,
                _ => panic!("expected Bob joined"),
            };
            // Tick 1: True R4-04 occupied-address rejection (Bob tries to resume onto Alice's a1).
            tx.send(make_inbound(a1, 2, 1, 0, t0, join_intent("Bob", &bob_tok, 0, ""))).unwrap();
            go_tx.send(()).unwrap();
            // Tick 2: idle past timeout -> Alice enters grace.
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
            go_tx.send(()).unwrap();
            // Tick 3: valid resume from free address a3 replaces Alice's grace epoch -> ResumeReplace.
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 3);
            tx.send(make_inbound(a3, 3, 1, 0, t0, join_intent("Alice", &tok, 0, ""))).unwrap();
            go_tx.send(()).unwrap();
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 4);
            run_cb.store(false, Ordering::Release);
            go_tx.send(()).unwrap();
        } else if mode == "grace_expired" {
            go_tx.send(()).unwrap();
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
            go_tx.send(()).unwrap();
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 3);
            run_cb.store(false, Ordering::Release);
            go_tx.send(()).unwrap();
        } else if mode == "zero_grace_timeout" {
            go_tx.send(()).unwrap();
            assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
            run_cb.store(false, Ordering::Release);
            go_tx.send(()).unwrap();
        } else {
            // match_ended: tick 1 ends match automatically.
            go_tx.send(()).unwrap();
        }

        let _ = handle.join().unwrap();
        std::fs::read_to_string(&tel_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };

    let r_res = run_reason_case("resume_replace", 10, "resume_replace");
    assert!(r_res.iter().any(|s| s.end_reason == SessionEpochEndReason::ResumeReplace));
    assert!(r_res.iter().any(|s| s.end_reason == SessionEpochEndReason::RoomDestroyed));

    let r_ge = run_reason_case("grace_expired", 5, "grace_expired");
    assert_eq!(r_ge[0].end_reason, SessionEpochEndReason::GraceExpired);

    let r_to = run_reason_case("zero_grace_timeout", 0, "zero_grace_timeout");
    assert_eq!(r_to[0].end_reason, SessionEpochEndReason::Timeout);

    let r_me = run_reason_case("match_ended", 5, "match_ended");
    assert_eq!(r_me[0].end_reason, SessionEpochEndReason::MatchEnded);

    // 2. Pong attribution invariant on same-tick disconnect + same-address new player join.
    let tel_pong = dir.path().join("pong_same_tick.sessions.jsonl");
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let shared_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let shared_addr = shared_sock.local_addr().unwrap();
    let t0 = Instant::now();
    let running = Arc::new(AtomicBool::new(true));
    let run_cb = Arc::clone(&running);
    let (at_tx, at_rx) = mpsc::channel::<u64>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Arc::new(Mutex::new(go_rx));
    let mut gl = GameLoop::new(60)
        .with_running_handle(running)
        .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
            loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
        )))
        .with_pong_sender(Arc::new(FixedPongSender(PongOutcome::Sent)))
        .with_before_tick_callback(Arc::new(move |tick| {
            if matches!(tick, 0..=2) {
                let _ = at_tx.send(tick);
                let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            }
        }));
    let tracker = SessionTelemetryTracker::new("run_pong".into(), 1, 1);
    let writer = SessionTelemetryWriter::create_exclusive(&tel_pong).unwrap();
    gl.attach_session_telemetry(tracker, writer, tel_pong.to_str().unwrap().to_string());
    let h_pong = thread::spawn(move || {
        let inst = Instance::new(1, 60, 60, 42);
        gl.start_with_outcome_and_clock(inst, rx, sock, move || t0)
    });
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    tx.send(make_inbound(shared_addr, 1, 1, 0, t0, join_intent("Orig", "", 0, ""))).unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
    let orig_ep = match wait_for_response(&shared_sock, Duration::from_secs(2)).unwrap().payload.unwrap() {
        server_packet::Payload::Response(r) => r.session_epoch,
        _ => panic!("expected joined"),
    };
    tx.send(make_inbound(shared_addr, 2, 1, orig_ep, t0, ping_intent(500))).unwrap();
    tx.send(make_inbound(shared_addr, 3, 1, orig_ep, t0, disconnect_intent("bye"))).unwrap();
    tx.send(make_inbound(shared_addr, 4, 1, 0, t0, join_intent("NewP", "", 0, ""))).unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
    run_cb.store(false, Ordering::Release);
    go_tx.send(()).unwrap();
    let _ = h_pong.join().unwrap();
    let rows: Vec<SessionEpochSummary> = std::fs::read_to_string(&tel_pong)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert_eq!(r.pongs_queued, r.pongs_sent + r.pongs_failed + r.pongs_abandoned);
    }
    let orig_row = rows.iter().find(|r| r.session_epoch == orig_ep).unwrap();
    let new_row = rows.iter().find(|r| r.session_epoch != orig_ep).unwrap();
    assert_eq!(orig_row.pongs_queued, 1);
    assert_eq!(orig_row.pongs_sent, 1);
    assert_eq!(new_row.pongs_queued, 0);

    // 3. RTT: 1 positive report + 30 idle ticks (count=1, delta=None), invalid-epoch ping ignored, resume resets RTT.
    let tel_rtt = dir.path().join("rtt_rules.sessions.jsonl");
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let rtt_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rtt_addr = rtt_sock.local_addr().unwrap();
    let t0 = Instant::now();
    let running = Arc::new(AtomicBool::new(true));
    let run_cb = Arc::clone(&running);
    let (at_tx, at_rx) = mpsc::channel::<u64>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Arc::new(Mutex::new(go_rx));
    let mut gl = GameLoop::new(240)
        .with_running_handle(running)
        .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
            loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
        )))
        .with_before_tick_callback(Arc::new(move |tick| {
            if matches!(tick, 0 | 1 | 32 | 33) {
                let _ = at_tx.send(tick);
                let _ = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            }
        }));
    let tracker = SessionTelemetryTracker::new("run_rtt".into(), 1, 1);
    let writer = SessionTelemetryWriter::create_exclusive(&tel_rtt).unwrap();
    gl.attach_session_telemetry(tracker, writer, tel_rtt.to_str().unwrap().to_string());
    let h_rtt = thread::spawn(move || {
        let inst = Instance::new(1, 240, 60, 42);
        gl.start_with_outcome_and_clock(inst, rx, sock, move || t0)
    });
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    tx.send(make_inbound(rtt_addr, 1, 1, 0, t0, join_intent("RttP", "", 0, ""))).unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
    let (rtok, rep1) = match wait_for_response(&rtt_sock, Duration::from_secs(2)).unwrap().payload.unwrap() {
        server_packet::Payload::Response(r) => (r.session_token, r.session_epoch),
        _ => panic!("expected joined"),
    };
    tx.send(make_inbound(rtt_addr, 2, 1, rep1.wrapping_add(55), t0, ping_intent(99999))).unwrap(); // invalid epoch
    tx.send(make_inbound(rtt_addr, 3, 1, rep1, t0, ping_intent(4200))).unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 32);
    // Resume from a new SocketAddr replaces the epoch and resets RTT counters.
    let rtt_addr2: SocketAddr = "127.0.0.1:49599".parse().unwrap();
    tx.send(make_inbound(rtt_addr2, 4, 1, 0, t0, join_intent("RttP", &rtok, 0, ""))).unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(at_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 33);
    run_cb.store(false, Ordering::Release);
    go_tx.send(()).unwrap();
    let _ = h_rtt.join().unwrap();
    let rtt_rows: Vec<SessionEpochSummary> = std::fs::read_to_string(&tel_rtt)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rtt_rows.len(), 2);
    let e1 = rtt_rows.iter().find(|r| r.session_epoch == rep1).unwrap();
    let e2 = rtt_rows.iter().find(|r| r.session_epoch != rep1).unwrap();
    assert_eq!(e1.client_reported_rtt_count, 1);
    assert_eq!(e1.client_reported_rtt_avg_us, Some(4200.0));
    assert_eq!(e1.client_reported_rtt_mean_abs_delta_us, None);
    assert_eq!(e2.client_reported_rtt_count, 0);
}

#[test]
fn test_r05_matrix_4c_grace_stop_movement_and_negative_removal() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#;
    let replay_path = dir.path().join("grace_4c.loci");
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    let tick_now = Arc::new(Mutex::new(t0));
    let tn_cb = Arc::clone(&tick_now);
    let running = Arc::new(AtomicBool::new(true));
    let run_cb = Arc::clone(&running);
    let mut gl = GameLoop::new(60)
        .with_running_handle(running)
        .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
            loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
        )))
        .with_before_tick_callback(Arc::new(move |tick| {
            let ts = match tick {
                0 => t0,
                1 => t0 + Duration::from_secs(6),
                2 => t0 + Duration::from_secs(7),
                3 => t0 + Duration::from_secs(12),
                _ => t0 + Duration::from_secs(12),
            };
            *tn_cb.lock().unwrap() = ts;
            if tick == 4 {
                run_cb.store(false, Ordering::Release);
            }
        }));
    gl.enable_recording(
        1,
        42,
        "grace4c".into(),
        1, // periodic every tick -> overlaps with grace entry on tick 1 and terminal tick!
        replay_path.to_str().unwrap().to_string(),
        Instance::hash_script_payload(script),
        script.to_string(),
    );
    let mut inst = Instance::new(1, 60, 5, 42).with_grace_period_secs(5);
    inst.load_script(script).unwrap();
    let a1: SocketAddr = "127.0.0.1:49401".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:49402".parse().unwrap();

    // Tick 0: a1 moves continuously; a2 stays stopped.
    tx.send(make_inbound(a1, 1, 1, 0, t0, join_intent("Mover", "", 0, ""))).unwrap();
    tx.send(make_inbound(a1, 2, 1, 0, t0, move_intent(3.0, 0.0))).unwrap();
    tx.send(make_inbound(a2, 1, 1, 0, t0, join_intent("Idle", "", 0, ""))).unwrap();
    let tn_clk = Arc::clone(&tick_now);
    let outcome = gl.start_with_outcome_and_clock(inst, rx, sock, move || *tn_clk.lock().unwrap());
    assert_eq!(outcome.capture.aggregate_status(), loci2d::room::CaptureStatus::Ok);

    // Verify raw checkpoints have strictly unique tick indices.
    let raw = std::fs::read(&replay_path).unwrap();
    let decoded = ReplayFile::decode(&raw[..]).unwrap();
    let mut cp_ticks: Vec<u64> = decoded.checkpoints.iter().map(|c| c.tick).collect();
    let raw_len = cp_ticks.len();
    cp_ticks.sort_unstable();
    cp_ticks.dedup();
    assert_eq!(raw_len, cp_ticks.len(), "overlapping checkpoints must be deduplicated");
    assert!(
        run_verify_cli(&[
            "--replay",
            replay_path.to_str().unwrap(),
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            "3",
        ])
        .status
        .success()
    );

    // Negative control: disposable copy removing ONLY StopMovement must report Desync Tick: 1.
    let mut stripped = decoded.clone();
    let mut removed = 0usize;
    for frame in &mut stripped.frames {
        let before = frame.entries.len();
        frame.entries.retain(|e| {
            !matches!(
                e.engine_event.as_ref().and_then(|ev| ev.event.as_ref()),
                Some(loci2d::network::packets::engine_event::Event::StopMovement(_))
            )
        });
        removed += before - frame.entries.len();
    }
    assert!(removed >= 1, "expected at least one StopMovement entry");
    let stripped_path = dir.path().join("grace_4c_stripped.loci");
    std::fs::write(&stripped_path, stripped.encode_to_vec()).unwrap();
    let out = run_verify_cli(&[
        "--replay",
        stripped_path.to_str().unwrap(),
        "--embedded-only",
        "--verify",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let has_desync_tick_1 = combined
        .lines()
        .any(|l| l.starts_with("Desync Tick:") && l.split_whitespace().last() == Some("1"));
    assert!(
        has_desync_tick_1,
        "expected Desync Tick: 1 after removing StopMovement, got: {combined}"
    );

    // Non-periodic grace transition records checkpoint in memory/final replay with ZERO non-final disk autosaves.
    let np_replay = dir.path().join("grace_non_periodic.loci");
    let non_final_writes = Arc::new(AtomicUsize::new(0));
    let nfw_c = Arc::clone(&non_final_writes);
    let sock_np = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx_np, rx_np) = mpsc::channel();
    let t0_np = Instant::now();
    let tick_now_np = Arc::new(Mutex::new(t0_np));
    let tn_np_cb = Arc::clone(&tick_now_np);
    let run_np = Arc::new(AtomicBool::new(true));
    let run_np_cb = Arc::clone(&run_np);
    let mut gl_np = GameLoop::new(60)
        .with_running_handle(run_np)
        .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
            loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
        )))
        .with_replay_fault_hook(Arc::new(move |is_final, _tick| {
            if !is_final {
                nfw_c.fetch_add(1, Ordering::AcqRel);
            }
            Ok(())
        }))
        .with_before_tick_callback(Arc::new(move |tick| {
            *tn_np_cb.lock().unwrap() = match tick {
                0 => t0_np,
                1 => t0_np + Duration::from_secs(6),
                _ => t0_np + Duration::from_secs(7),
            };
            if tick == 2 {
                run_np_cb.store(false, Ordering::Release);
            }
        }));
    gl_np.enable_recording(
        1,
        42,
        "grace_np".into(),
        60, // periodic only at 60 -> tick 1 grace is strictly non-periodic
        np_replay.to_str().unwrap().to_string(),
        Instance::hash_script_payload(script),
        script.to_string(),
    );
    let mut inst_np = Instance::new(1, 60, 5, 42).with_grace_period_secs(5);
    inst_np.load_script(script).unwrap();
    tx_np
        .send(make_inbound(a1, 1, 1, 0, t0_np, join_intent("G", "", 0, "")))
        .unwrap();
    tx_np
        .send(make_inbound(a1, 2, 1, 0, t0_np, move_intent(2.0, 0.0)))
        .unwrap();
    let tn_np_clk = Arc::clone(&tick_now_np);
    let out_np = gl_np.start_with_outcome_and_clock(inst_np, rx_np, sock_np, move || {
        *tn_np_clk.lock().unwrap()
    });
    assert_eq!(out_np.capture.aggregate_status(), loci2d::room::CaptureStatus::Ok);
    assert_eq!(
        non_final_writes.load(Ordering::Acquire),
        0,
        "grace-only tick must not trigger a non-final disk autosave"
    );
    let np_player = ReplayPlayer::load_from_file(&np_replay).unwrap();
    assert!(
        np_player.checkpoints().iter().any(|cp| cp.tick == 1),
        "grace transition checkpoint at tick 1 must be persisted in final replay"
    );
}

#[test]
fn test_r05_matrix_6_integrated_fatal_stages_and_lua_rejected_effects() {
    let dir = tempfile::tempdir().unwrap();

    // 1. SimulationTick fatal at tick 123 with checkpoint_interval = 60 -> final_tick=122, last cp=120, no fabricated cp at 122.
    let s123 = dir.path().join("fatal_123.lua");
    std::fs::write(&s123, "function on_tick(t) if t == 123 then error(\"boom123\") end end\n").unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            checkpoint_interval: 60,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let r = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            script_path: Some(s123.to_str().unwrap().to_string()),
            tick_rate: Some(1000),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.room_summary(1).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out123 = mgr.finished_history().into_iter().find(|o| o.room_id == 1).unwrap();
    assert!(matches!(
        out123.reason,
        TerminationReason::FatalError {
            stage: FatalStage::SimulationTick,
            failed_tick: Some(123),
            ..
        }
    ));
    assert_eq!(out123.final_tick, Some(122));
    assert_eq!(out123.capture.last_persisted_checkpoint_tick, Some(120));
    let rp = r.replay_path.unwrap();
    assert!(run_verify_cli(&["--replay", &rp, "--embedded-only", "--verify"]).status.success());
    let exp_fail = run_verify_cli(&[
        "--replay",
        &rp,
        "--embedded-only",
        "--verify",
        "--expect-final-tick",
        "122",
    ]);
    assert_eq!(exp_fail.status.code(), Some(1));
    let exp_out = format!(
        "{}{}",
        String::from_utf8_lossy(&exp_fail.stdout),
        String::from_utf8_lossy(&exp_fail.stderr)
    );
    assert!(
        exp_out.contains("Coverage")
            || exp_out.contains("coverage")
            || exp_out.contains("122")
            || exp_out.contains("120"),
        "unexpected --expect-final-tick failure output: {exp_out}"
    );

    // 2. Fatal Lua + final write failure combined preserves prior checkpoint and marks final_write=Failed.
    let r2 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            script_path: Some(s123.to_str().unwrap().to_string()),
            tick_rate: Some(1000),
            test_hooks: Some(RoomTestHooks {
                replay_fault_hook: Some(Arc::new(|is_final, _| {
                    if is_final {
                        Err(ReplayRecordError::Io(io::Error::other("final write boom")))
                    } else {
                        Ok(())
                    }
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.room_summary(2).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out2 = mgr.finished_history().into_iter().find(|o| o.room_id == 2).unwrap();
    assert!(out2.has_error);
    assert_eq!(out2.capture.replay.final_write, FinalWriteStatus::Failed);
    assert_eq!(out2.capture.last_persisted_checkpoint_tick, Some(120));
    assert!(run_verify_cli(&["--replay", r2.replay_path.as_deref().unwrap(), "--embedded-only", "--verify"]).status.success());

    // 3. TimeoutSweep fatal (on_player_leave error on zero-grace timeout).
    let s_ts = dir.path().join("fatal_leave.lua");
    std::fs::write(&s_ts, "function on_player_leave(id) error(\"leave_boom\") end\n").unwrap();
    let sock_ts = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_ts = RoomManager::start(
        sock_ts,
        RoomManagerConfig {
            multi_room: true,
            client_timeout_secs: 1,
            grace_period_secs: 0,
            checkpoint_interval: 10,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let r_ts = mgr_ts
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            script_path: Some(s_ts.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();
    let c_ts: SocketAddr = "127.0.0.1:49450".parse().unwrap();
    mgr_ts
        .send_inbound_for_test(1, make_inbound(c_ts, 1, 1, 0, Instant::now(), join_intent("T", "", 0, "")))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr_ts.room_summary(1).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let out_ts = mgr_ts.finished_history().into_iter().find(|o| o.room_id == 1).unwrap();
    assert!(matches!(
        out_ts.reason,
        TerminationReason::FatalError {
            stage: FatalStage::TimeoutSweep,
            ..
        }
    ));
    assert!(!mgr_ts.is_routed(1));
    assert!(run_verify_cli(&["--replay", r_ts.replay_path.as_deref().unwrap(), "--embedded-only", "--verify"]).status.success());
    mgr_ts.shutdown_all();

    // 4. Nonfatal Lua Rejected that mutates state before returning false, "blocked".
    let s_rej = dir.path().join("lua_rejected.lua");
    std::fs::write(
        &s_rej,
        r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_global("rej_mutated", "yes")
            return false, "blocked"
        end
    "#,
    )
    .unwrap();
    let r_rej = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(3),
            script_path: Some(s_rej.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();
    let c_rej = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr_rej = c_rej.local_addr().unwrap();
    mgr.send_inbound_for_test(3, make_inbound(addr_rej, 1, 3, 0, Instant::now(), join_intent("R", "", 0, "")))
        .unwrap();
    let ep = match wait_for_response(&c_rej, Duration::from_secs(2)).unwrap().payload.unwrap() {
        server_packet::Payload::Response(r) => r.session_epoch,
        _ => panic!("expected response"),
    };
    mgr.send_inbound_for_test(3, make_inbound(addr_rej, 2, 3, ep, Instant::now(), move_intent(1.0, 0.0)))
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    let out_rej = mgr.destroy_room(3).unwrap();
    assert!(!out_rej.has_error);
    let ft = out_rej.final_tick.unwrap();
    let rp_rej = r_rej.replay_path.unwrap();
    assert!(
        run_verify_cli(&[
            "--replay",
            &rp_rej,
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            &ft.to_string(),
        ])
        .status
        .success()
    );
    mgr.shutdown_all();
}

#[test]
fn test_r05_matrix_8_additional_terminal_and_override_cases() {
    let dir = tempfile::tempdir().unwrap();

    // 1. --embedded-only overrides conflicting local SCRIPTS_DIR env (and rejects --scripts-dir flag).
    let conflict_dir = dir.path().join("conflict_scripts");
    std::fs::create_dir_all(conflict_dir.join("synthetic_stop")).unwrap();
    std::fs::write(conflict_dir.join("synthetic_stop/main.lua"), "-- conflicting local script\n").unwrap();
    let v2_copy = dir.path().join("v2_copy.loci");
    std::fs::copy("tests/fixtures/synthetic_v2_stop_movement.loci", &v2_copy).unwrap();
    let emb_out = Command::new(env!("CARGO_BIN_EXE_loci2d"))
        .args([
            "--replay",
            v2_copy.to_str().unwrap(),
            "--embedded-only",
            "--verify",
        ])
        .env("SCRIPTS_DIR", conflict_dir.to_str().unwrap())
        .output()
        .unwrap();
    assert!(emb_out.status.success(), "{}", String::from_utf8_lossy(&emb_out.stderr));
    assert_eq!(
        run_verify_cli(&[
            "--replay",
            v2_copy.to_str().unwrap(),
            "--scripts-dir",
            conflict_dir.to_str().unwrap(),
            "--embedded-only",
            "--verify",
        ])
        .status
        .code(),
        Some(1)
    );

    // 2. Tick-0-only match passes --expect-final-tick 0 and fails --expect-final-tick 1.
    let t0_replay = dir.path().join("tick0_only.loci");
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (_tx, rx) = mpsc::channel();
    let running = Arc::new(AtomicBool::new(true));
    let run_cb = Arc::clone(&running);
    let mut gl = GameLoop::new(60)
        .with_running_handle(running)
        .with_stop_reason_handle(Arc::new(std::sync::atomic::AtomicU8::new(
            loci2d::game_loop::tick::STOP_OPERATOR_DESTROY,
        )))
        .with_before_tick_callback(Arc::new(move |tick| {
            if tick == 1 {
                run_cb.store(false, Ordering::Release);
            }
        }));
    gl.enable_recording(1, 42, "t0".into(), 60, t0_replay.to_str().unwrap().to_string(), String::new(), String::new());
    let inst = Instance::new(1, 60, 60, 42);
    let o0 = gl.start_with_outcome(inst, rx, sock);
    assert_eq!(o0.final_tick, Some(0));
    assert!(
        run_verify_cli(&["--replay", t0_replay.to_str().unwrap(), "--embedded-only", "--verify", "--expect-final-tick", "0"])
            .status
            .success()
    );
    assert_eq!(
        run_verify_cli(&["--replay", t0_replay.to_str().unwrap(), "--embedded-only", "--verify", "--expect-final-tick", "1"])
            .status
            .code(),
        Some(1)
    );

    // 3. Fatal error right after covered tick 1 (replay passes --expect-final-tick 1, RoomOutcome is NOT clean).
    let s_f1 = dir.path().join("fatal_t2.lua");
    std::fs::write(&s_f1, "function on_tick(t) if t == 2 then error(\"boom_t2\") end end\n").unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            checkpoint_interval: 1,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let r_f1 = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            script_path: Some(s_f1.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.room_summary(1).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let out_f1 = mgr.finished_history().into_iter().find(|o| o.room_id == 1).unwrap();
    assert!(out_f1.has_error);
    assert!(out_f1.reason.is_fatal());
    assert_eq!(out_f1.final_tick, Some(1));
    assert!(
        run_verify_cli(&[
            "--replay",
            r_f1.replay_path.as_deref().unwrap(),
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            "1",
        ])
        .status
        .success()
    );

    // 4. Complete replay with failed JSONL companion: replay verifies, RoomOutcome has_error=true & exit nonzero.
    let r_jf = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            tick_rate: Some(60),
            test_hooks: Some(RoomTestHooks {
                telemetry_fault_hook_factory: Some(Arc::new(|| TelemetryFaultHook {
                    fail_on_write: Some(Arc::new(|_attempt| Err(io::Error::other("jsonl boom")))),
                    fail_on_flush: None,
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let c_jf: SocketAddr = "127.0.0.1:49501".parse().unwrap();
    mgr.send_inbound_for_test(2, make_inbound(c_jf, 1, 2, 0, Instant::now(), join_intent("J", "", 0, "")))
        .unwrap();
    thread::sleep(Duration::from_millis(60));
    let out_jf = mgr.destroy_room(2).unwrap();
    assert!(out_jf.has_error);
    assert_eq!(out_jf.capture.aggregate_status(), loci2d::room::CaptureStatus::Failed);
    assert!(mgr.should_exit_nonzero());
    let ft_jf = out_jf.final_tick.unwrap();
    assert!(
        run_verify_cli(&[
            "--replay",
            r_jf.replay_path.as_deref().unwrap(),
            "--embedded-only",
            "--verify",
            "--expect-final-tick",
            &ft_jf.to_string(),
        ])
        .status
        .success()
    );
    mgr.shutdown_all();
}

#[test]
fn test_r05_r02_r09_lifecycle_and_cli_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. Starting phase shows capture=unavailable in both console `rooms` and `metrics`.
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
    let (ack_tx, ack_rx) = mpsc::channel();
    let (rel_tx, rel_rx) = mpsc::channel();
    let rel_rx = Arc::new(Mutex::new(rel_rx));
    let mgr_c = Arc::clone(&mgr);
    let creator = thread::spawn(move || {
        mgr_c.create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            test_hooks: Some(RoomTestHooks {
                after_init_ack: Some(Arc::new(move |_, _| {
                    let _ = ack_tx.send(());
                    let _ = rel_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
    });
    ack_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let mut rooms_out = Vec::new();
    let mut metrics_out = Vec::new();
    execute_console_line(&mgr, "rooms", true, &mut rooms_out);
    execute_console_line(&mgr, "metrics", true, &mut metrics_out);
    assert!(String::from_utf8(rooms_out).unwrap().contains("capture=unavailable"));
    assert!(String::from_utf8(metrics_out).unwrap().contains("capture=unavailable"));
    rel_tx.send(()).unwrap();
    let _ = creator.join().unwrap().unwrap();
    mgr.shutdown_all();

    // 2. Worker panic AFTER a prior autosave failure reports capture=FAILED.
    let sock_p = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_p = RoomManager::start(
        sock_p,
        RoomManagerConfig {
            multi_room: true,
            checkpoint_interval: 1,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let failed_once = Arc::new(AtomicBool::new(false));
    let fo1 = Arc::clone(&failed_once);
    let _rp = mgr_p
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            tick_rate: Some(60),
            test_hooks: Some(RoomTestHooks {
                replay_fault_hook: Some(Arc::new(move |is_final, _| {
                    if !is_final {
                        fo1.store(true, Ordering::Release);
                        Err(ReplayRecordError::Io(io::Error::other("autosave fail before panic")))
                    } else {
                        Ok(())
                    }
                })),
                before_final_flush: Some(Arc::new(|_, _| panic!("panic after capture failure"))),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !failed_once.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let out_p = mgr_p.destroy_room(1).unwrap();
    assert_eq!(out_p.capture.aggregate_status(), loci2d::room::CaptureStatus::Failed);
    assert!(out_p.format_log_line().contains("capture=FAILED"));
    mgr_p.shutdown_all();

    // 3. Publication-wins-before-tick-0: ticks_executed=0, final_tick=None, no_verifiable_ticks=true.
    let sock_0 = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_0 = Arc::new(
        RoomManager::start(
            sock_0,
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let (bt_tx, bt_rx) = mpsc::channel();
    let (r0_tx, r0_rx) = mpsc::channel();
    let r0_rx = Arc::new(Mutex::new(r0_rx));
    let _r0 = mgr_0
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            test_hooks: Some(RoomTestHooks {
                before_tick: Some(Arc::new(move |_, tick| {
                    if tick == 0 {
                        let _ = bt_tx.send(());
                        let _ = r0_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    }
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    bt_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let m0d = Arc::clone(&mgr_0);
    let d_th = thread::spawn(move || m0d.destroy_room(1));
    let dl = Instant::now() + Duration::from_secs(2);
    while mgr_0.is_routed(1) && Instant::now() < dl {
        thread::sleep(Duration::from_millis(2));
    }
    r0_tx.send(()).unwrap();
    let o0 = d_th.join().unwrap().unwrap();
    assert_eq!(o0.ticks_executed, Some(0));
    assert_eq!(o0.final_tick, None);
    assert_eq!(o0.no_verifiable_ticks, Some(true));
    mgr_0.shutdown_all();

    // 4. Single-room auto-exit (MatchState::Ended) with blocked stdin and WITHOUT --record exits 0.
    let end_script = dir.path().join("auto_end.lua");
    std::fs::write(&end_script, "function on_tick(t) if t == 1 then Loci.Commands.end_match(\"done\") end end\n").unwrap();
    let mut auto_child = Command::new(bin)
        .args(["--script-path", end_script.to_str().unwrap()])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "error")
        .stdin(Stdio::piped()) // kept open!
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = auto_child.wait().unwrap();
    assert_eq!(status.code(), Some(0));

    // 5. Real initial-room Lua error exits 1 cleanly.
    let bad_script = dir.path().join("bad_init.lua");
    std::fs::write(&bad_script, "function on_init() error(\"init_fail\") end\n").unwrap();
    let bad_out = Command::new(bin)
        .args(["--script-path", bad_script.to_str().unwrap()])
        .env("BIND_ADDR", "127.0.0.1:0")
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(1));

    // 6. request_shutdown() while create_room is blocked at after_init_ack cancels cleanly without stalling.
    let sock_sc = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_sc = Arc::new(
        RoomManager::start(
            sock_sc,
            RoomManagerConfig {
                multi_room: true,
                replays_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    assert_r5_post_ack_cancelled(&mgr_sc, dir.path(), 1, 1);
}

#[cfg(unix)]
#[test]
fn test_r2_01_destroy_saturated_queue_shutdown_priority() {
    let dir = tempfile::tempdir().unwrap();
    use loci2d::room::console::{ConsolePipeline, DEFAULT_ADMIN_QUEUE_CAPACITY};

    // 2. destroy-room A blocked in final flush with saturated queue + overflow + stop while B runs.
    struct ChanReader {
        rx: mpsc::Receiver<String>,
        pending: Vec<u8>,
        pos: usize,
    }
    impl std::io::Read for ChanReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            while self.pos >= self.pending.len() {
                match self.rx.recv() {
                    Ok(s) => {
                        self.pending = s.into_bytes();
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.pending.len() - self.pos);
            out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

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
    let (flush_hit_tx, flush_hit_rx) = mpsc::channel();
    let (flush_rel_tx, flush_rel_rx) = mpsc::channel();
    let flush_rel_rx = Arc::new(Mutex::new(flush_rel_rx));
    let _ra = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "a_blocked".into(),
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                before_final_flush: Some(Arc::new(move |_, _| {
                    let _ = flush_hit_tx.send(());
                    let _ = flush_rel_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let _rb = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "b_sibling".into(),
            ..Default::default()
        })
        .unwrap();

    let (in_tx, in_rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let pipeline = ConsolePipeline::spawn(
        Arc::clone(&mgr),
        Arc::clone(&flag),
        BufReader::new(ChanReader {
            rx: in_rx,
            pending: Vec::new(),
            pos: 0,
        }),
        SharedBuf(Arc::clone(&out_buf)),
        || false,
        DEFAULT_ADMIN_QUEUE_CAPACITY,
    );
    pipeline.mark_ready();

    in_tx.send("destroy-room 1\n".to_string()).unwrap();
    flush_hit_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    for _ in 0..DEFAULT_ADMIN_QUEUE_CAPACITY {
        in_tx.send("rooms\n".to_string()).unwrap();
    }
    in_tx
        .send("create-room --access-token SYN_R201_DESTROY_SECRET\n".to_string())
        .unwrap();
    in_tx.send("stop\n".to_string()).unwrap();

    // BEFORE releasing A: routes & alias withdrawn and B signaled to stop!
    let deadline = Instant::now() + Duration::from_secs(3);
    while (!mgr.is_shutdown_requested() || mgr.is_routed(1) || mgr.is_routed(2))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(mgr.is_shutdown_requested());
    assert!(!mgr.is_routed(1));
    assert!(!mgr.is_routed(2));
    assert_eq!(mgr.default_room_id(), None);

    // Release A and verify exactly one outcome per published room.
    flush_rel_tx.send(()).unwrap();
    pipeline.finish_executor();
    mgr.finish_shutdown();

    let hist = mgr.finished_history();
    assert_eq!(hist.iter().filter(|o| o.room_id == 1).count(), 1);
    assert_eq!(hist.iter().filter(|o| o.room_id == 2).count(), 1);
    let txt = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
    assert!(txt.contains("1 command rejected"), "got: {txt}");
    assert!(!txt.contains("SYN_R201_DESTROY_SECRET"));
}

#[test]
fn test_r2_03_broken_pipes_audit_persistence_and_reaper_panic() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    // 1. stdout closed BEFORE destroying healthy Room 1 while Room 2 continues; then create Room 3.
    let log1 = dir.path().join("r203_stdout_closed.log");
    let mut child = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--log-file",
            log1.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "rooms").unwrap();
        stdin.flush().unwrap();
    }
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("id=1 seq=1") {
            break;
        }
        line.clear();
    }
    // Close stdout pipe reader completely -> subsequent stdout writes fail with BrokenPipe!
    drop(reader);
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "create-room --map room2 --no-record").unwrap();
        writeln!(stdin, "destroy-room 1").unwrap();
        stdin.flush().unwrap();
    }
    // Wait until Room 1's outcome is persisted in log1 while stdout is closed (proves reaper survived).
    let dl1 = Instant::now() + Duration::from_secs(3);
    loop {
        let content = std::fs::read_to_string(&log1).unwrap_or_default();
        if content.contains("[RoomOutcome]") && content.contains("room_id=1") {
            break;
        }
        assert!(Instant::now() < dl1, "Room 1 outcome never reached log1: {content}");
        thread::sleep(Duration::from_millis(5));
    }
    // Now create Room 3 and destroy Rooms 2 & 3 while stdout remains closed!
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "create-room --map room3 --no-record").unwrap();
        writeln!(stdin, "destroy-room 2").unwrap();
        writeln!(stdin, "destroy-room 3").unwrap();
        stdin.flush().unwrap();
    }
    let dl2 = Instant::now() + Duration::from_secs(3);
    loop {
        let content = std::fs::read_to_string(&log1).unwrap_or_default();
        if content.lines().filter(|l| l.contains("[RoomOutcome]")).count() == 3 {
            break;
        }
        assert!(Instant::now() < dl2, "expected 3 outcomes in log1: {content}");
        thread::sleep(Duration::from_millis(5));
    }
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let st = child.wait().unwrap();
    assert_eq!(st.code(), Some(0), "broken stdout with healthy log must exit 0");
    let txt1 = std::fs::read_to_string(&log1).unwrap();
    let outcomes1: Vec<&str> = txt1.lines().filter(|l| l.contains("[RoomOutcome]")).collect();
    assert_eq!(outcomes1.len(), 3, "expected 3 RoomOutcome records, got: {txt1}");

    // 2. stderr closed during fatal Lua termination -> original fatal cause & record preserved, exit 1.
    let fatal_lua = dir.path().join("fatal_r203.lua");
    std::fs::write(&fatal_lua, "function on_tick(t) if t == 1 then error(\"r203_fatal\") end end\n").unwrap();
    let log2 = dir.path().join("r203_stderr_closed.log");
    let mut child2 = Command::new(bin)
        .args([
            "--no-record",
            "--script-path",
            fatal_lua.to_str().unwrap(),
            "--log-file",
            log2.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr2 = child2.stderr.take().unwrap();
    drop(stderr2); // Close stderr pipe immediately!
    let st2 = child2.wait().unwrap();
    assert_eq!(st2.code(), Some(1), "fatal Lua with closed stderr must still exit 1");
    let txt2 = std::fs::read_to_string(&log2).unwrap();
    assert!(txt2.contains("[RoomOutcome]") && txt2.contains("fatal_error"), "got: {txt2}");
    assert!(txt2.contains("r203_fatal"), "fatal cause lost: {txt2}");

    // 3. BOTH stdout and stderr closed with healthy --log-file -> 1 audit line, exit 0.
    let log3 = dir.path().join("r203_both_closed.log");
    let mut child3 = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--log-file",
            log3.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out3 = child3.stdout.take().unwrap();
    let err3 = child3.stderr.take().unwrap();
    {
        let stdin = child3.stdin.as_mut().unwrap();
        writeln!(stdin, "rooms").unwrap();
        stdin.flush().unwrap();
    }
    let mut r3 = BufReader::new(out3);
    let mut l3 = String::new();
    while r3.read_line(&mut l3).unwrap() > 0 {
        if l3.contains("id=1 seq=1") {
            break;
        }
        l3.clear();
    }
    drop(r3);
    drop(err3);
    {
        let stdin = child3.stdin.as_mut().unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let st3 = child3.wait().unwrap();
    assert_eq!(st3.code(), Some(0));
    let txt3 = std::fs::read_to_string(&log3).unwrap();
    assert_eq!(txt3.lines().filter(|l| l.contains("[RoomOutcome]")).count(), 1);

    // 4. Console closed WITHOUT --log-file -> normal reap, exit 0.
    let mut child4 = Command::new(bin)
        .args(["--multi-room", "--no-record"])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child4.stdout.take());
    drop(child4.stderr.take());
    thread::sleep(Duration::from_millis(80));
    {
        let stdin = child4.stdin.as_mut().unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    assert_eq!(child4.wait().unwrap().code(), Some(0));

    // 5. LOCI_LOG=off with healthy --log-file -> 1 audit line, zero console output.
    let log5 = dir.path().join("r203_off.log");
    let mut child5 = Command::new(bin)
        .args([
            "--multi-room",
            "--no-record",
            "--log-file",
            log5.to_str().unwrap(),
        ])
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    {
        let stdin = child5.stdin.as_mut().unwrap();
        writeln!(stdin, "stop").unwrap();
        stdin.flush().unwrap();
    }
    let out5 = child5.wait_with_output().unwrap();
    assert_eq!(out5.status.code(), Some(0));
    assert!(out5.stdout.is_empty());
    assert!(out5.stderr.is_empty());
    let txt5 = std::fs::read_to_string(&log5).unwrap();
    assert_eq!(txt5.lines().filter(|l| l.contains("[RoomOutcome]")).count(), 1);

    // 6. Controlled reaper panic -> emergency collection reaps Room 1 cleanly once,
    //    rejects further admission with ReaperUnavailable, and keeps capture flag independent.
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr = RoomManager::start(
        sock,
        RoomManagerConfig {
            multi_room: true,
            ..Default::default()
        },
    )
    .unwrap();
    let j1 = Arc::new(AtomicUsize::new(0));
    let _r = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            no_record: true,
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(Arc::clone(&j1)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    mgr.inject_reaper_panic_for_test();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !mgr.is_reaper_failed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(mgr.is_reaper_failed());
    assert!(!mgr.has_capture_or_fatal_error(), "isolated reaper panic must not set capture/fatal flag");
    assert!(mgr.should_exit_nonzero());
    let create_after = mgr.create_room(RoomCreateSpec {
        explicit_room_id: Some(2),
        no_record: true,
        ..Default::default()
    });
    assert_eq!(create_after.unwrap_err(), RoomError::ReaperUnavailable);
    mgr.finish_shutdown();
    assert_eq!(j1.load(Ordering::Acquire), 1, "worker 1 must be joined exactly once");
    assert_eq!(mgr.finished_history().len(), 1);
    assert!(mgr.list_rooms().is_empty());
}

#[test]
fn test_r3_01_reaper_panic_emergency_collection_and_flag_separation() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Panic with zero rooms -> admission closed, independent flag, exit nonzero.
    {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                ..Default::default()
            },
        )
        .unwrap();
        mgr.inject_reaper_panic_for_test();
        let dl = Instant::now() + Duration::from_secs(2);
        while !mgr.is_reaper_failed() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(mgr.is_reaper_failed());
        assert!(!mgr.has_capture_or_fatal_error());
        assert!(!mgr.has_audit_error());
        assert!(mgr.should_exit_nonzero());
        assert_eq!(
            mgr.create_room(RoomCreateSpec {
                no_record: true,
                ..Default::default()
            })
            .unwrap_err(),
            RoomError::ReaperUnavailable
        );
        mgr.finish_shutdown();
    }

    // 2. Active A (blocked at final flush) + Active B + Pending C (held at after_init_ack).
    //    Inject reaper panic: routes/alias withdrawn, B reaped while A waits, C cancelled without
    //    publishing route/outcome/replay, post-panic create (valid + missing script) refused with
    //    ReaperUnavailable, and after releasing A all 3 spawned workers are joined EXACTLY ONCE.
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
    let j_a = Arc::new(AtomicUsize::new(0));
    let j_b = Arc::new(AtomicUsize::new(0));
    let j_c = Arc::new(AtomicUsize::new(0));
    let (a_flush_hit_tx, a_flush_hit_rx) = mpsc::channel();
    let (a_flush_rel_tx, a_flush_rel_rx) = mpsc::channel();
    let a_flush_rel_rx = Arc::new(Mutex::new(a_flush_rel_rx));
    let _ra = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "a_slow".into(),
            set_default: true,
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(Arc::clone(&j_a)),
                before_final_flush: Some(Arc::new(move |_, _| {
                    let _ = a_flush_hit_tx.send(());
                    let _ = a_flush_rel_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let _rb = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            map_name: "b_fast".into(),
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(Arc::clone(&j_b)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    // Start pending room C and hold it at after_init_ack (before publication).
    let (c_ack_tx, c_ack_rx) = mpsc::channel();
    let (c_rel_tx, c_rel_rx) = mpsc::channel();
    let c_rel_rx = Arc::new(Mutex::new(c_rel_rx));
    let mgr_c = Arc::clone(&mgr);
    let j_c_clone = Arc::clone(&j_c);
    let c_replay = dir.path().join("c_must_rollback.loci");
    let c_replay_c = c_replay.clone();
    let c_thread = thread::spawn(move || {
        mgr_c.create_room(RoomCreateSpec {
            explicit_room_id: Some(3),
            map_name: "c_unpub".into(),
            record_path: Some(c_replay_c),
            test_hooks: Some(RoomTestHooks {
                join_counter: Some(j_c_clone),
                after_init_ack: Some(Arc::new(move |_, _| {
                    let _ = c_ack_tx.send(());
                    let _ = c_rel_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
    });
    r2_wait_recv(&c_ack_rx, "r301:c_after_init_ack");

    // Start destroy-room(1) in helper thread so A is genuinely blocked in final flush.
    let mgr_d = Arc::clone(&mgr);
    let d_thread = thread::spawn(move || mgr_d.destroy_room(1));
    r2_wait_recv(&a_flush_hit_rx, "r301:a_final_flush");

    // Inject reaper panic while A is blocked in flush, B is running, and C is at after_init_ack!
    mgr.inject_reaper_panic_for_test();
    let dl = Instant::now() + Duration::from_secs(3);
    while (!mgr.is_reaper_failed() || mgr.is_routed(1) || mgr.is_routed(2)) && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(mgr.is_reaper_failed());
    assert!(!mgr.is_routed(1));
    assert!(!mgr.is_routed(2));
    assert_eq!(mgr.default_room_id(), None);

    // B must be reaped WHILE A is still blocked in final flush!
    let dl_b = Instant::now() + Duration::from_secs(3);
    while j_b.load(Ordering::Acquire) < 1 && Instant::now() < dl_b {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(j_b.load(Ordering::Acquire), 1, "B must be reaped while A is blocked");
    assert_eq!(j_a.load(Ordering::Acquire), 0, "A must still be blocked");

    // Release pending C -> must NOT publish, must roll back replay file, must return error.
    c_rel_tx.send(()).unwrap();
    let c_res = c_thread.join().unwrap();
    assert!(
        matches!(c_res, Err(RoomError::Cancelled | RoomError::ReaperUnavailable | RoomError::ShuttingDown)),
        "C must not publish after reaper failure, got: {c_res:?}"
    );
    assert!(!c_replay.exists(), "cancelled C replay must be rolled back");
    assert!(!mgr.is_routed(3));

    // Subsequent valid and missing-script creates must immediately return ReaperUnavailable.
    assert_eq!(
        mgr.create_room(RoomCreateSpec {
            explicit_room_id: Some(4),
            no_record: true,
            ..Default::default()
        })
        .unwrap_err(),
        RoomError::ReaperUnavailable
    );
    assert_eq!(
        mgr.create_room(RoomCreateSpec {
            explicit_room_id: Some(5),
            script_path: Some(dir.path().join("missing.lua").to_str().unwrap().to_string()),
            no_record: true,
            ..Default::default()
        })
        .unwrap_err(),
        RoomError::ReaperUnavailable
    );

    // Release A and finish shutdown.
    a_flush_rel_tx.send(()).unwrap();
    let a_out = d_thread.join().unwrap().unwrap();
    assert_eq!(a_out.room_id, 1);
    mgr.finish_shutdown();

    assert_eq!(j_a.load(Ordering::Acquire), 1);
    assert_eq!(j_b.load(Ordering::Acquire), 1);
    assert_eq!(j_c.load(Ordering::Acquire), 1);
    assert!(mgr.list_rooms().is_empty());
    let hist = mgr.finished_history();
    assert_eq!(hist.iter().filter(|o| o.room_id == 1).count(), 1);
    assert_eq!(hist.iter().filter(|o| o.room_id == 2).count(), 1);
    assert_eq!(hist.iter().filter(|o| o.room_id == 3).count(), 0, "unpublished C must emit no RoomOutcome");
    assert!(!mgr.has_capture_or_fatal_error(), "healthy A & B + reaper panic must keep capture flag false");
    assert!(mgr.should_exit_nonzero());

    // 3. Worker panic with healthy reaper leaves sibling B running and reaper_failed == false.
    let sock_w = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let mgr_w = RoomManager::start(
        sock_w,
        RoomManagerConfig {
            multi_room: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let _rp = mgr_w
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            test_hooks: Some(RoomTestHooks {
                panic_after_publish: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let _rs = mgr_w
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(2),
            ..Default::default()
        })
        .unwrap();
    let dl_w = Instant::now() + Duration::from_secs(3);
    while mgr_w.room_summary(1).is_some() && Instant::now() < dl_w {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!mgr_w.is_reaper_failed());
    assert!(mgr_w.has_capture_or_fatal_error());
    assert!(mgr_w.is_routed(2), "healthy sibling B must keep running");
    mgr_w.shutdown_all();
}

#[test]
fn test_r2_02_option_value_sanitization_and_ambiguity_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let marker = "SYN_R202_MARKER_XYZ";
    let marker_lower = marker.to_ascii_lowercase();
    let eq_tok = format!("--access-token={marker}");

    let assert_clean_no_leak = |label: &str, text: &str| {
        assert!(
            !text.contains(marker) && !text.contains(&marker_lower),
            "R2-02 leak detected in {label} (content omitted for hygiene)"
        );
    };

    // 1. CLI startup matrix: every ambiguous / displaced option fails with exit 1,
    //    never echoes the marker (original or lowercase), and creates no files/dirs.
    let cli_cases: Vec<(&str, Vec<String>)> = vec![
        ("map_eq", vec!["--map".into(), eq_tok.clone()]),
        ("map_tok", vec!["--map".into(), "--access-token".into(), marker.into()]),
        ("map_gen", vec!["--map".into(), "--generate-access-token".into()]),
        ("map_norec", vec!["--map".into(), "--no-record".into()]),
        ("tok_map", vec!["--access-token".into(), "--map".into()]),
        ("rec_eq", vec!["--record".into(), eq_tok.clone()]),
        ("log_file_eq", vec!["--log-file".into(), eq_tok.clone()]),
        ("log_level_eq", vec!["--log-level".into(), eq_tok.clone()]),
        ("log_level_raw", vec!["--log-level".into(), marker.into()]),
        ("seed_eq", vec!["--seed".into(), eq_tok.clone()]),
        ("tick_rate_tok", vec!["--tick-rate".into(), "--access-token".into(), marker.into()]),
        ("expect_raw", vec!["--replay".into(), "x.loci".into(), "--verify".into(), "--expect-final-tick".into(), marker.into()]),
        ("replays_dir_eq", vec!["--replays-dir".into(), eq_tok.clone()]),
        // R3-02: surrounding ASCII / tab / Unicode U+00A0 whitespace around reserved options.
        ("map_sp_eq", vec!["--map".into(), format!(" {eq_tok}")]),
        ("map_tab_eq", vec!["--map".into(), format!("\t{eq_tok}\t")]),
        ("map_nbsp_eq", vec!["--map".into(), format!("\u{00a0}{eq_tok}\u{00a0}")]),
        ("map_sp_gen", vec!["--map".into(), " --generate-access-token ".into()]),
        ("tok_sp_gen", vec!["--access-token".into(), "  --generate-access-token".into()]),
        ("tok_sp_map", vec!["--access-token".into(), "  --map  ".into()]),
        ("tok_ws_only", vec!["--access-token".into(), "   \t  ".into()]),
        ("log_file_sp_eq", vec!["--log-file".into(), format!(" {eq_tok}")]),
        // R3-02: auth conflict with --log-file in both orders must NOT create log file or dir!
        (
            "log_conflict_1",
            vec![
                "--log-file".into(),
                dir.path().join("must_not_create_log_1/s.log").to_str().unwrap().to_string(),
                "--access-token".into(),
                marker.into(),
                "--generate-access-token".into(),
            ],
        ),
        (
            "log_conflict_2",
            vec![
                "--generate-access-token".into(),
                "--access-token".into(),
                marker.into(),
                "--log-file".into(),
                dir.path().join("must_not_create_log_2/s.log").to_str().unwrap().to_string(),
            ],
        ),
    ];
    for (label, args) in cli_cases {
        let out = Command::new(bin)
            .args(&args)
            .current_dir(dir.path())
            .env("BIND_ADDR", "127.0.0.1:0")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "CLI case {label} must exit 1");
        let so = String::from_utf8_lossy(&out.stdout);
        let se = String::from_utf8_lossy(&out.stderr);
        assert_clean_no_leak(&format!("cli/{label}/stdout"), &so);
        assert_clean_no_leak(&format!("cli/{label}/stderr"), &se);
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "invalid CLI invocations must not create any files or directories"
    );

    // 2. Console create-room matrix: refuses ambiguous lines, leaves server running & zero leaks.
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
    let console_cases = [
        format!("create-room --map --access-token={marker}"),
        format!("create-room --map --access-token {marker}"),
        "create-room --map --generate-access-token".to_string(),
        "create-room --map --no-record".to_string(),
        "create-room --access-token --map".to_string(),
        format!("create-room --record --access-token={marker}"),
        format!("create-room --seed --access-token={marker}"),
        format!("create-room --tick-rate --access-token={marker}"),
        format!("create-room --max-players --access-token={marker}"),
        format!("create-room --script-path --access-token={marker}"),
    ];
    for (idx, cmd) in console_cases.iter().enumerate() {
        let mut buf = Vec::new();
        execute_console_line(&mgr, cmd, true, &mut buf);
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("[Error]"), "console case #{idx} must return [Error]: {txt}");
        assert_clean_no_leak(&format!("console/#{idx}"), &txt);
        assert!(mgr.list_rooms().is_empty(), "console case #{idx} must not publish a room");
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "invalid console create-room commands must not reserve files"
    );

    // Valid console create-room continues working right after rejected attempts.
    let mut ok_buf = Vec::new();
    execute_console_line(&mgr, "create-room --map valid_after_r202 --no-record", true, &mut ok_buf);
    assert_eq!(mgr.list_rooms().len(), 1);
    mgr.shutdown_all();

    // 3. Legitimate hyphenated paths (`./-partida.loci`, `./--teste.lua`) remain accepted!
    let hyphen_script = dir.path().join("--teste.lua");
    let hyphen_replay = dir.path().join("-partida.loci");
    std::fs::write(&hyphen_script, "function on_tick(t) if t == 1 then Loci.Commands.end_match(\"ok\") end end\n").unwrap();
    let ok_out = Command::new(bin)
        .args([
            "--script-path",
            "./--teste.lua",
            "--record",
            "./-partida.loci",
        ])
        .current_dir(dir.path())
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("LOCI_LOG", "error")
        .output()
        .unwrap();
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "hyphenated paths must succeed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(hyphen_replay.exists());

    // 4. R3-02 positive controls: spaced `--record ' partida.loci '` preserves exact filename,
    //    `--map ' arena '` trims map name, and `--record ./--no-record` accepts option-like filename.
    let spaced_replay = dir.path().join(" partida.loci ");
    let literal_opt_replay = dir.path().join("--no-record");
    for target in [&spaced_replay, &literal_opt_replay] {
        let arg = if target == &literal_opt_replay {
            "./--no-record".to_string()
        } else {
            " partida.loci ".to_string()
        };
        let out = Command::new(bin)
            .args([
                "--map",
                " arena ",
                "--script-path",
                "./--teste.lua",
                "--record",
                &arg,
            ])
            .current_dir(dir.path())
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("LOCI_LOG", "error")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "R3-02 positive control '{arg}' failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(target.exists(), "expected exact filename preserved for '{arg}'");
        let player = ReplayPlayer::load_from_file(target).unwrap();
        assert_eq!(player.header().map_name, "arena");
    }
}

// ============================================================================
// R2-04 & R2-05 — Strict barrier overlap for saturated B (3 UDP observation
// points) + full 42-live / 42-replay FIFO boundary 4-way canonical parity matrix
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FifoBoundaryCase {
    ValidPingAtN,
    ValidPingAtNPlus1,
    InvalidEpochAtNValidAtNPlus1,
}

impl FifoBoundaryCase {
    fn label(self) -> &'static str {
        match self {
            Self::ValidPingAtN => "valid_at_N",
            Self::ValidPingAtNPlus1 => "valid_at_N+1",
            Self::InvalidEpochAtNValidAtNPlus1 => "stale_at_N_valid_at_N+1",
        }
    }

    fn expects_grace_on_boundary_tick(self) -> bool {
        !matches!(self, Self::ValidPingAtN)
    }
}

/// Strictly waits for a barrier notification; never silently succeeds on timeout/disconnect.
fn r2_wait_recv<T>(rx: &mpsc::Receiver<T>, ctx: &str) -> T {
    rx.recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|e| panic!("barrier failed at [{ctx}]: {e}"))
}

/// Sends one real UDP probe to Room B (room_id=2) and verifies fresh increments on BOTH
/// Room B's `ingress_queue_dropped` and global `queue_full_dropped`, with `rate_limited_dropped`
/// strictly unchanged (R2-04 Option B).
fn r2_probe_saturated_b(
    mgr: &RoomManager,
    server_addr: SocketAddr,
    probe_seq: u64,
    ctx: &str,
) {
    let b_before = mgr
        .room_summary(2)
        .unwrap_or_else(|| panic!("[{ctx}] Room B missing"))
        .metrics
        .ingress_queue_dropped;
    let em_before = mgr.edge_metrics_snapshot();
    let probe_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let pkt = encode_game_packet(probe_seq, 2, 0, ping_intent(0));
    probe_sock.send_to(&pkt, server_addr).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let b_now = mgr
            .room_summary(2)
            .unwrap_or_else(|| panic!("[{ctx}] Room B disappeared"))
            .metrics
            .ingress_queue_dropped;
        let em_now = mgr.edge_metrics_snapshot();
        if b_now > b_before && em_now.queue_full_dropped > em_before.queue_full_dropped {
            assert_eq!(
                em_now.rate_limited_dropped, em_before.rate_limited_dropped,
                "[{ctx}] drop must NOT be caused by IP rate limiter"
            );
            assert_eq!(
                mgr.room_summary(2).unwrap().metrics.ticks_executed,
                0,
                "[{ctx}] Room B must still have consumed zero ticks"
            );
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    panic!(
        "[{ctx}] expected fresh UDP queue-full drop on B (b_before={b_before}, g_before={})",
        em_before.queue_full_dropped
    );
}

#[derive(Clone)]
struct R2RunResult {
    hashes: Vec<(u64, [u8; 32])>,
    replay_path: String,
    final_tick: u64,
    stop_movement_ticks: Vec<u64>,
    checkpoint_ticks: Vec<u64>,
}

type TickHashList = Vec<(u64, [u8; 32])>;
type R2ReplayInspection = (TickHashList, Vec<u64>, Vec<u64>);

fn r2_replay_and_inspect(path: &str, tick_rate: u32, final_tick: u64) -> R2ReplayInspection {
    let player = ReplayPlayer::load_from_file(Path::new(path)).unwrap();
    let h = player.header();
    assert_eq!(h.tick_rate, tick_rate);
    replay_ticks(
        "FIFO",
        &player,
        h.instance_id,
        tick_rate,
        h.random_seed,
        final_tick,
    )
}

fn replay_ticks(
    scenario: &str,
    player: &ReplayPlayer,
    instance_id: u64,
    tick_rate: u32,
    seed: u64,
    final_tick: u64,
) -> R2ReplayInspection {
    let mut inst = Instance::new(instance_id, tick_rate, 60, seed);
    if !player.header().script_payload.is_empty() {
        assert!(
            inst.load_script(&player.header().script_payload).is_ok(),
            "[{scenario}] embedded script initialization failed"
        );
    }
    let mut hashes = Vec::new();
    let mut stop_ticks = Vec::new();
    for tick in 0..=final_tick {
        for frame in player.frames().iter().filter(|f| f.tick == tick) {
            for (index, e) in frame.entries.iter().enumerate() {
                if matches!(
                    e.engine_event.as_ref().and_then(|ev| ev.event.as_ref()),
                    Some(loci2d::network::packets::engine_event::Event::StopMovement(_))
                ) {
                    stop_ticks.push(tick);
                }
                assert!(
                    inst.apply_replay_entry(e).is_ok(),
                    "[{scenario}] tick {tick} entry {index} failed"
                );
            }
        }
        assert!(
            inst.tick_without_timeouts(tick).is_ok(),
            "[{scenario}] tick {tick} failed"
        );
        hashes.push((tick, compute_canonical_state_hash(&inst, tick)));
    }
    let cp_ticks: Vec<u64> = player.checkpoints().iter().map(|c| c.tick).collect();
    (hashes, stop_ticks, cp_ticks)
}

#[derive(Debug, Clone)]
struct R305HeaderExpect {
    instance_id: u64,
    tick_rate: u32,
    random_seed: u64,
    map_name: String,
    script_hash: String,
    script_payload: String,
}

impl R305HeaderExpect {
    fn new(
        instance_id: u64,
        tick_rate: u32,
        random_seed: u64,
        map_name: &str,
        script_payload: String,
    ) -> Self {
        let script_hash = Instance::hash_script_payload(&script_payload);
        Self {
            instance_id,
            tick_rate,
            random_seed,
            map_name: map_name.into(),
            script_hash,
            script_payload,
        }
    }

    fn inspect(&self, scenario: &str, decoded: &ReplayFile, terminal: u64) -> R2ReplayInspection {
        check_replay_header(scenario, decoded, self).unwrap_or_else(|e| panic!("{e}"));
        let player = ReplayPlayer::from_bytes(&decoded.encode_to_vec())
            .unwrap_or_else(|_| panic!("[{scenario}] replay decoding failed"));
        replay_ticks(
            scenario,
            &player,
            self.instance_id,
            self.tick_rate,
            self.random_seed,
            terminal,
        )
    }
}

fn assert_tick_parity(scenario: &str, terminal: u64, runs: &[(&str, &TickHashList)]) {
    for (side, run) in runs {
        assert_eq!(
            run.len() as u64,
            terminal + 1,
            "[{scenario}/{side}] sample count"
        );
        for (index, (tick, _)) in run.iter().enumerate() {
            assert_eq!(*tick, index as u64, "[{scenario}/{side}] tick order");
        }
    }
    for (side, run) in &runs[1..] {
        for ((tick, expected), (_, actual)) in runs[0].1.iter().zip(*run) {
            assert!(
                expected == actual,
                "[{scenario}/{side}] hash mismatch at tick {tick}"
            );
        }
    }
}

fn check_replay_header(ctx: &str, f: &ReplayFile, exp: &R305HeaderExpect) -> Result<(), String> {
    let h = f
        .header
        .as_ref()
        .ok_or_else(|| format!("[{ctx}] missing ReplayHeader"))?;
    if h.magic != "LOCI_REPLAY" {
        return Err(format!("[{ctx}] invalid header.magic"));
    }
    if h.version != 2 {
        return Err(format!(
            "[{ctx}] expected header.version=2, got {}",
            h.version
        ));
    }
    if h.instance_id != exp.instance_id {
        return Err(format!(
            "[{ctx}] header.instance_id mismatch (expected {}, got {})",
            exp.instance_id, h.instance_id
        ));
    }
    if h.tick_rate != exp.tick_rate {
        return Err(format!("[{ctx}] header.tick_rate mismatch"));
    }
    if h.random_seed != exp.random_seed {
        return Err(format!("[{ctx}] header.random_seed mismatch"));
    }
    if h.map_name != exp.map_name {
        return Err(format!("[{ctx}] header.map_name mismatch"));
    }
    if h.script_hash != exp.script_hash {
        return Err(format!("[{ctx}] header.script_hash mismatch"));
    }
    if h.script_payload != exp.script_payload {
        return Err(format!("[{ctx}] header.script_payload mismatch"));
    }
    Ok(())
}

/// R3-05 canonical structural comparator for decoded `.loci` v2 replays.
/// Compares header policy, frames, entries (order, entity_id, player_name, full intent/event),
/// and checkpoints (tick, state_sha256, active_entities), plus per-entry ADR-0024/sanitization
/// invariants, without printing sensitive payloads or tokens in error messages.
fn compare_decoded_replays_canonical(
    ctx: &str,
    expected: &ReplayFile,
    actual: &ReplayFile,
    exp_hdr_a: &R305HeaderExpect,
    exp_hdr_b: &R305HeaderExpect,
) -> Result<(), String> {
    check_replay_header(&format!("{ctx}/expected"), expected, exp_hdr_a)?;
    check_replay_header(&format!("{ctx}/actual"), actual, exp_hdr_b)?;

    let check_entry_invariants = |side: &str, fi: usize, ei: usize, e: &loci2d::network::packets::ReplayIntentEntry| -> Result<(), String> {
        let has_intent = e.intent.is_some();
        let has_event = e.engine_event.is_some();
        if has_intent == has_event {
            return Err(format!(
                "[{ctx}] {side}: frame[{fi}].entry[{ei}] must have exactly one of intent/engine_event"
            ));
        }
        if let Some(ref ci) = e.intent {
            match ci.intent.as_ref() {
                None => {
                    return Err(format!("[{ctx}] {side}: frame[{fi}].entry[{ei}] empty ClientIntent"));
                }
                Some(client_intent::Intent::Ping(_)) => {
                    return Err(format!("[{ctx}] {side}: frame[{fi}].entry[{ei}] unexpected PingIntent in replay"));
                }
                Some(client_intent::Intent::Join(j))
                    if !j.session_token.is_empty()
                        || !j.access_token.is_empty()
                        || j.client_capabilities != 0 =>
                {
                    return Err(format!(
                        "[{ctx}] {side}: frame[{fi}].entry[{ei}] unsanitized JoinIntent"
                    ));
                }
                _ => {}
            }
        }
        if let Some(ref ev) = e.engine_event {
            match ev.event.as_ref() {
                None => {
                    return Err(format!("[{ctx}] {side}: frame[{fi}].entry[{ei}] empty EngineEvent"));
                }
                Some(loci2d::network::packets::engine_event::Event::StopMovement(_)) => {
                    if !e.player_name.is_empty() {
                        return Err(format!(
                            "[{ctx}] {side}: frame[{fi}].entry[{ei}] StopMovement must have empty player_name"
                        ));
                    }
                }
            }
        }
        Ok(())
    };

    for (side, f) in [("expected", expected), ("actual", actual)] {
        for (fi, frame) in f.frames.iter().enumerate() {
            for (ei, entry) in frame.entries.iter().enumerate() {
                check_entry_invariants(side, fi, ei, entry)?;
            }
        }
    }

    if expected.frames.len() != actual.frames.len() {
        return Err(format!(
            "[{ctx}] frame count mismatch (expected {}, got {})",
            expected.frames.len(),
            actual.frames.len()
        ));
    }
    for (fi, (ef, af)) in expected.frames.iter().zip(actual.frames.iter()).enumerate() {
        if ef.tick != af.tick {
            return Err(format!(
                "[{ctx}] frame[{fi}].tick mismatch (expected {}, got {})",
                ef.tick, af.tick
            ));
        }
        if ef.entries.len() != af.entries.len() {
            return Err(format!(
                "[{ctx}] frame[{fi}] (tick {}) entry count mismatch (expected {}, got {})",
                ef.tick,
                ef.entries.len(),
                af.entries.len()
            ));
        }
        for (ei, (ee, ae)) in ef.entries.iter().zip(af.entries.iter()).enumerate() {
            if ee.entity_id != ae.entity_id {
                return Err(format!(
                    "[{ctx}] frame[{fi}] (tick {}).entry[{ei}].entity_id mismatch (expected {}, got {})",
                    ef.tick, ee.entity_id, ae.entity_id
                ));
            }
            if ee.player_name != ae.player_name {
                return Err(format!(
                    "[{ctx}] frame[{fi}] (tick {}).entry[{ei}].player_name mismatch",
                    ef.tick
                ));
            }
            if ee.intent != ae.intent {
                return Err(format!(
                    "[{ctx}] frame[{fi}] (tick {}).entry[{ei}].intent payload mismatch",
                    ef.tick
                ));
            }
            if ee.engine_event != ae.engine_event {
                return Err(format!(
                    "[{ctx}] frame[{fi}] (tick {}).entry[{ei}].engine_event payload mismatch",
                    ef.tick
                ));
            }
        }
    }

    if expected.checkpoints.len() != actual.checkpoints.len() {
        return Err(format!(
            "[{ctx}] checkpoint count mismatch (expected {}, got {})",
            expected.checkpoints.len(),
            actual.checkpoints.len()
        ));
    }
    for (ci, (ec, ac)) in expected.checkpoints.iter().zip(actual.checkpoints.iter()).enumerate() {
        if ec.tick != ac.tick {
            return Err(format!(
                "[{ctx}] checkpoint[{ci}].tick mismatch (expected {}, got {})",
                ec.tick, ac.tick
            ));
        }
        if ec.state_sha256 != ac.state_sha256 {
            return Err(format!(
                "[{ctx}] checkpoint[{ci}] (tick {}).state_sha256 mismatch",
                ec.tick
            ));
        }
        if ec.active_entities != ac.active_entities {
            return Err(format!(
                "[{ctx}] checkpoint[{ci}] (tick {}).active_entities mismatch (expected {}, got {})",
                ec.tick, ec.active_entities, ac.active_entities
            ));
        }
    }
    Ok(())
}

#[test]
fn test_r3_05_replay_comparator_mutation_controls() {
    let raw = std::fs::read("tests/fixtures/synthetic_v2_stop_movement.loci").unwrap();
    let base = ReplayFile::decode(&raw[..]).unwrap();
    // Parameters and source from the fixture generator at b89909b.
    let exp = R305HeaderExpect::new(
        1,
        30,
        42,
        "fixture_v2_stop",
        r#"
function on_move_intent(entity_id, dx, dy)
    Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
    return true
end
"#
        .into(),
    );
    let mut wrong_map = base.clone();
    wrong_map.header.as_mut().unwrap().map_name = "wrong_fixture".into();
    let mut wrong_script = base.clone();
    let h = wrong_script.header.as_mut().unwrap();
    h.script_payload = "-- replacement script".into();
    h.script_hash = Instance::hash_script_payload(&h.script_payload);
    for (copy, field) in [(&wrong_map, "map_name"), (&wrong_script, "script_hash")] {
        assert!(
            compare_decoded_replays_canonical(
                "shared wrong header",
                copy,
                &copy.clone(),
                &exp,
                &exp
            )
            .unwrap_err()
            .contains(field)
        );
    }

    // Baseline self-check passes.
    assert!(compare_decoded_replays_canonical("self", &base, &base, &exp, &exp).is_ok());

    // 1. start_timestamp-only mutation accepted.
    let mut ts_mut = base.clone();
    ts_mut.header.as_mut().unwrap().start_timestamp += 99_999;
    assert!(compare_decoded_replays_canonical("ts_mut", &base, &ts_mut, &exp, &exp).is_ok());

    // 2. StopMovement.player_name mutation -> identical hashes, comparator MUST reject!
    let mut sm_name = base.clone();
    let mut modified_sm = false;
    for f in &mut sm_name.frames {
        for e in &mut f.entries {
            if matches!(
                e.engine_event.as_ref().and_then(|ev| ev.event.as_ref()),
                Some(loci2d::network::packets::engine_event::Event::StopMovement(_))
            ) {
                e.player_name = "SYN_LEAK_NAME".to_string();
                modified_sm = true;
                break;
            }
        }
        if modified_sm {
            break;
        }
    }
    assert!(modified_sm);
    let original_ticks = exp.inspect("fixture/original", &base, 2).0;
    let mutated_ticks = exp.inspect("fixture/name mutation", &sm_name, 2).0;
    assert!(!base.frames.iter().any(|frame| frame.tick == 2));
    assert_tick_parity(
        "name mutation",
        2,
        &[("original", &original_ticks), ("mutated", &mutated_ticks)],
    );
    assert_eq!(base.checkpoints.len(), 3);
    for ((tick, hash), checkpoint) in original_ticks.iter().zip(&base.checkpoints) {
        assert_eq!(*tick, checkpoint.tick);
        assert!(
            hash.as_slice() == checkpoint.state_sha256,
            "fixture checkpoint at tick {tick}"
        );
    }
    let err_sm = compare_decoded_replays_canonical("sm_name", &base, &sm_name, &exp, &exp).unwrap_err();
    assert!(err_sm.contains("StopMovement") && !err_sm.contains("SYN_LEAK_NAME"));

    // 3. entity_id mutation rejected.
    let mut ent_mut = base.clone();
    ent_mut.frames[0].entries[0].entity_id += 1;
    assert!(
        compare_decoded_replays_canonical("ent_mut", &base, &ent_mut, &exp, &exp)
            .unwrap_err()
            .contains("entity_id")
    );

    // 4. Intent payload mutation rejected.
    let mut pay_mut = base.clone();
    if let Some(ref mut ci) = pay_mut.frames[0].entries[0].intent
        && let Some(client_intent::Intent::Join(ref mut j)) = ci.intent
    {
        j.player_name.push_str("_mod");
    }
    assert!(compare_decoded_replays_canonical("pay_mut", &base, &pay_mut, &exp, &exp).is_err());

    // 5. Swap two entries in the same tick rejected.
    let mut swap_mut = base.clone();
    if let Some(f) = swap_mut.frames.iter_mut().find(|f| f.entries.len() >= 2) {
        f.entries.swap(0, 1);
    } else {
        // Add a second distinct synthetic entry to both base_2 and swap_mut to exercise ordering.
        let mut base_2 = base.clone();
        let e_extra = base_2.frames[0].entries[0].clone();
        let mut e_extra_diff = e_extra.clone();
        e_extra_diff.entity_id += 100;
        base_2.frames[0].entries.push(e_extra_diff.clone());
        let mut sw = base_2.clone();
        sw.frames[0].entries.swap(0, 1);
        assert!(compare_decoded_replays_canonical("swap", &base_2, &sw, &exp, &exp).is_err());
        swap_mut = base.clone();
    }
    if swap_mut != base {
        assert!(compare_decoded_replays_canonical("swap", &base, &swap_mut, &exp, &exp).is_err());
    }

    // 6. active_entities-only mutation on a checkpoint rejected.
    let mut cp_ent = base.clone();
    cp_ent.checkpoints[0].active_entities += 1;
    assert!(
        compare_decoded_replays_canonical("cp_ent", &base, &cp_ent, &exp, &exp)
            .unwrap_err()
            .contains("active_entities")
    );

    // 7. Missing entry and missing last checkpoint rejected separately.
    let mut miss_entry = base.clone();
    miss_entry.frames[0].entries.pop();
    assert!(
        compare_decoded_replays_canonical("miss_entry", &base, &miss_entry, &exp, &exp)
            .unwrap_err()
            .contains("entry count")
    );
    let mut miss_cp = base.clone();
    miss_cp.checkpoints.pop();
    assert!(
        compare_decoded_replays_canonical("miss_cp", &base, &miss_cp, &exp, &exp)
            .unwrap_err()
            .contains("checkpoint count")
    );
}

const FIFO_ROOM_SCRIPT: &str = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#;

fn r2_run_room_a_scenario(
    dir: &Path,
    budget: usize,
    case: FifoBoundaryCase,
    with_sibling: Option<&str>,
) -> R2RunResult {
    let scenario = format!(
        "N={budget}/{}/{}",
        case.label(),
        with_sibling.unwrap_or("isolated")
    );
    let script_a_path = dir.join(format!(
        "parity_a_{budget}_{}.lua",
        case.label().replace('+', "p")
    ));
    std::fs::write(&script_a_path, FIFO_ROOM_SCRIPT).unwrap();

    // Ensure Room A's queue fits N+1 boundary entries + extra headroom.
    let queue_cap = budget + 16;
    let cfg = RoomManagerConfig {
        multi_room: true,
        max_packets_per_tick: budget,
        client_timeout_secs: 5,
        grace_period_secs: 10,
        checkpoint_interval: 10, // non-periodic at boundary tick 1 so grace checkpoint stands out
        room_queue_capacity: queue_cap,
        rate_limit_pps: 100_000,
        rate_limit_burst: 100_000,
        replays_dir: Some(dir.to_path_buf()),
        ..Default::default()
    };
    let effective_queue_cap = cfg.room_queue_capacity;
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = sock.local_addr().unwrap();
    let mgr = Arc::new(RoomManager::start(sock, cfg).unwrap());

    // Optional sibling Room B setup.
    let (b_at_tx, b_at_rx) = mpsc::channel::<()>();
    let (b_rel_tx, b_rel_rx) = mpsc::channel::<()>();
    let b_rel_rx = Arc::new(Mutex::new(b_rel_rx));
    let b_barrier_failed = Arc::new(AtomicBool::new(false));
    let b_autosave_fails = Arc::new(AtomicUsize::new(0));
    let b_first_fail_meta = Arc::new(Mutex::new(None::<(bool, Option<u64>)>));
    let (b_t10_hit_tx, b_t10_hit_rx) = mpsc::channel::<()>();
    let (b_t10_rel_tx, b_t10_rel_rx) = mpsc::channel::<()>();
    let b_t10_rel_rx = Arc::new(Mutex::new(b_t10_rel_rx));
    let (b_t11_hit_tx, b_t11_hit_rx) = mpsc::channel::<()>();
    let (b_t12_hit_tx, b_t12_hit_rx) = mpsc::channel::<()>();
    let mut b_created = None;

    if let Some(var) = with_sibling {
        let b_script = match var {
            "fatal_lua_b" => {
                let p = dir.join(format!("b_fatal_{budget}_{}.lua", case.label().replace('+', "p")));
                std::fs::write(&p, "function on_tick(t) if t == 1 then error(\"b boom\") end end\n").unwrap();
                Some(p.to_str().unwrap().to_string())
            }
            "different_map_b" => {
                let p = dir.join(format!("b_map_{budget}_{}.lua", case.label().replace('+', "p")));
                std::fs::write(
                    &p,
                    "function on_init() Loci.Commands.set_global(\"b\", \"1\") Loci.Commands.spawn_static_obstacle({ blueprint = \"b_wall\", position = { x = 5, y = 5 }, width = 2, height = 2, is_solid = true }) end\n",
                )
                .unwrap();
                Some(p.to_str().unwrap().to_string())
            }
            _ => None,
        };
        let b_hooks = RoomTestHooks {
            before_tick: match var {
                "saturated_queue_b" => Some({
                    let tx = b_at_tx.clone();
                    let rx = Arc::clone(&b_rel_rx);
                    let failed = Arc::clone(&b_barrier_failed);
                    let once = Arc::new(AtomicBool::new(false));
                    Arc::new(move |_rid: u64, tick: u64| {
                        if tick == 0 && !once.swap(true, Ordering::AcqRel) {
                            let _ = tx.send(());
                            if rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).is_err() {
                                failed.store(true, Ordering::Release);
                            }
                        }
                    }) as loci2d::room::manager::RoomBeforeTickCallback
                }),
                "autosave_fail_b" => Some({
                    let t10_tx = b_t10_hit_tx.clone();
                    let t10_rx = Arc::clone(&b_t10_rel_rx);
                    let t11_tx = b_t11_hit_tx.clone();
                    let t12_tx = b_t12_hit_tx.clone();
                    let failed = Arc::clone(&b_barrier_failed);
                    Arc::new(move |_rid: u64, tick: u64| {
                        if tick == 10 {
                            let _ = t10_tx.send(());
                            if t10_rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).is_err() {
                                failed.store(true, Ordering::Release);
                            }
                        } else if tick == 11 {
                            let _ = t11_tx.send(());
                        } else if tick == 12 {
                            let _ = t12_tx.send(());
                        }
                    }) as loci2d::room::manager::RoomBeforeTickCallback
                }),
                _ => None,
            },
            replay_fault_hook: (var == "autosave_fail_b").then(|| {
                let ctr = Arc::clone(&b_autosave_fails);
                let meta = Arc::clone(&b_first_fail_meta);
                Arc::new(move |is_final: bool, tick: Option<u64>| {
                    if !is_final {
                        ctr.fetch_add(1, Ordering::AcqRel);
                        let mut g = meta.lock().unwrap();
                        if g.is_none() {
                            *g = Some((is_final, tick));
                        }
                        Err(ReplayRecordError::Io(io::Error::other("b autosave fail")))
                    } else {
                        Ok(())
                    }
                }) as loci2d::room::ReplayWriteFaultHook
            }),
            ..Default::default()
        };
        let rb = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(2),
                map_name: var.into(),
                script_path: b_script,
                tick_rate: Some(60),
                test_hooks: Some(b_hooks),
                ..Default::default()
            })
            .unwrap();
        b_created = Some(rb);
    }

    // R2-04 Observation Point 1: For saturated_queue_b, pause B at tick 0, fill exact configured
    // capacity, and verify first real UDP drop BEFORE Room A executes tick 0!
    if with_sibling == Some("saturated_queue_b") {
        r2_wait_recv(&b_at_rx, &format!("{scenario}:B_paused_tick_0"));
        let fill_addr: SocketAddr = "127.0.0.1:49800".parse().unwrap();
        for seq in 1..=(effective_queue_cap as u64) {
            mgr.send_inbound_for_test(
                2,
                make_inbound(fill_addr, seq, 2, 0, Instant::now(), ping_intent(0)),
            )
            .unwrap_or_else(|e| panic!("[{scenario}] fill slot {seq}/{effective_queue_cap} failed: {e}"));
        }
        r2_probe_saturated_b(&mgr, server_addr, 9001, &format!("{scenario}:obs1_before_tick0"));
    }

    // Deterministic per-dequeue and per-sweep monotonic clock schedule (R-01 / R2-05).
    let t0 = Instant::now();
    let sample_schedule = Arc::new(Mutex::new(std::collections::VecDeque::<Instant>::new()));
    let push_schedule = |sched: &Arc<Mutex<std::collections::VecDeque<Instant>>>, items: Vec<Instant>| {
        let mut g = sched.lock().unwrap();
        g.clear();
        g.extend(items);
    };
    let (at_tx, at_rx) = mpsc::channel::<u64>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Arc::new(Mutex::new(go_rx));
    let a_barrier_failed = Arc::new(AtomicBool::new(false));
    let hashes = Arc::new(Mutex::new(Vec::<(u64, [u8; 32])>::new()));

    let a_hooks = RoomTestHooks {
        before_tick: Some({
            let tx = at_tx.clone();
            let rx = Arc::clone(&go_rx);
            let failed = Arc::clone(&a_barrier_failed);
            Arc::new(move |_rid: u64, tick: u64| {
                if matches!(tick, 0..=5) {
                    let _ = tx.send(tick);
                    if rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).is_err() {
                        failed.store(true, Ordering::Release);
                    }
                }
            })
        }),
        after_tick_hash: Some({
            let h = Arc::clone(&hashes);
            Arc::new(move |_rid: u64, tick: u64, hash: [u8; 32]| {
                h.lock().unwrap().push((tick, hash));
            })
        }),
        step_clock_factory: Some({
            let sched = Arc::clone(&sample_schedule);
            Arc::new(move |_rid: u64, _seq: u64| {
                let s = Arc::clone(&sched);
                Box::new(move || {
                    s.lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| panic!("step_clock_factory exhausted unexpectedly"))
                })
            })
        }),
        ..Default::default()
    };

    let alice_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let alice_addr = alice_sock.local_addr().unwrap();
    let ra = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: format!("r205_{budget}_{}", case.label().replace('+', "p")),
            script_path: Some(script_a_path.to_str().unwrap().to_string()),
            tick_rate: Some(60),
            test_hooks: Some(a_hooks),
            ..Default::default()
        })
        .unwrap();

    // Tick 0: Join Alice + Move(2.0, 0.0) at t0 (2 dequeues + 1 sweep).
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick0")), 0);
    push_schedule(&sample_schedule, vec![t0, t0, t0]);
    mgr.send_inbound_for_test(1, make_inbound(alice_addr, 1, 1, 0, t0, join_intent("Alice", "", 0, ""))).unwrap();
    mgr.send_inbound_for_test(1, make_inbound(alice_addr, 2, 1, 0, t0, move_intent(2.0, 0.0))).unwrap();
    go_tx.send(()).unwrap();

    // Tick 1: Boundary tick crossing timeout=5.000s during drain!
    // R3-04: For autosave_fail_b, synchronize B's first periodic autosave failure (tick 10)
    // BETWEEN A's tick 0 and tick 1, and wait for B to publish capture_failed before releasing A!
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick1")), 1);
    if with_sibling == Some("autosave_fail_b") {
        assert_eq!(hashes.lock().unwrap().len(), 1, "[{scenario}] A must have completed only tick 0 before B fails");
        assert_eq!(b_autosave_fails.load(Ordering::Acquire), 0, "[{scenario}] B must not have failed yet");
        r2_wait_recv(&b_t10_hit_rx, &format!("{scenario}:B_paused_before_tick10"));
        b_t10_rel_tx.send(()).unwrap();
        r2_wait_recv(&b_t11_hit_rx, &format!("{scenario}:B_completed_tick10_autosave_fail"));
        assert!(b_autosave_fails.load(Ordering::Acquire) >= 1, "[{scenario}] expected B autosave failure hook call");
        assert_eq!(
            *b_first_fail_meta.lock().unwrap(),
            Some((false, Some(10))),
            "[{scenario}] expected first B failure at (is_final=false, tick=Some(10))"
        );
        let dl_cf = Instant::now() + Duration::from_secs(2);
        while !mgr.room_summary(2).is_some_and(|s| s.metrics.capture_failed) && Instant::now() < dl_cf {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            mgr.room_summary(2).unwrap().metrics.capture_failed,
            "[{scenario}] B capture_failed must be published before A runs tick 1"
        );
    }
    let resp0 = wait_for_response(&alice_sock, Duration::from_secs(2))
        .unwrap_or_else(|| panic!("[{scenario}] missing joined response"));
    let (alice_token, epoch_1) = match resp0.payload.unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            (r.session_token, r.session_epoch)
        }
        _ => panic!("[{scenario}] expected joined response"),
    };
    let stale_ep = epoch_1.wrapping_add(777);
    let recv_at = t0 + Duration::from_millis(4_800);
    let drain_start = t0 + Duration::from_millis(4_900);
    let mut tick1_samples = Vec::with_capacity(budget + 1);
    for idx in 0..budget {
        // Strictly monotonic dequeue samples ending at 5.010s on the N-th dequeue.
        let dt_ms = if idx + 1 == budget {
            5_010
        } else {
            4_900 + ((idx as u64) * 100) / (budget.max(1) as u64)
        };
        tick1_samples.push(t0 + Duration::from_millis(dt_ms));
    }
    tick1_samples.push(t0 + Duration::from_millis(5_020)); // sweep sample at 5.020s
    let _ = drain_start;
    push_schedule(&sample_schedule, tick1_samples);

    let total_enqueued = match case {
        FifoBoundaryCase::ValidPingAtN => {
            for k in 0..(budget - 1) {
                mgr.send_inbound_for_test(
                    1,
                    make_inbound(alice_addr, 10 + k as u64, 1, stale_ep, recv_at, ping_intent(0)),
                )
                .unwrap();
            }
            mgr.send_inbound_for_test(
                1,
                make_inbound(alice_addr, 10 + budget as u64, 1, epoch_1, recv_at, ping_intent(0)),
            )
            .unwrap();
            budget
        }
        FifoBoundaryCase::ValidPingAtNPlus1 => {
            for k in 0..budget {
                mgr.send_inbound_for_test(
                    1,
                    make_inbound(alice_addr, 10 + k as u64, 1, stale_ep, recv_at, ping_intent(0)),
                )
                .unwrap();
            }
            mgr.send_inbound_for_test(
                1,
                make_inbound(alice_addr, 10 + budget as u64, 1, epoch_1, recv_at, ping_intent(0)),
            )
            .unwrap();
            budget + 1
        }
        FifoBoundaryCase::InvalidEpochAtNValidAtNPlus1 => {
            for k in 0..(budget - 1) {
                mgr.send_inbound_for_test(
                    1,
                    make_inbound(alice_addr, 10 + k as u64, 1, stale_ep, recv_at, ping_intent(0)),
                )
                .unwrap();
            }
            // Explicit stale-epoch MoveIntent at slot N consumes budget #N without renewing.
            mgr.send_inbound_for_test(
                1,
                make_inbound(alice_addr, 999, 1, stale_ep, recv_at, move_intent(9.0, 9.0)),
            )
            .unwrap();
            // Valid ping at slot N+1 deferred to tick 2.
            mgr.send_inbound_for_test(
                1,
                make_inbound(alice_addr, 1000, 1, epoch_1, recv_at, ping_intent(0)),
            )
            .unwrap();
            budget + 1
        }
    };
    assert!(total_enqueued <= effective_queue_cap);
    go_tx.send(()).unwrap();

    // Tick 2: deferred ping (if N+1) is drained here without resuming grace!
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick2")), 2);
    assert!(
        sample_schedule.lock().unwrap().is_empty(),
        "[{scenario}] tick 1 left unused clock samples"
    );
    let tick2_samples = if case.expects_grace_on_boundary_tick() {
        vec![t0 + Duration::from_millis(5_100), t0 + Duration::from_millis(5_110)]
    } else {
        vec![t0 + Duration::from_millis(5_110)]
    };
    push_schedule(&sample_schedule, tick2_samples);
    go_tx.send(()).unwrap();

    // Tick 3: R2-04 Observation Point 2 (mid-window) + recreate_b mid-match.
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick3")), 3);
    if with_sibling == Some("saturated_queue_b") {
        assert!(hashes.lock().unwrap().len() >= 3);
        r2_probe_saturated_b(&mgr, server_addr, 9002, &format!("{scenario}:obs2_after_tick2"));
    } else if with_sibling == Some("recreate_b") {
        let old_b = b_created.as_ref().unwrap();
        let _ = mgr.destroy_room(2).unwrap();
        let new_b = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(2),
                map_name: "recreated_b".into(),
                tick_rate: Some(60),
                ..Default::default()
            })
            .unwrap();
        assert_ne!(new_b.match_seq, old_b.match_seq);
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            if mgr.room_summary(2).is_some_and(|s| s.metrics.ticks_executed >= 2) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(mgr.room_summary(2).unwrap().metrics.ticks_executed >= 2);
    }
    if case.expects_grace_on_boundary_tick() {
        // Confirm still in grace before resuming!
        let s = mgr.room_summary(1).unwrap();
        assert_eq!(s.metrics.active_players, 0, "[{scenario}] expected 0 active before resume");
        assert_eq!(s.metrics.grace_players, 1, "[{scenario}] expected 1 in grace before resume");
        push_schedule(&sample_schedule, vec![t0 + Duration::from_millis(5_200), t0 + Duration::from_millis(5_210)]);
        mgr.send_inbound_for_test(
            1,
            make_inbound(
                alice_addr,
                2000,
                1,
                0,
                t0 + Duration::from_millis(5_200),
                join_intent("Alice", &alice_token, 0, ""),
            ),
        )
        .unwrap();
    } else {
        // Active session stays active!
        let s = mgr.room_summary(1).unwrap();
        assert_eq!(s.metrics.active_players, 1, "[{scenario}] expected 1 active (valid@N)");
        assert_eq!(s.metrics.grace_players, 0, "[{scenario}] expected 0 in grace (valid@N)");
        push_schedule(&sample_schedule, vec![t0 + Duration::from_millis(5_210)]);
    }
    go_tx.send(()).unwrap();

    // Tick 4: verify resumed response with new epoch for grace cases, then idle tail tick.
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick4")), 4);
    if case.expects_grace_on_boundary_tick() {
        let resp_res = wait_for_response(&alice_sock, Duration::from_secs(2))
            .unwrap_or_else(|| panic!("[{scenario}] missing resumed response"));
        match resp_res.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert_eq!(r.status, "resumed", "[{scenario}] expected resumed");
                assert_ne!(r.session_epoch, epoch_1, "[{scenario}] resume must renew epoch");
            }
            _ => panic!("[{scenario}] expected resumed response"),
        }
    }
    push_schedule(&sample_schedule, vec![t0 + Duration::from_millis(5_310)]);
    go_tx.send(()).unwrap();

    // Tick 5 latch: verify sibling condition & R2-04 Observation Point 3 BEFORE destroying A!
    assert_eq!(r2_wait_recv(&at_rx, &format!("{scenario}:tick5")), 5);
    if let Some(var) = with_sibling {
        let dl = Instant::now() + Duration::from_secs(4);
        match var {
            "normal_b" | "different_map_b" => {
                while Instant::now() < dl {
                    if mgr.room_summary(2).is_some_and(|s| s.metrics.ticks_executed >= 2) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(mgr.room_summary(2).unwrap().metrics.ticks_executed >= 2);
            }
            "saturated_queue_b" => {
                r2_probe_saturated_b(&mgr, server_addr, 9003, &format!("{scenario}:obs3_after_tick4"));
            }
            "autosave_fail_b" => {
                // R3-04: Confirm B progressed past tick 11 (before_tick(12)) AFTER failing tick 10!
                r2_wait_recv(&b_t12_hit_rx, &format!("{scenario}:B_progressed_past_tick11"));
                assert!(b_autosave_fails.load(Ordering::Acquire) >= 1);
                assert!(mgr.room_summary(2).unwrap().metrics.capture_failed);
            }
            "fatal_lua_b" => {
                while Instant::now() < dl {
                    if mgr.finished_history().iter().any(|o| o.room_id == 2 && o.reason.is_fatal()) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(mgr.finished_history().iter().any(|o| o.room_id == 2 && o.reason.is_fatal()));
            }
            _ => {}
        }
    }

    // Verify Room A itself had ZERO queue drops and ZERO capture failures.
    let s_a = mgr.room_summary(1).unwrap();
    assert_eq!(s_a.metrics.ingress_queue_dropped, 0, "[{scenario}] A must have 0 drops");
    assert!(!s_a.metrics.capture_failed, "[{scenario}] A must have healthy capture");

    // Destroy Room A synchronously while paused at tick 5 so final_tick == Some(4).
    let mgr_d = Arc::clone(&mgr);
    let destroy_th = thread::spawn(move || mgr_d.destroy_room(1));
    let w_dl = Instant::now() + Duration::from_secs(3);
    while mgr.is_routed(1) && Instant::now() < w_dl {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!mgr.is_routed(1), "[{scenario}] A route must be withdrawn before release");
    let _ = go_tx.send(());
    let o_a = destroy_th.join().unwrap().unwrap();
    let _ = b_rel_tx.send(());
    mgr.shutdown_all();

    assert!(!a_barrier_failed.load(Ordering::Acquire), "[{scenario}] Room A barrier timed out");
    assert!(!b_barrier_failed.load(Ordering::Acquire), "[{scenario}] Room B barrier timed out");
    assert_eq!(o_a.final_tick, Some(4), "[{scenario}] unexpected final_tick");
    assert!(!o_a.has_error, "[{scenario}] Room A outcome must be error-free");

    let replay_path = ra.replay_path.unwrap();
    let ver = run_verify_cli(&[
        "--replay",
        &replay_path,
        "--embedded-only",
        "--verify",
        "--expect-final-tick",
        "4",
    ]);
    assert!(
        ver.status.success(),
        "[{scenario}] verify failed: {}",
        String::from_utf8_lossy(&ver.stderr)
    );

    let (_, stop_movement_ticks, checkpoint_ticks) = r2_replay_and_inspect(&replay_path, 60, 4);
    if case.expects_grace_on_boundary_tick() {
        assert_eq!(stop_movement_ticks, vec![1], "[{scenario}] expected 1 StopMovement at tick 1");
        assert!(checkpoint_ticks.contains(&1), "[{scenario}] expected grace checkpoint at tick 1");
    } else {
        assert!(stop_movement_ticks.is_empty(), "[{scenario}] unexpected StopMovement: {stop_movement_ticks:?}");
        assert!(!checkpoint_ticks.contains(&1), "[{scenario}] unexpected grace checkpoint at tick 1");
    }

    R2RunResult {
        hashes: hashes.lock().unwrap().clone(),
        replay_path,
        final_tick: 4,
        stop_movement_ticks,
        checkpoint_ticks,
    }
}

#[test]
fn test_r2_04_saturated_b_overlap_three_observation_points() {
    let dir = tempfile::tempdir().unwrap();
    let iso = r2_run_room_a_scenario(dir.path(), 4, FifoBoundaryCase::ValidPingAtNPlus1, None);
    let (iso_rep, _, _) = r2_replay_and_inspect(&iso.replay_path, 60, iso.final_tick);
    assert_eq!(iso.hashes, iso_rep);

    let acc = r2_run_room_a_scenario(
        dir.path(),
        4,
        FifoBoundaryCase::ValidPingAtNPlus1,
        Some("saturated_queue_b"),
    );
    let (acc_rep, _, _) = r2_replay_and_inspect(&acc.replay_path, 60, acc.final_tick);
    assert_eq!(iso.hashes, acc.hashes);
    assert_eq!(iso.hashes, acc_rep);
    assert_eq!(iso.stop_movement_ticks, acc.stop_movement_ticks);
    assert_eq!(iso.checkpoint_ticks, acc.checkpoint_ticks);
}

#[test]
fn test_r2_05_full_42_run_fifo_boundary_four_way_parity() {
    let dir = tempfile::tempdir().unwrap();
    let variations = [
        "normal_b",
        "saturated_queue_b",
        "different_map_b",
        "autosave_fail_b",
        "recreate_b",
        "fatal_lua_b",
    ];
    let cases = [
        FifoBoundaryCase::ValidPingAtN,
        FifoBoundaryCase::ValidPingAtNPlus1,
        FifoBoundaryCase::InvalidEpochAtNValidAtNPlus1,
    ];

    let mut live_runs = 0usize;
    let mut four_way_comparisons = 0usize;

    for budget in [256usize, 4usize] {
        for case in cases {
            let map_name = format!("r205_{budget}_{}", case.label().replace('+', "p"));
            let source = dir.path().join(format!(
                "parity_a_{budget}_{}.lua",
                case.label().replace('+', "p")
            ));
            std::fs::write(&source, FIFO_ROOM_SCRIPT).unwrap();
            let iso_exp = R305HeaderExpect::new(
                1,
                60,
                42,
                &map_name,
                Instance::prepare_script_payload_from_file(&source).unwrap(),
            );

            let iso = r2_run_room_a_scenario(dir.path(), budget, case, None);
            let iso_decoded =
                ReplayFile::decode(&std::fs::read(&iso.replay_path).unwrap()[..]).unwrap();
            assert_eq!(iso.final_tick, 4);
            let (iso_rep, iso_stops, iso_cps) = iso_exp.inspect(
                &format!("N={budget}/{}/isolated", case.label()),
                &iso_decoded,
                4,
            );
            assert_tick_parity(
                case.label(),
                4,
                &[
                    ("isolated live", &iso.hashes),
                    ("isolated replay", &iso_rep),
                ],
            );
            live_runs += 1;

            for var in variations {
                let acc = r2_run_room_a_scenario(dir.path(), budget, case, Some(var));
                let acc_decoded =
                    ReplayFile::decode(&std::fs::read(&acc.replay_path).unwrap()[..]).unwrap();
                let ctx = format!("N={budget}/{}/{var}", case.label());
                compare_decoded_replays_canonical(&ctx, &iso_decoded, &acc_decoded, &iso_exp, &iso_exp)
                    .unwrap_or_else(|e| panic!("R3-05 canonical replay mismatch: {e}"));
                assert_eq!(acc.final_tick, 4, "[{ctx}] terminal");
                let (acc_rep, acc_stops, acc_cps) = iso_exp.inspect(&ctx, &acc_decoded, 4);
                assert_tick_parity(
                    &ctx,
                    4,
                    &[
                        ("isolated live", &iso.hashes),
                        ("isolated replay", &iso_rep),
                        ("accompanied live", &acc.hashes),
                        ("accompanied replay", &acc_rep),
                    ],
                );
                assert_eq!(
                    iso_stops,
                    acc_stops,
                    "N={budget} case={} var={var}: StopMovement mismatch",
                    case.label()
                );
                assert_eq!(
                    iso_cps,
                    acc_cps,
                    "N={budget} case={} var={var}: checkpoint ticks mismatch",
                    case.label()
                );
                live_runs += 1;
                four_way_comparisons += 1;
            }
        }
    }

    assert_eq!(live_runs, 42, "expected 42 live runs (6 isolated + 36 accompanied)");
    assert_eq!(four_way_comparisons, 36, "expected 36 four-way comparisons");
}

// ============================================================================
// R2-06 / R3-06 — Control vs injected stale-epoch observation after room
// recycling (Matrix #1): BOTH A2 and B instrumented with strict barriers and
// strict clocks (no silent fallback), real UDP routing proofs, active-A2 alias
// switch window, controlled-clock last_seen timeline, and R3-05 full canonical
// replay comparison for BOTH A2 and B.
// ============================================================================

struct RecyclingInbox<'a> {
    socket: &'a UdpSocket,
    pending: Vec<ServerPacket>,
    retired: Option<(u64, u32)>,
    min_ticks: std::collections::BTreeMap<(u64, u32), u64>,
}

impl RecyclingInbox<'_> {
    fn receive(&mut self, context: &str, matches: impl Fn(&ServerPacket) -> bool) -> ServerPacket {
        if let Some(index) = self.pending.iter().position(&matches) {
            return self.pending.remove(index);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(packet) = recv_server_packet(self.socket, Duration::from_millis(25)) {
                if matches(&packet) {
                    return packet;
                }
                let key = (packet.room_id, packet.session_epoch);
                if self.retired == Some(key)
                    || matches!(&packet.payload, Some(server_packet::Payload::WorldState(ws))
                        if self.min_ticks.get(&key).is_some_and(|tick| ws.tick < *tick))
                {
                    continue;
                }
                if matches!(
                    packet.payload,
                    Some(
                        server_packet::Payload::Response(_) | server_packet::Payload::WorldState(_)
                    )
                ) {
                    assert!(
                        self.pending.len() < 128,
                        "[{context}] UDP observation backlog exceeded"
                    );
                    self.pending.push(packet);
                }
            }
        }
        panic!("[{context}] UDP observation timed out");
    }

    fn response(&mut self, context: &str, sequence: u64, room: u64) -> ServerPacket {
        self.receive(context, |packet| {
            packet.room_id == room
                && packet.sequence_id == sequence
                && matches!(&packet.payload, Some(server_packet::Payload::Response(r))
                    if r.sequence_id == sequence && r.room_id == room
                    && r.session_epoch == packet.session_epoch
                    && (room != 0 || r.session_epoch == 0 && r.status.starts_with("rejected: ")))
        })
    }

    fn snapshot(
        &mut self,
        context: &str,
        room: u64,
        epoch: u32,
        tick: u64,
    ) -> (ServerPacket, loci2d::network::packets::WorldState) {
        self.pending.retain(|packet| !(packet.room_id == room && packet.session_epoch == epoch
            && matches!(&packet.payload, Some(server_packet::Payload::WorldState(ws)) if ws.tick < tick)));
        let packet = self.receive(context, |packet| {
            packet.room_id == room && packet.session_epoch == epoch
                && matches!(&packet.payload, Some(server_packet::Payload::WorldState(ws)) if ws.tick == tick)
        });
        self.min_ticks.insert((room, epoch), tick + 1);
        let Some(server_packet::Payload::WorldState(ws)) = packet.payload.clone() else {
            unreachable!()
        };
        (packet, ws)
    }

    fn retire(&mut self, room: u64, epoch: u32) {
        self.retired = Some((room, epoch));
        self.pending
            .retain(|packet| (packet.room_id, packet.session_epoch) != (room, epoch));
    }
}

#[test]
fn test_r2_06_recycling_control_vs_injected_stale_epoch_and_alias() {
    #[derive(Debug)]
    struct R306VariantResult {
        a2_hashes: Vec<(u64, [u8; 32])>,
        b_hashes: Vec<(u64, [u8; 32])>,
        a2_decoded: ReplayFile,
        b_decoded: ReplayFile,
        a2_stop_ticks: Vec<u64>,
        a2_move_count_in_replay: usize,
        a2_dequeue_delta_at_k: u64,
        b_dequeue_delta_at_k: u64,
        alias_a2_dq: u64,
        alias_b_dq: u64,
        a2_final_tick: u64,
        b_final_tick: u64,
    }

    let wait_routed = |mgr: &RoomManager, target: u64, ctx: &str| {
        let dl = Instant::now() + Duration::from_secs(2);
        while mgr.edge_metrics_snapshot().packets_routed < target {
            assert!(Instant::now() < dl, "[{ctx}] timed out waiting for packets_routed >= {target}");
            thread::sleep(Duration::from_millis(2));
        }
    };

    let scripts = tempfile::tempdir().unwrap();
    let script_a = scripts.path().join("r206_a.lua");
    std::fs::write(
        &script_a,
        r#"
        MOVE_CALLS = 0
        JOIN_COUNT = 0
        function on_player_join(id)
            JOIN_COUNT = JOIN_COUNT + 1
            Loci.Commands.set_global("join_count", tostring(JOIN_COUNT))
            Loci.Commands.set_global("room_tag", "A")
        end
        function on_move_intent(id, dx, dy)
            MOVE_CALLS = MOVE_CALLS + 1
            Loci.Commands.set_global("move_calls", tostring(MOVE_CALLS))
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#,
    )
    .unwrap();
    let script_b = scripts.path().join("r206_b.lua");
    std::fs::write(
        &script_b,
        r#"
        B_MOVES = 0
        function on_init()
            Loci.Commands.set_global("room_tag", "B")
        end
        function on_move_intent(id, dx, dy)
            B_MOVES = B_MOVES + 1
            Loci.Commands.set_global("b_moves", tostring(B_MOVES))
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#,
    )
    .unwrap();

    let a2_exp = R305HeaderExpect::new(
        1,
        60,
        42,
        "r206_a",
        Instance::prepare_script_payload_from_file(&script_a).unwrap(),
    );
    let b_exp = R305HeaderExpect::new(
        2,
        60,
        42,
        "r206_b",
        Instance::prepare_script_payload_from_file(&script_b).unwrap(),
    );

    let run_variant = |inject_stale: bool| -> R306VariantResult {
        let label = if inject_stale { "injected" } else { "control" };
        let dir = tempfile::tempdir().unwrap();
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let server_addr = sock.local_addr().unwrap();
        let mgr = Arc::new(
            RoomManager::start(
                sock,
                RoomManagerConfig {
                    multi_room: true,
                    client_timeout_secs: 5,
                    grace_period_secs: 10,
                    checkpoint_interval: 10,
                    replays_dir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            )
            .unwrap(),
        );

        let r_a1 = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                map_name: "r206_a".into(),
                script_path: Some(script_a.to_str().unwrap().to_string()),
                access_token: Some("invite_gen1".into()),
                set_default: true,
                tick_rate: Some(60),
                ..Default::default()
            })
            .unwrap();

        // R3-06: Instrument Room B independently from creation with strict barriers & clocks.
        let t0 = Instant::now();
        let b_sched = Arc::new(Mutex::new(std::collections::VecDeque::<Instant>::new()));
        let set_b_sched = |items: Vec<Instant>| {
            let mut g = b_sched.lock().unwrap();
            assert!(g.is_empty(), "[{label}/B] previous clock schedule had unconsumed samples");
            g.extend(items);
        };
        let (b_at_tx, b_at_rx) = mpsc::channel::<u64>();
        let (b_go_tx, b_go_rx) = mpsc::channel::<()>();
        let b_go_rx = Arc::new(Mutex::new(b_go_rx));
        let b_hashes = Arc::new(Mutex::new(Vec::<(u64, [u8; 32])>::new()));
        let b_barrier_failed = Arc::new(AtomicBool::new(false));
        let (b_session_tx, b_session_rx) = mpsc::channel();
        let b_hooks = RoomTestHooks {
            tick_observer: Some(Arc::new(move |tick, instance| {
                if (1..=3).contains(&tick) {
                    let mut sessions = instance.sessions.values();
                    let session = sessions.next().expect("B session");
                    assert!(sessions.next().is_none());
                    assert!(matches!(
                        session.state,
                        loci2d::world::session::SessionState::Active
                    ));
                    b_session_tx
                        .send((
                            tick,
                            session.session_epoch,
                            session.entity_id,
                            session.last_seen,
                            session.last_movement_sequence_id.unwrap_or(0),
                        ))
                        .unwrap();
                }
            })),
            before_tick: Some({
                let tx = b_at_tx.clone();
                let rx = Arc::clone(&b_go_rx);
                let failed = Arc::clone(&b_barrier_failed);
                Arc::new(move |_rid: u64, tick: u64| {
                    if matches!(tick, 0..=4) {
                        let _ = tx.send(tick);
                        if rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).is_err() {
                            failed.store(true, Ordering::Release);
                        }
                    }
                })
            }),
            after_tick_hash: Some({
                let h = Arc::clone(&b_hashes);
                Arc::new(move |_rid: u64, tick: u64, hash: [u8; 32]| {
                    h.lock().unwrap().push((tick, hash));
                })
            }),
            step_clock_factory: Some({
                let s = Arc::clone(&b_sched);
                Arc::new(move |_rid: u64, _seq: u64| {
                    let s2 = Arc::clone(&s);
                    Box::new(move || {
                        s2.lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| panic!("R3-06 B clock schedule exhausted"))
                    })
                })
            }),
            ..Default::default()
        };
        let r_b = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(2),
                map_name: "r206_b".into(),
                script_path: Some(script_b.to_str().unwrap().to_string()),
                tick_rate: Some(60),
                test_hooks: Some(b_hooks),
                ..Default::default()
            })
            .unwrap();

        // Single client SocketAddr across A1 -> B -> A2.
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut inbox = RecyclingInbox {
            socket: &client,
            pending: Vec::new(),
            retired: None,
            min_ticks: Default::default(),
        };
        client
            .send_to(
                &encode_game_packet(1, 1, 0, join_intent("Shared", "", 0, "invite_gen1")),
                server_addr,
            )
            .unwrap();
        let resp_a1 = inbox.response(&format!("{label}/A1 join"), 1, 1);
        let epoch_a1 = match resp_a1.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert_eq!(r.status, "joined");
                assert!(r.session_epoch > 0);
                r.session_epoch
            }
            _ => panic!("expected response"),
        };

        let active_deadline = Instant::now() + Duration::from_secs(2);
        while mgr.room_summary(1).unwrap().metrics.active_players != 1 {
            assert!(
                Instant::now() < active_deadline,
                "[{label}/A1] join did not complete"
            );
            thread::sleep(Duration::from_millis(2));
        }
        // Leave A1 cleanly -> join B on the SAME SocketAddr (at B tick 0).
        assert_eq!(r2_wait_recv(&b_at_rx, &format!("{label}:B_tick0")), 0);
        set_b_sched(vec![t0, t0]);
        let routed_before_leave = mgr.edge_metrics_snapshot().packets_routed;
        client
            .send_to(
                &encode_game_packet(2, 1, epoch_a1, disconnect_intent("switch")),
                server_addr,
            )
            .unwrap();
        wait_routed(&mgr, routed_before_leave + 1, &format!("{label}:leave_a1"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while mgr.room_summary(1).unwrap().metrics.active_players != 0 {
            assert!(
                Instant::now() < deadline,
                "[{label}/A1] client did not leave"
            );
            thread::sleep(Duration::from_millis(2));
        }
        client
            .send_to(
                &encode_game_packet(3, 2, 0, join_intent("Shared", "", 0, "")),
                server_addr,
            )
            .unwrap();
        wait_routed(&mgr, routed_before_leave + 2, &format!("{label}:join_b"));
        b_go_tx.send(()).unwrap();
        let resp_b = inbox.response(&format!("{label}/B join"), 3, 2);
        let epoch_b = match resp_b.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert_eq!(r.status, "joined");
                assert!(r.session_epoch > 0);
                r.session_epoch
            }
            _ => panic!("expected joined B"),
        };
        assert_eq!(r2_wait_recv(&b_at_rx, &format!("{label}:B_tick1")), 1);

        // Destroy and collect A1; confirm default alias withdrawn.
        let _ = mgr.destroy_room(r_a1.room_id).unwrap();
        assert_eq!(mgr.default_room_id(), None);
        inbox.retire(1, epoch_a1);

        // Prepare A2 with strict controlled clock & barriers on ticks 0..=6.
        let a2_sched = Arc::new(Mutex::new(std::collections::VecDeque::<Instant>::new()));
        let set_a2_sched = |items: Vec<Instant>| {
            let mut g = a2_sched.lock().unwrap();
            assert!(g.is_empty(), "[{label}/A2] previous clock schedule had unconsumed samples");
            g.extend(items);
        };
        let (a2_at_tx, a2_at_rx) = mpsc::channel::<u64>();
        let (a2_go_tx, a2_go_rx) = mpsc::channel::<()>();
        let a2_go_rx = Arc::new(Mutex::new(a2_go_rx));
        let a2_hashes = Arc::new(Mutex::new(Vec::<(u64, [u8; 32])>::new()));
        let a2_barrier_failed = Arc::new(AtomicBool::new(false));
        let a2_hooks = RoomTestHooks {
            before_tick: Some({
                let tx = a2_at_tx.clone();
                let rx = Arc::clone(&a2_go_rx);
                let failed = Arc::clone(&a2_barrier_failed);
                Arc::new(move |_rid: u64, tick: u64| {
                    if matches!(tick, 0..=6) {
                        let _ = tx.send(tick);
                        if rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).is_err() {
                            failed.store(true, Ordering::Release);
                        }
                    }
                })
            }),
            after_tick_hash: Some({
                let h = Arc::clone(&a2_hashes);
                Arc::new(move |_rid: u64, tick: u64, hash: [u8; 32]| {
                    h.lock().unwrap().push((tick, hash));
                })
            }),
            step_clock_factory: Some({
                let s = Arc::clone(&a2_sched);
                Arc::new(move |_rid: u64, _seq: u64| {
                    let s2 = Arc::clone(&s);
                    Box::new(move || {
                        s2.lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| panic!("R3-06 A2 clock schedule exhausted"))
                    })
                })
            }),
            ..Default::default()
        };

        let r_a2 = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                map_name: "r206_a".into(),
                script_path: Some(script_a.to_str().unwrap().to_string()),
                access_token: Some("invite_gen2".into()),
                tick_rate: Some(60),
                test_hooks: Some(a2_hooks),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r_a2.room_id, 1);
        assert_ne!(r_a2.match_seq, r_a1.match_seq);
        assert_eq!(mgr.default_room_id(), None, "recycled A2 must NOT inherit old alias");

        // A2 tick 0: old invite rejected (zero room/epoch) + new invite accepted.
        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick0")), 0);
        set_a2_sched(vec![t0, t0, t0]);
        let r0 = mgr.edge_metrics_snapshot().packets_routed;
        client
            .send_to(
                &encode_game_packet(4, 1, 0, join_intent("Stale", "", 0, "invite_gen1")),
                server_addr,
            )
            .unwrap();
        client
            .send_to(
                &encode_game_packet(5, 1, 0, join_intent("Shared", "", 0, "invite_gen2")),
                server_addr,
            )
            .unwrap();
        wait_routed(&mgr, r0 + 2, &format!("{label}:a2_invites"));
        a2_go_tx.send(()).unwrap();

        let rej = inbox.response(&format!("{label}/A2 old invite"), 4, 0);
        assert_eq!(rej.room_id, 0);
        assert_eq!(rej.session_epoch, 0);
        assert!(
            matches!(rej.payload, Some(server_packet::Payload::Response(r)) if r.session_token.is_empty())
        );
        let resp_a2 = inbox.response(&format!("{label}/A2 join"), 5, 1);
        let epoch_a2 = match resp_a2.payload.unwrap() {
            server_packet::Payload::Response(r) => {
                assert_eq!(r.status, "joined");
                assert!(r.session_epoch > 0);
                r.session_epoch
            }
            _ => panic!("expected joined A2"),
        };
        assert_ne!(epoch_a2, epoch_a1);

        // A2 tick 1 (0.0s): legitimate MoveIntent seq=10 -> ACK 10, move_calls=1.
        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick1")), 1);
        set_a2_sched(vec![t0, t0]);
        let r1 = mgr.edge_metrics_snapshot().packets_routed;
        client
            .send_to(
                &encode_game_packet(10, 1, epoch_a2, move_intent(2.0, 0.0)),
                server_addr,
            )
            .unwrap();
        wait_routed(&mgr, r1 + 1, &format!("{label}:a2_legit_move"));
        a2_go_tx.send(()).unwrap();

        // Advance B tick 1 cleanly (no input) so B pauses at tick 2 alongside A2 tick 2 (window K).
        set_b_sched(vec![t0 + Duration::from_millis(1_000)]);
        b_go_tx.send(()).unwrap();
        assert_eq!(r2_wait_recv(&b_at_rx, &format!("{label}:B_tick2")), 2);

        // Window K (A2 tick 2 at 4.0s, B tick 2): inject stale MoveIntent(seq=99, epoch=epoch_a1)
        // ONLY in injected variant, release BOTH workers, and confirm BOTH complete tick 2!
        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick2")), 2);
        let (ws_pkt_1, ws_1) = inbox.snapshot(&format!("{label}/A2 legit move"), 1, epoch_a2, 1);
        assert_eq!(ws_pkt_1.ack_movement_sequence_id, 10);
        assert!(ws_1.globals.iter().any(|g| g.key == "move_calls" && g.value == "1"));

        let observe_b = |inbox: &mut RecyclingInbox<'_>, tick, ack, activity| {
            let (observed_tick, epoch, entity, last_seen, movement_ack) =
                r2_wait_recv(&b_session_rx, &format!("{label}/B tick {tick} session"));
            assert_eq!(
                (observed_tick, epoch, last_seen, movement_ack),
                (tick, epoch_b, activity, ack),
                "[{label}/B tick {tick}] session activity"
            );
            let summary = mgr.room_summary(2).unwrap();
            assert_eq!(
                summary.match_seq, r_b.match_seq,
                "[{label}/B tick {tick}] generation"
            );
            assert_eq!(
                (
                    summary.metrics.active_players,
                    summary.metrics.grace_players
                ),
                (1, 0)
            );
            let (packet, ws) = inbox.snapshot(&format!("{label}/B tick {tick}"), 2, epoch_b, tick);
            assert_eq!(
                packet.ack_movement_sequence_id, ack,
                "[{label}/B tick {tick}] wire ACK"
            );
            assert!(
                ws.entities.iter().any(|e| e.id == entity),
                "[{label}/B tick {tick}] entity"
            );
            assert!(
                ws.globals
                    .iter()
                    .any(|g| g.key == "room_tag" && g.value == "B")
            );
            let moves = ws
                .globals
                .iter()
                .find(|g| g.key == "b_moves")
                .map(|g| g.value.as_str());
            assert_eq!(
                moves,
                if ack == 0 { None } else { Some("1") },
                "[{label}/B tick {tick}] Lua count"
            );
            entity
        };
        let b_entity = observe_b(&mut inbox, 1, 0, t0);
        let routed_before_k = mgr.edge_metrics_snapshot().packets_routed;
        let a2_wait_before_k = mgr.room_summary(1).unwrap().metrics.ingress_wait_count;
        let b_wait_before_k = mgr.room_summary(2).unwrap().metrics.ingress_wait_count;
        let t_4s = t0 + Duration::from_millis(4_000);
        if inject_stale {
            set_a2_sched(vec![t_4s, t_4s]);
            let rk = mgr.edge_metrics_snapshot().packets_routed;
            client
                .send_to(
                    &encode_game_packet(99, 1, epoch_a1, move_intent(9.0, 9.0)),
                    server_addr,
                )
                .unwrap();
            wait_routed(&mgr, rk + 1, &format!("{label}:stale_move_k"));
        } else {
            set_a2_sched(vec![t_4s]);
        }
        set_b_sched(vec![t0 + Duration::from_millis(2_000)]);
        a2_go_tx.send(()).unwrap();
        b_go_tx.send(()).unwrap();

        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick3")), 3);
        assert_eq!(r2_wait_recv(&b_at_rx, &format!("{label}:B_tick3")), 3);
        assert_eq!(observe_b(&mut inbox, 2, 0, t0), b_entity);
        assert_eq!(
            mgr.edge_metrics_snapshot().packets_routed - routed_before_k,
            u64::from(inject_stale)
        );
        let a2_dq_k = mgr.room_summary(1).unwrap().metrics.ingress_wait_count - a2_wait_before_k;
        let b_dq_k = mgr.room_summary(2).unwrap().metrics.ingress_wait_count - b_wait_before_k;
        assert_eq!(a2_dq_k, u64::from(inject_stale), "[{label}] unexpected A2 dequeue delta at K");
        assert_eq!(b_dq_k, 0, "[{label}] B must see 0 dequeues from stale A1 packet");
        let (ws_pkt_k, ws_k) = inbox.snapshot(&format!("{label}/A2 K"), 1, epoch_a2, 2);
        assert_eq!(ws_pkt_k.ack_movement_sequence_id, 10, "[{label}] stale packet must not advance ACK");
        assert!(ws_k.globals.iter().any(|g| g.key == "move_calls" && g.value == "1"));
        assert!(ws_k.globals.iter().any(|g| g.key == "join_count" && g.value == "1"));

        // R3-06 Alias window WHILE A2 IS STILL ACTIVE (before grace!):
        // Set default room to B (2), send legitimate MoveIntent(seq=20, room_id=0, epoch=epoch_b),
        // release BOTH A2 tick 3 (4.9s) and B tick 3, and verify exclusive effect on B!
        mgr.set_default_room(r_b.room_id).unwrap();
        assert_eq!(mgr.default_room_id(), Some(2));
        let a2_wait_before_alias = mgr.room_summary(1).unwrap().metrics.ingress_wait_count;
        let b_wait_before_alias = mgr.room_summary(2).unwrap().metrics.ingress_wait_count;
        let r_alias = mgr.edge_metrics_snapshot().packets_routed;
        client
            .send_to(
                &encode_game_packet(20, 0, epoch_b, move_intent(1.0, 0.0)),
                server_addr,
            )
            .unwrap();
        wait_routed(&mgr, r_alias + 1, &format!("{label}:alias_move_b"));
        set_a2_sched(vec![t0 + Duration::from_millis(4_900)]);
        set_b_sched(vec![t0 + Duration::from_millis(3_000), t0 + Duration::from_millis(3_000)]);
        a2_go_tx.send(()).unwrap();
        b_go_tx.send(()).unwrap();

        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick4")), 4);
        assert_eq!(r2_wait_recv(&b_at_rx, &format!("{label}:B_tick4")), 4);
        let alias_a2_dq = mgr.room_summary(1).unwrap().metrics.ingress_wait_count - a2_wait_before_alias;
        let alias_b_dq = mgr.room_summary(2).unwrap().metrics.ingress_wait_count - b_wait_before_alias;
        assert_eq!(alias_a2_dq, 0, "[{label}] A2 must receive 0 dequeues from alias targeting B");
        assert_eq!(alias_b_dq, 1, "[{label}] B must receive 1 dequeue from alias targeting B");
        assert_eq!(mgr.edge_metrics_snapshot().packets_routed - r_alias, 1);
        assert_eq!(
            observe_b(&mut inbox, 3, 20, t0 + Duration::from_secs(3)),
            b_entity
        );
        let (a2_packet, a2_world) = inbox.snapshot(&format!("{label}/A2 alias"), 1, epoch_a2, 3);
        assert_eq!(a2_packet.ack_movement_sequence_id, 10);
        assert!(
            a2_world
                .globals
                .iter()
                .any(|g| g.key == "move_calls" && g.value == "1")
        );

        // Verify A2 remained active at 4.9s, then sweep at 5.0s enters grace (last_seen intact!).
        assert_eq!(mgr.room_summary(1).unwrap().metrics.active_players, 1, "[{label}] A2 must be active at 4.9s");
        assert_eq!(mgr.room_summary(1).unwrap().metrics.grace_players, 0, "[{label}] A2 must not be in grace at 4.9s");
        set_a2_sched(vec![t0 + Duration::from_millis(5_000)]);
        a2_go_tx.send(()).unwrap();

        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick5")), 5);
        assert_eq!(mgr.room_summary(1).unwrap().metrics.active_players, 0, "[{label}] A2 must enter grace at 5.0s");
        assert_eq!(mgr.room_summary(1).unwrap().metrics.grace_players, 1, "[{label}] A2 must be in grace at 5.0s");
        set_a2_sched(vec![t0 + Duration::from_millis(5_100)]);
        a2_go_tx.send(()).unwrap();

        assert_eq!(r2_wait_recv(&a2_at_rx, &format!("{label}:A2_tick6")), 6);
        assert_eq!(mgr.room_summary(1).unwrap().metrics.active_players, 0);
        assert_eq!(mgr.room_summary(1).unwrap().metrics.grace_players, 1);

        // Destroy A2 at tick 6 (final_tick == 5) and B at tick 4 (final_tick == 3).
        let mgr_d1 = Arc::clone(&mgr);
        let d1_th = thread::spawn(move || mgr_d1.destroy_room(1));
        let w_dl = Instant::now() + Duration::from_secs(3);
        while mgr.is_routed(1) {
            assert!(Instant::now() < w_dl, "[{label}] A2 route not withdrawn");
            thread::sleep(Duration::from_millis(2));
        }
        a2_go_tx.send(()).unwrap();
        let o_a2 = d1_th.join().unwrap().unwrap();
        let a2_ft = o_a2.final_tick.expect("A2 final_tick must be known");
        assert_eq!(a2_ft, 5);
        assert!(!o_a2.has_error);
        assert_eq!((o_a2.room_id, o_a2.match_seq), (1, r_a2.match_seq));
        assert_eq!(o_a2.capture.last_persisted_checkpoint_tick, Some(5));

        let mgr_d2 = Arc::clone(&mgr);
        let d2_th = thread::spawn(move || mgr_d2.destroy_room(2));
        let w_dl2 = Instant::now() + Duration::from_secs(3);
        while mgr.is_routed(2) {
            assert!(Instant::now() < w_dl2, "[{label}] B route not withdrawn");
            thread::sleep(Duration::from_millis(2));
        }
        b_go_tx.send(()).unwrap();
        let o_b = d2_th.join().unwrap().unwrap();
        let b_ft = o_b.final_tick.expect("B final_tick must be known");
        assert_eq!(b_ft, 3);
        assert!(!o_b.has_error);
        assert_eq!((o_b.room_id, o_b.match_seq), (2, r_b.match_seq));
        assert_eq!(o_b.capture.last_persisted_checkpoint_tick, Some(3));
        mgr.shutdown_all();

        assert!(!a2_barrier_failed.load(Ordering::Acquire), "[{label}] A2 barrier timed out");
        assert!(!b_barrier_failed.load(Ordering::Acquire), "[{label}] B barrier timed out");

        let a2_rp = r_a2.replay_path.unwrap();
        let b_rp = r_b.replay_path.unwrap();
        assert!(
            run_verify_cli(&["--replay", &a2_rp, "--embedded-only", "--verify", "--expect-final-tick", &a2_ft.to_string()])
                .status
                .success()
        );
        assert!(
            run_verify_cli(&["--replay", &b_rp, "--embedded-only", "--verify", "--expect-final-tick", &b_ft.to_string()])
                .status
                .success()
        );

        let a2_decoded = ReplayFile::decode(&std::fs::read(&a2_rp).unwrap()[..]).unwrap();
        let b_decoded = ReplayFile::decode(&std::fs::read(&b_rp).unwrap()[..]).unwrap();
        let b_moves: Vec<_> = b_decoded
            .frames
            .iter()
            .flat_map(|frame| {
                frame.entries.iter().filter_map(move |entry| {
                    entry
                        .intent
                        .as_ref()
                        .filter(|intent| {
                            matches!(intent.intent, Some(client_intent::Intent::Move(_)))
                        })
                        .map(|intent| (frame.tick, entry.entity_id, intent))
                })
            })
            .collect();
        assert_eq!(b_moves.len(), 1, "[{label}/B] recorded movement count");
        let (tick, entity, intent) = b_moves[0];
        assert_eq!(
            (tick, entity),
            (3, b_entity),
            "[{label}/B] recorded movement target"
        );
        assert!(
            intent == &move_intent(1.0, 0.0),
            "[{label}/B] recorded movement payload"
        );
        assert!(
            a2_decoded
                .checkpoints
                .iter()
                .any(|checkpoint| checkpoint.tick == 4)
        );
        let a2_move_count_in_replay = a2_decoded
            .frames
            .iter()
            .flat_map(|f| &f.entries)
            .filter(|e| {
                matches!(
                    e.intent.as_ref().and_then(|i| i.intent.as_ref()),
                    Some(client_intent::Intent::Move(_))
                )
            })
            .count();
        let a2_stop_ticks: Vec<u64> = a2_decoded
            .frames
            .iter()
            .flat_map(|f| f.entries.iter().map(move |e| (f.tick, e)))
            .filter(|(_, e)| {
                matches!(
                    e.engine_event.as_ref().and_then(|ev| ev.event.as_ref()),
                    Some(loci2d::network::packets::engine_event::Event::StopMovement(_))
                )
            })
            .map(|(t, _)| t)
            .collect();

        R306VariantResult {
            a2_hashes: a2_hashes.lock().unwrap().clone(),
            b_hashes: b_hashes.lock().unwrap().clone(),
            a2_decoded,
            b_decoded,
            a2_stop_ticks,
            a2_move_count_in_replay,
            a2_dequeue_delta_at_k: a2_dq_k,
            b_dequeue_delta_at_k: b_dq_k,
            alias_a2_dq,
            alias_b_dq,
            a2_final_tick: a2_ft,
            b_final_tick: b_ft,
        }
    };

    let ctrl = run_variant(false);
    let inj = run_variant(true);

    assert_eq!(ctrl.a2_dequeue_delta_at_k, 0);
    assert_eq!(inj.a2_dequeue_delta_at_k, 1);
    assert_eq!(ctrl.b_dequeue_delta_at_k, 0);
    assert_eq!(inj.b_dequeue_delta_at_k, 0);
    assert_eq!(ctrl.alias_a2_dq, 0);
    assert_eq!(inj.alias_a2_dq, 0);
    assert_eq!(ctrl.alias_b_dq, 1);
    assert_eq!(inj.alias_b_dq, 1);
    assert_eq!(ctrl.a2_move_count_in_replay, 1);
    assert_eq!(inj.a2_move_count_in_replay, 1);
    assert_eq!(ctrl.a2_stop_ticks, vec![4]);
    assert_eq!(inj.a2_stop_ticks, vec![4]);
    assert_eq!(ctrl.a2_final_tick, 5);
    assert_eq!(inj.a2_final_tick, 5);
    assert_eq!(ctrl.b_final_tick, 3);
    assert_eq!(inj.b_final_tick, 3);
    assert_eq!(ctrl.a2_hashes, inj.a2_hashes, "A2 canonical hashes must match control vs injected");
    assert_eq!(ctrl.b_hashes, inj.b_hashes, "B canonical hashes must match control vs injected");

    for (room, terminal, expected, live_control, live_injected, control, injected) in [
        (
            "A2",
            5,
            &a2_exp,
            &ctrl.a2_hashes,
            &inj.a2_hashes,
            &ctrl.a2_decoded,
            &inj.a2_decoded,
        ),
        (
            "B",
            3,
            &b_exp,
            &ctrl.b_hashes,
            &inj.b_hashes,
            &ctrl.b_decoded,
            &inj.b_decoded,
        ),
    ] {
        compare_decoded_replays_canonical(room, control, injected, expected, expected)
            .unwrap_or_else(|e| panic!("{e}"));
        let replay_control = expected
            .inspect(&format!("{room}/control"), control, terminal)
            .0;
        let replay_injected = expected
            .inspect(&format!("{room}/injected"), injected, terminal)
            .0;
        assert_tick_parity(
            room,
            terminal,
            &[
                ("control live", live_control),
                ("control replay", &replay_control),
                ("injected live", live_injected),
                ("injected replay", &replay_injected),
            ],
        );
    }
}

#[test]
fn test_r4_02_invite_generation_and_delivery_by_policy() {
    use loci2d::room::outcome::log_room_outcome;

    for playtest in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let address = socket.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let mgr = RoomManager::start_with_hooks(
            socket,
            RoomManagerConfig {
                playtest,
                multi_room: true,
                max_rooms: 1,
                replays_dir: Some(dir.path().to_owned()),
                ..Default::default()
            },
            Arc::new(log_room_outcome),
            Some(RoomTestHooks {
                invite_generation_count: Some(Arc::clone(&count)),
                ..Default::default()
            }),
        )
        .unwrap();
        let execute = |line: &str, tty: bool| {
            let mut output = Vec::new();
            execute_console_line(&mgr, line, tty, &mut output);
            String::from_utf8(output).unwrap()
        };
        let explicit = "create-room --access-token SYN_EXPLICIT";
        let generated = "create-room --generate-access-token";
        let command_count = || count.load(Ordering::Acquire);
        assert!(mgr.list_rooms().is_empty());
        assert_eq!(command_count(), 0);
        assert!(!execute(generated, false).contains("[Auth]"));
        assert!(
            !execute("create-room --generate-access-token --tick-rate 0", true).contains("[Auth]")
        );
        assert_eq!(command_count(), 0);

        if playtest {
            assert!(!execute(explicit, false).contains("Created room"));
            assert!(!execute("create-room", false).contains("Created room"));
        } else {
            let open = execute("create-room", false);
            assert!(open.contains("auth=open") && !open.contains("[Auth]"));
            let room = mgr.list_rooms()[0].room_id;
            mgr.destroy_room(room).unwrap();
        }
        let explicit_result = execute(explicit, playtest);
        assert!(explicit_result.contains("auth=token"));
        assert!(!explicit_result.contains("SYN_EXPLICIT") && !explicit_result.contains("[Auth]"));
        let room = mgr.list_rooms()[0].room_id;
        assert!(!execute(generated, true).contains("[Auth]"), "at capacity");
        assert_eq!(command_count(), 0);
        mgr.destroy_room(room).unwrap();

        let commands = if playtest {
            vec!["create-room", generated]
        } else {
            vec![generated]
        };
        for (index, command) in commands.into_iter().enumerate() {
            let output = execute(command, true);
            let room = mgr.list_rooms()[0].room_id;
            let invite_lines: Vec<_> = output
                .lines()
                .filter(|line| line.starts_with("[Auth]"))
                .collect();
            assert_eq!(invite_lines.len(), 1);
            assert!(output.find("Created room").unwrap() < output.find("[Auth]").unwrap());
            let invite = invite_lines[0].rsplit_once(": ").unwrap().1;
            assert!(
                invite.len() == 16
                    && invite
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert_eq!(command_count(), index + 1);
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client
                .send_to(
                    &encode_game_packet(1, room, 0, join_intent("InviteUser", "", 0, invite)),
                    address,
                )
                .unwrap();
            let mut inbox = RecyclingInbox {
                socket: &client,
                pending: Vec::new(),
                retired: None,
                min_ticks: Default::default(),
            };
            let response = inbox.response("generated invite authenticates its room", 1, room);
            assert!(
                matches!(response.payload, Some(server_packet::Payload::Response(r)) if r.status == "joined")
            );

            assert!(!execute("rooms", true).contains(invite));
            assert!(!execute(&format!("metrics {room}"), true).contains(invite));
            let summary = mgr.room_summary(room).unwrap();
            let outcome = mgr.destroy_room(room).unwrap();
            for capture in [summary.replay_path, summary.telemetry_path]
                .into_iter()
                .flatten()
            {
                let bytes = std::fs::read(capture).unwrap();
                assert!(
                    !bytes
                        .windows(invite.len())
                        .any(|window| window == invite.as_bytes())
                );
            }
            assert!(!format!("{outcome:?}").contains(invite));
            assert!(!execute("rooms --history", true).contains(invite));
        }
        let total = command_count();
        let failed = execute(
            "create-room --generate-access-token --script-path ./missing.lua",
            true,
        );
        assert!(failed.contains("Room creation failed") && !failed.contains("[Auth]"));
        assert_eq!(command_count(), total + 1);
        mgr.request_shutdown();
        assert!(!execute(generated, true).contains("[Auth]"));
        assert_eq!(command_count(), total + 1);
        mgr.finish_shutdown();
    }

    for multi_room in [false, true] {
        let count = Arc::new(AtomicUsize::new(0));
        let mgr = RoomManager::start_with_hooks(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            RoomManagerConfig {
                multi_room,
                max_rooms: 2,
                ..Default::default()
            },
            Arc::new(log_room_outcome),
            Some(RoomTestHooks {
                invite_generation_count: Some(Arc::clone(&count)),
                ..Default::default()
            }),
        )
        .unwrap();
        let initial = mgr
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert!(initial.generated_invite_token.is_none());
        let generated = RoomCreateSpec {
            explicit_room_id: Some(1),
            generate_access_token: true,
            ..Default::default()
        };
        let refused = mgr.create_room(generated.clone());
        if multi_room {
            assert!(matches!(
                refused,
                Err(RoomError::RoomIdInUse { room_id: 1 })
            ));
        } else {
            assert!(matches!(refused, Err(RoomError::SingleRoomModeLimit)));
        }
        mgr.inject_reaper_panic_for_test();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !mgr.is_reaper_failed() {
            assert!(Instant::now() < deadline, "reaper failure was not observed");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(matches!(
            mgr.create_room(generated),
            Err(RoomError::ReaperUnavailable)
        ));
        assert_eq!(count.load(Ordering::Acquire), 0);
        mgr.finish_shutdown();
    }
}

#[cfg(unix)]
#[test]
fn test_r5_01_queue_capacity_cli_env_and_api() {
    use room_shutdown_process::ServerProcess;
    use loci2d::network::edge::{DEFAULT_ROOM_QUEUE_CAPACITY, MAX_ROOM_QUEUE_CAPACITY};

    assert_eq!(RoomManagerConfig::default().room_queue_capacity, DEFAULT_ROOM_QUEUE_CAPACITY);
    let dir = tempfile::tempdir().unwrap();
    for capacity in [0, 1, 1024, 65_536, 65_537, usize::MAX] {
        let valid = (1..=MAX_ROOM_QUEUE_CAPACITY).contains(&capacity);
        let manager = RoomManager::start(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            RoomManagerConfig { room_queue_capacity: capacity, ..Default::default() });
        assert_eq!(manager.is_ok(), valid, "API capacity {capacity}");
        if let Ok(manager) = manager {
            let created = manager.create_room(RoomCreateSpec::default()).unwrap();
            manager.destroy_room(created.room_id).unwrap();
            manager.finish_shutdown();
        }

        for via_env in [false, true] {
            let isolated = tempfile::tempdir_in(dir.path()).unwrap();
            let mut command = Command::new(env!("CARGO_BIN_EXE_loci2d"));
            command.current_dir(isolated.path()).args(["--multi-room", "--no-default-room"])
                .env("LOCI_LOG", "info").env_remove("ROOM_QUEUE_CAPACITY");
            if via_env {
                command.env("ROOM_QUEUE_CAPACITY", capacity.to_string());
            } else {
                command.args(["--room-queue-capacity", &capacity.to_string()]);
            }
            let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
            command.env("BIND_ADDR", if valid { "127.0.0.1:0".into() } else { occupied.local_addr().unwrap().to_string() });
            let mut child = ServerProcess::spawn(&mut command);
            if valid {
                child.await_stdout("queue capacity startup", |out| out.contains("Server running").then_some(()));
                writeln!(child.stdin(), "create-room --default").unwrap();
                child.stdin().flush().unwrap();
                child.await_stdout("dynamic room published", |out| out.contains("[Room] Created room_id=1").then_some(()));
                child.sigint();
            }
            let (exit, stdout, stderr) = child.finish();
            assert_eq!(exit.code(), Some(if valid { 0 } else { 1 }), "capacity {capacity}, env={via_env}");
            if valid {
                assert_eq!(stdout.matches("[RoomOutcome]").count(), 1);
                assert!(stdout.contains(&format!("room_queue_capacity={capacity}")) || stdout.contains(&format!("queue_cap={capacity}")));
            } else {
                assert!(stderr.contains("--room-queue-capacity"));
                assert!(!stdout.contains("[Auth]") && !stdout.contains("Server running"));
                assert!(std::fs::read_dir(isolated.path()).unwrap().next().is_none());
            }
        }
    }

    let mut child = ServerProcess::spawn(Command::new(env!("CARGO_BIN_EXE_loci2d"))
        .current_dir(dir.path()).env("BIND_ADDR", "127.0.0.1:0").env("LOCI_LOG", "info")
        .env_remove("ROOM_QUEUE_CAPACITY"));
    child.await_stdout("default queue capacity startup", |out| out.contains("Server running").then_some(()));
    child.sigint();
    let (exit, out, _) = child.finish();
    assert_eq!(exit.code(), Some(0));
    assert!(out.contains("room_queue_capacity=1024") || out.contains("queue_cap=1024"));
}

#[test]
fn test_r5_02_publication_wins_before_first_tick() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        RoomManager::start(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            RoomManagerConfig {
                replays_dir: Some(root.path().into()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let joins = Arc::new(AtomicUsize::new(0));
    let ticks = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        let (hit, observed) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let room = manager
            .create_room(RoomCreateSpec {
                set_default: true,
                test_hooks: Some(RoomTestHooks {
                    before_tick: Some(Arc::new(move |id, tick| {
                        hit.send((id, tick)).unwrap();
                        resume
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    })),
                    after_tick_hash: Some(Arc::new({
                        let ticks = Arc::clone(&ticks);
                        move |_, _, _| {
                            ticks.fetch_add(1, Ordering::Relaxed);
                        }
                    })),
                    join_counter: Some(Arc::clone(&joins)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            r2_wait_recv(&observed, "R5-02 publication wins"),
            (room.room_id, 0)
        );
        assert!(manager.is_routed(room.room_id));
        assert_eq!(manager.default_room_id(), Some(room.room_id));
        let (requested, confirmation) = mpsc::channel();
        let (completed, stopped) = mpsc::channel();
        let manager = &manager;
        let stopper = scope.spawn(move || {
            manager.request_shutdown();
            let notified = requested.send(());
            manager.finish_shutdown();
            notified.unwrap();
            completed.send(()).unwrap();
        });
        r2_wait_recv(&confirmation, "R5-02 publish-wins stop requested");
        assert!(!manager.is_routed(room.room_id));
        release.send(()).unwrap();
        r2_wait_recv(&stopped, "R5-02 publish-wins collected");
        stopper.join().unwrap();
        let history = manager.finished_history();
        assert_eq!(history.len(), 1);
        assert_eq!(
            (history[0].room_id, history[0].match_seq),
            (room.room_id, room.match_seq)
        );
        assert_eq!(history[0].reason, TerminationReason::ServerShutdown);
        assert_eq!(history[0].ticks_executed, Some(0));
        assert_eq!(history[0].final_tick, None);
        assert_eq!(history[0].no_verifiable_ticks, Some(true));
        let replay =
            ReplayPlayer::load_from_file(Path::new(room.replay_path.as_ref().unwrap())).unwrap();
        assert!(replay.checkpoints().is_empty() && replay.frames().is_empty());
    });
    assert_eq!(joins.load(Ordering::Acquire), 1);
    assert_eq!(ticks.load(Ordering::Acquire), 0);
    assert!(!manager.should_exit_nonzero());
}

// ============================================================================
// Phase 7 · B2-01 Server Scope Matrix (S4), Credentials (S6), RoomManager (S8)
// ============================================================================

fn b2_01_validate_response_scope(
    pkt: &ServerPacket,
    expected_room: u64,
    expected_epoch: u32,
    expect_success: bool,
) -> Result<(), &'static str> {
    if pkt.ack_movement_sequence_id != 0 {
        return Err("non-zero ack_movement_sequence_id");
    }
    let Some(server_packet::Payload::Response(r)) = pkt.payload.as_ref() else {
        return Err("missing ServerResponse");
    };
    if pkt.sequence_id != r.sequence_id {
        return Err("sequence_id mismatch");
    }
    if pkt.room_id != r.room_id || pkt.session_epoch != r.session_epoch {
        return Err("envelope/response scope mismatch");
    }
    if pkt.room_id != expected_room || pkt.session_epoch != expected_epoch {
        return Err("unexpected room_id or session_epoch");
    }
    if (pkt.room_id == 0) != (pkt.session_epoch == 0) {
        return Err("mixed zero/nonzero scope");
    }
    if expect_success {
        if r.entity_id == 0 || r.session_token.is_empty() || r.session_epoch == 0 {
            return Err("malformed success response");
        }
    } else if r.entity_id != 0 || !r.session_token.is_empty() {
        return Err("malformed rejection/error response");
    }
    Ok(())
}

enum UdpReadOutcome {
    Packet {
        src: SocketAddr,
        packet: ServerPacket,
    },
    TimedOut,
    DecodeError {
        src: SocketAddr,
        err: String,
    },
    IoError(io::Error),
}

struct ReadTimeoutGuard<'a> {
    sock: &'a UdpSocket,
    orig: Option<Duration>,
}

impl Drop for ReadTimeoutGuard<'_> {
    fn drop(&mut self) {
        let _ = self.sock.set_read_timeout(self.orig);
    }
}

fn recv_server_packet_checked(sock: &UdpSocket, timeout: Duration) -> UdpReadOutcome {
    let orig = match sock.read_timeout() {
        Ok(t) => t,
        Err(e) => return UdpReadOutcome::IoError(e),
    };
    let effective_timeout = if timeout.is_zero() {
        Duration::from_micros(1)
    } else {
        timeout
    };
    if let Err(e) = sock.set_read_timeout(Some(effective_timeout)) {
        return UdpReadOutcome::IoError(e);
    }
    let _guard = ReadTimeoutGuard { sock, orig };
    let mut buf = vec![0u8; 65_535];
    match sock.recv_from(&mut buf) {
        Ok((n, src)) => match ServerPacket::decode(&buf[..n]) {
            Ok(packet) => UdpReadOutcome::Packet { src, packet },
            Err(err) => UdpReadOutcome::DecodeError {
                src,
                err: err.to_string(),
            },
        },
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            UdpReadOutcome::TimedOut
        }
        Err(e) => UdpReadOutcome::IoError(e),
    }
}

#[derive(Debug, Clone)]
enum ExpectedPositiveControl {
    Pong {
        expected_seq: u64,
        room_id: u64,
        session_epoch: u32,
        forbidden_seqs: Vec<u64>,
    },
    JoinSuccess {
        expected_seq: u64,
        expected_room_id: u64,
        forbidden_seqs: Vec<u64>,
    },
}

#[derive(Debug)]
struct SilentDropWindow {
    start: Instant,
    control_timeout: Duration,
    post_control_tail: Duration,
    hard_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasJoinPhase {
    BeforeValidJoinSent,
    AwaitingConfirmation {
        provisional_scope: Option<(u64, u32)>,
        provisional_snapshot_count: usize,
    },
    Confirmed {
        room_id: u64,
        session_epoch: u32,
        entity_id: u64,
    },
}

#[derive(Debug)]
struct SilentDropClassifier {
    expected_server: SocketAddr,
    control: ExpectedPositiveControl,
    alias_phase: Option<AliasJoinPhase>,
    allowed_session_scope: Option<(u64, u32)>,
    allow_obstacle_sync: bool,
    allow_fragments: bool,
    first_control_at: Option<Instant>,
    control_packet: Option<ServerPacket>,
    control_count: usize,
    accepted_periodic_count: usize,
    control_deadline: Instant,
    post_control_tail: Duration,
    hard_deadline: Instant,
}

impl SilentDropClassifier {
    fn new(
        expected_server: SocketAddr,
        control: ExpectedPositiveControl,
        allowed_session_scope: Option<(u64, u32)>,
        allow_obstacle_sync: bool,
        allow_fragments: bool,
        window: SilentDropWindow,
    ) -> Self {
        let alias_phase = match &control {
            ExpectedPositiveControl::JoinSuccess { .. } => {
                Some(AliasJoinPhase::BeforeValidJoinSent)
            }
            ExpectedPositiveControl::Pong { .. } => None,
        };
        Self {
            expected_server,
            control,
            alias_phase,
            allowed_session_scope,
            allow_obstacle_sync,
            allow_fragments,
            first_control_at: None,
            control_packet: None,
            control_count: 0,
            accepted_periodic_count: 0,
            control_deadline: window.start + window.control_timeout,
            post_control_tail: window.post_control_tail,
            hard_deadline: window.start + window.hard_timeout,
        }
    }

    fn mark_valid_join_sent(&mut self) {
        if let Some(AliasJoinPhase::BeforeValidJoinSent) = self.alias_phase {
            self.alias_phase = Some(AliasJoinPhase::AwaitingConfirmation {
                provisional_scope: None,
                provisional_snapshot_count: 0,
            });
        } else {
            panic!(
                "mark_valid_join_sent called in invalid phase {:?}",
                self.alias_phase
            );
        }
    }

    fn current_deadline(&self) -> Instant {
        match self.first_control_at {
            Some(t) => (t + self.post_control_tail).min(self.hard_deadline),
            None => self.control_deadline.min(self.hard_deadline),
        }
    }

    fn classify_datagram(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: ServerPacket,
    ) -> Result<(), String> {
        if src != self.expected_server {
            return Err(format!(
                "unexpected sender {src} (expected {})",
                self.expected_server
            ));
        }
        let Some(payload) = pkt.payload.as_ref() else {
            return Err("received ServerPacket with missing payload".to_string());
        };
        match payload {
            server_packet::Payload::WorldState(_) => match &mut self.alias_phase {
                Some(AliasJoinPhase::BeforeValidJoinSent) => Err(format!(
                    "unexpected WorldState ({}/{}) received before valid join was sent",
                    pkt.room_id, pkt.session_epoch
                )),
                Some(AliasJoinPhase::AwaitingConfirmation {
                    provisional_scope,
                    provisional_snapshot_count,
                }) => {
                    let ExpectedPositiveControl::JoinSuccess {
                        expected_room_id, ..
                    } = &self.control
                    else {
                        unreachable!();
                    };
                    if pkt.room_id != *expected_room_id || pkt.session_epoch == 0 {
                        return Err(format!(
                            "invalid pending WorldState scope ({}/{}) expected room {expected_room_id} and positive epoch",
                            pkt.room_id, pkt.session_epoch
                        ));
                    }
                    if pkt.ack_movement_sequence_id != 0 {
                        return Err(format!(
                            "non-zero ack_movement_sequence_id ({}) on pending WorldState",
                            pkt.ack_movement_sequence_id
                        ));
                    }
                    let scope = (pkt.room_id, pkt.session_epoch);
                    match provisional_scope {
                        None => {
                            *provisional_scope = Some(scope);
                            *provisional_snapshot_count = 1;
                        }
                        Some(existing) if *existing == scope => {
                            *provisional_snapshot_count += 1;
                        }
                        Some(existing) => {
                            return Err(format!(
                                "divergent pending WorldState scope ({}/{}) conflicts with provisional ({}/{})",
                                scope.0, scope.1, existing.0, existing.1
                            ));
                        }
                    }
                    self.accepted_periodic_count += 1;
                    Ok(())
                }
                Some(AliasJoinPhase::Confirmed {
                    room_id,
                    session_epoch,
                    ..
                }) => {
                    if (pkt.room_id, pkt.session_epoch) != (*room_id, *session_epoch) {
                        return Err(format!(
                            "unexpected post-confirm WorldState scope ({}/{}) expected ({room_id}/{session_epoch})",
                            pkt.room_id, pkt.session_epoch
                        ));
                    }
                    self.accepted_periodic_count += 1;
                    Ok(())
                }
                None => {
                    if self.allowed_session_scope != Some((pkt.room_id, pkt.session_epoch)) {
                        return Err(format!(
                            "unexpected WorldState scope ({}/{}) expected {:?}",
                            pkt.room_id, pkt.session_epoch, self.allowed_session_scope
                        ));
                    }
                    self.accepted_periodic_count += 1;
                    Ok(())
                }
            },
            server_packet::Payload::WorldStateFragment(_) => {
                if !self.allow_fragments {
                    return Err(format!(
                        "unexpected WorldStateFragment in scenario (scope {}/{})",
                        pkt.room_id, pkt.session_epoch
                    ));
                }
                if self.allowed_session_scope != Some((pkt.room_id, pkt.session_epoch)) {
                    return Err(format!(
                        "unexpected WorldStateFragment scope ({}/{}) expected {:?}",
                        pkt.room_id, pkt.session_epoch, self.allowed_session_scope
                    ));
                }
                self.accepted_periodic_count += 1;
                Ok(())
            }
            server_packet::Payload::ObstacleSync(_) => {
                if !self.allow_obstacle_sync {
                    return Err(format!(
                        "unexpected ObstacleSync in scenario (scope {}/{})",
                        pkt.room_id, pkt.session_epoch
                    ));
                }
                if self.allowed_session_scope != Some((pkt.room_id, pkt.session_epoch)) {
                    return Err(format!(
                        "unexpected ObstacleSync scope ({}/{}) expected {:?}",
                        pkt.room_id, pkt.session_epoch, self.allowed_session_scope
                    ));
                }
                if pkt.ack_movement_sequence_id != 0 {
                    return Err(format!(
                        "non-zero ack_movement_sequence_id ({}) on ObstacleSync",
                        pkt.ack_movement_sequence_id
                    ));
                }
                self.accepted_periodic_count += 1;
                Ok(())
            }
            server_packet::Payload::Pong(pong) => match &self.control {
                ExpectedPositiveControl::JoinSuccess { .. } => Err(format!(
                    "unexpected Pong (seq={}) while expecting JoinSuccess control",
                    pong.client_sequence_id
                )),
                ExpectedPositiveControl::Pong {
                    expected_seq,
                    room_id,
                    session_epoch,
                    forbidden_seqs,
                } => {
                    if forbidden_seqs.contains(&pong.client_sequence_id)
                        || forbidden_seqs.contains(&pkt.sequence_id)
                    {
                        return Err(format!(
                            "forbidden Pong observed (outer_seq={}, client_sequence_id={}, scope={}/{})",
                            pkt.sequence_id,
                            pong.client_sequence_id,
                            pkt.room_id,
                            pkt.session_epoch
                        ));
                    }
                    if pong.client_sequence_id != *expected_seq || pkt.sequence_id != *expected_seq
                    {
                        return Err(format!(
                            "unexpected Pong sequence (outer_seq={}, client_sequence_id={}, expected={expected_seq})",
                            pkt.sequence_id, pong.client_sequence_id
                        ));
                    }
                    if pkt.room_id != *room_id
                        || pkt.session_epoch != *session_epoch
                        || pkt.ack_movement_sequence_id != 0
                    {
                        return Err(format!(
                            "invalid Pong scope/ack (room={}, epoch={}, ack={}, expected={room_id}/{session_epoch}/0)",
                            pkt.room_id, pkt.session_epoch, pkt.ack_movement_sequence_id
                        ));
                    }
                    if self.first_control_at.is_none() {
                        self.first_control_at = Some(now);
                        self.control_packet = Some(pkt);
                    }
                    self.control_count += 1;
                    Ok(())
                }
            },
            server_packet::Payload::Response(resp) => match &self.control {
                ExpectedPositiveControl::Pong { .. } => Err(format!(
                    "forbidden ServerResponse observed (outer_seq={}, resp_seq={}, status='{}', scope={}/{})",
                    pkt.sequence_id, resp.sequence_id, resp.status, pkt.room_id, pkt.session_epoch
                )),
                ExpectedPositiveControl::JoinSuccess {
                    expected_seq,
                    expected_room_id,
                    forbidden_seqs,
                } => {
                    if forbidden_seqs.contains(&resp.sequence_id)
                        || forbidden_seqs.contains(&pkt.sequence_id)
                    {
                        return Err(format!(
                            "forbidden ServerResponse observed (outer_seq={}, resp_seq={}, status='{}', scope={}/{})",
                            pkt.sequence_id,
                            resp.sequence_id,
                            resp.status,
                            pkt.room_id,
                            pkt.session_epoch
                        ));
                    }
                    if resp.sequence_id != *expected_seq || pkt.sequence_id != *expected_seq {
                        return Err(format!(
                            "unexpected ServerResponse sequence (outer_seq={}, resp_seq={}, expected={expected_seq}, status='{}')",
                            pkt.sequence_id, resp.sequence_id, resp.status
                        ));
                    }
                    if matches!(self.alias_phase, Some(AliasJoinPhase::BeforeValidJoinSent)) {
                        return Err(format!(
                            "premature ServerResponse (seq={}, status='{}') before valid join was sent",
                            resp.sequence_id, resp.status
                        ));
                    }
                    if pkt.ack_movement_sequence_id != 0
                        || resp.status != "joined"
                        || pkt.room_id != *expected_room_id
                        || resp.room_id != *expected_room_id
                        || pkt.session_epoch != resp.session_epoch
                        || resp.session_epoch == 0
                        || resp.entity_id == 0
                        || resp.session_token.is_empty()
                    {
                        return Err(format!(
                            "invalid JoinSuccess positive control (status='{}', outer_scope={}/{}, inner_scope={}/{}, ack={}, entity_id={}, has_token={})",
                            resp.status,
                            pkt.room_id,
                            pkt.session_epoch,
                            resp.room_id,
                            resp.session_epoch,
                            pkt.ack_movement_sequence_id,
                            resp.entity_id,
                            !resp.session_token.is_empty()
                        ));
                    }
                    match self.alias_phase {
                        Some(AliasJoinPhase::AwaitingConfirmation {
                            provisional_scope, ..
                        }) => {
                            if let Some(prov) = provisional_scope
                                && prov != (resp.room_id, resp.session_epoch)
                            {
                                return Err(format!(
                                    "JoinSuccess scope ({}/{}) conflicts with provisional WorldState scope ({}/{})",
                                    resp.room_id, resp.session_epoch, prov.0, prov.1
                                ));
                            }
                            self.alias_phase = Some(AliasJoinPhase::Confirmed {
                                room_id: resp.room_id,
                                session_epoch: resp.session_epoch,
                                entity_id: resp.entity_id,
                            });
                            self.first_control_at = Some(now);
                            self.allowed_session_scope = Some((resp.room_id, resp.session_epoch));
                            self.control_packet = Some(pkt);
                            self.control_count += 1;
                            Ok(())
                        }
                        Some(AliasJoinPhase::Confirmed {
                            room_id,
                            session_epoch,
                            entity_id,
                        }) => {
                            let orig_token_matches = self
                                .control_packet
                                .as_ref()
                                .and_then(|p| match p.payload.as_ref() {
                                    Some(server_packet::Payload::Response(orig)) => {
                                        Some(orig.session_token == resp.session_token)
                                    }
                                    _ => None,
                                })
                                .unwrap_or(false);
                            if (resp.room_id, resp.session_epoch) != (room_id, session_epoch) {
                                return Err(format!(
                                    "conflicting duplicate JoinSuccess scope ({}/{}) expected ({room_id}/{session_epoch})",
                                    resp.room_id, resp.session_epoch
                                ));
                            }
                            if resp.entity_id != entity_id {
                                return Err(format!(
                                    "conflicting duplicate JoinSuccess entity_id ({}) expected ({entity_id})",
                                    resp.entity_id
                                ));
                            }
                            if !orig_token_matches {
                                return Err(
                                    "conflicting duplicate JoinSuccess session_token mismatch (redacted)"
                                        .to_string(),
                                );
                            }
                            self.control_count += 1;
                            Ok(())
                        }
                        Some(AliasJoinPhase::BeforeValidJoinSent) | None => unreachable!(),
                    }
                }
            },
        }
    }

    fn finish(self) -> Result<ServerPacket, String> {
        self.control_packet
            .ok_or_else(|| "missing required positive control within observation window".to_string())
    }
}

fn observe_udp_until_metric<F>(
    sock: &UdpSocket,
    classifier: &mut SilentDropClassifier,
    metric_ready: F,
    metric_name: &str,
) -> Result<(), String>
where
    F: Fn() -> bool,
{
    loop {
        let now = Instant::now();
        let deadline = classifier.current_deadline();
        if metric_ready() {
            return Ok(());
        }
        if now >= deadline {
            return Err(format!(
                "timed out waiting for metric '{metric_name}' while observing silent drop"
            ));
        }
        let step = deadline.saturating_duration_since(now).min(Duration::from_millis(20));
        match recv_server_packet_checked(sock, step) {
            UdpReadOutcome::Packet { src, packet } => {
                classifier.classify_datagram(Instant::now(), src, packet)?;
            }
            UdpReadOutcome::TimedOut => {}
            UdpReadOutcome::DecodeError { src, err } => {
                return Err(format!("malformed datagram from {src}: {err}"));
            }
            UdpReadOutcome::IoError(err) => {
                return Err(format!("UDP read error: {err}"));
            }
        }
    }
}

fn observe_udp_silent_drop_with_metric<F>(
    sock: &UdpSocket,
    mut classifier: SilentDropClassifier,
    metric_ready: Option<(F, &str)>,
) -> Result<ServerPacket, String>
where
    F: Fn() -> bool,
{
    loop {
        let now = Instant::now();
        let deadline = classifier.current_deadline();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let step = if metric_ready.as_ref().is_some_and(|(f, _)| !f()) {
            remaining.min(Duration::from_millis(20))
        } else {
            remaining
        };
        match recv_server_packet_checked(sock, step) {
            UdpReadOutcome::Packet { src, packet } => {
                classifier.classify_datagram(Instant::now(), src, packet)?;
            }
            UdpReadOutcome::TimedOut => {}
            UdpReadOutcome::DecodeError { src, err } => {
                return Err(format!("malformed datagram from {src}: {err}"));
            }
            UdpReadOutcome::IoError(err) => {
                return Err(format!("UDP read error: {err}"));
            }
        }
    }
    if let Some((ready, name)) = metric_ready
        && !ready()
    {
        return Err(format!(
            "demux metric '{name}' did not increment within observation window"
        ));
    }
    classifier.finish()
}

fn observe_udp_silent_drop(
    sock: &UdpSocket,
    classifier: SilentDropClassifier,
) -> Result<ServerPacket, String> {
    observe_udp_silent_drop_with_metric::<fn() -> bool>(sock, classifier, None)
}

#[test]
fn test_b2_01_s4_server_response_scope_matrix_and_silent_drops() {
    use loci2d::network::packets::{CAP_DELTA_STATE, CAP_VERSIONED_OBSTACLES};

    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("s4_scope.lua");
    std::fs::write(
        &script_path,
        r#"
        function on_move_intent(entity_id, dx, dy)
            if Loci.get_global("reject_move") == "true" then
                return false, "move_blocked"
            end
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
            return true
        end
        function on_action(entity_id, ability_id, dx, dy)
            if ability_id == 99 then
                Loci.Commands.set_global("huge_state", string.rep("z", 75000))
                return true
            end
            return true
        end
    "#,
    )
    .unwrap();
    let fatal_script = dir.path().join("s4_fatal.lua");
    std::fs::write(
        &fatal_script,
        r#"
        local joined = false
        local countdown = 0
        function on_player_join(entity_id)
            joined = true
            return true
        end
        function on_tick(t)
            if joined then
                countdown = countdown + 1
                if countdown >= 2 then
                    error("s4_fatal_boom")
                end
            end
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
            default_max_players: 2,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Silence: alias 0 without default room drops silently and increments unknown_room_dropped;
    // keep the SAME collector open across room creation and the subsequent valid Join 10.
    let c1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c3 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let before_alias_drop = mgr.edge_metrics_snapshot().unknown_room_dropped;
    let mut alias_collector = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::JoinSuccess {
            expected_seq: 10,
            expected_room_id: 7,
            forbidden_seqs: vec![1],
        },
        None,
        false,
        false,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(180),
            hard_timeout: Duration::from_millis(2500),
        },
    );
    c1.send_to(
        &encode_game_packet(1, 0, 0, join_intent("NoDefault", "", 0, "")),
        server_addr,
    )
    .unwrap();
    observe_udp_until_metric(
        &c1,
        &mut alias_collector,
        || mgr.edge_metrics_snapshot().unknown_room_dropped > before_alias_drop,
        "unknown_room_dropped (alias 0 without default)",
    )
    .expect("alias 0 drop before creating room");

    // Create default room 7 with invite and capacity 2.
    mgr.create_room(RoomCreateSpec {
        explicit_room_id: Some(7),
        map_name: "s4_room".into(),
        script_path: Some(script_path.to_str().unwrap().to_string()),
        access_token: Some("synthetic_s4_invite".into()),
        max_players: Some(2),
        set_default: true,
        tick_rate: Some(60),
        ..Default::default()
    })
    .unwrap();

    // 2. Success via alias 0 resolves to room_id=7 inside the SAME collector.
    c1.send_to(
        &encode_game_packet(10, 0, 0, join_intent("C1", "", 0, "synthetic_s4_invite")),
        server_addr,
    )
    .unwrap();
    alias_collector.mark_valid_join_sent();
    let r1_pkt = observe_udp_silent_drop(&c1, alias_collector)
        .expect("c1 join 10 positive control after silent alias 0 drop");
    let (eid1, ep1, tok1) = match r1_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            assert_eq!(r.sequence_id, 10);
            assert_eq!(r1_pkt.room_id, 7);
            assert_eq!(b2_01_validate_response_scope(&r1_pkt, 7, r.session_epoch, true), Ok(()));
            (r.entity_id, r.session_epoch, r.session_token.clone())
        }
        _ => panic!("expected c1 response"),
    };

    // 3. Invalid invite on explicit room 7 -> Unbound (0/0), entity_id=0, empty token; then retry succeeds.
    c2.send_to(
        &encode_game_packet(200, 7, 0, join_intent("C2", "", CAP_DELTA_STATE | CAP_VERSIONED_OBSTACLES, "wrong")),
        server_addr,
    )
    .unwrap();
    let bad_inv_pkt = wait_for_response(&c2, Duration::from_secs(2)).expect("bad invite rej");
    assert_eq!(b2_01_validate_response_scope(&bad_inv_pkt, 0, 0, false), Ok(()));
    assert_eq!(bad_inv_pkt.sequence_id, 200);

    c2.send_to(
        &encode_game_packet(
            201,
            7,
            0,
            join_intent(
                "C2",
                "",
                CAP_DELTA_STATE | CAP_VERSIONED_OBSTACLES,
                "synthetic_s4_invite",
            ),
        ),
        server_addr,
    )
    .unwrap();
    let r2_pkt = wait_for_response(&c2, Duration::from_secs(2)).expect("c2 join explicit");
    let (eid2, ep2) = match r2_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(r.status, "joined");
            assert_eq!(r.sequence_id, 201);
            assert_eq!(b2_01_validate_response_scope(&r2_pkt, 7, r.session_epoch, true), Ok(()));
            (r.entity_id, r.session_epoch)
        }
        _ => panic!("expected c2 response"),
    };
    assert_ne!(eid1, eid2);

    // 4. Silence: unknown room 999 with single collector and positive Pong 301 control on c1.
    let before_unknown = mgr.edge_metrics_snapshot().unknown_room_dropped;
    let unknown_collector = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 301,
            room_id: 7,
            session_epoch: ep1,
            forbidden_seqs: vec![300],
        },
        Some((7, ep1)),
        false,
        false,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(180),
            hard_timeout: Duration::from_millis(2500),
        },
    );
    c1.send_to(
        &encode_game_packet(300, 999, 0, join_intent("Ghost", "", 0, "")),
        server_addr,
    )
    .unwrap();
    c1.send_to(&encode_game_packet(301, 7, ep1, ping_intent(0)), server_addr)
        .unwrap();
    let pong_ctrl = observe_udp_silent_drop_with_metric(
        &c1,
        unknown_collector,
        Some((
            || mgr.edge_metrics_snapshot().unknown_room_dropped > before_unknown,
            "unknown_room_dropped (room 999)",
        )),
    )
    .expect("unknown room 999 silent drop + Pong 301 positive control");
    assert_eq!(pong_ctrl.room_id, 7);
    assert_eq!(pong_ctrl.session_epoch, ep1);

    // 5. Silence: stale gameplay epoch (310) and zero epoch (311) on modern session with single collector.
    let stale_epoch = if ep2 == u32::MAX { 1 } else { ep2 + 1 };
    let epoch_collector = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 312,
            room_id: 7,
            session_epoch: ep2,
            forbidden_seqs: vec![310, 311],
        },
        Some((7, ep2)),
        true,
        true,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(180),
            hard_timeout: Duration::from_millis(2500),
        },
    );
    c2.send_to(&encode_game_packet(310, 7, stale_epoch, ping_intent(0)), server_addr)
        .unwrap();
    c2.send_to(&encode_game_packet(311, 7, 0, ping_intent(0)), server_addr)
        .unwrap();
    c2.send_to(&encode_game_packet(312, 7, ep2, ping_intent(0)), server_addr)
        .unwrap();
    let pong_c2 = observe_udp_silent_drop(&c2, epoch_collector)
        .expect("stale/zero epoch silent drop + Pong 312 positive control");
    assert_eq!(pong_c2.session_epoch, ep2);

    // 6. Full explicit room 7 -> Unbound (0/0), entity_id=0, empty token.
    c3.send_to(
        &encode_game_packet(400, 7, 0, join_intent("C3", "", 0, "synthetic_s4_invite")),
        server_addr,
    )
    .unwrap();
    let full_pkt = wait_for_response(&c3, Duration::from_secs(2)).expect("full room rej");
    assert_eq!(b2_01_validate_response_scope(&full_pkt, 0, 0, false), Ok(()));
    assert_eq!(full_pkt.sequence_id, 400);

    // 7. Rebind to occupied address (explicit room 7 and alias 0) -> Unbound (0/0), both sessions stay alive.
    for (seq, rid) in [(500, 7), (501, 0)] {
        c2.send_to(
            &encode_game_packet(seq, rid, 0, join_intent("C1", &tok1, 0, "")),
            server_addr,
        )
        .unwrap();
        let occ_pkt = wait_for_response(&c2, Duration::from_secs(2)).expect("occupied addr rej");
        assert_eq!(b2_01_validate_response_scope(&occ_pkt, 0, 0, false), Ok(()));
        assert_eq!(occ_pkt.sequence_id, seq);
    }
    c1.send_to(&encode_game_packet(510, 7, ep1, ping_intent(0)), server_addr)
        .unwrap();
    c2.send_to(&encode_game_packet(511, 7, ep2, ping_intent(0)), server_addr)
        .unwrap();
    let c1_alive = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 510,
            room_id: 7,
            session_epoch: ep1,
            forbidden_seqs: vec![],
        },
        Some((7, ep1)),
        false,
        false,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(50),
            hard_timeout: Duration::from_secs(2),
        },
    );
    let c2_alive = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 511,
            room_id: 7,
            session_epoch: ep2,
            forbidden_seqs: vec![],
        },
        Some((7, ep2)),
        true,
        true,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(50),
            hard_timeout: Duration::from_secs(2),
        },
    );
    assert!(observe_udp_silent_drop(&c1, c1_alive).is_ok());
    assert!(observe_udp_silent_drop(&c2, c2_alive).is_ok());

    // 8. Asynchronous oversized state error on room 7 -> SessionBound (7, ep2, seq=tick).
    c2.send_to(
        &encode_game_packet(
            600,
            7,
            ep2,
            ClientIntent {
                intent: Some(client_intent::Intent::Action(ActionIntent {
                    ability_id: 99,
                    target_direction: None,
                })),
            },
        ),
        server_addr,
    )
    .unwrap();
    let async_err = wait_for_response(&c2, Duration::from_secs(2)).expect("oversized state error");
    assert_eq!(b2_01_validate_response_scope(&async_err, 7, ep2, false), Ok(()));
    if let Some(server_packet::Payload::Response(r)) = async_err.payload.as_ref() {
        assert!(r.status.starts_with("error:"));
    }

    // 9. Negative controls: injected entity_id, token, mixed scope, and envelope mismatch MUST fail validator.
    let mut bad_id = occ_like_error_template(500);
    if let Some(server_packet::Payload::Response(ref mut r)) = bad_id.payload {
        r.entity_id = eid1;
    }
    assert!(b2_01_validate_response_scope(&bad_id, 0, 0, false).is_err());

    let mut bad_tok = occ_like_error_template(500);
    if let Some(server_packet::Payload::Response(ref mut r)) = bad_tok.payload {
        r.session_token = "synthetic_leaked".to_string();
    }
    assert!(b2_01_validate_response_scope(&bad_tok, 0, 0, false).is_err());

    let mut mixed_scope = occ_like_error_template(500);
    mixed_scope.room_id = 7;
    if let Some(server_packet::Payload::Response(ref mut r)) = mixed_scope.payload {
        r.room_id = 7;
    }
    assert!(b2_01_validate_response_scope(&mixed_scope, 7, 0, false).is_err());

    let mut mismatch = occ_like_error_template(500);
    mismatch.room_id = 7;
    assert!(b2_01_validate_response_scope(&mismatch, 0, 0, false).is_err());

    // 10. Fatal simulation disconnect on separate room 8 -> SessionBound (8, ep8), entity_id=0.
    mgr.create_room(RoomCreateSpec {
        explicit_room_id: Some(8),
        map_name: "s4_fatal".into(),
        script_path: Some(fatal_script.to_str().unwrap().to_string()),
        tick_rate: Some(60),
        ..Default::default()
    })
    .unwrap();
    let cf = UdpSocket::bind("127.0.0.1:0").unwrap();
    cf.send_to(
        &encode_game_packet(700, 8, 0, join_intent("FatalUser", "", 0, "")),
        server_addr,
    )
    .unwrap();
    let rf_pkt = wait_for_response(&cf, Duration::from_secs(2)).expect("cf join");
    let ep_f = match rf_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(b2_01_validate_response_scope(&rf_pkt, 8, r.session_epoch, true), Ok(()));
            r.session_epoch
        }
        _ => panic!("expected cf join response"),
    };
    let fatal_pkt = wait_for_response(&cf, Duration::from_secs(2)).expect("fatal disconnect");
    assert_eq!(b2_01_validate_response_scope(&fatal_pkt, 8, ep_f, false), Ok(()));
    if let Some(server_packet::Payload::Response(r)) = fatal_pkt.payload.as_ref() {
        assert_eq!(r.status, "Disconnect: Server Error");
    }

    mgr.shutdown_all();
}

fn occ_like_error_template(seq: u64) -> ServerPacket {
    ServerPacket {
        sequence_id: seq,
        ack_movement_sequence_id: 0,
        room_id: 0,
        session_epoch: 0,
        payload: Some(server_packet::Payload::Response(
            loci2d::network::packets::ServerResponse {
                sequence_id: seq,
                status: "rejected: occupied".to_string(),
                session_token: String::new(),
                room_id: 0,
                session_epoch: 0,
                entity_id: 0,
            },
        )),
    }
}

#[test]
fn test_b2_01_r01_silent_drop_classifier_matrix_and_live_negative_controls() {
    use loci2d::network::packets::{Pong, WorldState};

    let srv: SocketAddr = "127.0.0.1:49000".parse().unwrap();
    let other_srv: SocketAddr = "127.0.0.1:49001".parse().unwrap();
    let make_pong = |seq: u64, room_id: u64, epoch: u32| ServerPacket {
        sequence_id: seq,
        ack_movement_sequence_id: 0,
        room_id,
        session_epoch: epoch,
        payload: Some(server_packet::Payload::Pong(Pong {
            client_sequence_id: seq,
            client_timestamp: 0,
            server_tick: 1,
            server_hold_us: 10,
        })),
    };
    let make_ws = |tick: u64, room_id: u64, epoch: u32| ServerPacket {
        sequence_id: tick,
        ack_movement_sequence_id: 0,
        room_id,
        session_epoch: epoch,
        payload: Some(server_packet::Payload::WorldState(WorldState {
            tick,
            ..Default::default()
        })),
    };
    let make_cls = |start: Instant| {
        SilentDropClassifier::new(
            srv,
            ExpectedPositiveControl::Pong {
                expected_seq: 312,
                room_id: 7,
                session_epoch: 42,
                forbidden_seqs: vec![310, 311],
            },
            Some((7, 42)),
            false,
            false,
            SilentDropWindow {
                start,
                control_timeout: Duration::from_secs(2),
                post_control_tail: Duration::from_millis(180),
                hard_timeout: Duration::from_millis(2500),
            },
        )
    };
    let run_seq = |items: Vec<(Duration, SocketAddr, ServerPacket)>| -> Result<ServerPacket, String> {
        let t0 = Instant::now();
        let mut cls = make_cls(t0);
        for (offset, src, pkt) in items {
            cls.classify_datagram(t0 + offset, src, pkt)?;
        }
        cls.finish()
    };

    // 1. [312] -> accept
    assert!(run_seq(vec![(Duration::from_millis(10), srv, make_pong(312, 7, 42))]).is_ok());

    // 2. [310, 311, 312] -> reject at 310
    let err = run_seq(vec![
        (Duration::from_millis(10), srv, make_pong(310, 7, 42)),
        (Duration::from_millis(20), srv, make_pong(311, 7, 42)),
        (Duration::from_millis(30), srv, make_pong(312, 7, 42)),
    ])
    .unwrap_err();
    assert!(err.contains("310"), "expected 310 in error: {err}");

    // 3. [312, 310, 311] -> reject at 310 even after positive control
    let err = run_seq(vec![
        (Duration::from_millis(10), srv, make_pong(312, 7, 42)),
        (Duration::from_millis(20), srv, make_pong(310, 7, 42)),
        (Duration::from_millis(30), srv, make_pong(311, 7, 42)),
    ])
    .unwrap_err();
    assert!(err.contains("310"), "expected 310 in error: {err}");

    // 4. [311, 312, 310] -> reject at 311
    let err = run_seq(vec![
        (Duration::from_millis(10), srv, make_pong(311, 7, 42)),
        (Duration::from_millis(20), srv, make_pong(312, 7, 42)),
        (Duration::from_millis(30), srv, make_pong(310, 7, 42)),
    ])
    .unwrap_err();
    assert!(err.contains("311"), "expected 311 in error: {err}");

    // 5. [312, 312] -> accept valid duplicate WITHOUT extending deadline
    {
        let t0 = Instant::now();
        let mut cls = make_cls(t0);
        cls.classify_datagram(t0 + Duration::from_millis(10), srv, make_pong(312, 7, 42))
            .unwrap();
        let deadline_after_first = cls.current_deadline();
        cls.classify_datagram(t0 + Duration::from_millis(120), srv, make_pong(312, 7, 42))
            .unwrap();
        assert_eq!(cls.current_deadline(), deadline_after_first);
        assert!(cls.finish().is_ok());
    }

    // 6. [snapshot(tick=310), 312, snapshot(tick=312)] -> accept periodic snapshots without extending deadline
    {
        let t0 = Instant::now();
        let mut cls = make_cls(t0);
        cls.classify_datagram(t0 + Duration::from_millis(5), srv, make_ws(310, 7, 42))
            .unwrap();
        cls.classify_datagram(t0 + Duration::from_millis(10), srv, make_pong(312, 7, 42))
            .unwrap();
        let deadline_after_ctrl = cls.current_deadline();
        cls.classify_datagram(t0 + Duration::from_millis(150), srv, make_ws(312, 7, 42))
            .unwrap();
        assert_eq!(cls.current_deadline(), deadline_after_ctrl);
        assert_eq!(cls.accepted_periodic_count, 2);
        assert!(cls.finish().is_ok());
    }

    // 7. [rejected: 310, 312] -> reject unexpected ServerResponse
    let err = run_seq(vec![
        (Duration::from_millis(10), srv, occ_like_error_template(310)),
        (Duration::from_millis(20), srv, make_pong(312, 7, 42)),
    ])
    .unwrap_err();
    assert!(err.contains("ServerResponse") && err.contains("310"), "unexpected error: {err}");

    // 8. [312 with wrong epoch] -> reject invalid scope
    let err = run_seq(vec![(Duration::from_millis(10), srv, make_pong(312, 7, 99))]).unwrap_err();
    assert!(err.contains("scope") || err.contains("epoch"), "unexpected error: {err}");

    // 9. [] -> reject missing positive control
    let err = run_seq(vec![]).unwrap_err();
    assert!(err.contains("missing required positive control"), "unexpected error: {err}");

    // Extra integrity checks: wrong sender, invalid snapshot scope, missing payload.
    assert!(run_seq(vec![(Duration::from_millis(5), other_srv, make_pong(312, 7, 42))]).is_err());
    assert!(run_seq(vec![(Duration::from_millis(5), srv, make_ws(1, 7, 99))]).is_err());
    assert!(
        run_seq(vec![(
            Duration::from_millis(5),
            srv,
            ServerPacket {
                sequence_id: 1,
                ack_movement_sequence_id: 0,
                room_id: 7,
                session_epoch: 42,
                payload: None,
            },
        )])
        .is_err()
    );

    // Live UDP negative controls against RoomManager reproducing the original false positives.
    let dir = tempfile::tempdir().unwrap();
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
    mgr.create_room(RoomCreateSpec {
        explicit_room_id: Some(7),
        map_name: "r01_neg".into(),
        access_token: Some("synthetic_r01_invite".into()),
        set_default: true,
        tick_rate: Some(60),
        ..Default::default()
    })
    .unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .send_to(
            &encode_game_packet(1, 7, 0, join_intent("Neg", "", 0, "synthetic_r01_invite")),
            server_addr,
        )
        .unwrap();
    let join_pkt = wait_for_response(&client, Duration::from_secs(2)).expect("neg join");
    let ep = match join_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => r.session_epoch,
        _ => panic!("expected join response"),
    };

    // Live negative control A: send forbidden pings 310 & 311 with VALID epoch before 312.
    let neg_epoch_cls = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 312,
            room_id: 7,
            session_epoch: ep,
            forbidden_seqs: vec![310, 311],
        },
        Some((7, ep)),
        false,
        false,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(180),
            hard_timeout: Duration::from_millis(2500),
        },
    );
    client
        .send_to(&encode_game_packet(310, 7, ep, ping_intent(0)), server_addr)
        .unwrap();
    client
        .send_to(&encode_game_packet(311, 7, ep, ping_intent(0)), server_addr)
        .unwrap();
    client
        .send_to(&encode_game_packet(312, 7, ep, ping_intent(0)), server_addr)
        .unwrap();
    let neg_epoch_err = observe_udp_silent_drop(&client, neg_epoch_cls)
        .expect_err("live negative control must catch forbidden valid-epoch Pong 310/311");
    assert!(
        neg_epoch_err.contains("forbidden Pong")
            && (neg_epoch_err.contains("310") || neg_epoch_err.contains("311")),
        "unexpected live negative control error: {neg_epoch_err}"
    );
    eprintln!("[R-01 negative control A observed] {neg_epoch_err}");

    // Live negative control B: send join 300 to EXISTING room 7 (wrong invite -> rejected:) before Pong 301.
    let client2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    client2
        .send_to(
            &encode_game_packet(2, 7, 0, join_intent("Neg2", "", 0, "synthetic_r01_invite")),
            server_addr,
        )
        .unwrap();
    let j2 = wait_for_response(&client2, Duration::from_secs(2)).expect("neg2 join");
    let ep2 = match j2.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => r.session_epoch,
        _ => panic!("expected join2 response"),
    };
    let neg_resp_cls = SilentDropClassifier::new(
        server_addr,
        ExpectedPositiveControl::Pong {
            expected_seq: 301,
            room_id: 7,
            session_epoch: ep2,
            forbidden_seqs: vec![300],
        },
        Some((7, ep2)),
        false,
        false,
        SilentDropWindow {
            start: Instant::now(),
            control_timeout: Duration::from_secs(2),
            post_control_tail: Duration::from_millis(180),
            hard_timeout: Duration::from_millis(2500),
        },
    );
    client2
        .send_to(
            &encode_game_packet(300, 7, 0, join_intent("BadJoin", "", 0, "wrong")),
            server_addr,
        )
        .unwrap();
    client2
        .send_to(&encode_game_packet(301, 7, ep2, ping_intent(0)), server_addr)
        .unwrap();
    let neg_resp_err = observe_udp_silent_drop(&client2, neg_resp_cls)
        .expect_err("live negative control must catch forbidden ServerResponse 300");
    assert!(
        neg_resp_err.contains("forbidden ServerResponse") && neg_resp_err.contains("300"),
        "unexpected live negative control error: {neg_resp_err}"
    );
    eprintln!("[R-01 negative control B observed] {neg_resp_err}");

    mgr.shutdown_all();
}

#[test]
fn test_b2_01_s6_credentials_hygiene_redaction_replay_strip_and_success_only_token() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("s6_script.lua");
    std::fs::write(
        &script_path,
        r#"
        function on_move_intent(entity_id, dx, dy)
            return false, "denied"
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
            default_max_players: 2,
            ..Default::default()
        },
    )
    .unwrap();

    let invite = "synthetic_s6_invite_code";
    let room = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: "s6_room".into(),
            script_path: Some(script_path.to_str().unwrap().to_string()),
            access_token: Some(invite.into()),
            max_players: Some(2),
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();

    let c1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c3 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut issued_tokens: Vec<String> = Vec::new();

    // Invalid invite -> no token, entity_id=0.
    c1.send_to(
        &encode_game_packet(1, 1, 0, join_intent("Bad", "", 0, "wrong_synthetic")),
        server_addr,
    )
    .unwrap();
    let bad_pkt = wait_for_response(&c1, Duration::from_secs(2)).unwrap();
    assert_eq!(b2_01_validate_response_scope(&bad_pkt, 0, 0, false), Ok(()));

    // Valid joins -> non-empty token and positive entity_id.
    c1.send_to(
        &encode_game_packet(2, 1, 0, join_intent("S6A", "", 0, invite)),
        server_addr,
    )
    .unwrap();
    let r1 = wait_for_response(&c1, Duration::from_secs(2)).unwrap();
    let (tok1, ep1) = match r1.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(b2_01_validate_response_scope(&r1, 1, r.session_epoch, true), Ok(()));
            (r.session_token.clone(), r.session_epoch)
        }
        _ => panic!("expected response"),
    };
    issued_tokens.push(tok1.clone());

    c2.send_to(
        &encode_game_packet(3, 1, 0, join_intent("S6B", "", 0, invite)),
        server_addr,
    )
    .unwrap();
    let r2 = wait_for_response(&c2, Duration::from_secs(2)).unwrap();
    let tok2 = match r2.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            assert_eq!(b2_01_validate_response_scope(&r2, 1, r.session_epoch, true), Ok(()));
            r.session_token.clone()
        }
        _ => panic!("expected response"),
    };
    issued_tokens.push(tok2);

    // Full room -> no token, entity_id=0.
    c3.send_to(
        &encode_game_packet(4, 1, 0, join_intent("S6C", "", 0, invite)),
        server_addr,
    )
    .unwrap();
    let full = wait_for_response(&c3, Duration::from_secs(2)).unwrap();
    assert_eq!(b2_01_validate_response_scope(&full, 0, 0, false), Ok(()));

    // Occupied address -> no token, entity_id=0.
    c2.send_to(
        &encode_game_packet(5, 1, 0, join_intent("S6A", &tok1, 0, "")),
        server_addr,
    )
    .unwrap();
    let occ = wait_for_response(&c2, Duration::from_secs(2)).unwrap();
    assert_eq!(b2_01_validate_response_scope(&occ, 0, 0, false), Ok(()));

    // Lua rejected move -> no token, entity_id=0.
    c1.send_to(&encode_game_packet(6, 1, ep1, move_intent(1.0, 0.0)), server_addr)
        .unwrap();
    let rej_move = wait_for_response(&c1, Duration::from_secs(2)).unwrap();
    assert_eq!(b2_01_validate_response_scope(&rej_move, 1, ep1, false), Ok(()));

    let _ = mgr.destroy_room(1).unwrap();

    // Console output must never expose invite or issued session tokens.
    let mut inspect = Vec::new();
    execute_console_line(&mgr, "rooms --history", true, &mut inspect);
    execute_console_line(&mgr, "metrics 1", true, &mut inspect);
    let inspect_text = String::from_utf8(inspect).unwrap();
    assert!(!inspect_text.contains(invite), "invite leaked in console output");
    for tok in &issued_tokens {
        assert!(!inspect_text.contains(tok), "session token leaked in console output");
    }

    // Recorded replay bytes must never contain invite or issued session tokens.
    let replay_bytes = std::fs::read(room.replay_path.as_ref().unwrap()).unwrap();
    assert!(
        !replay_bytes
            .windows(invite.len())
            .any(|w| w == invite.as_bytes()),
        "invite leaked in replay bytes"
    );
    for tok in &issued_tokens {
        assert!(
            !replay_bytes.windows(tok.len()).any(|w| w == tok.as_bytes()),
            "session token leaked in replay bytes"
        );
    }

    mgr.shutdown_all();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum S8WanStatePolicy {
    DeltaFrom(u64),
    KeyframesOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum S8ValidationViolation {
    WanScopeMismatch {
        room_id: u64,
        session_epoch: u32,
    },
    LegacyScopeMismatch {
        room_id: u64,
        session_epoch: u32,
    },
    WanSwappedMovementAck {
        ack: u64,
    },
    LegacySwappedMovementAck {
        ack: u64,
    },
    ForbiddenWanDelta {
        tick: u64,
        baseline_tick: u64,
    },
    WanDeltaBaselineMismatch {
        got: u64,
        expected: u64,
    },
    WanDeltaTickNotAfterBaseline {
        tick: u64,
        baseline: u64,
    },
    WanDeltaEmbeddedObstacles {
        count: usize,
    },
    WanKeyframeEmbeddedObstacles {
        count: usize,
    },
    WanObstaclesVersionMismatch {
        got: u32,
        expected: u32,
    },
    WanEntityCountMismatch {
        count: usize,
    },
    WanDeltaUnexpectedName {
        entity_id: u64,
    },
    WanKeyframeNameMismatch,
    WanMissingEntity {
        entity_id: u64,
    },
    LegacyReceivedDelta {
        is_delta: bool,
        baseline_tick: u64,
    },
    LegacyMissingObstacle,
    LegacyObstaclesVersionMismatch {
        got: u32,
        expected: u32,
    },
    LegacyEntityCountMismatch {
        count: usize,
    },
    LegacyNameMismatch,
    LegacyMissingEntity {
        entity_id: u64,
    },
    IncompatibleWanDisplacement {
        entity_id: u64,
        dx: i32,
        dy: i32,
    },
    IncompatibleLegacyDisplacement {
        entity_id: u64,
        dx: i32,
        dy: i32,
    },
    MissingPosition {
        label: &'static str,
        entity_id: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum S8PendingReason {
    EmptyBoth,
    EmptyWan {
        leg_valid_seen: usize,
    },
    EmptyLegacy {
        wan_valid_seen: usize,
    },
    MissingPostMoveWan {
        wan_world_states_seen: usize,
        leg_valid_seen: usize,
    },
    MissingPostMoveLegacy {
        wan_valid_seen: usize,
        leg_world_states_seen: usize,
    },
    MissingRequiredWanDelta {
        wan_valid_keyframes_seen: usize,
        leg_valid_seen: usize,
    },
    LegacyTickBeforeWan {
        min_wan_tick: u64,
        max_leg_tick: u64,
    },
}

#[derive(Debug, Clone)]
struct S8ValidatedPair {
    wan_tick: u64,
    leg_tick: u64,
    same_tick: bool,
    wan_policy: S8WanStatePolicy,
    wan_packet: ServerPacket,
    leg_packet: ServerPacket,
    wan_valid_seen: usize,
    leg_valid_seen: usize,
}

#[derive(Debug, Clone)]
enum S8ValidationStatus {
    Pending(S8PendingReason),
    Validated(Box<S8ValidatedPair>),
    Violation(S8ValidationViolation),
}

#[derive(Debug, Clone, Copy)]
struct S8ObservationWindow {
    hard_timeout: Duration,
    post_pair_tail: Option<Duration>,
}

#[derive(Debug, Clone)]
struct S8ScenarioConfig {
    wan_caps: u32,
    confirm_positive_ack: bool,
    expect_delta: bool,
    window: S8ObservationWindow,
    verify_replay: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum S8ScenarioError {
    Violation(S8ValidationViolation),
    Pending(S8PendingReason),
    InsufficientTailTime {
        tail_required: Duration,
        remaining_before_hard_deadline: Duration,
    },
    StorageLimitExceeded {
        wan_count: usize,
        leg_count: usize,
        limit: usize,
    },
    TransportOrSetup(String),
}

#[derive(Debug, Clone)]
struct S8PostMoveExpect {
    room_id: u64,
    wan_eid: u64,
    leg_eid: u64,
    wan_ep: u32,
    leg_ep: u32,
    k_observed: u64,
    wan_policy: S8WanStatePolicy,
    obs_version: u32,
    init_positions: std::collections::BTreeMap<u64, (i32, i32)>,
}

#[derive(Debug, Clone)]
struct S8RunCapture {
    expect: S8PostMoveExpect,
    wan_caps: u32,
    wan_ack_sent: u64,
    validated: S8ValidatedPair,
    all_wan_packets: Vec<ServerPacket>,
    all_leg_packets: Vec<ServerPacket>,
    window_elapsed: Duration,
    tail_observed: Option<Duration>,
}

fn s8_check_displacements(
    entities: &[loci2d::network::packets::EntityState],
    expect: &S8PostMoveExpect,
    label: &'static str,
) -> Result<bool, S8ValidationViolation> {
    let e_wan = entities
        .iter()
        .find(|e| e.id == expect.wan_eid)
        .ok_or(if label == "WAN" {
            S8ValidationViolation::WanMissingEntity {
                entity_id: expect.wan_eid,
            }
        } else {
            S8ValidationViolation::LegacyMissingEntity {
                entity_id: expect.wan_eid,
            }
        })?;
    let e_leg = entities
        .iter()
        .find(|e| e.id == expect.leg_eid)
        .ok_or(if label == "WAN" {
            S8ValidationViolation::WanMissingEntity {
                entity_id: expect.leg_eid,
            }
        } else {
            S8ValidationViolation::LegacyMissingEntity {
                entity_id: expect.leg_eid,
            }
        })?;
    let p_wan = e_wan
        .position
        .as_ref()
        .ok_or(S8ValidationViolation::MissingPosition {
            label,
            entity_id: expect.wan_eid,
        })?;
    let p_leg = e_leg
        .position
        .as_ref()
        .ok_or(S8ValidationViolation::MissingPosition {
            label,
            entity_id: expect.leg_eid,
        })?;
    let b_wan = expect.init_positions[&expect.wan_eid];
    let b_leg = expect.init_positions[&expect.leg_eid];
    let wan_dx = p_wan.x_bits - b_wan.0;
    let wan_dy = p_wan.y_bits - b_wan.1;
    let leg_dx = p_leg.x_bits - b_leg.0;
    let leg_dy = p_leg.y_bits - b_leg.1;

    // Any axis swap or cross-player displacement mismatch fails immediately.
    if wan_dx < 0 || wan_dy != 0 {
        return Err(S8ValidationViolation::IncompatibleWanDisplacement {
            entity_id: expect.wan_eid,
            dx: wan_dx,
            dy: wan_dy,
        });
    }
    if leg_dx != 0 || leg_dy < 0 {
        return Err(S8ValidationViolation::IncompatibleLegacyDisplacement {
            entity_id: expect.leg_eid,
            dx: leg_dx,
            dy: leg_dy,
        });
    }
    Ok(wan_dx > 0 && leg_dy > 0)
}

#[derive(Debug)]
struct S8SessionPairValidator {
    expect: S8PostMoveExpect,
    first_violation: Option<S8ValidationViolation>,
    wan_world_states_seen: usize,
    leg_world_states_seen: usize,
    wan_valid_keyframes_seen: usize,
    valid_wan_by_tick: std::collections::BTreeMap<u64, ServerPacket>,
    valid_leg_by_tick: std::collections::BTreeMap<u64, ServerPacket>,
}

impl S8SessionPairValidator {
    fn new(expect: S8PostMoveExpect) -> Self {
        Self {
            expect,
            first_violation: None,
            wan_world_states_seen: 0,
            leg_world_states_seen: 0,
            wan_valid_keyframes_seen: 0,
            valid_wan_by_tick: std::collections::BTreeMap::new(),
            valid_leg_by_tick: std::collections::BTreeMap::new(),
        }
    }

    fn record_violation(&mut self, v: S8ValidationViolation) {
        if self.first_violation.is_none() {
            self.first_violation = Some(v);
        }
    }

    fn observe_wan(&mut self, pkt: &ServerPacket) {
        if self.first_violation.is_some() {
            return;
        }
        if pkt.room_id != self.expect.room_id || pkt.session_epoch != self.expect.wan_ep {
            self.record_violation(S8ValidationViolation::WanScopeMismatch {
                room_id: pkt.room_id,
                session_epoch: pkt.session_epoch,
            });
            return;
        }
        let Some(server_packet::Payload::WorldState(ws)) = pkt.payload.as_ref() else {
            return;
        };
        self.wan_world_states_seen += 1;
        if pkt.ack_movement_sequence_id == 11 {
            self.record_violation(S8ValidationViolation::WanSwappedMovementAck { ack: 11 });
            return;
        }

        // In KeyframesOnly, ANY delta or non-zero baseline is forbidden regardless of ACK or tick.
        if matches!(self.expect.wan_policy, S8WanStatePolicy::KeyframesOnly)
            && (ws.is_delta || ws.baseline_tick != 0)
        {
            self.record_violation(S8ValidationViolation::ForbiddenWanDelta {
                tick: ws.tick,
                baseline_tick: ws.baseline_tick,
            });
            return;
        }

        if ws.is_delta {
            let S8WanStatePolicy::DeltaFrom(expected_k) = self.expect.wan_policy else {
                unreachable!();
            };
            if ws.baseline_tick != expected_k {
                self.record_violation(S8ValidationViolation::WanDeltaBaselineMismatch {
                    got: ws.baseline_tick,
                    expected: expected_k,
                });
                return;
            }
            if ws.tick <= expected_k {
                self.record_violation(S8ValidationViolation::WanDeltaTickNotAfterBaseline {
                    tick: ws.tick,
                    baseline: expected_k,
                });
                return;
            }
            if !ws.obstacles.is_empty() {
                self.record_violation(S8ValidationViolation::WanDeltaEmbeddedObstacles {
                    count: ws.obstacles.len(),
                });
                return;
            }
            if ws.obstacles_version != self.expect.obs_version {
                self.record_violation(S8ValidationViolation::WanObstaclesVersionMismatch {
                    got: ws.obstacles_version,
                    expected: self.expect.obs_version,
                });
                return;
            }
            if pkt.ack_movement_sequence_id == 10 {
                if ws.entities.len() != 2 {
                    self.record_violation(S8ValidationViolation::WanEntityCountMismatch {
                        count: ws.entities.len(),
                    });
                    return;
                }
                for ent in &ws.entities {
                    if !ent.name.is_empty() {
                        self.record_violation(S8ValidationViolation::WanDeltaUnexpectedName {
                            entity_id: ent.id,
                        });
                        return;
                    }
                }
                match s8_check_displacements(&ws.entities, &self.expect, "WAN") {
                    Ok(true) => {
                        self.valid_wan_by_tick
                            .entry(ws.tick)
                            .or_insert_with(|| pkt.clone());
                    }
                    Ok(false) => {}
                    Err(v) => self.record_violation(v),
                }
            }
            return;
        }

        // Non-delta WAN keyframe.
        if ws.tick > self.expect.k_observed && pkt.ack_movement_sequence_id == 10 {
            if ws.baseline_tick != 0 {
                self.record_violation(S8ValidationViolation::ForbiddenWanDelta {
                    tick: ws.tick,
                    baseline_tick: ws.baseline_tick,
                });
                return;
            }
            if !ws.obstacles.is_empty() {
                self.record_violation(S8ValidationViolation::WanKeyframeEmbeddedObstacles {
                    count: ws.obstacles.len(),
                });
                return;
            }
            if ws.obstacles_version != self.expect.obs_version {
                self.record_violation(S8ValidationViolation::WanObstaclesVersionMismatch {
                    got: ws.obstacles_version,
                    expected: self.expect.obs_version,
                });
                return;
            }
            if ws.entities.len() != 2 {
                self.record_violation(S8ValidationViolation::WanEntityCountMismatch {
                    count: ws.entities.len(),
                });
                return;
            }
            let Some(e_wan) = ws.entities.iter().find(|e| e.id == self.expect.wan_eid) else {
                self.record_violation(S8ValidationViolation::WanMissingEntity {
                    entity_id: self.expect.wan_eid,
                });
                return;
            };
            let Some(e_leg) = ws.entities.iter().find(|e| e.id == self.expect.leg_eid) else {
                self.record_violation(S8ValidationViolation::WanMissingEntity {
                    entity_id: self.expect.leg_eid,
                });
                return;
            };
            if e_wan.name != "WanPlayer" || e_leg.name != "LegPlayer" {
                self.record_violation(S8ValidationViolation::WanKeyframeNameMismatch);
                return;
            }
            match s8_check_displacements(&ws.entities, &self.expect, "WAN") {
                Ok(true) => match self.expect.wan_policy {
                    S8WanStatePolicy::KeyframesOnly => {
                        self.valid_wan_by_tick
                            .entry(ws.tick)
                            .or_insert_with(|| pkt.clone());
                    }
                    S8WanStatePolicy::DeltaFrom(_) => {
                        self.wan_valid_keyframes_seen += 1;
                    }
                },
                Ok(false) => {}
                Err(v) => self.record_violation(v),
            }
        }
    }

    fn observe_legacy(&mut self, pkt: &ServerPacket) {
        if self.first_violation.is_some() {
            return;
        }
        if pkt.room_id != self.expect.room_id || pkt.session_epoch != self.expect.leg_ep {
            self.record_violation(S8ValidationViolation::LegacyScopeMismatch {
                room_id: pkt.room_id,
                session_epoch: pkt.session_epoch,
            });
            return;
        }
        let Some(server_packet::Payload::WorldState(ws)) = pkt.payload.as_ref() else {
            return;
        };
        self.leg_world_states_seen += 1;
        if pkt.ack_movement_sequence_id == 10 {
            self.record_violation(S8ValidationViolation::LegacySwappedMovementAck { ack: 10 });
            return;
        }
        if ws.is_delta || ws.baseline_tick != 0 {
            self.record_violation(S8ValidationViolation::LegacyReceivedDelta {
                is_delta: ws.is_delta,
                baseline_tick: ws.baseline_tick,
            });
            return;
        }
        if ws.tick > self.expect.k_observed && pkt.ack_movement_sequence_id == 11 {
            if ws.obstacles.len() != 1 || ws.obstacles[0].blueprint != "pillar" {
                self.record_violation(S8ValidationViolation::LegacyMissingObstacle);
                return;
            }
            if ws.obstacles_version != self.expect.obs_version {
                self.record_violation(S8ValidationViolation::LegacyObstaclesVersionMismatch {
                    got: ws.obstacles_version,
                    expected: self.expect.obs_version,
                });
                return;
            }
            if ws.entities.len() != 2 {
                self.record_violation(S8ValidationViolation::LegacyEntityCountMismatch {
                    count: ws.entities.len(),
                });
                return;
            }
            let Some(e_wan) = ws.entities.iter().find(|e| e.id == self.expect.wan_eid) else {
                self.record_violation(S8ValidationViolation::LegacyMissingEntity {
                    entity_id: self.expect.wan_eid,
                });
                return;
            };
            let Some(e_leg) = ws.entities.iter().find(|e| e.id == self.expect.leg_eid) else {
                self.record_violation(S8ValidationViolation::LegacyMissingEntity {
                    entity_id: self.expect.leg_eid,
                });
                return;
            };
            if e_wan.name != "WanPlayer" || e_leg.name != "LegPlayer" {
                self.record_violation(S8ValidationViolation::LegacyNameMismatch);
                return;
            }
            match s8_check_displacements(&ws.entities, &self.expect, "legacy") {
                Ok(true) => {
                    self.valid_leg_by_tick
                        .entry(ws.tick)
                        .or_insert_with(|| pkt.clone());
                }
                Ok(false) => {}
                Err(v) => self.record_violation(v),
            }
        }
    }

    fn status(&self) -> S8ValidationStatus {
        if let Some(ref v) = self.first_violation {
            return S8ValidationStatus::Violation(v.clone());
        }
        if self.wan_world_states_seen == 0 && self.leg_world_states_seen == 0 {
            return S8ValidationStatus::Pending(S8PendingReason::EmptyBoth);
        }
        if self.wan_world_states_seen == 0 {
            return S8ValidationStatus::Pending(S8PendingReason::EmptyWan {
                leg_valid_seen: self.valid_leg_by_tick.len(),
            });
        }
        if self.leg_world_states_seen == 0 {
            return S8ValidationStatus::Pending(S8PendingReason::EmptyLegacy {
                wan_valid_seen: self.valid_wan_by_tick.len(),
            });
        }
        if self.valid_wan_by_tick.is_empty() {
            if matches!(self.expect.wan_policy, S8WanStatePolicy::DeltaFrom(_))
                && self.wan_valid_keyframes_seen > 0
            {
                return S8ValidationStatus::Pending(S8PendingReason::MissingRequiredWanDelta {
                    wan_valid_keyframes_seen: self.wan_valid_keyframes_seen,
                    leg_valid_seen: self.valid_leg_by_tick.len(),
                });
            }
            return S8ValidationStatus::Pending(S8PendingReason::MissingPostMoveWan {
                wan_world_states_seen: self.wan_world_states_seen,
                leg_valid_seen: self.valid_leg_by_tick.len(),
            });
        }
        if self.valid_leg_by_tick.is_empty() {
            return S8ValidationStatus::Pending(S8PendingReason::MissingPostMoveLegacy {
                wan_valid_seen: self.valid_wan_by_tick.len(),
                leg_world_states_seen: self.leg_world_states_seen,
            });
        }

        // Prefer exact same-tick comparison across both sessions.
        for (&t, wan_pkt) in &self.valid_wan_by_tick {
            if let Some(leg_pkt) = self.valid_leg_by_tick.get(&t) {
                return S8ValidationStatus::Validated(Box::new(S8ValidatedPair {
                    wan_tick: t,
                    leg_tick: t,
                    same_tick: true,
                    wan_policy: self.expect.wan_policy,
                    wan_packet: wan_pkt.clone(),
                    leg_packet: leg_pkt.clone(),
                    wan_valid_seen: self.valid_wan_by_tick.len(),
                    leg_valid_seen: self.valid_leg_by_tick.len(),
                }));
            }
        }

        // Otherwise require a legacy full snapshot strictly after the earliest validated WAN state.
        let (&min_wan_tick, wan_pkt) = self.valid_wan_by_tick.iter().next().unwrap();
        if let Some((&leg_tick, leg_pkt)) = self
            .valid_leg_by_tick
            .iter()
            .rev()
            .find(|&(&t, _)| t > min_wan_tick)
        {
            return S8ValidationStatus::Validated(Box::new(S8ValidatedPair {
                wan_tick: min_wan_tick,
                leg_tick,
                same_tick: false,
                wan_policy: self.expect.wan_policy,
                wan_packet: wan_pkt.clone(),
                leg_packet: leg_pkt.clone(),
                wan_valid_seen: self.valid_wan_by_tick.len(),
                leg_valid_seen: self.valid_leg_by_tick.len(),
            }));
        }

        let max_leg_tick = *self.valid_leg_by_tick.keys().next_back().unwrap();
        S8ValidationStatus::Pending(S8PendingReason::LegacyTickBeforeWan {
            min_wan_tick,
            max_leg_tick,
        })
    }
}

fn validate_s8_session_pair(
    wan_packets: &[ServerPacket],
    leg_packets: &[ServerPacket],
    expect: &S8PostMoveExpect,
) -> S8ValidationStatus {
    let mut validator = S8SessionPairValidator::new(expect.clone());
    for pkt in wan_packets {
        validator.observe_wan(pkt);
    }
    for pkt in leg_packets {
        validator.observe_legacy(pkt);
    }
    validator.status()
}

fn s8_recv_from_server(
    sock: &UdpSocket,
    expected_server: SocketAddr,
    timeout: Duration,
) -> Result<Option<ServerPacket>, String> {
    match recv_server_packet_checked(sock, timeout) {
        UdpReadOutcome::Packet { src, packet } => {
            if src != expected_server {
                return Err(format!(
                    "unexpected sender {src} (expected {expected_server})"
                ));
            }
            Ok(Some(packet))
        }
        UdpReadOutcome::TimedOut => Ok(None),
        UdpReadOutcome::DecodeError { src, err } => {
            Err(format!("malformed packet from {src}: {err}"))
        }
        UdpReadOutcome::IoError(err) => Err(format!("UDP read error: {err}")),
    }
}

fn run_s8_room_manager_scenario(cfg: S8ScenarioConfig) -> Result<S8RunCapture, S8ScenarioError> {
    use std::collections::BTreeMap;

    const MAX_CAPTURE_PACKETS: usize = 512;

    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("s8_room.lua");
    std::fs::write(
        &script_path,
        r#"
        local spawn_idx = 0
        function on_init()
            Loci.Commands.spawn_static_obstacle({
                blueprint = "pillar",
                shape = "aabb",
                position = { x = -150.0, y = -150.0 },
                width = 2.0,
                height = 2.0,
                is_solid = true,
                collision_type = "solid"
            })
        end
        function on_player_join(entity_id)
            spawn_idx = spawn_idx + 1
            if spawn_idx == 1 then
                Loci.Commands.set_position(entity_id, { x = -60.0, y = -20.0 })
            else
                Loci.Commands.set_position(entity_id, { x = -20.0, y = -60.0 })
            end
            return true
        end
        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx * 4.0, y = dy * 4.0 })
            return true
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

    let room = mgr
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(10),
            map_name: "s8_room".into(),
            script_path: Some(script_path.to_str().unwrap().to_string()),
            set_default: true,
            tick_rate: Some(60),
            ..Default::default()
        })
        .unwrap();

    let leg = UdpSocket::bind("127.0.0.1:0").unwrap();
    let wan = UdpSocket::bind("127.0.0.1:0").unwrap();

    // Join legacy (caps=0) via alias 0 and WAN via explicit room_id=10.
    leg.send_to(
        &encode_game_packet(1, 0, 0, join_intent("LegPlayer", "", 0, "")),
        server_addr,
    )
    .unwrap();
    let leg_pkt = {
        let dl = Instant::now() + Duration::from_secs(2);
        loop {
            let now = Instant::now();
            if now >= dl {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(
                    "timed out waiting for legacy join".to_string(),
                ));
            }
            let step = dl.saturating_duration_since(now).min(Duration::from_millis(40));
            match s8_recv_from_server(&leg, server_addr, step) {
                Ok(Some(p)) if matches!(p.payload, Some(server_packet::Payload::Response(_))) => {
                    break p;
                }
                Ok(_) => {}
                Err(e) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::TransportOrSetup(e));
                }
            }
        }
    };
    let (leg_eid, leg_ep) = match leg_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            if let Err(e) = b2_01_validate_response_scope(&leg_pkt, 10, r.session_epoch, true) {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(format!(
                    "invalid legacy join response: {e}"
                )));
            }
            (r.entity_id, r.session_epoch)
        }
        _ => unreachable!(),
    };

    wan.send_to(
        &encode_game_packet(2, 10, 0, join_intent("WanPlayer", "", cfg.wan_caps, "")),
        server_addr,
    )
    .unwrap();
    let wan_pkt = {
        let dl = Instant::now() + Duration::from_secs(2);
        loop {
            let now = Instant::now();
            if now >= dl {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(
                    "timed out waiting for WAN join".to_string(),
                ));
            }
            let step = dl.saturating_duration_since(now).min(Duration::from_millis(40));
            match s8_recv_from_server(&wan, server_addr, step) {
                Ok(Some(p)) if matches!(p.payload, Some(server_packet::Payload::Response(_))) => {
                    break p;
                }
                Ok(_) => {}
                Err(e) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::TransportOrSetup(e));
                }
            }
        }
    };
    let (wan_eid, wan_ep) = match wan_pkt.payload.as_ref().unwrap() {
        server_packet::Payload::Response(r) => {
            if let Err(e) = b2_01_validate_response_scope(&wan_pkt, 10, r.session_epoch, true) {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(format!(
                    "invalid WAN join response: {e}"
                )));
            }
            (r.entity_id, r.session_epoch)
        }
        _ => unreachable!(),
    };
    if leg_eid == wan_eid {
        mgr.shutdown_all();
        return Err(S8ScenarioError::TransportOrSetup(
            "legacy and WAN sessions received identical entity_id".to_string(),
        ));
    }

    // Collect initial keyframes: WAN tick K > 0 without embedded obstacles; legacy with obstacle.
    let wan_kf = {
        let dl = Instant::now() + Duration::from_secs(2);
        loop {
            let now = Instant::now();
            if now >= dl {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(
                    "timed out waiting for initial WAN keyframe with tick > 0".to_string(),
                ));
            }
            let step = dl.saturating_duration_since(now).min(Duration::from_millis(40));
            let pkt = match s8_recv_from_server(&wan, server_addr, step) {
                Ok(p) => p,
                Err(e) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::TransportOrSetup(e));
                }
            };
            if let Some(p) = pkt {
                if p.room_id != 10 || p.session_epoch != wan_ep {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::Violation(
                        S8ValidationViolation::WanScopeMismatch {
                            room_id: p.room_id,
                            session_epoch: p.session_epoch,
                        },
                    ));
                }
                if let Some(server_packet::Payload::WorldState(ws)) = p.payload
                    && ws.tick > 0
                    && !ws.is_delta
                    && ws.baseline_tick == 0
                    && ws.entities.len() == 2
                    && ws.obstacles.is_empty()
                    && ws.obstacles_version > 0
                    && ws
                        .entities
                        .iter()
                        .any(|e| e.id == wan_eid && e.name == "WanPlayer")
                    && ws
                        .entities
                        .iter()
                        .any(|e| e.id == leg_eid && e.name == "LegPlayer")
                {
                    break ws;
                }
            }
        }
    };
    let k_observed = wan_kf.tick;
    let obs_version = wan_kf.obstacles_version;
    let init_positions: BTreeMap<u64, (i32, i32)> = wan_kf
        .entities
        .iter()
        .map(|e| {
            let p = e.position.as_ref().unwrap();
            (e.id, (p.x_bits, p.y_bits))
        })
        .collect();

    let leg_kf = {
        let dl = Instant::now() + Duration::from_secs(2);
        loop {
            let now = Instant::now();
            if now >= dl {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(
                    "timed out waiting for initial legacy keyframe".to_string(),
                ));
            }
            let step = dl.saturating_duration_since(now).min(Duration::from_millis(40));
            let pkt = match s8_recv_from_server(&leg, server_addr, step) {
                Ok(p) => p,
                Err(e) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::TransportOrSetup(e));
                }
            };
            if let Some(p) = pkt {
                if p.room_id != 10 || p.session_epoch != leg_ep {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::Violation(
                        S8ValidationViolation::LegacyScopeMismatch {
                            room_id: p.room_id,
                            session_epoch: p.session_epoch,
                        },
                    ));
                }
                if let Some(server_packet::Payload::WorldState(ws)) = p.payload
                    && !ws.is_delta
                    && ws.baseline_tick == 0
                    && ws.entities.len() == 2
                    && ws.obstacles.len() == 1
                    && ws.obstacles[0].blueprint == "pillar"
                    && ws.obstacles_version == obs_version
                    && ws
                        .entities
                        .iter()
                        .any(|e| e.id == wan_eid && e.name == "WanPlayer")
                    && ws
                        .entities
                        .iter()
                        .any(|e| e.id == leg_eid && e.name == "LegPlayer")
                {
                    break ws;
                }
            }
        }
    };
    for ent in &leg_kf.entities {
        let p = ent.position.as_ref().unwrap();
        if init_positions.get(&ent.id) != Some(&(p.x_bits, p.y_bits)) {
            mgr.shutdown_all();
            return Err(S8ScenarioError::TransportOrSetup(
                "initial positions diverged between WAN and legacy keyframes".to_string(),
            ));
        }
    }

    // Confirm K on WAN (+X, seq=10) or send ack_snapshot_tick=0; keep ACK=0 on legacy (+Y, seq=11).
    let wan_ack_sent = if cfg.confirm_positive_ack {
        k_observed
    } else {
        0
    };
    wan.send_to(
        &encode_game_packet_with_ack(10, 10, wan_ep, wan_ack_sent, false, move_intent(1.0, 0.0)),
        server_addr,
    )
    .unwrap();
    leg.send_to(
        &encode_game_packet_with_ack(11, 10, leg_ep, 0, false, move_intent(0.0, 1.0)),
        server_addr,
    )
    .unwrap();

    let wan_policy = if cfg.expect_delta {
        S8WanStatePolicy::DeltaFrom(k_observed)
    } else {
        S8WanStatePolicy::KeyframesOnly
    };
    let expect = S8PostMoveExpect {
        room_id: 10,
        wan_eid,
        leg_eid,
        wan_ep,
        leg_ep,
        k_observed,
        wan_policy,
        obs_version,
        init_positions,
    };

    // Bounded monotonic collection across both sockets.
    let window_start = Instant::now();
    let hard_deadline = window_start + cfg.window.hard_timeout;
    let mut validator = S8SessionPairValidator::new(expect.clone());
    let mut all_wan_packets: Vec<ServerPacket> = Vec::new();
    let mut all_leg_packets: Vec<ServerPacket> = Vec::new();
    let mut first_pair_at: Option<Instant> = None;
    let mut active_deadline = hard_deadline;

    let validated = loop {
        let now = Instant::now();
        if now >= active_deadline {
            match validator.status() {
                S8ValidationStatus::Validated(pair) => break *pair,
                S8ValidationStatus::Violation(v) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::Violation(v));
                }
                S8ValidationStatus::Pending(p) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::Pending(p));
                }
            }
        }

        let remaining = active_deadline.saturating_duration_since(now);
        let step = remaining.min(Duration::from_millis(15));
        match s8_recv_from_server(&wan, server_addr, step) {
            Ok(Some(p)) => {
                if all_wan_packets.len() >= MAX_CAPTURE_PACKETS {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::StorageLimitExceeded {
                        wan_count: all_wan_packets.len(),
                        leg_count: all_leg_packets.len(),
                        limit: MAX_CAPTURE_PACKETS,
                    });
                }
                validator.observe_wan(&p);
                all_wan_packets.push(p);
            }
            Ok(None) => {}
            Err(e) => {
                mgr.shutdown_all();
                return Err(S8ScenarioError::TransportOrSetup(e));
            }
        }

        let now_after_wan = Instant::now();
        if now_after_wan < active_deadline {
            let leg_step = active_deadline
                .saturating_duration_since(now_after_wan)
                .min(Duration::from_millis(15));
            match s8_recv_from_server(&leg, server_addr, leg_step) {
                Ok(Some(p)) => {
                    if all_leg_packets.len() >= MAX_CAPTURE_PACKETS {
                        mgr.shutdown_all();
                        return Err(S8ScenarioError::StorageLimitExceeded {
                            wan_count: all_wan_packets.len(),
                            leg_count: all_leg_packets.len(),
                            limit: MAX_CAPTURE_PACKETS,
                        });
                    }
                    validator.observe_legacy(&p);
                    all_leg_packets.push(p);
                }
                Ok(None) => {}
                Err(e) => {
                    mgr.shutdown_all();
                    return Err(S8ScenarioError::TransportOrSetup(e));
                }
            }
        }

        match validator.status() {
            S8ValidationStatus::Violation(v) => {
                mgr.shutdown_all();
                return Err(S8ScenarioError::Violation(v));
            }
            S8ValidationStatus::Pending(_) => {}
            S8ValidationStatus::Validated(pair) => {
                if let Some(tail) = cfg.window.post_pair_tail {
                    if first_pair_at.is_none() {
                        let t0 = Instant::now();
                        let remaining_hard = hard_deadline.saturating_duration_since(t0);
                        if remaining_hard < tail {
                            mgr.shutdown_all();
                            return Err(S8ScenarioError::InsufficientTailTime {
                                tail_required: tail,
                                remaining_before_hard_deadline: remaining_hard,
                            });
                        }
                        first_pair_at = Some(t0);
                        active_deadline = t0 + tail;
                    }
                } else {
                    if pair.same_tick {
                        break *pair;
                    }
                    if first_pair_at.is_none() {
                        let t0 = Instant::now();
                        first_pair_at = Some(t0);
                        active_deadline = (t0 + Duration::from_millis(80)).min(hard_deadline);
                    }
                }
            }
        }
    };

    let window_elapsed = window_start.elapsed();
    let tail_observed = first_pair_at.map(|t0| t0.elapsed());

    if cfg.verify_replay {
        let outcome = mgr.destroy_room(10).unwrap();
        assert!(!outcome.has_error);
        let rp = room.replay_path.as_deref().unwrap();
        let mut verify_args = vec!["--replay", rp, "--embedded-only", "--verify"];
        let ft_str = outcome.final_tick.map(|t| t.to_string());
        if let Some(ref ft) = ft_str {
            verify_args.push("--expect-final-tick");
            verify_args.push(ft);
        }
        assert!(
            run_verify_cli(&verify_args).status.success(),
            "RoomManager replay verification failed"
        );
    }

    mgr.shutdown_all();
    Ok(S8RunCapture {
        expect,
        wan_caps: cfg.wan_caps,
        wan_ack_sent,
        validated,
        all_wan_packets,
        all_leg_packets,
        window_elapsed,
        tail_observed,
    })
}

#[test]
fn test_b2_01_s8_room_manager_live_udp_both_capabilities_and_replay_verify() {
    use loci2d::network::packets::{CAP_DELTA_STATE, CAP_VERSIONED_OBSTACLES};

    let cap = run_s8_room_manager_scenario(S8ScenarioConfig {
        wan_caps: CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE,
        confirm_positive_ack: true,
        expect_delta: true,
        window: S8ObservationWindow {
            hard_timeout: Duration::from_secs(2),
            post_pair_tail: None,
        },
        verify_replay: true,
    })
    .expect("S8 RoomManager live UDP WAN delta + legacy full snapshot + replay verify");
    eprintln!(
        "[S8 ok] caps=0x{:x}, K={}, wan_ack_sent={}, wan_tick={}, leg_tick={}, same_tick={}, wan_pkts={}, leg_pkts={}, wan_valid={}, leg_valid={}, elapsed_ms={}",
        cap.wan_caps,
        cap.expect.k_observed,
        cap.wan_ack_sent,
        cap.validated.wan_tick,
        cap.validated.leg_tick,
        cap.validated.same_tick,
        cap.all_wan_packets.len(),
        cap.all_leg_packets.len(),
        cap.validated.wan_valid_seen,
        cap.validated.leg_valid_seen,
        cap.window_elapsed.as_millis()
    );
}

#[test]
fn test_b2_01_r02_s8_wan_delta_and_legacy_isolation_negative_controls() {
    use loci2d::network::packets::{CAP_DELTA_STATE, CAP_VERSIONED_OBSTACLES};

    const POST_PAIR_TAIL: Duration = Duration::from_millis(250);

    // Control 1: remove ONLY CAP_DELTA_STATE from WAN join -> must positively deliver
    // post-movement WAN keyframes (full names, no delta during full tail) and legacy snapshots,
    // and then fail with MissingRequiredWanDelta when DeltaFrom(K) is reapplied.
    let c1 = run_s8_room_manager_scenario(S8ScenarioConfig {
        wan_caps: CAP_VERSIONED_OBSTACLES,
        confirm_positive_ack: true,
        expect_delta: false,
        window: S8ObservationWindow {
            hard_timeout: Duration::from_secs(2),
            post_pair_tail: Some(POST_PAIR_TAIL),
        },
        verify_replay: false,
    })
    .expect("control 1 (no CAP_DELTA_STATE) must positively validate KeyframesOnly over full tail");
    assert_eq!(c1.validated.wan_policy, S8WanStatePolicy::KeyframesOnly);
    assert!(
        c1.tail_observed.is_some_and(|d| d >= POST_PAIR_TAIL),
        "control 1 required at least {POST_PAIR_TAIL:?} after the pair, observed {:?}",
        c1.tail_observed
    );
    let mut c1_delta_expect = c1.expect.clone();
    c1_delta_expect.wan_policy = S8WanStatePolicy::DeltaFrom(c1.expect.k_observed);
    let c1_recheck =
        validate_s8_session_pair(&c1.all_wan_packets, &c1.all_leg_packets, &c1_delta_expect);
    assert!(
        matches!(
            c1_recheck,
            S8ValidationStatus::Pending(S8PendingReason::MissingRequiredWanDelta {
                wan_valid_keyframes_seen,
                leg_valid_seen,
            }) if wan_valid_keyframes_seen > 0 && leg_valid_seen > 0
        ),
        "expected MissingRequiredWanDelta with positive traffic on control 1, got {c1_recheck:?}"
    );
    eprintln!(
        "[R2-01 control 1 ok] caps=0x{:x}, K={}, wan_ack_sent={}, wan_tick={}, leg_tick={}, same_tick={}, wan_pkts={}, leg_pkts={}, tail_ms={:?}, elapsed_ms={}",
        c1.wan_caps,
        c1.expect.k_observed,
        c1.wan_ack_sent,
        c1.validated.wan_tick,
        c1.validated.leg_tick,
        c1.validated.same_tick,
        c1.all_wan_packets.len(),
        c1.all_leg_packets.len(),
        c1.tail_observed.map(|d| d.as_millis()),
        c1.window_elapsed.as_millis()
    );

    // Control 2: fresh session with ack_snapshot_tick=0 from start -> must positively validate
    // KeyframesOnly over full tail, and fail with MissingRequiredWanDelta under DeltaFrom(K).
    let c2 = run_s8_room_manager_scenario(S8ScenarioConfig {
        wan_caps: CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE,
        confirm_positive_ack: false,
        expect_delta: false,
        window: S8ObservationWindow {
            hard_timeout: Duration::from_secs(2),
            post_pair_tail: Some(POST_PAIR_TAIL),
        },
        verify_replay: false,
    })
    .expect("control 2 (ack_snapshot_tick=0) must positively validate KeyframesOnly over full tail");
    assert_eq!(c2.wan_ack_sent, 0);
    assert_eq!(c2.validated.wan_policy, S8WanStatePolicy::KeyframesOnly);
    assert!(
        c2.tail_observed.is_some_and(|d| d >= POST_PAIR_TAIL),
        "control 2 required at least {POST_PAIR_TAIL:?} after the pair, observed {:?}",
        c2.tail_observed
    );
    let mut c2_delta_expect = c2.expect.clone();
    c2_delta_expect.wan_policy = S8WanStatePolicy::DeltaFrom(c2.expect.k_observed);
    let c2_recheck =
        validate_s8_session_pair(&c2.all_wan_packets, &c2.all_leg_packets, &c2_delta_expect);
    assert!(
        matches!(
            c2_recheck,
            S8ValidationStatus::Pending(S8PendingReason::MissingRequiredWanDelta {
                wan_valid_keyframes_seen,
                leg_valid_seen,
            }) if wan_valid_keyframes_seen > 0 && leg_valid_seen > 0
        ),
        "expected MissingRequiredWanDelta with positive traffic on control 2, got {c2_recheck:?}"
    );
    eprintln!(
        "[R2-01 control 2 ok] caps=0x{:x}, K={}, wan_ack_sent={}, wan_tick={}, leg_tick={}, same_tick={}, wan_pkts={}, leg_pkts={}, tail_ms={:?}, elapsed_ms={}",
        c2.wan_caps,
        c2.expect.k_observed,
        c2.wan_ack_sent,
        c2.validated.wan_tick,
        c2.validated.leg_tick,
        c2.validated.same_tick,
        c2.all_wan_packets.len(),
        c2.all_leg_packets.len(),
        c2.tail_observed.map(|d| d.as_millis()),
        c2.window_elapsed.as_millis()
    );

    // Capture a real valid S8 pair for packet-level negative controls 3-7.
    let good = run_s8_room_manager_scenario(S8ScenarioConfig {
        wan_caps: CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE,
        confirm_positive_ack: true,
        expect_delta: true,
        window: S8ObservationWindow {
            hard_timeout: Duration::from_secs(2),
            post_pair_tail: None,
        },
        verify_replay: false,
    })
    .expect("baseline valid S8 capture");

    // Control 3: alter baseline_tick of observed WAN delta.
    let mut bad_baseline = good.validated.wan_packet.clone();
    if let Some(server_packet::Payload::WorldState(ref mut ws)) = bad_baseline.payload {
        ws.baseline_tick = good.expect.k_observed + 1;
    }
    let c3 = validate_s8_session_pair(
        &[bad_baseline],
        std::slice::from_ref(&good.validated.leg_packet),
        &good.expect,
    );
    assert!(
        matches!(
            c3,
            S8ValidationStatus::Violation(S8ValidationViolation::WanDeltaBaselineMismatch { .. })
        ),
        "unexpected control 3 status: {c3:?}"
    );
    eprintln!("[R-02 control 3 observed] {c3:?}");

    // Control 4: swap assigned entity IDs between WAN and legacy players.
    let mut swapped_expect = good.expect.clone();
    std::mem::swap(&mut swapped_expect.wan_eid, &mut swapped_expect.leg_eid);
    let c4 = validate_s8_session_pair(
        std::slice::from_ref(&good.validated.wan_packet),
        std::slice::from_ref(&good.validated.leg_packet),
        &swapped_expect,
    );
    assert!(
        matches!(
            c4,
            S8ValidationStatus::Violation(
                S8ValidationViolation::IncompatibleWanDisplacement { .. }
            )
        ),
        "unexpected control 4 status: {c4:?}"
    );
    eprintln!("[R-02 control 4 observed] {c4:?}");

    // Control 5: deliver delta to legacy client.
    let mut leg_delta = good.validated.leg_packet.clone();
    if let Some(server_packet::Payload::WorldState(ref mut ws)) = leg_delta.payload {
        ws.is_delta = true;
        ws.baseline_tick = good.expect.k_observed;
    }
    let c5 = validate_s8_session_pair(
        std::slice::from_ref(&good.validated.wan_packet),
        &[leg_delta],
        &good.expect,
    );
    assert!(
        matches!(
            c5,
            S8ValidationStatus::Violation(S8ValidationViolation::LegacyReceivedDelta {
                is_delta: true,
                ..
            })
        ),
        "unexpected control 5 status: {c5:?}"
    );
    eprintln!("[R-02 control 5 observed] {c5:?}");

    // Control 6: deliver only keyframes to WAN after confirmation.
    let mut wan_only_kf = good.validated.wan_packet.clone();
    if let Some(server_packet::Payload::WorldState(ref mut ws)) = wan_only_kf.payload {
        ws.is_delta = false;
        ws.baseline_tick = 0;
        for ent in &mut ws.entities {
            if ent.id == good.expect.wan_eid {
                ent.name = "WanPlayer".to_string();
            } else if ent.id == good.expect.leg_eid {
                ent.name = "LegPlayer".to_string();
            }
        }
    }
    let c6 = validate_s8_session_pair(
        &[wan_only_kf],
        std::slice::from_ref(&good.validated.leg_packet),
        &good.expect,
    );
    assert!(
        matches!(
            c6,
            S8ValidationStatus::Pending(S8PendingReason::MissingRequiredWanDelta {
                wan_valid_keyframes_seen: 1,
                leg_valid_seen: 1,
            })
        ),
        "unexpected control 6 status: {c6:?}"
    );
    eprintln!("[R-02 control 6 observed] {c6:?}");

    // Control 7: swap movement ACKs between sessions.
    let mut wan_bad_ack = good.validated.wan_packet.clone();
    wan_bad_ack.ack_movement_sequence_id = 11;
    let mut leg_bad_ack = good.validated.leg_packet.clone();
    leg_bad_ack.ack_movement_sequence_id = 10;
    let c7 = validate_s8_session_pair(&[wan_bad_ack], &[leg_bad_ack], &good.expect);
    assert!(
        matches!(
            c7,
            S8ValidationStatus::Violation(S8ValidationViolation::WanSwappedMovementAck { ack: 11 })
        ),
        "unexpected control 7 status: {c7:?}"
    );
    eprintln!("[R-02 control 7 observed] {c7:?}");
}

#[test]
fn test_b2_01_r2_01_s8_validator_regression_matrix() {
    use loci2d::network::packets::{EntityState, StaticObstacleState, Vector2, WorldState};
    use std::collections::BTreeMap;

    let mut init_positions = BTreeMap::new();
    init_positions.insert(101u64, (-60_i32, -20_i32));
    init_positions.insert(102u64, (-20_i32, -60_i32));
    let k = 5u64;
    let obs_version = 1u32;

    let expect_kf = S8PostMoveExpect {
        room_id: 10,
        wan_eid: 101,
        leg_eid: 102,
        wan_ep: 2,
        leg_ep: 1,
        k_observed: k,
        wan_policy: S8WanStatePolicy::KeyframesOnly,
        obs_version,
        init_positions: init_positions.clone(),
    };
    let mut expect_delta = expect_kf.clone();
    expect_delta.wan_policy = S8WanStatePolicy::DeltaFrom(k);

    let make_pkt = |epoch: u32,
                    ack: u64,
                    tick: u64,
                    is_delta: bool,
                    baseline_tick: u64,
                    with_names: bool,
                    with_obstacle: bool,
                    moved: bool|
     -> ServerPacket {
        let (wan_x, leg_y) = if moved { (-50, -50) } else { (-60, -60) };
        let entities = vec![
            EntityState {
                id: 101,
                name: if with_names { "WanPlayer".into() } else { String::new() },
                position: Some(Vector2 { x_bits: wan_x, y_bits: -20 }),
                ..Default::default()
            },
            EntityState {
                id: 102,
                name: if with_names { "LegPlayer".into() } else { String::new() },
                position: Some(Vector2 { x_bits: -20, y_bits: leg_y }),
                ..Default::default()
            },
        ];
        let obstacles = if with_obstacle {
            vec![StaticObstacleState {
                blueprint: "pillar".into(),
                ..Default::default()
            }]
        } else {
            vec![]
        };
        ServerPacket {
            room_id: 10,
            session_epoch: epoch,
            ack_movement_sequence_id: ack,
            payload: Some(server_packet::Payload::WorldState(WorldState {
                tick,
                is_delta,
                baseline_tick,
                entities,
                obstacles,
                obstacles_version: obs_version,
                ..Default::default()
            })),
            ..Default::default()
        }
    };

    let valid_wan_kf = make_pkt(2, 10, k + 2, false, 0, true, false, true);
    let valid_leg = make_pkt(1, 11, k + 2, false, 0, true, true, true);
    let forbidden_delta_early = make_pkt(2, 0, k + 1, true, k + 99, false, false, false);
    let forbidden_delta_late = make_pkt(2, 10, k + 3, true, k, false, false, true);

    // 1. Both empty.
    assert!(matches!(
        validate_s8_session_pair(&[], &[], &expect_kf),
        S8ValidationStatus::Pending(S8PendingReason::EmptyBoth)
    ));
    // 2. Only WAN empty.
    assert!(matches!(
        validate_s8_session_pair(&[], std::slice::from_ref(&valid_leg), &expect_kf),
        S8ValidationStatus::Pending(S8PendingReason::EmptyWan { leg_valid_seen: 1 })
    ));
    // 3. Only legacy empty.
    assert!(matches!(
        validate_s8_session_pair(std::slice::from_ref(&valid_wan_kf), &[], &expect_kf),
        S8ValidationStatus::Pending(S8PendingReason::EmptyLegacy { wan_valid_seen: 1 })
    ));
    // 4. Only pre-movement snapshots (tick <= K, ack=0).
    let pre_wan = make_pkt(2, 0, k, false, 0, true, false, false);
    let pre_leg = make_pkt(1, 0, k, false, 0, true, true, false);
    assert!(matches!(
        validate_s8_session_pair(&[pre_wan], &[pre_leg], &expect_kf),
        S8ValidationStatus::Pending(S8PendingReason::MissingPostMoveWan { .. })
    ));
    // 5. Correct ACK without actual displacement.
    let no_move_wan = make_pkt(2, 10, k + 2, false, 0, true, false, false);
    assert!(matches!(
        validate_s8_session_pair(&[no_move_wan], std::slice::from_ref(&valid_leg), &expect_kf),
        S8ValidationStatus::Pending(S8PendingReason::MissingPostMoveWan { .. })
    ));
    // 6. Correct displacement with wrong ACK (e.g. 0 instead of 10).
    let wrong_ack_wan = make_pkt(2, 0, k + 2, false, 0, true, false, true);
    assert!(matches!(
        validate_s8_session_pair(
            &[wrong_ack_wan],
            std::slice::from_ref(&valid_leg),
            &expect_kf
        ),
        S8ValidationStatus::Pending(S8PendingReason::MissingPostMoveWan { .. })
    ));
    // 7. Forbidden WAN delta BEFORE valid pair in KeyframesOnly (even with invalid baseline & ACK 0).
    assert!(matches!(
        validate_s8_session_pair(
            &[forbidden_delta_early, valid_wan_kf.clone()],
            std::slice::from_ref(&valid_leg),
            &expect_kf
        ),
        S8ValidationStatus::Violation(S8ValidationViolation::ForbiddenWanDelta {
            tick: 6,
            baseline_tick: 104,
        })
    ));
    // 8. Forbidden WAN delta AFTER same-tick valid pair in KeyframesOnly.
    let mut validator = S8SessionPairValidator::new(expect_kf.clone());
    validator.observe_wan(&valid_wan_kf);
    validator.observe_legacy(&valid_leg);
    assert!(matches!(
        validator.status(),
        S8ValidationStatus::Validated(pair)
            if pair.same_tick && pair.wan_tick == k + 2 && pair.leg_tick == k + 2
    ));
    validator.observe_wan(&forbidden_delta_late);
    assert!(matches!(
        validator.status(),
        S8ValidationStatus::Violation(S8ValidationViolation::ForbiddenWanDelta {
            tick: 8,
            baseline_tick: 5,
        })
    ));
    // 9. Only valid keyframes under DeltaFrom(K).
    assert!(matches!(
        validate_s8_session_pair(
            std::slice::from_ref(&valid_wan_kf),
            std::slice::from_ref(&valid_leg),
            &expect_delta
        ),
        S8ValidationStatus::Pending(S8PendingReason::MissingRequiredWanDelta {
            wan_valid_keyframes_seen: 1,
            leg_valid_seen: 1,
        })
    ));

    // Positive control: KeyframesOnly accepts valid pair with same tick.
    assert!(matches!(
        validate_s8_session_pair(
            std::slice::from_ref(&valid_wan_kf),
            std::slice::from_ref(&valid_leg),
            &expect_kf
        ),
        S8ValidationStatus::Validated(ref pair)
            if pair.wan_tick == 7 && pair.leg_tick == 7 && pair.same_tick
    ));
}

#[test]
fn test_b2_01_r2_02_alias_join_reordering_classifier_matrix() {
    use loci2d::network::packets::{
        ObstacleSyncChunk, Pong, ServerResponse, WorldState, WorldStateFragment,
    };

    let server_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    let wrong_addr: SocketAddr = "127.0.0.1:41999".parse().unwrap();
    let t0 = Instant::now();

    let new_alias_classifier = || {
        SilentDropClassifier::new(
            server_addr,
            ExpectedPositiveControl::JoinSuccess {
                expected_seq: 10,
                expected_room_id: 7,
                forbidden_seqs: vec![1],
            },
            None,
            false,
            false,
            SilentDropWindow {
                start: t0,
                control_timeout: Duration::from_secs(2),
                post_control_tail: Duration::from_millis(180),
                hard_timeout: Duration::from_millis(2500),
            },
        )
    };

    let make_ws = |room_id: u64, epoch: u32, ack: u64, tick: u64| ServerPacket {
        room_id,
        session_epoch: epoch,
        sequence_id: tick,
        ack_movement_sequence_id: ack,
        payload: Some(server_packet::Payload::WorldState(WorldState {
            tick,
            ..Default::default()
        })),
    };

    let make_join = |room_id: u64, epoch: u32, entity_id: u64, token: &str| ServerPacket {
        room_id,
        session_epoch: epoch,
        sequence_id: 10,
        ack_movement_sequence_id: 0,
        payload: Some(server_packet::Payload::Response(ServerResponse {
            sequence_id: 10,
            status: "joined".to_string(),
            session_token: token.to_string(),
            room_id,
            session_epoch: epoch,
            entity_id,
        })),
    };

    let make_r1 = |room_id: u64, epoch: u32| ServerPacket {
        room_id,
        session_epoch: epoch,
        sequence_id: 1,
        ack_movement_sequence_id: 0,
        payload: Some(server_packet::Payload::Response(ServerResponse {
            sequence_id: 1,
            status: "rejected".to_string(),
            room_id,
            session_epoch: epoch,
            entity_id: 0,
            ..Default::default()
        })),
    };

    let synth_tok_a = "synthetic_alias_tok_a";
    let synth_tok_b = "synthetic_alias_tok_b";

    // Case 1: J(3) -> W(3) (normal order).
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(50), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3) accepted");
        c.classify_datagram(t0 + Duration::from_millis(60), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3) after J(3) accepted");
        assert_eq!(c.current_deadline(), t0 + Duration::from_millis(230));
        let pkt = c.finish().expect("control present");
        assert_eq!(pkt.session_epoch, 3);
    }

    // Case 2: W(3) -> J(3) (reordered snapshot before joined).
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        // Snapshot tick collides with seq=10 to verify type check precedes seq check.
        c.classify_datagram(t0 + Duration::from_millis(40), server_addr, make_ws(7, 3, 0, 10))
            .expect("pending W(3) accepted");
        // Snapshot must not start post-control tail or satisfy control.
        assert_eq!(c.current_deadline(), t0 + Duration::from_secs(2));
        c.classify_datagram(t0 + Duration::from_millis(55), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3) matching provisional W(3) accepted");
        assert_eq!(c.current_deadline(), t0 + Duration::from_millis(235));
        let pkt = c.finish().expect("control present");
        assert_eq!(pkt.room_id, 7);
        assert_eq!(pkt.session_epoch, 3);
    }

    // Case 3: W(3) -> W(3) -> J(3) (constant storage, single provisional scope).
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(30), server_addr, make_ws(7, 3, 0, 1))
            .expect("first W(3)");
        c.classify_datagram(t0 + Duration::from_millis(35), server_addr, make_ws(7, 3, 0, 2))
            .expect("second W(3)");
        assert!(matches!(
            c.alias_phase,
            Some(AliasJoinPhase::AwaitingConfirmation {
                provisional_scope: Some((7, 3)),
                provisional_snapshot_count: 2,
            })
        ));
        c.classify_datagram(t0 + Duration::from_millis(50), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3)");
        assert!(c.finish().is_ok());
    }

    // Case 4: W(3) observed BEFORE valid join sent -> immediate error.
    {
        let mut c = new_alias_classifier();
        let err = c
            .classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect_err("W(3) before send must fail");
        assert!(err.contains("before valid join was sent"), "unexpected error: {err}");
    }

    // Case 5: Snapshot from another room (9 != 7) -> immediate error.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        let err = c
            .classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(9, 3, 0, 1))
            .expect_err("wrong room snapshot must fail");
        assert!(err.contains("invalid pending WorldState scope"), "unexpected error: {err}");
    }

    // Case 6: W(0) (zero epoch) -> immediate error.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        let err = c
            .classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 0, 0, 1))
            .expect_err("epoch 0 snapshot must fail");
        assert!(err.contains("positive epoch"), "unexpected error: {err}");
    }

    // Case 7: W(3) -> J(4) -> rejected before confirming control.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(20), server_addr, make_join(7, 4, 42, synth_tok_a))
            .expect_err("J(4) conflicting with W(3) must fail");
        assert!(err.contains("conflicts with provisional"), "unexpected error: {err}");
        assert!(c.control_packet.is_none());
    }

    // Case 8: W(3) -> W(4) -> immediate divergence error.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(20), server_addr, make_ws(7, 4, 0, 2))
            .expect_err("W(4) conflicting with W(3) must fail");
        assert!(err.contains("divergent pending WorldState"), "unexpected error: {err}");
    }

    // Case 9: W(3) without confirmation -> finish() fails.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3)");
        let err = c.finish().expect_err("missing control must fail");
        assert!(err.contains("missing required positive control"), "unexpected error: {err}");
    }

    // Case 10: W(3) -> R1 -> J(3) -> fails immediately upon observing R1.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(15), server_addr, make_r1(0, 0))
            .expect_err("R1 before J(3) must fail");
        assert!(err.contains("forbidden ServerResponse"), "unexpected error: {err}");
    }

    // Case 11: W(3) -> J(3) -> R1 -> fails during post-control tail.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(10), server_addr, make_ws(7, 3, 0, 1))
            .expect("W(3)");
        c.classify_datagram(t0 + Duration::from_millis(20), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(40), server_addr, make_r1(0, 0))
            .expect_err("R1 after J(3) must fail");
        assert!(err.contains("forbidden ServerResponse"), "unexpected error: {err}");
    }

    // Case 12: J(3) -> J(4) -> conflicting duplicate scope rejected.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(20), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(40), server_addr, make_join(7, 4, 42, synth_tok_a))
            .expect_err("J(4) duplicate must fail");
        assert!(err.contains("conflicting duplicate JoinSuccess scope"), "unexpected error: {err}");
    }

    // Case 13: Continuous snapshots without confirmation preserve original 2s deadline.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        for i in 1..=25u64 {
            c.classify_datagram(
                t0 + Duration::from_millis(i * 100),
                server_addr,
                make_ws(7, 3, 0, i),
            )
            .expect("pending W(3)");
            assert_eq!(c.current_deadline(), t0 + Duration::from_secs(2));
        }
        assert!(c.finish().is_err());
    }

    // Complementary checks required by R2-02:
    // (a) Identical duplicate J(3) preserves original confirmation deadline.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(50), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("first J(3)");
        let first_dl = c.current_deadline();
        c.classify_datagram(t0 + Duration::from_millis(120), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("identical duplicate J(3)");
        assert_eq!(c.current_deadline(), first_dl);
        assert_eq!(c.control_count, 2);
    }

    // (b) Divergent duplicate entity_id and session_token rejected without leaking token.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(50), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("first J(3)");
        let err_eid = c
            .classify_datagram(t0 + Duration::from_millis(60), server_addr, make_join(7, 3, 99, synth_tok_a))
            .expect_err("duplicate entity_id mismatch must fail");
        assert!(err_eid.contains("entity_id"), "unexpected error: {err_eid}");
        let err_tok = c
            .classify_datagram(t0 + Duration::from_millis(70), server_addr, make_join(7, 3, 42, synth_tok_b))
            .expect_err("duplicate token mismatch must fail");
        assert!(err_tok.contains("redacted"), "unexpected error: {err_tok}");
        assert!(!err_tok.contains(synth_tok_a) && !err_tok.contains(synth_tok_b));
    }

    // (c) Divergent snapshot after confirmation fails.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        c.classify_datagram(t0 + Duration::from_millis(50), server_addr, make_join(7, 3, 42, synth_tok_a))
            .expect("J(3)");
        let err = c
            .classify_datagram(t0 + Duration::from_millis(60), server_addr, make_ws(7, 4, 0, 2))
            .expect_err("post-confirm divergent snapshot must fail");
        assert!(err.contains("post-confirm WorldState"), "unexpected error: {err}");
    }

    // (d) Pending phase rejects non-zero ACK, wrong sender, fragments, ObstacleSync, Pong, missing payload.
    {
        let mut c = new_alias_classifier();
        c.mark_valid_join_sent();
        assert!(
            c.classify_datagram(t0, server_addr, make_ws(7, 3, 1, 1))
                .expect_err("non-zero ack")
                .contains("non-zero ack_movement_sequence_id")
        );
        assert!(
            c.classify_datagram(t0, wrong_addr, make_ws(7, 3, 0, 1))
                .expect_err("wrong sender")
                .contains("unexpected sender")
        );
        assert!(
            c.classify_datagram(
                t0,
                server_addr,
                ServerPacket {
                    room_id: 7,
                    session_epoch: 3,
                    payload: Some(server_packet::Payload::WorldStateFragment(
                        WorldStateFragment::default(),
                    )),
                    ..Default::default()
                },
            )
            .expect_err("fragment forbidden")
            .contains("WorldStateFragment")
        );
        assert!(
            c.classify_datagram(
                t0,
                server_addr,
                ServerPacket {
                    room_id: 7,
                    session_epoch: 3,
                    payload: Some(server_packet::Payload::ObstacleSync(
                        ObstacleSyncChunk::default(),
                    )),
                    ..Default::default()
                },
            )
            .expect_err("obstacle sync forbidden")
            .contains("ObstacleSync")
        );
        assert!(
            c.classify_datagram(
                t0,
                server_addr,
                ServerPacket {
                    room_id: 7,
                    session_epoch: 3,
                    payload: Some(server_packet::Payload::Pong(Pong {
                        client_sequence_id: 10,
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .expect_err("pong forbidden")
            .contains("Pong")
        );
        assert!(
            c.classify_datagram(
                t0,
                server_addr,
                ServerPacket {
                    room_id: 7,
                    session_epoch: 3,
                    payload: None,
                    ..Default::default()
                },
            )
            .expect_err("missing payload")
            .contains("missing payload")
        );
    }

    // (e) Premature J(3) and R1 before valid join sent both fail immediately.
    {
        let mut c1 = new_alias_classifier();
        assert!(
            c1.classify_datagram(t0, server_addr, make_join(7, 3, 42, synth_tok_a))
                .expect_err("premature J(3)")
                .contains("before valid join was sent")
        );
        let mut c2 = new_alias_classifier();
        assert!(
            c2.classify_datagram(t0, server_addr, make_r1(0, 0))
                .expect_err("R1 before send")
                .contains("forbidden ServerResponse")
        );
    }
}
