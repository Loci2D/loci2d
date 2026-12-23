use loci2d::network::{
    ClientIntent, JoinIntent, MoveIntent, ReplayCheckpoint, ReplayFile, ReplayHeader,
    ReplayIntentEntry, ReplayTickFrame, ServerPacket, Vector2, client_intent, run_server,
    server_packet,
};
use loci2d::replay::{ReplayError, ReplayPlayer, ReplayScriptSelection, compute_canonical_state_hash};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{Instance, SCHEMA_VERSION};
use loci2d::world::physics::MapBounds;
use prost::Message;
use std::net::UdpSocket;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn join_entry(entity_id: u64, name: &str) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: name.to_string(),
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: name.to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
            })),
        }),
        engine_event: None,
    }
}

fn move_entry(entity_id: u64, dx: f32, dy: f32) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: String::new(),
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Move(MoveIntent {
                direction: Some(Vector2 {
                    x_bits: (dx * 65536.0) as i32,
                    y_bits: (dy * 65536.0) as i32,
                }),
            })),
        }),
        engine_event: None,
    }
}

fn build_v1_replay_file(
    map_name: &str,
    script_hash: String,
    script_payload: String,
    frames: Vec<ReplayTickFrame>,
    checkpoints: Vec<ReplayCheckpoint>,
) -> ReplayFile {
    ReplayFile {
        header: Some(ReplayHeader {
            magic: "LOCI_REPLAY".to_string(),
            version: 1,
            tick_rate: 30,
            start_timestamp: 0,
            instance_id: 1,
            random_seed: 42,
            map_name: map_name.to_string(),
            script_hash,
            script_payload,
        }),
        frames,
        checkpoints,
    }
}

fn compute_script_free_checkpoints(frames: &[ReplayTickFrame], ticks: &[u64]) -> Vec<ReplayCheckpoint> {
    let mut inst = Instance::new(1, 30, 60, 42);
    let end_tick = ticks.iter().copied().max().unwrap_or(0);
    let mut cps = Vec::new();
    for tick in 0..=end_tick {
        for frame in frames.iter().filter(|f| f.tick == tick) {
            for entry in &frame.entries {
                inst.apply_replay_entry(entry).unwrap();
            }
        }
        inst.tick_without_timeouts(tick).unwrap();
        if ticks.contains(&tick) {
            cps.push(ReplayCheckpoint {
                tick,
                state_sha256: compute_canonical_state_hash(&inst, tick).to_vec(),
                active_entities: inst.entities.len() as u32,
            });
        }
    }
    cps
}

fn compute_scripted_checkpoints(
    script: &str,
    frames: &[ReplayTickFrame],
    ticks: &[u64],
) -> Vec<ReplayCheckpoint> {
    let mut inst = Instance::new(1, 30, 60, 42);
    inst.load_script(script).unwrap();
    let end_tick = ticks.iter().copied().max().unwrap_or(0);
    let mut cps = Vec::new();
    for tick in 0..=end_tick {
        for frame in frames.iter().filter(|f| f.tick == tick) {
            for entry in &frame.entries {
                inst.apply_replay_entry(entry).unwrap();
            }
        }
        inst.tick_without_timeouts(tick).unwrap();
        if ticks.contains(&tick) {
            cps.push(ReplayCheckpoint {
                tick,
                state_sha256: compute_canonical_state_hash(&inst, tick).to_vec(),
                active_entities: inst.entities.len() as u32,
            });
        }
    }
    cps
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loci2d"))
        .env("LOCI_LOG", "info")
        .env_remove("RUST_LOG")
        .env_remove("SCRIPT_PATH")
        .args(args)
        .output()
        .expect("run loci2d CLI")
}

fn combined_logs(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn f02_error_variants_and_cli_markers() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Decode error
    let bad_proto_path = dir.path().join("bad_proto.loci");
    std::fs::write(&bad_proto_path, [0xff, 0xff, 0xff]).unwrap();
    let err = ReplayPlayer::load_from_file(&bad_proto_path).err().unwrap();
    assert!(matches!(err, ReplayError::Decode(_)));
    let out = run_cli(&["--replay", bad_proto_path.to_str().unwrap(), "--verify"]);
    assert_eq!(out.status.code(), Some(1));
    let logs = combined_logs(&out);
    assert!(!logs.contains("Desync Tick:"));
    assert!(!logs.contains("✅"));

    // 2. I/O error
    let missing_path = dir.path().join("does_not_exist.loci");
    let err = ReplayPlayer::load_from_file(&missing_path).err().unwrap();
    assert!(matches!(err, ReplayError::Io(_)));

    // 3. Format error (bad version)
    let mut bad_ver = build_v1_replay_file("test_map", String::new(), String::new(), vec![], vec![]);
    bad_ver.header.as_mut().unwrap().version = 9;
    let bad_ver_path = dir.path().join("bad_ver.loci");
    std::fs::write(&bad_ver_path, bad_ver.encode_to_vec()).unwrap();
    let err = ReplayPlayer::load_from_file(&bad_ver_path).err().unwrap();
    assert!(matches!(err, ReplayError::Format { .. }));
    assert!(err.to_string().contains("Unsupported replay version: 9"));
    let out = run_cli(&["--replay", bad_ver_path.to_str().unwrap(), "--verify"]);
    assert_eq!(out.status.code(), Some(1));
    let logs = combined_logs(&out);
    assert!(!logs.contains("Desync Tick:"));
    assert!(!logs.contains("✅"));

    // 4. Unverifiable (0 checkpoints) checked BEFORE script checks, while CSV/broadcast still work
    let no_cp = build_v1_replay_file(
        "test_map",
        "bad_expected_hash".to_string(),
        "corrupted_payload".to_string(),
        vec![ReplayTickFrame {
            tick: 0,
            entries: vec![join_entry(1, "Alice")],
        }],
        vec![],
    );
    let no_cp_path = dir.path().join("no_cp.loci");
    std::fs::write(&no_cp_path, no_cp.encode_to_vec()).unwrap();
    let mut player = ReplayPlayer::load_from_file(&no_cp_path).unwrap();
    let err = player.verify_determinism().unwrap_err();
    assert!(matches!(err, ReplayError::Unverifiable(_)));
    assert!(err.to_string().contains("no checkpoints"));

    let out = run_cli(&[
        "--replay",
        no_cp_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--verify",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let logs = combined_logs(&out);
    assert!(logs.contains("no checkpoints"));
    assert!(!logs.contains("Desync Tick:"));
    assert!(!logs.contains("✅"));

    // Valid 0-checkpoint replay still succeeds in CSV and broadcast
    let valid_no_cp = build_v1_replay_file(
        "script_free_map",
        String::new(),
        String::new(),
        vec![ReplayTickFrame {
            tick: 0,
            entries: vec![join_entry(1, "Alice")],
        }],
        vec![],
    );
    let valid_no_cp_path = dir.path().join("valid_no_cp.loci");
    std::fs::write(&valid_no_cp_path, valid_no_cp.encode_to_vec()).unwrap();
    let csv_path = dir.path().join("valid_no_cp.csv");
    let out = run_cli(&[
        "--replay",
        valid_no_cp_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--export-csv",
        csv_path.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", combined_logs(&out));
    assert!(csv_path.exists());

    // 5. Real Desync alone emits `Desync Tick:`
    let frames = vec![ReplayTickFrame {
        tick: 0,
        entries: vec![join_entry(1, "Alice")],
    }];
    let desync_file = build_v1_replay_file(
        "script_free_map",
        String::new(),
        String::new(),
        frames,
        vec![ReplayCheckpoint {
            tick: 2,
            state_sha256: vec![0xAB; 32],
            active_entities: 1,
        }],
    );
    let desync_path = dir.path().join("desync.loci");
    std::fs::write(&desync_path, desync_file.encode_to_vec()).unwrap();
    let out = run_cli(&[
        "--replay",
        desync_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--verify",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let logs = combined_logs(&out);
    assert!(logs.contains("Desync Tick:         2"), "got:\n{logs}");
}

#[test]
fn f01_script_validation_matrix_v1() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
        INIT_COUNT = (INIT_COUNT or 0) + 1
        function on_init()
            Loci.Commands.set_global("init_ok", "true")
        end
    "#;
    let script_hash = Instance::hash_script_payload(script);
    let frames = vec![ReplayTickFrame {
        tick: 0,
        entries: vec![join_entry(1, "Alice")],
    }];
    let cps = compute_scripted_checkpoints(script, &frames, &[1]);

    // Write matching local script file & directory bundle
    let local_file = dir.path().join("match.lua");
    std::fs::write(&local_file, script).unwrap();
    let scripts_dir = dir.path().join("scripts");
    let map_dir = scripts_dir.join("f01_map");
    std::fs::create_dir_all(&map_dir).unwrap();
    std::fs::write(map_dir.join("main.lua"), script).unwrap();
    let bundle_payload = Instance::prepare_script_payload_from_file(map_dir.join("main.lua")).unwrap();
    let bundle_hash = Instance::hash_script_payload(&bundle_payload);
    let bundle_cps = compute_scripted_checkpoints(&bundle_payload, &frames, &[1]);

    // Row 1: Matching embedded -> pass & on_init once
    let matching = build_v1_replay_file(
        "f01_map",
        script_hash.clone(),
        script.to_string(),
        frames.clone(),
        cps.clone(),
    );
    let mut player = ReplayPlayer::from_bytes(&matching.encode_to_vec()).unwrap();
    let inst = player
        .prepare_instance(ReplayScriptSelection::Embedded, false)
        .unwrap();
    let init_count: i64 = inst.script_engine.lua().globals().get("INIT_COUNT").unwrap();
    assert_eq!(init_count, 1);
    player.verify_determinism().unwrap();

    // Row 1b: Matching local bundle -> pass & logs local source
    let matching_bundle = build_v1_replay_file(
        "f01_map",
        bundle_hash.clone(),
        bundle_payload.clone(),
        frames.clone(),
        bundle_cps.clone(),
    );
    let bundle_path = dir.path().join("matching_bundle.loci");
    std::fs::write(&bundle_path, matching_bundle.encode_to_vec()).unwrap();
    let out = run_cli(&[
        "--replay",
        bundle_path.to_str().unwrap(),
        "--scripts-dir",
        scripts_dir.to_str().unwrap(),
        "--verify",
    ]);
    assert!(out.status.success(), "{}", combined_logs(&out));
    assert!(combined_logs(&out).contains("Loading local script bundle from"));

    // Row 2: Corrupted embedded payload rejected even with matching local override or prepared instance
    let corrupted_emb = build_v1_replay_file(
        "f01_map",
        script_hash.clone(),
        format!("{script}\n-- tampered"),
        frames.clone(),
        cps.clone(),
    );
    let mut player = ReplayPlayer::from_bytes(&corrupted_emb.encode_to_vec()).unwrap();
    assert!(matches!(
        player.prepare_instance(ReplayScriptSelection::ExplicitPath(&local_file), false),
        Err(ReplayError::ScriptMismatch { .. })
    ));
    let mut prepared = Instance::new(1, 30, 60, 42);
    prepared.load_script(script).unwrap();
    assert!(matches!(
        player.verify_determinism_with_instance(&mut prepared),
        Err(ReplayError::ScriptMismatch { .. })
    ));
    let csv_guard = dir.path().join("must_not_truncate.csv");
    std::fs::write(&csv_guard, "sentinel").unwrap();
    assert!(matches!(
        player.export_csv_with_instance(&mut prepared, &csv_guard),
        Err(ReplayError::ScriptMismatch { .. })
    ));
    assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "sentinel");

    // Row 3: Matching embedded + missing explicit override or wrong local bundle -> fail without fallback
    let other_dir = dir.path().join("wrong_scripts");
    let wrong_map_dir = other_dir.join("f01_map");
    std::fs::create_dir_all(&wrong_map_dir).unwrap();
    std::fs::write(wrong_map_dir.join("main.lua"), "function on_init() end").unwrap();

    let mut player = ReplayPlayer::from_bytes(&matching.encode_to_vec()).unwrap();
    let missing_override = dir.path().join("missing.lua");
    assert!(matches!(
        player.prepare_instance(ReplayScriptSelection::ExplicitPath(&missing_override), false),
        Err(ReplayError::ScriptMismatch { actual_hash: None, .. })
    ));
    assert!(matches!(
        player.prepare_instance(ReplayScriptSelection::LocalDirOrEmbedded(&other_dir), false),
        Err(ReplayError::ScriptMismatch { .. })
    ));
    let mut uninit = Instance::new(1, 30, 60, 42);
    assert!(matches!(
        player.verify_determinism_with_instance(&mut uninit),
        Err(ReplayError::ScriptMismatch { actual_hash: None, .. })
    ));

    // Row 4: Absent embedded + hash present + matching local script or prepared instance -> pass (legacy v1)
    let legacy_no_payload = build_v1_replay_file(
        "f01_map",
        script_hash.clone(),
        String::new(),
        frames.clone(),
        cps.clone(),
    );
    let mut player = ReplayPlayer::from_bytes(&legacy_no_payload.encode_to_vec()).unwrap();
    let mut inst = player
        .prepare_instance(ReplayScriptSelection::ExplicitPath(&local_file), false)
        .unwrap();
    player.verify_determinism_with_instance(&mut inst).unwrap();

    // Prepared instance with custom geometry & init counter must NOT re-run on_init
    let mut prepared_geo = Instance::new(1, 30, 60, 42);
    let custom_bounds = MapBounds::new(
        DeterministicVector2::from_i32(-25, -25),
        DeterministicVector2::from_i32(25, 25),
    );
    prepared_geo.set_map_bounds(custom_bounds.clone());
    prepared_geo.load_script(script).unwrap();
    let before_count: i64 = prepared_geo
        .script_engine
        .lua()
        .globals()
        .get("INIT_COUNT")
        .unwrap();
    assert_eq!(before_count, 1);
    let custom_cps = {
        let mut sim = Instance::new(1, 30, 60, 42);
        sim.set_map_bounds(custom_bounds.clone());
        sim.load_script(script).unwrap();
        sim.apply_replay_entry(&frames[0].entries[0]).unwrap();
        sim.tick_without_timeouts(0).unwrap();
        vec![ReplayCheckpoint {
            tick: 0,
            state_sha256: compute_canonical_state_hash(&sim, 0).to_vec(),
            active_entities: 1,
        }]
    };
    let geo_file = build_v1_replay_file(
        "f01_map",
        script_hash.clone(),
        String::new(),
        frames.clone(),
        custom_cps,
    );
    let mut geo_player = ReplayPlayer::from_bytes(&geo_file.encode_to_vec()).unwrap();
    geo_player
        .verify_determinism_with_instance(&mut prepared_geo)
        .unwrap();
    let after_count: i64 = prepared_geo
        .script_engine
        .lua()
        .globals()
        .get("INIT_COUNT")
        .unwrap();
    assert_eq!(after_count, 1);
    assert_eq!(prepared_geo.map_bounds, custom_bounds);

    // Row 5: Absent embedded + hash present + no script -> fail even if checkpoints would match
    let mut player = ReplayPlayer::from_bytes(&legacy_no_payload.encode_to_vec()).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::ScriptMismatch { actual_hash: None, .. })
    ));

    // Row 6: Absent embedded + empty hash + no script -> pass; reject unexpected script or payload
    let free_cps = compute_script_free_checkpoints(&frames, &[0]);
    let script_free = build_v1_replay_file(
        "script_free_map",
        String::new(),
        String::new(),
        frames.clone(),
        free_cps.clone(),
    );
    let mut player = ReplayPlayer::from_bytes(&script_free.encode_to_vec()).unwrap();
    player.verify_determinism().unwrap();
    let mut unexpected_inst = Instance::new(1, 30, 60, 42);
    unexpected_inst.load_script(script).unwrap();
    assert!(matches!(
        player.verify_determinism_with_instance(&mut unexpected_inst),
        Err(ReplayError::ScriptMismatch { .. })
    ));
    let payload_with_empty_hash = build_v1_replay_file(
        "script_free_map",
        String::new(),
        script.to_string(),
        frames.clone(),
        free_cps,
    );
    let mut player = ReplayPlayer::from_bytes(&payload_with_empty_hash.encode_to_vec()).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::ScriptMismatch { .. })
    ));

    // Row 7: Matching hash + syntax error & failing on_init -> ScriptInitialization
    let bad_syntax = "function on_init( broken";
    let bad_syntax_file = build_v1_replay_file(
        "f01_map",
        Instance::hash_script_payload(bad_syntax),
        bad_syntax.to_string(),
        frames.clone(),
        vec![ReplayCheckpoint {
            tick: 0,
            state_sha256: vec![0; 32],
            active_entities: 0,
        }],
    );
    let bad_syntax_path = dir.path().join("bad_syntax.loci");
    std::fs::write(&bad_syntax_path, bad_syntax_file.encode_to_vec()).unwrap();
    let mut player = ReplayPlayer::load_from_file(&bad_syntax_path).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::ScriptInitialization { .. })
    ));
    let out = run_cli(&[
        "--replay",
        bad_syntax_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--verify",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!combined_logs(&out).contains("Desync Tick:"));

    let bad_init = "function on_init() error('init boom') end";
    let bad_init_file = build_v1_replay_file(
        "f01_map",
        Instance::hash_script_payload(bad_init),
        bad_init.to_string(),
        frames,
        vec![ReplayCheckpoint {
            tick: 0,
            state_sha256: vec![0; 32],
            active_entities: 0,
        }],
    );
    let mut player = ReplayPlayer::from_bytes(&bad_init_file.encode_to_vec()).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::ScriptInitialization { .. })
    ));

    // CLI broadcast failure exits 1 without printing completion
    let out = run_cli(&[
        "--replay",
        bad_syntax_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--broadcast",
        "127.0.0.1:0",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!combined_logs(&out).contains("Replay broadcast completed"));
}

#[test]
fn p11_fatal_entry_and_simulation_errors_vs_pr63_rejection() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Fatal error inside on_move_intent even though checkpoint hash matches canonical state
    let intent_err_script = r#"
        function on_move_intent(entity_id, dx, dy)
            error("move boom")
        end
    "#;
    let frames = vec![
        ReplayTickFrame {
            tick: 0,
            entries: vec![join_entry(1, "Alice")],
        },
        ReplayTickFrame {
            tick: 1,
            entries: vec![move_entry(1, 1.0, 0.0)],
        },
    ];
    let matching_cps = compute_script_free_checkpoints(&frames, &[0, 1]);
    let intent_err_file = build_v1_replay_file(
        "p11_intent_err",
        Instance::hash_script_payload(intent_err_script),
        intent_err_script.to_string(),
        frames.clone(),
        matching_cps,
    );
    let intent_err_path = dir.path().join("intent_err.loci");
    std::fs::write(&intent_err_path, intent_err_file.encode_to_vec()).unwrap();

    let mut player = ReplayPlayer::load_from_file(&intent_err_path).unwrap();
    let err = player.verify_determinism().unwrap_err();
    assert!(
        matches!(
            &err,
            ReplayError::Execution {
                tick: 1,
                entry_index: Some(0),
                entity_id: Some(1),
                ..
            }
        ),
        "unexpected error: {err:?}"
    );

    let csv_path = dir.path().join("intent_err.csv");
    let err = player.export_csv(&csv_path).unwrap_err();
    assert!(matches!(
        err,
        ReplayError::Execution {
            tick: 1,
            entry_index: Some(0),
            entity_id: Some(1),
            ..
        }
    ));
    let csv_text = std::fs::read_to_string(&csv_path).unwrap();
    assert!(csv_text.lines().any(|l| l.starts_with("0,1,Alice,")));
    assert!(!csv_text.lines().any(|l| l.starts_with("1,")));

    // Broadcast must fail at tick 1 without emitting tick 1 or terminal frames
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let broadcast_addr = socket.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let net_sock = Arc::clone(&socket);
    thread::spawn(move || run_server(net_sock, tx));
    let running = Arc::new(AtomicBool::new(true));
    let err = player
        .broadcast_live(socket, rx, 10.0, 8, running)
        .unwrap_err();
    assert!(matches!(
        err,
        ReplayError::Execution {
            tick: 1,
            entry_index: Some(0),
            entity_id: Some(1),
            ..
        }
    ));
    let _ = broadcast_addr;

    // CLI verify & export-csv both exit 1 without Desync Tick or success
    let out = run_cli(&[
        "--replay",
        intent_err_path.to_str().unwrap(),
        "--scripts-dir",
        "/nonexistent",
        "--verify",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let logs = combined_logs(&out);
    assert!(!logs.contains("Desync Tick:"));
    assert!(!logs.contains("✅"));
    assert!(logs.contains("tick 1"));

    // 2. Fatal error inside on_tick (simulation error, no entry index)
    let tick_err_script = r#"
        function on_tick(tick)
            if tick == 1 then
                error("sim boom")
            end
        end
    "#;
    let tick_err_file = build_v1_replay_file(
        "p11_tick_err",
        Instance::hash_script_payload(tick_err_script),
        tick_err_script.to_string(),
        frames.clone(),
        compute_script_free_checkpoints(&frames, &[0, 1]),
    );
    let mut player = ReplayPlayer::from_bytes(&tick_err_file.encode_to_vec()).unwrap();
    let err = player.verify_determinism().unwrap_err();
    assert!(matches!(
        err,
        ReplayError::Execution {
            tick: 1,
            entry_index: None,
            entity_id: None,
            ..
        }
    ));

    // Broadcast with spectator ensures failed tick 1 is not sent
    let spec_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    spec_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let srv_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let srv_addr = srv_sock.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let net_sock = Arc::clone(&srv_sock);
    thread::spawn(move || run_server(net_sock, tx));
    let ping = loci2d::network::GamePacket {
        sequence_id: 1,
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
    spec_sock.send_to(&ping.encode_to_vec(), srv_addr).unwrap();
    thread::sleep(Duration::from_millis(20));
    let running = Arc::new(AtomicBool::new(true));
    let err = player
        .broadcast_live(srv_sock, rx, 10.0, 8, running)
        .unwrap_err();
    assert!(matches!(
        err,
        ReplayError::Execution {
            tick: 1,
            entry_index: None,
            entity_id: None,
            ..
        }
    ));
    let mut buf = [0u8; 2048];
    while let Ok((n, _)) = spec_sock.recv_from(&mut buf) {
        if let Ok(pkt) = ServerPacket::decode(&buf[..n])
            && let Some(server_packet::Payload::WorldState(ws)) = pkt.payload
        {
            assert!(
                ws.tick < 1,
                "failed tick {} must not be broadcast to spectators",
                ws.tick
            );
        }
    }

    // 3. PR #63 control: callback returns false after mutating Lua counter -> runs once and verifies
    let reject_script = r#"
        local count = 0
        function on_move_intent(entity_id, dx, dy)
            count = count + 1
            Loci.Commands.set_global("reject_count", tostring(count))
            return false, "blocked"
        end
        function on_tick(tick)
            if count > 0 and tick == 2 then
                Loci.Commands.set_global("seen_after_reject", tostring(count))
            end
        end
    "#;
    let reject_frames = vec![
        ReplayTickFrame {
            tick: 0,
            entries: vec![join_entry(1, "Alice")],
        },
        ReplayTickFrame {
            tick: 1,
            entries: vec![move_entry(1, 1.0, 0.0)],
        },
    ];
    let reject_cps = compute_scripted_checkpoints(reject_script, &reject_frames, &[1, 2]);
    let reject_file = build_v1_replay_file(
        "pr63_control",
        Instance::hash_script_payload(reject_script),
        reject_script.to_string(),
        reject_frames,
        reject_cps,
    );
    let mut player = ReplayPlayer::from_bytes(&reject_file.encode_to_vec()).unwrap();
    let mut inst = player
        .prepare_instance(ReplayScriptSelection::Embedded, false)
        .unwrap();
    let report = player.verify_determinism_with_instance(&mut inst).unwrap();
    assert_eq!(report.verified_checkpoints, 2);
    assert_eq!(
        inst.globals.get("seen_after_reject").map(String::as_str),
        Some("1")
    );
}

fn build_replay_with_version(
    version: u32,
    map_name: &str,
    script_hash: String,
    script_payload: String,
    frames: Vec<ReplayTickFrame>,
    checkpoints: Vec<ReplayCheckpoint>,
) -> ReplayFile {
    ReplayFile {
        header: Some(ReplayHeader {
            magic: "LOCI_REPLAY".to_string(),
            version,
            tick_rate: 30,
            start_timestamp: 0,
            instance_id: 1,
            random_seed: 42,
            map_name: map_name.to_string(),
            script_hash,
            script_payload,
        }),
        frames,
        checkpoints,
    }
}

fn run_cli_in_dir(cwd: &std::path::Path, envs: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loci2d"));
    cmd.current_dir(cwd)
        .env("LOCI_LOG", "info")
        .env_remove("RUST_LOG")
        .env_remove("SCRIPT_PATH")
        .env_remove("SCRIPTS_DIR")
        .args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run loci2d CLI")
}

#[cfg(unix)]
struct RestoreModeGuard {
    path: std::path::PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for RestoreModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

#[test]
fn r01_local_autodiscovery_containment_and_embedded_only() {
    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().join("clean_cwd");
    std::fs::create_dir_all(&workdir).unwrap();

    let script = r#"
        function on_init()
            Loci.Commands.set_global("r01_mode", "ok")
        end
    "#;
    let divergent_script = r#"
        function on_init()
            Loci.Commands.set_global("r01_mode", "divergent")
        end
    "#;
    let bad_lua = "function on_init( broken";

    let frames = vec![ReplayTickFrame {
        tick: 0,
        entries: vec![join_entry(1, "Alice")],
    }];

    // Prepare a real VFS bundle for simple and nested relative map tests
    let scripts_root = dir.path().join("scripts");
    let simple_dir = scripts_root.join("simple_map");
    let nested_dir = scripts_root.join("season1").join("nested_map");
    std::fs::create_dir_all(&simple_dir).unwrap();
    std::fs::create_dir_all(&nested_dir).unwrap();
    std::fs::write(simple_dir.join("main.lua"), script).unwrap();
    std::fs::write(nested_dir.join("main.lua"), script).unwrap();
    let bundle_payload =
        Instance::prepare_script_payload_from_file(simple_dir.join("main.lua")).unwrap();
    let bundle_hash = Instance::hash_script_payload(&bundle_payload);
    let bundle_cps = compute_scripted_checkpoints(&bundle_payload, &frames, &[0, 1]);

    // External dir holding a divergent main.lua (outside scripts_root)
    let external_dir = dir.path().join("external_abs");
    std::fs::create_dir_all(&external_dir).unwrap();
    std::fs::write(external_dir.join("main.lua"), divergent_script).unwrap();

    // Exact review repro: copy synthetic_v1_control.loci, change only header.map_name to external_dir
    let orig_v1_bytes = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/synthetic_v1_control.loci"),
    )
    .unwrap();
    let mut abs_v1 = ReplayFile::decode(&orig_v1_bytes[..]).unwrap();
    abs_v1.header.as_mut().unwrap().map_name = external_dir.to_str().unwrap().to_string();
    let abs_v1_path = dir.path().join("abs_map_v1.loci");
    std::fs::write(&abs_v1_path, abs_v1.encode_to_vec()).unwrap();

    // Must ignore absolute map_name in --verify, --export-csv, and --broadcast
    for extra in [
        vec!["--scripts-dir", "/nonexistent"],
        vec!["--scripts-dir", scripts_root.to_str().unwrap()],
        vec!["--embedded-only"],
    ] {
        let mut v_args = vec!["--replay", abs_v1_path.to_str().unwrap()];
        v_args.extend_from_slice(&extra);
        v_args.push("--verify");
        let out = run_cli_in_dir(&workdir, &[], &v_args);
        assert!(out.status.success(), "verify {extra:?}: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));

        let csv_out = dir.path().join("abs_out.csv");
        let mut c_args = vec!["--replay", abs_v1_path.to_str().unwrap()];
        c_args.extend_from_slice(&extra);
        c_args.extend_from_slice(&["--export-csv", csv_out.to_str().unwrap()]);
        let out = run_cli_in_dir(&workdir, &[], &c_args);
        assert!(out.status.success(), "csv {extra:?}: {}", combined_logs(&out));
        assert!(csv_out.exists());

        let mut b_args = vec!["--replay", abs_v1_path.to_str().unwrap()];
        b_args.extend_from_slice(&extra);
        b_args.extend_from_slice(&["--broadcast", "127.0.0.1:0", "--speed", "10.0"]);
        let out = run_cli_in_dir(&workdir, &[], &b_args);
        assert!(out.status.success(), "broadcast {extra:?}: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));
    }

    // Exercise both v1 and v2 across ineligible map names, simple/nested, divergent local, and env/.env
    for version in [1u32, 2u32] {
        // Simple & nested relative resolve locally when present and fall back when absent
        for map_name in ["simple_map", "season1/nested_map"] {
            let rf = build_replay_with_version(
                version,
                map_name,
                bundle_hash.clone(),
                bundle_payload.clone(),
                frames.clone(),
                bundle_cps.clone(),
            );
            let player = ReplayPlayer::from_bytes(&rf.encode_to_vec()).unwrap();
            assert!(player
                .prepare_instance(ReplayScriptSelection::LocalDirOrEmbedded(&scripts_root), false)
                .is_ok());
            assert!(player
                .prepare_instance(
                    ReplayScriptSelection::LocalDirOrEmbedded(&dir.path().join("empty_root")),
                    false
                )
                .is_ok());
        }

        // Ineligible metadata names remain valid in from_bytes and skip local auto-discovery
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("main.lua"), divergent_script).unwrap();
        for ineligible in [
            external_dir.to_str().unwrap(),
            "../outside",
            "simple_map/../../outside",
            "",
            ".",
        ] {
            let rf = build_replay_with_version(
                version,
                ineligible,
                bundle_hash.clone(),
                bundle_payload.clone(),
                frames.clone(),
                bundle_cps.clone(),
            );
            let player = ReplayPlayer::from_bytes(&rf.encode_to_vec()).unwrap();
            player
                .prepare_instance(ReplayScriptSelection::LocalDirOrEmbedded(&scripts_root), false)
                .unwrap_or_else(|e| panic!("v{version} map_name='{ineligible}' failed: {e}"));
        }

        // Unix symlink escaping tests (both map directory symlink and main.lua symlink)
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_root = dir.path().join(format!("sym_root_v{version}"));
            std::fs::create_dir_all(&sym_root).unwrap();
            symlink(&external_dir, sym_root.join("linked_dir")).unwrap();

            let linked_file_dir = sym_root.join("linked_file_map");
            std::fs::create_dir_all(&linked_file_dir).unwrap();
            symlink(
                external_dir.join("main.lua"),
                linked_file_dir.join("main.lua"),
            )
            .unwrap();

            for sym_map in ["linked_dir", "linked_file_map"] {
                let rf = build_replay_with_version(
                    version,
                    sym_map,
                    bundle_hash.clone(),
                    bundle_payload.clone(),
                    frames.clone(),
                    bundle_cps.clone(),
                );
                let player = ReplayPlayer::from_bytes(&rf.encode_to_vec()).unwrap();
                player
                    .prepare_instance(ReplayScriptSelection::LocalDirOrEmbedded(&sym_root), false)
                    .unwrap_or_else(|e| panic!("v{version} symlink '{sym_map}' escaped root: {e}"));
            }
        }

        // Eligible divergent local script fails default mode, passes --embedded-only (even with env + .env)
        let div_root = dir.path().join(format!("div_root_v{version}"));
        let div_map_dir = div_root.join("simple_map");
        std::fs::create_dir_all(&div_map_dir).unwrap();
        let div_main = div_map_dir.join("main.lua");
        std::fs::write(&div_main, divergent_script).unwrap();

        let rf = build_replay_with_version(
            version,
            "simple_map",
            bundle_hash.clone(),
            bundle_payload.clone(),
            frames.clone(),
            bundle_cps.clone(),
        );
        let rf_path = dir.path().join(format!("valid_bundle_v{version}.loci"));
        std::fs::write(&rf_path, rf.encode_to_vec()).unwrap();

        let csv_guard = dir.path().join(format!("guard_v{version}.csv"));
        std::fs::write(&csv_guard, "KEEP_ME").unwrap();

        // Default mode selects eligible divergent local script -> fails cleanly
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                rf_path.to_str().unwrap(),
                "--scripts-dir",
                div_root.to_str().unwrap(),
                "--verify",
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(!combined_logs(&out).contains("Desync Tick:"));
        assert!(!combined_logs(&out).contains("✅"));

        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                rf_path.to_str().unwrap(),
                "--scripts-dir",
                div_root.to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");

        // --embedded-only passes in verify, csv, and broadcast even with SCRIPT_PATH, SCRIPTS_DIR, AND .env
        let env_workdir = dir.path().join(format!("env_cwd_v{version}"));
        std::fs::create_dir_all(&env_workdir).unwrap();
        std::fs::write(
            env_workdir.join(".env"),
            format!(
                "SCRIPT_PATH={}\nSCRIPTS_DIR={}\n",
                div_main.display(),
                div_root.display()
            ),
        )
        .unwrap();
        let envs = [
            ("SCRIPT_PATH", div_main.to_str().unwrap()),
            ("SCRIPTS_DIR", div_root.to_str().unwrap()),
        ];

        let out = run_cli_in_dir(
            &env_workdir,
            &envs,
            &["--replay", rf_path.to_str().unwrap(), "--embedded-only", "--verify"],
        );
        assert!(out.status.success(), "v{version} embedded-only verify: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));

        let csv_emb = dir.path().join(format!("emb_v{version}.csv"));
        let out = run_cli_in_dir(
            &env_workdir,
            &envs,
            &[
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--export-csv",
                csv_emb.to_str().unwrap(),
            ],
        );
        assert!(out.status.success(), "v{version} embedded-only csv: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));
        assert!(csv_emb.exists());

        let out = run_cli_in_dir(
            &env_workdir,
            &envs,
            &[
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--broadcast",
                "127.0.0.1:0",
                "--speed",
                "10.0",
            ],
        );
        assert!(out.status.success(), "v{version} embedded-only broadcast: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));

        // Corrupted embedded payload + matching valid local script -> fails preserving CSV
        let corrupt_rf = build_replay_with_version(
            version,
            "simple_map",
            bundle_hash.clone(),
            format!("{bundle_payload} "),
            frames.clone(),
            bundle_cps.clone(),
        );
        let corrupt_path = dir.path().join(format!("corrupt_v{version}.loci"));
        std::fs::write(&corrupt_path, corrupt_rf.encode_to_vec()).unwrap();
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                corrupt_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");

        // Missing explicit script -> fails without fallback, preserves CSV
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                rf_path.to_str().unwrap(),
                "--script-path",
                dir.path().join("nope.lua").to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");

        // Syntax error in selected local script -> fails preserving CSV
        let bad_lua_path = dir.path().join(format!("bad_v{version}.lua"));
        std::fs::write(&bad_lua_path, bad_lua).unwrap();
        let bad_lua_rf = build_replay_with_version(
            version,
            "simple_map",
            Instance::hash_script_payload(bad_lua),
            bad_lua.to_string(),
            frames.clone(),
            bundle_cps.clone(),
        );
        let bad_lua_rf_path = dir.path().join(format!("bad_lua_v{version}.loci"));
        std::fs::write(&bad_lua_rf_path, bad_lua_rf.encode_to_vec()).unwrap();
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                bad_lua_rf_path.to_str().unwrap(),
                "--script-path",
                bad_lua_path.to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");

        // Unreadable eligible local script / dir (Unix non-root only) -> fails without fallback
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unrd_root = dir.path().join(format!("unrd_root_v{version}"));
            let unrd_map = unrd_root.join("simple_map");
            std::fs::create_dir_all(&unrd_map).unwrap();
            let unrd_main = unrd_map.join("main.lua");
            std::fs::write(&unrd_main, script).unwrap();

            // Check whether chmod 0o000 actually blocks reads (skipped if running as root)
            std::fs::set_permissions(&unrd_main, std::fs::Permissions::from_mode(0o000)).unwrap();
            let file_guard = RestoreModeGuard {
                path: unrd_main.clone(),
                mode: 0o644,
            };
            if std::fs::read_to_string(&unrd_main).is_err() {
                let out = run_cli_in_dir(
                    &workdir,
                    &[],
                    &[
                        "--replay",
                        rf_path.to_str().unwrap(),
                        "--scripts-dir",
                        unrd_root.to_str().unwrap(),
                        "--export-csv",
                        csv_guard.to_str().unwrap(),
                    ],
                );
                assert_eq!(out.status.code(), Some(1), "unreadable local main.lua must fail without fallback");
                assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");
            }
            drop(file_guard);

            std::fs::set_permissions(&unrd_map, std::fs::Permissions::from_mode(0o000)).unwrap();
            let dir_guard = RestoreModeGuard {
                path: unrd_map.clone(),
                mode: 0o755,
            };
            if std::fs::read_dir(&unrd_map).is_err() {
                let out = run_cli_in_dir(
                    &workdir,
                    &[],
                    &[
                        "--replay",
                        rf_path.to_str().unwrap(),
                        "--scripts-dir",
                        unrd_root.to_str().unwrap(),
                        "--verify",
                    ],
                );
                assert_eq!(out.status.code(), Some(1), "unreadable eligible map dir must fail without fallback");
                assert!(!combined_logs(&out).contains("✅"));
            }
            drop(dir_guard);
        }

        // Script-free (empty hash & empty payload) passes with --embedded-only
        let free_cps = compute_script_free_checkpoints(&frames, &[0]);
        let free_rf = build_replay_with_version(
            version,
            "script_free_map",
            String::new(),
            String::new(),
            frames.clone(),
            free_cps,
        );
        let free_path = dir.path().join(format!("free_v{version}.loci"));
        std::fs::write(&free_path, free_rf.encode_to_vec()).unwrap();
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &["--replay", free_path.to_str().unwrap(), "--embedded-only", "--verify"],
        );
        assert!(out.status.success(), "v{version} script-free embedded-only: {}", combined_logs(&out));

        // CLI argument conflicts in both orders
        for conflict_args in [
            vec![
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--script-path",
                div_main.to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
            vec![
                "--script-path",
                div_main.to_str().unwrap(),
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
            vec![
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--scripts-dir",
                div_root.to_str().unwrap(),
                "--verify",
            ],
            vec![
                "--scripts-dir",
                div_root.to_str().unwrap(),
                "--replay",
                rf_path.to_str().unwrap(),
                "--embedded-only",
                "--verify",
            ],
        ] {
            let out = run_cli_in_dir(&workdir, &[], &conflict_args);
            assert_eq!(out.status.code(), Some(1), "expected conflict for {conflict_args:?}");
            let logs = combined_logs(&out);
            assert!(logs.contains("cannot be combined"), "got: {logs}");
            assert_eq!(std::fs::read_to_string(&csv_guard).unwrap(), "KEEP_ME");
        }
    }

    // Legacy v1 hash-only: passes with local source, fails under --embedded-only
    let hash_only_v1 = build_replay_with_version(
        1,
        "simple_map",
        bundle_hash,
        String::new(),
        frames,
        bundle_cps,
    );
    let hash_only_path = dir.path().join("hash_only_v1.loci");
    std::fs::write(&hash_only_path, hash_only_v1.encode_to_vec()).unwrap();
    let out = run_cli_in_dir(
        &workdir,
        &[],
        &[
            "--replay",
            hash_only_path.to_str().unwrap(),
            "--scripts-dir",
            scripts_root.to_str().unwrap(),
            "--verify",
        ],
    );
    assert!(out.status.success(), "{}", combined_logs(&out));

    let out = run_cli_in_dir(
        &workdir,
        &[],
        &[
            "--replay",
            hash_only_path.to_str().unwrap(),
            "--embedded-only",
            "--verify",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!combined_logs(&out).contains("Desync Tick:"));

    // --embedded-only without --replay -> usage error
    for missing_replay in [
        vec!["--embedded-only"],
        vec!["--embedded-only", "--verify"],
    ] {
        let out = run_cli_in_dir(&workdir, &[], &missing_replay);
        assert_eq!(out.status.code(), Some(1));
        assert!(combined_logs(&out).contains("--embedded-only requires a replay file"));
    }
}

#[cfg(unix)]
#[test]
fn r01_internal_symlink_permission_denied_never_falls_back_to_embedded() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().join("cwd");
    std::fs::create_dir_all(&workdir).unwrap();

    let divergent_script = "function on_init() Loci.Commands.set_global('sym', 'divergent') end\n";
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Load original v1 and v2 fixture bytes (never modifying tests/fixtures/)
    let v1_orig = std::fs::read(manifest_dir.join("tests/fixtures/synthetic_v1_control.loci")).unwrap();
    let v2_orig = std::fs::read(manifest_dir.join("tests/fixtures/synthetic_v2_stop_movement.loci")).unwrap();

    let samples = [
        ("v1", "fixture_v1_arena", v1_orig.clone()),
        ("v2", "fixture_v2_stop", v2_orig.clone()),
    ];

    // Helper: assert default mode fails without fallback/CSV overwrite/broadcast start,
    // while --embedded-only succeeds.
    let assert_denied_blocks_fallback = |replay_path: &std::path::Path,
                                         scripts_root: &std::path::Path,
                                         csv_guard: &std::path::Path,
                                         label: &str| {
        // Rust API
        let player = ReplayPlayer::load_from_file(replay_path).unwrap();
        let err = player
            .prepare_instance(ReplayScriptSelection::LocalDirOrEmbedded(scripts_root), false)
            .unwrap_err();
        assert!(
            matches!(err, ReplayError::ScriptInitialization { .. }),
            "{label}: expected ScriptInitialization, got {err:?}"
        );

        // CLI --verify
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--verify",
            ],
        );
        assert_eq!(out.status.code(), Some(1), "{label} verify: {}", combined_logs(&out));
        let logs = combined_logs(&out);
        assert!(!logs.contains("Loading embedded script payload from replay header"), "{label} verify fell back: {logs}");
        assert!(!logs.contains("✅"), "{label} verify falsely succeeded: {logs}");
        assert!(!logs.contains("Desync Tick:"), "{label} verify emitted desync marker: {logs}");

        // CLI --export-csv
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--export-csv",
                csv_guard.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1), "{label} csv: {}", combined_logs(&out));
        assert_eq!(std::fs::read_to_string(csv_guard).unwrap(), "KEEP_ME", "{label} csv modified");

        // CLI --broadcast
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--broadcast",
                "127.0.0.1:0",
                "--speed",
                "10.0",
            ],
        );
        assert_eq!(out.status.code(), Some(1), "{label} broadcast: {}", combined_logs(&out));
        let logs = combined_logs(&out);
        assert!(!logs.contains("Replay broadcast started"), "{label} broadcast started: {logs}");
        assert!(!logs.contains("Replay broadcast completed"), "{label} broadcast completed: {logs}");

        // CLI --embedded-only must still succeed in all 3 modes
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &["--replay", replay_path.to_str().unwrap(), "--embedded-only", "--verify"],
        );
        assert!(out.status.success(), "{label} embedded-only verify: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));

        let csv_ok = dir.path().join(format!("{label}_ok.csv"));
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--embedded-only",
                "--export-csv",
                csv_ok.to_str().unwrap(),
            ],
        );
        assert!(out.status.success(), "{label} embedded-only csv: {}", combined_logs(&out));

        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--embedded-only",
                "--broadcast",
                "127.0.0.1:0",
                "--speed",
                "10.0",
            ],
        );
        assert!(out.status.success(), "{label} embedded-only broadcast: {}", combined_logs(&out));
    };

    // 1. File symlinks (relative internal & absolute internal) + resolvable external control
    for (tag, map_name, bytes) in &samples {
        let replay_path = dir.path().join(format!("file_sym_{tag}.loci"));
        std::fs::write(&replay_path, bytes).unwrap();
        let csv_guard = dir.path().join(format!("file_sym_{tag}.csv"));
        std::fs::write(&csv_guard, "KEEP_ME").unwrap();

        let outside_dir = dir.path().join(format!("outside_file_{tag}"));
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("main.lua"), divergent_script).unwrap();

        let scripts_root = dir.path().join(format!("scripts_file_{tag}"));
        let shared_dir = scripts_root.join("shared");
        let map_dir = scripts_root.join(map_name);
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::create_dir_all(&map_dir).unwrap();
        let shared_main = shared_dir.join("main.lua");
        std::fs::write(&shared_main, divergent_script).unwrap();
        let link_path = map_dir.join("main.lua");

        // Control: resolvable external relative symlink falls back cleanly to embedded
        symlink(format!("../../outside_file_{tag}/main.lua"), &link_path).unwrap();
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--verify",
            ],
        );
        assert!(out.status.success(), "file_sym_{tag} external control: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));
        std::fs::remove_file(&link_path).unwrap();

        for (mode_name, target) in [
            ("rel", std::path::PathBuf::from("../shared/main.lua")),
            ("abs", std::fs::canonicalize(&shared_main).unwrap()),
        ] {
            if link_path.symlink_metadata().is_ok() {
                std::fs::remove_file(&link_path).unwrap();
            }
            symlink(&target, &link_path).unwrap();

            // Accessible -> fails on script hash mismatch
            let out = run_cli_in_dir(
                &workdir,
                &[],
                &[
                    "--replay",
                    replay_path.to_str().unwrap(),
                    "--scripts-dir",
                    scripts_root.to_str().unwrap(),
                    "--verify",
                ],
            );
            assert_eq!(out.status.code(), Some(1));
            assert!(!combined_logs(&out).contains("Loading embedded script payload from replay header"));

            // Remove traverse/read permission on shared_dir
            std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let guard = RestoreModeGuard {
                path: shared_dir.clone(),
                mode: 0o755,
            };
            // Skip permission assertions only if OS allows access (e.g. root)
            if std::fs::canonicalize(&link_path).is_err() {
                assert_denied_blocks_fallback(
                    &replay_path,
                    &scripts_root,
                    &csv_guard,
                    &format!("file_{tag}_{mode_name}"),
                );
            }
            drop(guard);
        }
    }

    // 2. Intermediate directory symlinks (relative internal & absolute internal) + external control
    for (tag, orig_bytes) in [("v1", &v1_orig), ("v2", &v2_orig)] {
        let mut rf = ReplayFile::decode(&orig_bytes[..]).unwrap();
        rf.header.as_mut().unwrap().map_name = "group/link_dir/leaf".to_string();
        let replay_path = dir.path().join(format!("dir_sym_{tag}.loci"));
        std::fs::write(&replay_path, rf.encode_to_vec()).unwrap();
        let csv_guard = dir.path().join(format!("dir_sym_{tag}.csv"));
        std::fs::write(&csv_guard, "KEEP_ME").unwrap();

        let outside_map = dir.path().join(format!("outside_map_{tag}"));
        std::fs::create_dir_all(outside_map.join("leaf")).unwrap();
        std::fs::write(outside_map.join("leaf/main.lua"), divergent_script).unwrap();

        let scripts_root = dir.path().join(format!("scripts_dir_{tag}"));
        let shared_parent = scripts_root.join("shared_parent");
        let target_dir = shared_parent.join("target_dir");
        let group_dir = scripts_root.join("group");
        std::fs::create_dir_all(target_dir.join("leaf")).unwrap();
        std::fs::create_dir_all(&group_dir).unwrap();
        std::fs::write(target_dir.join("leaf/main.lua"), divergent_script).unwrap();
        let link_dir = group_dir.join("link_dir");

        // Control: resolvable external relative intermediate directory symlink falls back cleanly
        symlink(format!("../../outside_map_{tag}"), &link_dir).unwrap();
        let out = run_cli_in_dir(
            &workdir,
            &[],
            &[
                "--replay",
                replay_path.to_str().unwrap(),
                "--scripts-dir",
                scripts_root.to_str().unwrap(),
                "--verify",
            ],
        );
        assert!(out.status.success(), "dir_sym_{tag} external control: {}", combined_logs(&out));
        assert!(combined_logs(&out).contains("Loading embedded script payload from replay header"));
        std::fs::remove_file(&link_dir).unwrap();

        for (mode_name, target) in [
            ("rel", std::path::PathBuf::from("../shared_parent/target_dir")),
            ("abs", std::fs::canonicalize(&target_dir).unwrap()),
        ] {
            if link_dir.symlink_metadata().is_ok() {
                std::fs::remove_file(&link_dir).unwrap();
            }
            symlink(&target, &link_dir).unwrap();

            // Remove traverse/read permission on shared_parent
            std::fs::set_permissions(&shared_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
            let guard = RestoreModeGuard {
                path: shared_parent.clone(),
                mode: 0o755,
            };
            if std::fs::canonicalize(&link_dir).is_err() {
                assert_denied_blocks_fallback(
                    &replay_path,
                    &scripts_root,
                    &csv_guard,
                    &format!("dir_{tag}_{mode_name}"),
                );
            }
            drop(guard);
        }
    }
}
