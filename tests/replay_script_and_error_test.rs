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
