use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ClientIntent, EngineEvent, JoinIntent, MoveIntent, ReplayCheckpoint, ReplayFile, ReplayHeader,
    ReplayIntentEntry, ReplayTickFrame, StopMovementEvent, Vector2, client_intent, engine_event,
};
use loci2d::replay::{
    ReplayError, ReplayPlayer, ReplayRecordError, ReplayRecorder, compute_canonical_state_hash,
};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{Instance, SCHEMA_VERSION};
use prost::Message;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

const FIXTURE_SCRIPT: &str = r#"
function on_move_intent(entity_id, dx, dy)
    Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
    return true
end
"#;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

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

fn stop_movement_entry(entity_id: u64) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: String::new(),
        intent: None,
        engine_event: Some(EngineEvent {
            event: Some(engine_event::Event::StopMovement(StopMovementEvent {})),
        }),
    }
}

fn build_v2_no_events_fixture_bytes() -> Vec<u8> {
    let script_hash = Instance::hash_script_payload(FIXTURE_SCRIPT);
    let mut sim = Instance::new(1, 30, 60, 42);
    sim.load_script(FIXTURE_SCRIPT).unwrap();

    let t0 = vec![join_entry(1, "Alice"), move_entry(1, 2.0, 0.0)];
    for e in &t0 {
        sim.apply_replay_entry(e).unwrap();
    }
    sim.tick_without_timeouts(0).unwrap();
    let cp0 = ReplayCheckpoint {
        tick: 0,
        state_sha256: compute_canonical_state_hash(&sim, 0).to_vec(),
        active_entities: sim.entities.len() as u32,
    };
    sim.tick_without_timeouts(1).unwrap();
    let cp1 = ReplayCheckpoint {
        tick: 1,
        state_sha256: compute_canonical_state_hash(&sim, 1).to_vec(),
        active_entities: sim.entities.len() as u32,
    };

    let file = ReplayFile {
        header: Some(ReplayHeader {
            magic: "LOCI_REPLAY".to_string(),
            version: 2,
            tick_rate: 30,
            start_timestamp: 0,
            instance_id: 1,
            random_seed: 42,
            map_name: "fixture_v2_no_events".to_string(),
            script_hash,
            script_payload: FIXTURE_SCRIPT.to_string(),
        }),
        frames: vec![ReplayTickFrame { tick: 0, entries: t0 }],
        checkpoints: vec![cp0, cp1],
    };
    file.encode_to_vec()
}

fn build_v2_stop_movement_fixture_bytes() -> Vec<u8> {
    let script_hash = Instance::hash_script_payload(FIXTURE_SCRIPT);
    let mut sim = Instance::new(1, 30, 60, 42);
    sim.load_script(FIXTURE_SCRIPT).unwrap();

    let t0 = vec![join_entry(1, "Alice"), move_entry(1, 2.0, 0.0)];
    for e in &t0 {
        sim.apply_replay_entry(e).unwrap();
    }
    sim.tick_without_timeouts(0).unwrap();
    let cp0 = ReplayCheckpoint {
        tick: 0,
        state_sha256: compute_canonical_state_hash(&sim, 0).to_vec(),
        active_entities: sim.entities.len() as u32,
    };

    // Manually apply the canonical StopMovement mutation for tick 1
    let ent = sim.entities.get_mut(&1).unwrap();
    ent.velocity = DeterministicVector2::ZERO;
    if let Some(ref mut nav) = ent.navigation {
        nav.clear();
    }
    sim.tick_without_timeouts(1).unwrap();
    let cp1 = ReplayCheckpoint {
        tick: 1,
        state_sha256: compute_canonical_state_hash(&sim, 1).to_vec(),
        active_entities: sim.entities.len() as u32,
    };

    sim.tick_without_timeouts(2).unwrap();
    let cp2 = ReplayCheckpoint {
        tick: 2,
        state_sha256: compute_canonical_state_hash(&sim, 2).to_vec(),
        active_entities: sim.entities.len() as u32,
    };

    let file = ReplayFile {
        header: Some(ReplayHeader {
            magic: "LOCI_REPLAY".to_string(),
            version: 2,
            tick_rate: 30,
            start_timestamp: 0,
            instance_id: 1,
            random_seed: 42,
            map_name: "fixture_v2_stop".to_string(),
            script_hash,
            script_payload: FIXTURE_SCRIPT.to_string(),
        }),
        frames: vec![
            ReplayTickFrame { tick: 0, entries: t0 },
            ReplayTickFrame {
                tick: 1,
                entries: vec![stop_movement_entry(1)],
            },
        ],
        checkpoints: vec![cp0, cp1, cp2],
    };
    file.encode_to_vec()
}

fn export_v2_fixtures_if_requested(fixtures: &[(&str, Vec<u8>)]) {
    let Ok(out_dir_raw) = std::env::var("LOCI_EXPORT_V2_FIXTURES_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(&out_dir_raw);
    let canonical_refs = std::fs::canonicalize(fixture_dir()).unwrap();
    let resolved_out = if out_dir.exists() {
        std::fs::canonicalize(&out_dir).unwrap()
    } else {
        let mut ancestor = out_dir.as_path();
        while !ancestor.exists() {
            ancestor = match ancestor.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => break,
            };
        }
        if ancestor.exists() {
            let base = std::fs::canonicalize(ancestor).unwrap();
            base.join(out_dir.strip_prefix(ancestor).unwrap_or(&out_dir))
        } else {
            out_dir.clone()
        }
    };
    assert!(
        !resolved_out.starts_with(&canonical_refs),
        "LOCI_EXPORT_V2_FIXTURES_DIR must point outside tests/fixtures/ (got '{}')",
        out_dir.display()
    );
    std::fs::create_dir_all(&out_dir).unwrap();
    for (name, bytes) in fixtures {
        std::fs::write(out_dir.join(name), bytes).unwrap();
    }
}

/// Independently reproduces the two static v2 fixtures in memory via `ReplayFile` and Prost
/// (without depending on `ReplayRecorder::new`) and compares them byte-for-byte against
/// the committed reference files under `tests/fixtures/`.
/// Optionally exports the generated files to an external directory via `LOCI_EXPORT_V2_FIXTURES_DIR`.
/// See `tests/fixtures/README.md` for the frozen v1 control provenance procedure.
#[test]
fn reproduce_and_compare_v2_static_fixtures() {
    let dir = fixture_dir();
    let generated = vec![
        (
            "synthetic_v2_no_events.loci",
            build_v2_no_events_fixture_bytes(),
        ),
        (
            "synthetic_v2_stop_movement.loci",
            build_v2_stop_movement_fixture_bytes(),
        ),
    ];

    for (name, expected_bytes) in &generated {
        let ref_path = dir.join(name);
        let actual_bytes = std::fs::read(&ref_path)
            .unwrap_or_else(|e| panic!("failed to read reference fixture '{name}': {e}"));
        assert_eq!(
            actual_bytes.as_slice(),
            expected_bytes.as_slice(),
            "generated v2 fixture '{name}' differs byte-for-byte from '{}'",
            ref_path.display()
        );
    }

    export_v2_fixtures_if_requested(&generated);
}

#[test]
fn static_v1_control_and_v2_fixtures_load_and_verify() {
    let dir = fixture_dir();

    // v1 fixture passes verification on the dual v1/v2 reader
    let v1_path = dir.join("synthetic_v1_control.loci");
    let mut v1_player = ReplayPlayer::load_from_file(&v1_path).expect("load v1 control");
    assert_eq!(v1_player.header().version, 1);
    let report = v1_player.verify_determinism().expect("v1 control verifies");
    assert_eq!(report.verified_checkpoints, 2);

    // v2 fixtures decode cleanly at Prost wire level AND verify via ReplayPlayer
    let v2_no_events_bytes = std::fs::read(dir.join("synthetic_v2_no_events.loci")).unwrap();
    let v2_no_events = ReplayFile::decode(&v2_no_events_bytes[..]).unwrap();
    assert_eq!(v2_no_events.header.as_ref().unwrap().version, 2);
    assert!(v2_no_events.frames.iter().all(|f| f.entries.iter().all(|e| e.engine_event.is_none())));

    let v2_stop_bytes = std::fs::read(dir.join("synthetic_v2_stop_movement.loci")).unwrap();
    let v2_stop = ReplayFile::decode(&v2_stop_bytes[..]).unwrap();
    assert_eq!(v2_stop.header.as_ref().unwrap().version, 2);
    let stop = &v2_stop.frames[1].entries[0];
    assert_eq!(stop.entity_id, 1);
    assert!(stop.player_name.is_empty());
    assert!(stop.intent.is_none());
    assert!(matches!(
        &stop.engine_event,
        Some(EngineEvent {
            event: Some(engine_event::Event::StopMovement(_))
        })
    ));

    for (name, bytes, expected_cps) in [
        ("v2_no_events", &v2_no_events_bytes, 2usize),
        ("v2_stop_movement", &v2_stop_bytes, 3usize),
    ] {
        let mut player = ReplayPlayer::from_bytes(bytes).expect(name);
        let report = player.verify_determinism().expect(name);
        assert_eq!(report.verified_checkpoints, expected_cps, "{name}");
    }

    // Unsupported versions are still rejected explicitly
    let mut v3 = v2_no_events.clone();
    v3.header.as_mut().unwrap().version = 3;
    let err = ReplayPlayer::from_bytes(&v3.encode_to_vec()).err().unwrap();
    assert!(matches!(err, ReplayError::Format { .. }));
    assert!(err.to_string().contains("Unsupported replay version: 3"));
}

#[test]
fn v2_writer_validates_entries_before_opening_destination() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing.loci");
    let sentinel = b"DO_NOT_OVERWRITE_SENTINEL";
    std::fs::write(&existing, sentinel).unwrap();

    // 1. Valid v2 StopMovement serializes cleanly
    let mut rec = ReplayRecorder::new(
        1,
        30,
        42,
        "v2_valid".to_string(),
        60,
        String::new(),
        String::new(),
    );
    assert_eq!(rec.header().version, 2);
    rec.record_tick(5, vec![join_entry(1, "Alice"), move_entry(1, 1.0, 0.0)]);
    rec.record_tick(6, vec![join_entry(2, "Bob")]);
    rec.record_tick(5, vec![stop_movement_entry(1)]);
    assert!(rec.to_bytes().is_ok());

    // 2. Dual payload (intent + engine_event) rejected with logical tick entry_index
    let mut dual = ReplayRecorder::new(1, 30, 42, "dual".into(), 60, String::new(), String::new());
    dual.record_tick(1, vec![join_entry(1, "Alice")]);
    dual.record_tick(2, vec![join_entry(2, "Bob")]);
    dual.record_tick(
        1,
        vec![ReplayIntentEntry {
            entity_id: 7,
            player_name: String::new(),
            intent: move_entry(7, 1.0, 0.0).intent,
            engine_event: stop_movement_entry(7).engine_event,
        }],
    );
    assert!(matches!(
        dual.save_to_file(&existing),
        Err(ReplayRecordError::InvalidEntry {
            tick: 1,
            entry_index: 1,
            entity_id: 7,
            ..
        })
    ));
    assert_eq!(std::fs::read(&existing).unwrap(), sentinel);

    // 3. Empty (None, None)
    let mut empty = ReplayRecorder::new(1, 30, 42, "empty".into(), 60, String::new(), String::new());
    empty.record_tick(
        2,
        vec![ReplayIntentEntry {
            entity_id: 3,
            player_name: String::new(),
            intent: None,
            engine_event: None,
        }],
    );
    assert!(matches!(
        empty.to_bytes(),
        Err(ReplayRecordError::InvalidEntry {
            tick: 2,
            entry_index: 0,
            entity_id: 3,
            ..
        })
    ));

    // 4. Empty ClientIntent { intent: None }
    let mut empty_ci = ReplayRecorder::new(1, 30, 42, "empty_ci".into(), 60, String::new(), String::new());
    empty_ci.record_tick(
        3,
        vec![ReplayIntentEntry {
            entity_id: 4,
            player_name: String::new(),
            intent: Some(ClientIntent { intent: None }),
            engine_event: None,
        }],
    );
    assert!(matches!(
        empty_ci.to_bytes(),
        Err(ReplayRecordError::InvalidEntry {
            tick: 3,
            entry_index: 0,
            entity_id: 4,
            ..
        })
    ));

    // 5. Empty EngineEvent { event: None }
    let mut empty_ee = ReplayRecorder::new(1, 30, 42, "empty_ee".into(), 60, String::new(), String::new());
    empty_ee.record_tick(
        4,
        vec![ReplayIntentEntry {
            entity_id: 5,
            player_name: String::new(),
            intent: None,
            engine_event: Some(EngineEvent { event: None }),
        }],
    );
    assert!(matches!(
        empty_ee.to_bytes(),
        Err(ReplayRecordError::InvalidEntry {
            tick: 4,
            entry_index: 0,
            entity_id: 5,
            ..
        })
    ));

    // 6. I/O error on unwritable destination (existing directory)
    let ok_rec = ReplayRecorder::new(1, 30, 42, "io".into(), 60, String::new(), String::new());
    let err = ok_rec.save_to_file(dir.path()).unwrap_err();
    assert!(matches!(err, ReplayRecordError::Io(_)));
}

#[test]
fn game_loop_propagates_autosave_and_final_flush_errors_without_dropping_entries() {
    let dir = tempfile::tempdir().unwrap();
    // Passing a directory path causes every save_to_file call to fail with Io error
    let unwritable_path = dir.path().to_str().unwrap().to_string();

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (intent_tx, intent_rx) = mpsc::channel();
    drop(intent_tx);

    let mut game_loop = GameLoop::new(60);
    game_loop.enable_recording(
        1,
        42,
        "flush_err".to_string(),
        1, // autosave every tick
        unwritable_path,
        String::new(),
        String::new(),
    );
    let running = game_loop.running_handle();

    let loop_sock = Arc::clone(&socket);
    let handle = thread::spawn(move || {
        let instance = Instance::new(1, 60, 60, 42);
        game_loop.start(instance, intent_rx, loop_sock);
        (
            game_loop.autosave_failure_count(),
            game_loop.take_record_error(),
            game_loop.recorder().map(|r| r.checkpoint_count()).unwrap_or(0),
        )
    });

    thread::sleep(Duration::from_millis(80));
    running.store(false, Ordering::Relaxed);
    let (autosave_failures, final_err, checkpoint_count) = handle.join().unwrap();

    assert!(autosave_failures >= 1, "expected at least one autosave failure");
    assert!(matches!(final_err, Some(ReplayRecordError::Io(_))));
    assert!(checkpoint_count >= 1, "checkpoints must not be dropped on autosave failure");
}
