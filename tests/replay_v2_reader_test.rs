use loci2d::network::{
    ClientIntent, DisconnectIntent, EngineEvent, JoinIntent, MoveIntent, ReplayCheckpoint,
    ReplayFile, ReplayHeader, ReplayIntentEntry, ReplayTickFrame, StopMovementEvent, Vector2,
    client_intent, engine_event, run_server,
};
use loci2d::replay::{ReplayError, ReplayPlayer, ReplayRecorder, compute_canonical_state_hash};
use loci2d::world::entity::{Entity, EntityType};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{Instance, SCHEMA_VERSION};
use prost::Message;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn make_header(version: u32, script_hash: String, script_payload: String) -> ReplayHeader {
    ReplayHeader {
        magic: "LOCI_REPLAY".to_string(),
        version,
        tick_rate: 30,
        start_timestamp: 0,
        instance_id: 1,
        random_seed: 42,
        map_name: "v2_reader_test".to_string(),
        script_hash,
        script_payload,
    }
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

fn disconnect_entry(entity_id: u64, name: &str) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: name.to_string(),
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                reason: "left".to_string(),
            })),
        }),
        engine_event: None,
    }
}

fn stop_entry(entity_id: u64, player_name: &str) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: player_name.to_string(),
        intent: None,
        engine_event: Some(EngineEvent {
            event: Some(engine_event::Event::StopMovement(StopMovementEvent {})),
        }),
    }
}

fn empty_entry(entity_id: u64) -> ReplayIntentEntry {
    ReplayIntentEntry {
        entity_id,
        player_name: String::new(),
        intent: None,
        engine_event: None,
    }
}

#[test]
fn reader_accepts_v1_and_v2_fixtures_in_verify_csv_broadcast_and_cli() {
    let dir = tempfile::tempdir().unwrap();
    let fdir = fixture_dir();
    let bin = env!("CARGO_BIN_EXE_loci2d");

    for fname in [
        "synthetic_v1_control.loci",
        "synthetic_v2_no_events.loci",
        "synthetic_v2_stop_movement.loci",
    ] {
        let path = fdir.join(fname);
        let mut player = ReplayPlayer::load_from_file(&path).expect(fname);
        player.verify_determinism().expect(fname);

        let csv_path = dir.path().join(format!("{fname}.csv"));
        player.export_csv(&csv_path).expect(fname);
        assert!(csv_path.exists());

        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (tx, rx) = mpsc::channel();
        let net_sock = Arc::clone(&sock);
        thread::spawn(move || run_server(net_sock, tx));
        player
            .broadcast_live(sock, rx, 10.0, 4, Arc::new(AtomicBool::new(true)))
            .expect(fname);

        let out = Command::new(bin)
            .env("LOCI_LOG", "info")
            .env_remove("RUST_LOG")
            .env_remove("SCRIPT_PATH")
            .args([
                "--replay",
                path.to_str().unwrap(),
                "--scripts-dir",
                "/nonexistent",
                "--verify",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{fname}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Confirm writer is now on version 2 (Commit 4)
    let rec = ReplayRecorder::new(1, 30, 42, "now_v2".into(), 60, String::new(), String::new());
    assert_eq!(rec.header().version, 2);
}

#[test]
fn reader_rejects_invalid_versions_and_entry_shapes_before_checkpoint_and_script_checks() {
    let dir = tempfile::tempdir().unwrap();

    // Unsupported versions: 0 and 3
    for bad_ver in [0u32, 3u32] {
        let rf = ReplayFile {
            header: Some(make_header(bad_ver, String::new(), String::new())),
            frames: vec![],
            checkpoints: vec![],
        };
        let err = ReplayPlayer::from_bytes(&rf.encode_to_vec()).err().unwrap();
        assert!(matches!(err, ReplayError::Format { .. }));
        assert!(
            err.to_string()
                .contains(&format!("Unsupported replay version: {bad_ver}, expected 1 or 2"))
        );
    }

    // v1 with EngineEvent rejected with entry context
    let v1_ee = ReplayFile {
        header: Some(make_header(1, "bad_hash".into(), "bad_payload".into())),
        frames: vec![ReplayTickFrame {
            tick: 2,
            entries: vec![join_entry(1, "A"), stop_entry(1, "")],
        }],
        checkpoints: vec![],
    };
    let err = ReplayPlayer::from_bytes(&v1_ee.encode_to_vec())
        .err()
        .unwrap();
    assert!(matches!(
        err,
        ReplayError::Format {
            tick: Some(2),
            entry_index: Some(1),
            entity_id: Some(1),
            ..
        }
    ));

    // F-04 split non-consecutive frames for both v1 and v2
    for version in [1u32, 2u32] {
        let split_bad = ReplayFile {
            header: Some(make_header(version, "bad_hash".into(), "bad_payload".into())),
            frames: vec![
                ReplayTickFrame {
                    tick: 5,
                    entries: vec![join_entry(1, "Alice"), move_entry(1, 1.0, 0.0)],
                },
                ReplayTickFrame {
                    tick: 6,
                    entries: vec![join_entry(2, "Bob")],
                },
                ReplayTickFrame {
                    tick: 5,
                    entries: vec![empty_entry(1)],
                },
            ],
            checkpoints: vec![],
        };
        let bytes = split_bad.encode_to_vec();
        let path = dir.path().join(format!("split_bad_v{version}.loci"));
        std::fs::write(&path, &bytes).unwrap();

        for err in [
            ReplayPlayer::from_bytes(&bytes).err().unwrap(),
            ReplayPlayer::load_from_file(&path).err().unwrap(),
        ] {
            assert!(
                matches!(
                    err,
                    ReplayError::Format {
                        tick: Some(5),
                        entry_index: Some(2),
                        entity_id: Some(1),
                        ..
                    }
                ),
                "v{version}: {err:?}"
            );
        }

        // Intervening tick starts entry_index at 0
        let bad_intervening = ReplayFile {
            header: Some(make_header(version, "bad_hash".into(), "bad_payload".into())),
            frames: vec![
                ReplayTickFrame {
                    tick: 5,
                    entries: vec![join_entry(1, "Alice")],
                },
                ReplayTickFrame {
                    tick: 6,
                    entries: vec![ReplayIntentEntry {
                        entity_id: 9,
                        player_name: String::new(),
                        intent: Some(ClientIntent { intent: None }),
                        engine_event: None,
                    }],
                },
            ],
            checkpoints: vec![],
        };
        assert!(matches!(
            ReplayPlayer::from_bytes(&bad_intervening.encode_to_vec()).err(),
            Some(ReplayError::Format {
                tick: Some(6),
                entry_index: Some(0),
                entity_id: Some(9),
                ..
            })
        ));

        // Valid structure + 0 checkpoints + bad script -> Unverifiable before script check
        let valid_no_cp = ReplayFile {
            header: Some(make_header(version, "bad_hash".into(), "bad_payload".into())),
            frames: vec![ReplayTickFrame {
                tick: 5,
                entries: vec![join_entry(1, "Alice")],
            }],
            checkpoints: vec![],
        };
        let mut player = ReplayPlayer::from_bytes(&valid_no_cp.encode_to_vec()).unwrap();
        let err = player.verify_determinism().unwrap_err();
        assert!(matches!(err, ReplayError::Unverifiable(_)));
        assert!(err.to_string().contains("no checkpoints"));
    }

    // Dual intent + engine_event and empty EngineEvent
    let dual = ReplayFile {
        header: Some(make_header(2, String::new(), String::new())),
        frames: vec![ReplayTickFrame {
            tick: 1,
            entries: vec![ReplayIntentEntry {
                entity_id: 4,
                player_name: String::new(),
                intent: move_entry(4, 1.0, 0.0).intent,
                engine_event: stop_entry(4, "").engine_event,
            }],
        }],
        checkpoints: vec![],
    };
    assert!(matches!(
        ReplayPlayer::from_bytes(&dual.encode_to_vec()).err(),
        Some(ReplayError::Format {
            tick: Some(1),
            entry_index: Some(0),
            entity_id: Some(4),
            ..
        })
    ));

    let empty_ee = ReplayFile {
        header: Some(make_header(2, String::new(), String::new())),
        frames: vec![ReplayTickFrame {
            tick: 1,
            entries: vec![ReplayIntentEntry {
                entity_id: 8,
                player_name: String::new(),
                intent: None,
                engine_event: Some(EngineEvent { event: None }),
            }],
        }],
        checkpoints: vec![],
    };
    assert!(matches!(
        ReplayPlayer::from_bytes(&empty_ee.encode_to_vec()).err(),
        Some(ReplayError::Format {
            tick: Some(1),
            entry_index: Some(0),
            entity_id: Some(8),
            ..
        })
    ));
}

#[test]
fn f04_split_frame_application_order_and_missing_stop_target() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
        function on_move_intent(id, dx, dy)
            Loci.Commands.set_velocity(id, { x = dx, y = dy })
        end
    "#;
    let hash = Instance::hash_script_payload(script);

    // v2 valid split tick 5: Join(1), Move(1), [tick 6 dummy], StopMovement(1)
    let v2_frames = vec![
        ReplayTickFrame {
            tick: 5,
            entries: vec![join_entry(1, "Alice"), move_entry(1, 3.0, 0.0)],
        },
        ReplayTickFrame {
            tick: 6,
            entries: vec![move_entry(1, 0.0, 0.0)],
        },
        ReplayTickFrame {
            tick: 5,
            entries: vec![stop_entry(1, "IgnoredWrongName")],
        },
    ];
    let mut sim = Instance::new(1, 30, 60, 42);
    sim.load_script(script).unwrap();
    for t in 0..=6 {
        if t == 5 {
            sim.apply_replay_entry(&v2_frames[0].entries[0]).unwrap();
            sim.apply_replay_entry(&v2_frames[0].entries[1]).unwrap();
            sim.apply_replay_entry(&v2_frames[2].entries[0]).unwrap();
        } else if t == 6 {
            sim.apply_replay_entry(&v2_frames[1].entries[0]).unwrap();
        }
        sim.tick_without_timeouts(t).unwrap();
    }
    let cp5 = ReplayCheckpoint {
        tick: 6,
        state_sha256: compute_canonical_state_hash(&sim, 6).to_vec(),
        active_entities: sim.entities.len() as u32,
    };
    let valid_split = ReplayFile {
        header: Some(make_header(2, hash.clone(), script.to_string())),
        frames: v2_frames,
        checkpoints: vec![cp5],
    };
    let mut player = ReplayPlayer::from_bytes(&valid_split.encode_to_vec()).unwrap();
    player.verify_determinism().unwrap();
    player.export_csv(dir.path().join("split_v2.csv")).unwrap();
    {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (tx, rx) = mpsc::channel();
        let net_sock = Arc::clone(&sock);
        thread::spawn(move || run_server(net_sock, tx));
        player
            .broadcast_live(sock, rx, 10.0, 4, Arc::new(AtomicBool::new(true)))
            .unwrap();
    }

    // v1 valid split tick 5: Join(1), Move(1), [tick 6 dummy], Move(1) across all 3 consumers
    let v1_frames = vec![
        ReplayTickFrame {
            tick: 5,
            entries: vec![join_entry(1, "Alice"), move_entry(1, 3.0, 0.0)],
        },
        ReplayTickFrame {
            tick: 6,
            entries: vec![move_entry(1, 0.0, 0.0)],
        },
        ReplayTickFrame {
            tick: 5,
            entries: vec![move_entry(1, 0.5, 0.0)],
        },
    ];
    let mut sim_v1 = Instance::new(1, 30, 60, 42);
    sim_v1.load_script(script).unwrap();
    for t in 0..=6 {
        if t == 5 {
            sim_v1.apply_replay_entry(&v1_frames[0].entries[0]).unwrap();
            sim_v1.apply_replay_entry(&v1_frames[0].entries[1]).unwrap();
            sim_v1.apply_replay_entry(&v1_frames[2].entries[0]).unwrap();
        } else if t == 6 {
            sim_v1.apply_replay_entry(&v1_frames[1].entries[0]).unwrap();
        }
        sim_v1.tick_without_timeouts(t).unwrap();
    }
    let v1_split = ReplayFile {
        header: Some(make_header(1, hash.clone(), script.to_string())),
        frames: v1_frames,
        checkpoints: vec![ReplayCheckpoint {
            tick: 6,
            state_sha256: compute_canonical_state_hash(&sim_v1, 6).to_vec(),
            active_entities: sim_v1.entities.len() as u32,
        }],
    };
    let mut v1_player = ReplayPlayer::from_bytes(&v1_split.encode_to_vec()).unwrap();
    v1_player.verify_determinism().unwrap();
    v1_player
        .export_csv(dir.path().join("split_v1.csv"))
        .unwrap();
    {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (tx, rx) = mpsc::channel();
        let net_sock = Arc::clone(&sock);
        thread::spawn(move || run_server(net_sock, tx));
        v1_player
            .broadcast_live(sock, rx, 10.0, 4, Arc::new(AtomicBool::new(true)))
            .unwrap();
    }

    // Replace Move(1) with Disconnect(1) -> loads cleanly, fails only at application time
    let missing_target = ReplayFile {
        header: Some(make_header(2, hash, script.to_string())),
        frames: vec![
            ReplayTickFrame {
                tick: 5,
                entries: vec![join_entry(1, "Alice"), disconnect_entry(1, "Alice")],
            },
            ReplayTickFrame {
                tick: 5,
                entries: vec![stop_entry(1, "")],
            },
        ],
        checkpoints: vec![ReplayCheckpoint {
            tick: 5,
            state_sha256: vec![0; 32],
            active_entities: 0,
        }],
    };
    let mut player = ReplayPlayer::from_bytes(&missing_target.encode_to_vec()).unwrap();
    let expected_err = |err: ReplayError| {
        matches!(
            err,
            ReplayError::Format {
                tick: Some(5),
                entry_index: Some(2),
                entity_id: Some(1),
                ..
            }
        )
    };
    assert!(expected_err(player.verify_determinism().unwrap_err()));
    assert!(expected_err(
        player.export_csv(dir.path().join("missing.csv")).unwrap_err()
    ));
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let (tx, rx) = mpsc::channel();
    let net_sock = Arc::clone(&sock);
    thread::spawn(move || run_server(net_sock, tx));
    assert!(expected_err(
        player
            .broadcast_live(sock, rx, 10.0, 4, Arc::new(AtomicBool::new(true)))
            .unwrap_err()
    ));
}

#[test]
fn f04_stop_movement_preserves_entity_and_obstacle_id_allocators() {
    let make_inst = || {
        let mut inst = Instance::new(1, 30, 60, 42);
        let mut e = Entity::new(10, "Ten".to_string(), EntityType::Player);
        e.velocity = DeterministicVector2::from_i32(2, 0);
        inst.add_entity(e);
        inst
    };

    let mut live = make_inst();
    assert_eq!(live.apply_stop_movement(10), Some(true));
    assert_eq!(live.allocate_entity_id(), 1);
    assert_eq!(live.allocate_obstacle_id(), 1);

    let mut replay = make_inst();
    replay.apply_replay_entry(&stop_entry(10, "")).unwrap();
    assert_eq!(replay.allocate_entity_id(), 1);
    assert_eq!(replay.allocate_obstacle_id(), 1);

    let control = make_inst();
    assert_eq!(control.allocate_entity_id(), 1);
    assert_eq!(control.allocate_obstacle_id(), 1);
}

#[test]
fn f01_and_p11_checks_also_hold_for_v2_replays() {
    // F-01: corrupted embedded payload on v2 rejected before playback
    let script = "function on_move_intent(id, dx, dy) error('v2 boom') end";
    let hash = Instance::hash_script_payload(script);
    let bad_emb = ReplayFile {
        header: Some(make_header(2, hash.clone(), format!("{script} -- tampered"))),
        frames: vec![ReplayTickFrame {
            tick: 0,
            entries: vec![join_entry(1, "Alice")],
        }],
        checkpoints: vec![ReplayCheckpoint {
            tick: 0,
            state_sha256: vec![0; 32],
            active_entities: 1,
        }],
    };
    let mut player = ReplayPlayer::from_bytes(&bad_emb.encode_to_vec()).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::ScriptMismatch { .. })
    ));

    // P1.1: fatal error in v2 replay with matching checkpoint hash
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
    let mut free_sim = Instance::new(1, 30, 60, 42);
    free_sim.apply_replay_entry(&frames[0].entries[0]).unwrap();
    free_sim.tick_without_timeouts(0).unwrap();
    free_sim.apply_replay_entry(&frames[1].entries[0]).unwrap();
    free_sim.tick_without_timeouts(1).unwrap();
    let cp1 = ReplayCheckpoint {
        tick: 1,
        state_sha256: compute_canonical_state_hash(&free_sim, 1).to_vec(),
        active_entities: free_sim.entities.len() as u32,
    };
    let fatal_v2 = ReplayFile {
        header: Some(make_header(2, hash, script.to_string())),
        frames,
        checkpoints: vec![cp1],
    };
    let mut player = ReplayPlayer::from_bytes(&fatal_v2.encode_to_vec()).unwrap();
    assert!(matches!(
        player.verify_determinism(),
        Err(ReplayError::Execution {
            tick: 1,
            entry_index: Some(0),
            entity_id: Some(1),
            ..
        })
    ));
}
