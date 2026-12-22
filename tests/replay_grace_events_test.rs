use fixed::types::I16F16;
use loci2d::network::{
    ClientIntent, EngineEvent, JoinIntent, MoveIntent, MoveToPositionIntent, ReplayFile,
    ReplayIntentEntry, Vector2, client_intent, engine_event, run_server,
};
use loci2d::replay::{ReplayError, ReplayPlayer, ReplayRecorder, compute_canonical_state_hash};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use loci2d::world::session::SessionState;
use prost::Message;
use std::net::{SocketAddr, UdpSocket};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const GRACE_SCRIPT: &str = r#"
    move_calls = 0
    nav_calls = 0
    leave_calls = 0
    reject_next_move = false

    function on_init()
        Loci.Commands.set_global("g_keep", "42")
    end

    function on_player_join(entity_id)
        Loci.Commands.set_property(entity_id, "hp", "99")
    end

    function on_move_intent(entity_id, dx, dy)
        move_calls = move_calls + 1
        if reject_next_move then
            reject_next_move = false
            return false, "blocked"
        end
        Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
        return true
    end

    function on_nav_intent(entity_id, tx, ty)
        nav_calls = nav_calls + 1
        Loci.Commands.set_navigation_target(entity_id, { x = tx, y = ty })
        Loci.Commands.set_move_speed(entity_id, 2.0)
        return true
    end

    function on_player_leave(entity_id)
        leave_calls = leave_calls + 1
    end
"#;

fn join_intent(name: &str, token: &str) -> ClientIntent {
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

fn move_intent(dx: f32, dy: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: (dx * 65536.0) as i32,
                y_bits: (dy * 65536.0) as i32,
            }),
        })),
    }
}

fn nav_intent(tx: f32, ty: f32) -> ClientIntent {
    ClientIntent {
        intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(Vector2 {
                x_bits: I16F16::from_num(tx).to_bits(),
                y_bits: I16F16::from_num(ty).to_bits(),
            }),
        })),
    }
}

fn is_stop_movement(entry: &ReplayIntentEntry) -> bool {
    matches!(
        &entry.engine_event,
        Some(EngineEvent {
            event: Some(engine_event::Event::StopMovement(_))
        })
    )
}

fn is_disconnect(entry: &ReplayIntentEntry) -> bool {
    matches!(
        &entry.intent,
        Some(ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(_))
        })
    )
}

fn assert_tick_by_tick_parity(bytes: &[u8], live_hashes: &[(u64, [u8; 32])]) {
    let player = ReplayPlayer::from_bytes(bytes).expect("load recorded v2 replay");
    let mut replay_inst = Instance::new(1, 30, 60, 42);
    replay_inst
        .load_script(&player.header().script_payload)
        .expect("load embedded script");

    for &(tick, expected_hash) in live_hashes {
        for frame in player.frames().iter().filter(|f| f.tick == tick) {
            for entry in &frame.entries {
                replay_inst.apply_replay_entry(entry).unwrap();
            }
        }
        replay_inst.tick_without_timeouts(tick).unwrap();
        let actual_hash = compute_canonical_state_hash(&replay_inst, tick);
        assert_eq!(
            actual_hash, expected_hash,
            "live vs replay canonical hash diverged at tick {tick}"
        );
    }
}

#[test]
fn f03_single_monotonic_instant_boundaries_and_multi_session_sweep() {
    let timeout = Duration::from_secs(5);
    let grace = Duration::from_secs(10);
    let t0 = Instant::now();
    let t1 = t0 + timeout;
    let t2 = t1 + grace;
    // Older entered grace at t0 - 5s, so with 10s grace it expires at exactly t1 = t0 + 5s.
    let old_t0 = t0 - Duration::from_secs(10);

    let mut inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    inst.load_script(GRACE_SCRIPT).unwrap();

    let a1: SocketAddr = "127.0.0.1:41001".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:41002".parse().unwrap();
    let a3: SocketAddr = "127.0.0.1:41003".parse().unwrap();

    for (addr, name) in [(a1, "Alice"), (a2, "Bob"), (a3, "Older")] {
        assert!(matches!(
            inst.apply_intent(addr, join_intent(name, "")),
            ApplyIntentResult::Ok(Some(_))
        ));
        assert!(matches!(
            inst.apply_intent(addr, move_intent(1.0, 0.0)),
            ApplyIntentResult::Ok(Some(_))
        ));
    }

    // Align Alice & Bob to t0; put Older in grace far in the past so it expires at t1
    inst.sessions.get_mut(&a1).unwrap().last_seen = t0;
    inst.sessions.get_mut(&a2).unwrap().last_seen = t0;
    inst.sessions.get_mut(&a3).unwrap().last_seen = old_t0;
    let out_old = inst.sweep_timeouts_for_loop_outcome_at(old_t0 + timeout).unwrap();
    assert_eq!(out_old.entries.len(), 1);
    assert!(is_stop_movement(&out_old.entries[0]));
    assert!(out_old.grace_state_changed);

    // Reference instant earlier than last_seen with positive timeout -> no transition, no panic
    let earlier = t0.checked_sub(Duration::from_secs(1)).unwrap_or(t0);
    let out_early = inst.sweep_timeouts_for_loop_outcome_at(earlier).unwrap();
    assert!(out_early.entries.is_empty());

    // Just before t1: Alice & Bob stay active
    let pre_t1 = t1 - Duration::from_nanos(1);
    let out_pre = inst.sweep_timeouts_for_loop_outcome_at(pre_t1).unwrap();
    assert!(!out_pre.entries.iter().any(|e| e.entity_id == 1 || e.entity_id == 2));
    assert!(inst.sessions.contains_key(&a1));
    assert!(inst.sessions.contains_key(&a2));

    // Exactly at t1: Alice & Bob enter grace together with entered_at == t1; Older expires in same sweep
    let out_t1 = inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(out_t1.grace_state_changed);
    assert_eq!(out_t1.entries.len(), 3);
    assert_eq!(out_t1.entries[0].entity_id, 1);
    assert!(is_stop_movement(&out_t1.entries[0]));
    assert_eq!(out_t1.entries[1].entity_id, 2);
    assert!(is_stop_movement(&out_t1.entries[1]));
    assert_eq!(out_t1.entries[2].entity_id, 3);
    assert!(is_disconnect(&out_t1.entries[2]));
    assert_eq!(out_t1.entries[2].player_name, "Older");

    assert_eq!(
        inst.disconnected_sessions[&1].state,
        SessionState::GracePeriod { entered_at: t1 }
    );
    assert_eq!(
        inst.disconnected_sessions[&2].state,
        SessionState::GracePeriod { entered_at: t1 }
    );

    // Repeating sweep at t1 produces zero duplicate events
    let out_t1_repeat = inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(out_t1_repeat.entries.is_empty());
    assert!(!out_t1_repeat.grace_state_changed);

    // Just before t2: Alice & Bob still in grace
    let out_pre_t2 = inst
        .sweep_timeouts_for_loop_outcome_at(t2 - Duration::from_nanos(1))
        .unwrap();
    assert!(out_pre_t2.entries.is_empty());

    // Exactly at t2: both expire once with one on_player_leave each (total leaves = 3)
    let out_t2 = inst.sweep_timeouts_for_loop_outcome_at(t2).unwrap();
    assert!(!out_t2.grace_state_changed);
    assert_eq!(out_t2.entries.len(), 2);
    assert!(out_t2.entries.iter().all(is_disconnect));
    let leaves: i64 = inst.script_engine.lua().globals().get("leave_calls").unwrap();
    assert_eq!(leaves, 3);

    // Missing entity cleanup happens independently without duplicate Disconnect/leave
    let a4: SocketAddr = "127.0.0.1:41004".parse().unwrap();
    inst.apply_intent(a4, join_intent("Ghost", ""));
    inst.sessions.get_mut(&a4).unwrap().last_seen = t0;
    inst.remove_entity(4);
    let out_ghost = inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(out_ghost.entries.is_empty());
    assert!(!out_ghost.grace_state_changed);
    assert!(inst.disconnected_sessions.is_empty());
    let leaves_after: i64 = inst.script_engine.lua().globals().get("leave_calls").unwrap();
    assert_eq!(leaves_after, 3);
}

#[test]
fn f07_stop_movement_writes_empty_name_and_reader_ignores_override() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(5);
    let t2 = t1 + Duration::from_secs(10);

    let mut live = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    live.load_script(GRACE_SCRIPT).unwrap();
    let mut rec = ReplayRecorder::new(
        1,
        30,
        42,
        "f07_name".to_string(),
        60,
        live.script_hash.clone(),
        live.script_payload.clone(),
    );

    let addr: SocketAddr = "127.0.0.1:42001".parse().unwrap();
    let mut t0_entries = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(addr, join_intent("NamedHero", "")) {
        t0_entries.push(e);
    }
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(addr, move_intent(2.0, 0.0)) {
        t0_entries.push(e);
    }
    live.sessions.get_mut(&addr).unwrap().last_seen = t0;
    live.tick_without_timeouts(0).unwrap();
    rec.commit_completed_tick(0, t0_entries, false, &live);

    let o1 = live.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    live.tick_without_timeouts(1).unwrap();
    rec.commit_completed_tick(1, o1.entries, o1.grace_state_changed, &live);

    let o2 = live.sweep_timeouts_for_loop_outcome_at(t2).unwrap();
    live.tick_without_timeouts(2).unwrap();
    rec.commit_completed_tick(2, o2.entries, o2.grace_state_changed, &live);
    rec.record_state_checkpoint(2, &live);

    let bytes = rec.to_bytes().unwrap();
    let decoded = ReplayFile::decode(&bytes[..]).unwrap();
    assert_eq!(decoded.header.as_ref().unwrap().version, 2);
    let stop = &decoded.frames[1].entries[0];
    assert!(is_stop_movement(stop));
    assert_eq!(stop.entity_id, 1);
    assert_eq!(stop.player_name, "");
    let disc = &decoded.frames[2].entries[0];
    assert!(is_disconnect(disc));
    assert_eq!(disc.player_name, "NamedHero");

    // Mutate StopMovement player_name to a bogus non-empty string -> still targets entity_id 1
    let mut tampered = decoded;
    tampered.frames[1].entries[0].player_name = "DifferentPlayer".to_string();
    let mut player = ReplayPlayer::from_bytes(&tampered.encode_to_vec()).unwrap();
    player.verify_determinism().unwrap();
}

#[test]
fn p12_controlled_grace_nav_resume_isolation_cadence_and_negative_masking() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(5);
    let t2 = t1 + Duration::from_secs(10);

    // 1. Directional move + navigation + waypoints + resume + Lua rejection isolation
    let mut live = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    live.load_script(GRACE_SCRIPT).unwrap();
    let mut rec = ReplayRecorder::new(
        1,
        30,
        42,
        "p12_controlled".to_string(),
        60,
        live.script_hash.clone(),
        live.script_payload.clone(),
    );
    let mut live_hashes = Vec::new();

    let a_dir: SocketAddr = "127.0.0.1:43001".parse().unwrap();
    let a_nav: SocketAddr = "127.0.0.1:43002".parse().unwrap();
    let a_stat: SocketAddr = "127.0.0.1:43003".parse().unwrap();
    let a_rebind: SocketAddr = "127.0.0.1:43004".parse().unwrap();
    let a_resume: SocketAddr = "127.0.0.1:43005".parse().unwrap();

    // Tick 0: joins + directional move + nav target + stationary entity
    let mut e0 = Vec::new();
    let mut dir_token = String::new();
    for (addr, name) in [(a_dir, "Mover"), (a_nav, "Nav"), (a_stat, "Stationary")] {
        if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(addr, join_intent(name, "")) {
            e0.push(e);
        }
        if addr == a_dir {
            dir_token = live.sessions[&addr].session_token.clone();
        }
    }
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(a_dir, move_intent(3.0, 0.0)) {
        e0.push(e);
    }
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(a_nav, nav_intent(50.0, 0.0)) {
        e0.push(e);
    }

    // Active socket rebind on Mover must NOT emit StopMovement
    let mut rebind_token = dir_token.clone();
    if let ApplyIntentResult::Ok(Some(e)) =
        live.apply_intent(a_rebind, join_intent("Mover", &rebind_token))
    {
        e0.push(e);
    }
    rebind_token = live.sessions[&a_rebind].session_token.clone();

    // Same-address rejoin without epoch change must NOT emit StopMovement
    if let ApplyIntentResult::Ok(Some(e)) = live.apply_intent(a_stat, join_intent("Stationary", "")) {
        e0.push(e);
    }

    for addr in [a_rebind, a_nav, a_stat] {
        live.sessions.get_mut(&addr).unwrap().last_seen = t0;
    }
    live.tick_without_timeouts(0).unwrap();
    rec.commit_completed_tick(0, e0, false, &live);
    live_hashes.push((0, compute_canonical_state_hash(&live, 0)));

    // Record callback counts right before grace entry
    let move_before: i64 = live.script_engine.lua().globals().get("move_calls").unwrap();
    let nav_before: i64 = live.script_engine.lua().globals().get("nav_calls").unwrap();
    let leave_before: i64 = live.script_engine.lua().globals().get("leave_calls").unwrap();

    // Tick 1: zero client inputs; Nav (43002) & Mover (43004) enter grace in SocketAddr order, Stationary does NOT
    let o1 = live.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(o1.grace_state_changed);
    assert_eq!(o1.entries.len(), 2);
    assert!(is_stop_movement(&o1.entries[0]) && o1.entries[0].entity_id == 2);
    assert!(is_stop_movement(&o1.entries[1]) && o1.entries[1].entity_id == 1);
    // Preserved state & zero extra Lua callbacks
    assert_eq!(live.globals.get("g_keep").map(String::as_str), Some("42"));
    assert_eq!(
        live.get_entity(1).unwrap().properties.get("hp").map(String::as_str),
        Some("99")
    );
    assert_eq!(live.get_entity(1).unwrap().velocity, DeterministicVector2::ZERO);
    let nav_after_stop = live.get_entity(2).unwrap().navigation.as_ref().unwrap();
    assert!(nav_after_stop.target.is_none());
    assert!(nav_after_stop.waypoints.is_empty());
    assert_eq!(nav_after_stop.current_waypoint_index, 0);
    assert_eq!(
        live.script_engine.lua().globals().get::<i64>("move_calls").unwrap(),
        move_before
    );
    assert_eq!(
        live.script_engine.lua().globals().get::<i64>("nav_calls").unwrap(),
        nav_before
    );
    assert_eq!(
        live.script_engine.lua().globals().get::<i64>("leave_calls").unwrap(),
        leave_before
    );

    live.tick_without_timeouts(1).unwrap();
    let autosave_1 = rec.commit_completed_tick(1, o1.entries, o1.grace_state_changed, &live);
    assert!(!autosave_1, "grace-only checkpoint must not trigger autosave");
    live_hashes.push((1, compute_canonical_state_hash(&live, 1)));

    // Tick 2: resume Mover on new socket -> does NOT restore prior velocity
    let mut e2 = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) =
        live.apply_intent(a_resume, join_intent("Mover", &rebind_token))
    {
        e2.push(e);
    }
    assert_eq!(live.get_entity(1).unwrap().velocity, DeterministicVector2::ZERO);
    live.tick_without_timeouts(2).unwrap();
    rec.commit_completed_tick(2, e2, false, &live);
    live_hashes.push((2, compute_canonical_state_hash(&live, 2)));
    rec.record_state_checkpoint(2, &live);

    let bytes = rec.to_bytes().unwrap();
    assert_tick_by_tick_parity(&bytes, &live_hashes);
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    player.verify_determinism().unwrap();

    // CSV & broadcast parity on v2 replay
    let csv_path = dir.path().join("p12.csv");
    player.export_csv(&csv_path).unwrap();
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let net_sock = Arc::clone(&sock);
    thread::spawn(move || run_server(net_sock, tx));
    player
        .broadcast_live(sock, rx, 10.0, 4, Arc::new(AtomicBool::new(true)))
        .unwrap();

    // 2. Cadence check: interval 60, two qualifying stops at tick 70, zero inputs
    //    -> 2 ordered entries, 1 checkpoint at 70, periodic at 60 & 120, autosaves at 60 & 120 only
    let mut cad_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    cad_inst.load_script(GRACE_SCRIPT).unwrap();
    let mut cad_rec = ReplayRecorder::new(
        1,
        30,
        42,
        "cadence".into(),
        60,
        cad_inst.script_hash.clone(),
        cad_inst.script_payload.clone(),
    );
    let mut autosaves = Vec::new();
    for tick in 0..=120u64 {
        let mut entries = Vec::new();
        let mut grace_changed = false;
        if tick == 0 {
            let addr1: SocketAddr = "127.0.0.1:44001".parse().unwrap();
            let addr2: SocketAddr = "127.0.0.1:44002".parse().unwrap();
            if let ApplyIntentResult::Ok(Some(e)) = cad_inst.apply_intent(addr1, join_intent("P1", "")) {
                entries.push(e);
            }
            if let ApplyIntentResult::Ok(Some(e)) = cad_inst.apply_intent(addr2, join_intent("P2", "")) {
                entries.push(e);
            }
            if let ApplyIntentResult::Ok(Some(e)) = cad_inst.apply_intent(addr1, move_intent(1.0, 0.0)) {
                entries.push(e);
            }
            if let ApplyIntentResult::Ok(Some(e)) = cad_inst.apply_intent(addr2, move_intent(-1.0, 0.0)) {
                entries.push(e);
            }
            cad_inst.sessions.get_mut(&addr1).unwrap().last_seen = t0;
            cad_inst.sessions.get_mut(&addr2).unwrap().last_seen = t0;
        }
        if tick == 70 {
            let o = cad_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
            assert_eq!(o.entries.len(), 2);
            grace_changed = o.grace_state_changed;
            entries.extend(o.entries);
        }
        cad_inst.tick_without_timeouts(tick).unwrap();
        if cad_rec.commit_completed_tick(tick, entries, grace_changed, &cad_inst) {
            autosaves.push(tick);
        }
    }
    assert_eq!(autosaves, vec![60, 120]);
    assert_eq!(
        cad_rec.checkpoints().iter().map(|c| c.tick).collect::<Vec<_>>(),
        vec![60, 70, 120]
    );

    // 3. Simulated dropped entry: grace checkpoint still recorded independently
    let mut drop_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    drop_inst.load_script(GRACE_SCRIPT).unwrap();
    let mut drop_rec = ReplayRecorder::new(1, 30, 42, "drop".into(), 60, String::new(), String::new());
    let ad: SocketAddr = "127.0.0.1:45001".parse().unwrap();
    drop_inst.apply_intent(ad, join_intent("Drop", ""));
    drop_inst.apply_intent(ad, move_intent(1.0, 0.0));
    drop_inst.sessions.get_mut(&ad).unwrap().last_seen = t0;
    let o_drop = drop_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(o_drop.grace_state_changed);
    drop_inst.tick_without_timeouts(0).unwrap();
    // Drop entries on purpose; checkpoint at tick 0 must still be recorded & deduplicated on shutdown
    assert!(!drop_rec.commit_completed_tick(0, vec![], o_drop.grace_state_changed, &drop_inst));
    assert!(!drop_rec.record_state_checkpoint(0, &drop_inst));
    assert_eq!(drop_rec.checkpoints().iter().map(|c| c.tick).collect::<Vec<_>>(), vec![0]);

    // 4. Negative fixture (move at 0, grace at 1, expire at 2) & terminal-only masking control
    let mut neg_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    neg_inst.load_script(GRACE_SCRIPT).unwrap();
    let mut neg_rec = ReplayRecorder::new(
        1,
        30,
        42,
        "neg_mask".into(),
        60,
        neg_inst.script_hash.clone(),
        neg_inst.script_payload.clone(),
    );
    let an: SocketAddr = "127.0.0.1:46001".parse().unwrap();
    let mut n0 = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) = neg_inst.apply_intent(an, join_intent("Mask", "")) {
        n0.push(e);
    }
    if let ApplyIntentResult::Ok(Some(e)) = neg_inst.apply_intent(an, move_intent(2.0, 0.0)) {
        n0.push(e);
    }
    neg_inst.sessions.get_mut(&an).unwrap().last_seen = t0;
    neg_inst.tick_without_timeouts(0).unwrap();
    neg_rec.commit_completed_tick(0, n0, false, &neg_inst);

    let no1 = neg_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert_eq!(no1.entries.len(), 1);
    neg_inst.tick_without_timeouts(1).unwrap();
    neg_rec.commit_completed_tick(1, no1.entries, no1.grace_state_changed, &neg_inst);
    let live_hash_t1 = compute_canonical_state_hash(&neg_inst, 1);

    let no2 = neg_inst.sweep_timeouts_for_loop_outcome_at(t2).unwrap();
    assert_eq!(no2.entries.len(), 1);
    neg_inst.tick_without_timeouts(2).unwrap();
    neg_rec.commit_completed_tick(2, no2.entries, no2.grace_state_changed, &neg_inst);
    neg_rec.record_state_checkpoint(2, &neg_inst);
    let live_hash_t2 = compute_canonical_state_hash(&neg_inst, 2);

    let orig_bytes = neg_rec.to_bytes().unwrap();
    ReplayPlayer::from_bytes(&orig_bytes)
        .unwrap()
        .verify_determinism()
        .unwrap();

    // Copy 1: remove ONLY StopMovement, retain tick 1 & tick 2 checkpoints -> desync at tick 1
    let mut stripped = ReplayFile::decode(&orig_bytes[..]).unwrap();
    stripped.frames.retain(|f| f.tick != 1);
    let stripped_path = dir.path().join("stripped.loci");
    std::fs::write(&stripped_path, stripped.encode_to_vec()).unwrap();
    let err = ReplayPlayer::load_from_file(&stripped_path)
        .unwrap()
        .verify_determinism()
        .unwrap_err();
    assert!(
        matches!(err, ReplayError::Desync(ref r) if r.tick == 1),
        "expected desync at tick 1, got {err:?}"
    );
    let cli_out = Command::new(env!("CARGO_BIN_EXE_loci2d"))
        .env("LOCI_LOG", "info")
        .env_remove("RUST_LOG")
        .env_remove("SCRIPT_PATH")
        .args([
            "--replay",
            stripped_path.to_str().unwrap(),
            "--scripts-dir",
            "/nonexistent",
            "--verify",
        ])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(1));
    let cli_logs = format!(
        "{}\n{}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(cli_logs.contains("Desync Tick:         1"), "got:\n{cli_logs}");

    // Copy 2 (terminal-only masking control): remove StopMovement AND keep only tick 2 checkpoint
    let mut terminal_only = stripped.clone();
    terminal_only.checkpoints.retain(|cp| cp.tick == 2);
    let mut masked_inst = Instance::new(1, 30, 60, 42);
    masked_inst.load_script(GRACE_SCRIPT).unwrap();
    for frame in terminal_only.frames.iter().filter(|f| f.tick == 0) {
        for e in &frame.entries {
            masked_inst.apply_replay_entry(e).unwrap();
        }
    }
    masked_inst.tick_without_timeouts(0).unwrap();
    masked_inst.tick_without_timeouts(1).unwrap();
    assert_ne!(
        compute_canonical_state_hash(&masked_inst, 1),
        live_hash_t1,
        "tick 1 must differ in memory without StopMovement"
    );
    for frame in terminal_only.frames.iter().filter(|f| f.tick == 2) {
        for e in &frame.entries {
            masked_inst.apply_replay_entry(e).unwrap();
        }
    }
    masked_inst.tick_without_timeouts(2).unwrap();
    assert_eq!(
        compute_canonical_state_hash(&masked_inst, 2),
        live_hash_t2,
        "tick 2 matches after disconnect removes the entity"
    );
    ReplayPlayer::from_bytes(&terminal_only.encode_to_vec())
        .unwrap()
        .verify_determinism()
        .expect("terminal-only checkpoint hides tick 1 divergence");
}

#[test]
fn s6a_zero_grace_waypoint_only_reject_move_periodic_overlap_and_fatal_midtick() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(5);

    // 1. Zero-grace timeout disconnects immediately without StopMovement or grace checkpoint
    let mut zero_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(0);
    zero_inst.load_script(GRACE_SCRIPT).unwrap();
    let az: SocketAddr = "127.0.0.1:47001".parse().unwrap();
    zero_inst.apply_intent(az, join_intent("Zero", ""));
    zero_inst.apply_intent(az, move_intent(2.0, 0.0));
    zero_inst.sessions.get_mut(&az).unwrap().last_seen = t0;
    let oz = zero_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(!oz.grace_state_changed);
    assert_eq!(oz.entries.len(), 1);
    assert!(is_disconnect(&oz.entries[0]));
    assert!(!is_stop_movement(&oz.entries[0]));

    // 2. Waypoint-only / non-zero current_waypoint_index with zero velocity still triggers StopMovement
    let mut wp_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    wp_inst.load_script(GRACE_SCRIPT).unwrap();
    let aw: SocketAddr = "127.0.0.1:47002".parse().unwrap();
    wp_inst.apply_intent(aw, join_intent("Walker", ""));
    wp_inst.entities.get_mut(&1).unwrap().velocity = DeterministicVector2::ZERO;
    let nav = wp_inst.entities.get_mut(&1).unwrap().navigation.as_mut().unwrap();
    nav.waypoints.push(DeterministicVector2::from_i32(10, 0));
    nav.current_waypoint_index = 1;
    wp_inst.sessions.get_mut(&aw).unwrap().last_seen = t0;
    let ow = wp_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(ow.grace_state_changed);
    assert_eq!(ow.entries.len(), 1);
    assert!(is_stop_movement(&ow.entries[0]));
    let nav_after = wp_inst.get_entity(1).unwrap().navigation.as_ref().unwrap();
    assert!(nav_after.target.is_none());
    assert!(nav_after.waypoints.is_empty());
    assert_eq!(nav_after.current_waypoint_index, 0);

    // 3. Script where on_move_intent rejects MoveIntent (returns false), yet StopMovement stops entity
    //    that is already moving with zero extra Lua callbacks and verifies bit-exactly.
    let reject_script = r#"
        move_calls = 0
        nav_calls = 0
        leave_calls = 0
        function on_player_join(id)
            Loci.Commands.set_velocity(id, { x = 1.5, y = 0.0 })
        end
        function on_move_intent(id, dx, dy)
            move_calls = move_calls + 1
            return false, "blocked"
        end
        function on_nav_intent(id, x, y)
            nav_calls = nav_calls + 1
            return false, "blocked"
        end
        function on_player_leave(id)
            leave_calls = leave_calls + 1
        end
    "#;
    let mut rj_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    rj_inst.load_script(reject_script).unwrap();
    let mut rj_rec = ReplayRecorder::new(
        1,
        30,
        42,
        "reject_stop".into(),
        60,
        rj_inst.script_hash.clone(),
        rj_inst.script_payload.clone(),
    );
    let ar: SocketAddr = "127.0.0.1:47003".parse().unwrap();
    let mut r0 = Vec::new();
    if let ApplyIntentResult::Ok(Some(e)) = rj_inst.apply_intent(ar, join_intent("Rej", "")) {
        r0.push(e);
    }
    if let ApplyIntentResult::Rejected {
        replay_entry: Some(e),
        ..
    } = rj_inst.apply_intent(ar, move_intent(1.0, 0.0))
    {
        r0.push(e);
    }
    rj_inst.sessions.get_mut(&ar).unwrap().last_seen = t0;
    rj_inst.tick_without_timeouts(0).unwrap();
    rj_rec.commit_completed_tick(0, r0, false, &rj_inst);
    assert_eq!(rj_inst.get_entity(1).unwrap().velocity, DeterministicVector2::from_f32(1.5, 0.0));

    let moves_before: i64 = rj_inst.script_engine.lua().globals().get("move_calls").unwrap();
    let navs_before: i64 = rj_inst.script_engine.lua().globals().get("nav_calls").unwrap();
    let leaves_before: i64 = rj_inst.script_engine.lua().globals().get("leave_calls").unwrap();
    let ro1 = rj_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    assert!(ro1.grace_state_changed);
    assert_eq!(ro1.entries.len(), 1);
    assert!(is_stop_movement(&ro1.entries[0]));
    assert_eq!(rj_inst.get_entity(1).unwrap().velocity, DeterministicVector2::ZERO);
    assert_eq!(rj_inst.script_engine.lua().globals().get::<i64>("move_calls").unwrap(), moves_before);
    assert_eq!(rj_inst.script_engine.lua().globals().get::<i64>("nav_calls").unwrap(), navs_before);
    assert_eq!(rj_inst.script_engine.lua().globals().get::<i64>("leave_calls").unwrap(), leaves_before);
    rj_inst.tick_without_timeouts(1).unwrap();
    rj_rec.commit_completed_tick(1, ro1.entries, ro1.grace_state_changed, &rj_inst);
    ReplayPlayer::from_bytes(&rj_rec.to_bytes().unwrap())
        .unwrap()
        .verify_determinism()
        .unwrap();

    // 4. Transition on periodic deadline (tick 60) + normal shutdown on tick 60
    //    -> 1 checkpoint at 60, scheduled save due, shutdown deduplicates, final flush succeeds
    let mut p_inst = Instance::new(1, 30, 5, 42).with_grace_period_secs(10);
    p_inst.load_script(GRACE_SCRIPT).unwrap();
    let mut p_rec = ReplayRecorder::new(
        1,
        30,
        42,
        "periodic_overlap".into(),
        60,
        p_inst.script_hash.clone(),
        p_inst.script_payload.clone(),
    );
    let ap: SocketAddr = "127.0.0.1:47004".parse().unwrap();
    p_inst.apply_intent(ap, join_intent("Per", ""));
    p_inst.apply_intent(ap, move_intent(1.0, 0.0));
    p_inst.sessions.get_mut(&ap).unwrap().last_seen = t0;
    let op = p_inst.sweep_timeouts_for_loop_outcome_at(t1).unwrap();
    p_inst.tick_without_timeouts(60).unwrap();
    assert!(p_rec.commit_completed_tick(60, op.entries, op.grace_state_changed, &p_inst));
    assert!(!p_rec.record_state_checkpoint(60, &p_inst));
    assert_eq!(p_rec.checkpoint_count(), 1);
    let overlap_path = dir.path().join("overlap_60.loci");
    p_rec.save_to_file(&overlap_path).unwrap();
    assert!(overlap_path.exists());

    // 5. Mid-tick fatal Lua error in GameLoop after a grace stop aborts without committing
    //    the partial frame, grace checkpoint, or terminal checkpoint on the failed tick.
    let fatal_after_stop_script = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
        function on_tick(tick)
            if tick == 0 then
                error("boom after stop")
            end
        end
    "#;
    let fatal_path = dir.path().join("fatal_after_stop.loci");
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let mut game_loop = loci2d::game_loop::tick::GameLoop::new(30);
    game_loop.enable_recording(
        1,
        42,
        "fatal_stop".into(),
        60,
        fatal_path.to_str().unwrap().to_string(),
        Instance::hash_script_payload(fatal_after_stop_script),
        fatal_after_stop_script.to_string(),
    );
    let mut f_inst = Instance::new(1, 30, 0, 42).with_grace_period_secs(30);
    f_inst.load_script(fatal_after_stop_script).unwrap();
    let af: SocketAddr = "127.0.0.1:47005".parse().unwrap();
    f_inst.apply_intent(af, join_intent("Doomed", ""));
    f_inst.apply_intent(af, move_intent(1.0, 0.0));
    drop(tx);
    game_loop.start(f_inst, rx, sock);
    let saved = ReplayPlayer::load_from_file(&fatal_path).expect("saved empty replay on abort");
    assert_eq!(saved.frames().len(), 0);
    assert_eq!(saved.checkpoints().len(), 0);
}
