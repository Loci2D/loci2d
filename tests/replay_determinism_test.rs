#![allow(unused_must_use)]
use loci2d::game_loop::tick::GameLoop;
use loci2d::network::{
    ClientIntent, DisconnectIntent, GamePacket, JoinIntent, MoveIntent, MoveToPositionIntent,
    ReplayIntentEntry, Vector2, client_intent, run_server,
};
use loci2d::replay::{ReplayPlayer, ReplayRecorder};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::Instance;
use prost::Message;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
mod common;

#[test]
fn test_1000_tick_multi_player_replay_determinism() {
    let tick_rate = 30u32;
    let total_ticks = 1000u64;
    let checkpoint_interval = 50u64;
    let seed = 99999u64;

    let mut author_instance = Instance::new(1, tick_rate, 60, 42);
    let script = common::PASSTHROUGH_MOVEMENT_SCRIPT;
    author_instance.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        seed,
        "determinism_arena".to_string(),
        checkpoint_interval,
        author_instance.script_hash.clone(),
        author_instance.script_payload.clone(),
    );

    // Schedule 10 players joining and moving over 1000 ticks
    let player_count = 10;
    for tick in 1..=total_ticks {
        let mut tick_entries = Vec::new();

        // Staggered joins
        if tick <= player_count * 10 && tick % 10 == 0 {
            let pid = tick / 10;
            let name = format!("Player_{}", pid);
            author_instance.handle_join(
                format!("127.0.0.1:{}", 10000 + pid).parse().unwrap(),
                name.clone(),
            );

            tick_entries.push(ReplayIntentEntry {
                entity_id: pid,
                player_name: name,
                intent: Some(ClientIntent {
                    intent: Some(client_intent::Intent::Join(JoinIntent {
                        player_name: format!("Player_{}", pid),
                        schema_version: 1,
                        session_token: String::new(),
                        client_capabilities: 0,
                        access_token: String::new(),
                    })),
                }),
                engine_event: None,
            });
        }

        // Direction changes based on tick
        if tick % 25 == 0 {
            for pid in 1..=player_count {
                if let Some(entity) = author_instance.entities.get_mut(&pid) {
                    let angle = ((tick * pid) % 360) as f32;
                    let dx = (angle.to_radians()).cos() * 2.0;
                    let dy = (angle.to_radians()).sin() * 2.0;
                    entity.velocity = DeterministicVector2::from_f32(dx, dy);

                    tick_entries.push(ReplayIntentEntry {
                        entity_id: pid,
                        player_name: String::new(),
                        intent: Some(ClientIntent {
                            intent: Some(client_intent::Intent::Move(MoveIntent {
                                direction: Some(DeterministicVector2::from_f32(dx, dy).to_proto()),
                            })),
                        }),
                        engine_event: None,
                    });
                }
            }
        }

        // Staggered disconnects in the last 200 ticks
        if tick > 800 && tick % 40 == 0 {
            let pid = (tick - 800) / 40;
            if pid <= player_count {
                author_instance.entities.remove(&pid);
                tick_entries.push(ReplayIntentEntry {
                    entity_id: pid,
                    player_name: String::new(),
                    intent: Some(ClientIntent {
                        intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                            reason: "Test complete".to_string(),
                        })),
                    }),
                    engine_event: None,
                });
            }
        }

        // Record tick entries
        recorder.record_tick(tick, tick_entries);

        // Advance author simulation
        author_instance.tick(tick);

        // Record checkpoints
        recorder.maybe_record_checkpoint(tick, &author_instance);
    }

    // Assert checkpoints were captured
    assert_eq!(
        recorder.checkpoint_count(),
        (total_ticks / checkpoint_interval) as usize
    );

    let bytes = recorder.to_bytes().expect("Failed to encode ReplayFile");

    // Save to tempfile and verify via ReplayPlayer
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("match_1000_ticks.loci");
    std::fs::write(&file_path, &bytes).unwrap();

    let mut player = ReplayPlayer::load_from_file(&file_path).expect("Failed to load ReplayPlayer");
    let mut verify_instance = Instance::new(1, tick_rate, 60, 42);
    let script = common::PASSTHROUGH_MOVEMENT_SCRIPT;
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("1000-tick replay must verify with 0 desyncs");

    assert_eq!(report.total_ticks, total_ticks);
    assert_eq!(
        report.verified_checkpoints,
        (total_ticks / checkpoint_interval) as usize
    );
    assert!(!report.final_hash.is_empty());

    // Explicit Cross-Architecture Mathematical Proof:
    // This hash must be identical on both x86_64 and ARM64.
    // If floating-point non-determinism leaks in, this will fail on one of the runners.
    assert_eq!(
        report.final_hash,
        "c1d08042eee6cfe3683a9ff4da2d34e5c8ce41340af351f3a63f0276c412d107",
        "Cross-architecture determinism compromised!"
    );
}

#[test]
fn test_rejoin_entity_state_preservation_determinism() {
    let mut live_instance = Instance::new(1, 30, 60, 42);
    live_instance.load_script(common::PASSTHROUGH_MOVEMENT_SCRIPT).unwrap();
    let mut recorder =
        ReplayRecorder::new(1, 30, 42, "rejoin_arena".to_string(), 10, live_instance.script_hash.clone(), live_instance.script_payload.clone());
    let addr = "127.0.0.1:20000".parse().unwrap();

    // 1. Initial Join as "Alice"
    live_instance.handle_join(addr, "Alice".to_string());
    recorder.record_tick(
        1,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: "Alice".to_string(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Alice".to_string(),
                schema_version: 1, session_token: String::new() , client_capabilities: 0, access_token: String::new()})),
            }),
            engine_event: None,
        }],
    );
    live_instance.tick(1);

    // 2. Set velocity and tick 2..=5
    live_instance.entities.get_mut(&1).unwrap().velocity = DeterministicVector2::from_f32(2.0, 1.0);
    recorder.record_tick(
        2,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: String::new(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(Vector2 {
                        x_bits: (2.0f32 * 65536.0) as i32,
                        y_bits: (1.0f32 * 65536.0) as i32,
                    }),
                })),
            }),
            engine_event: None,
        }],
    );

    for t in 2..=5 {
        live_instance.tick(t);
    }

    // 3. Rejoin with new name "Alice_Updated" at tick 6
    live_instance.handle_join(addr, "Alice_Updated".to_string());
    recorder.record_tick(
        6,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: "Alice_Updated".to_string(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Alice_Updated".to_string(),
                schema_version: 1, session_token: String::new() , client_capabilities: 0, access_token: String::new()})),
            }),
            engine_event: None,
        }],
    );

    for t in 6..=10 {
        live_instance.tick(t);
    }
    recorder.maybe_record_checkpoint(10, &live_instance);

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    let mut verify_instance = Instance::new(1, 30, 60, 42);
    let script = common::PASSTHROUGH_MOVEMENT_SCRIPT;
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Rejoin replay must match live state deterministically");

    assert_eq!(report.total_ticks, 10);
    assert_eq!(report.verified_checkpoints, 1);
}

#[test]
fn test_inactivity_timeout_disconnect_synchronization() {
    let temp_dir = tempfile::tempdir().unwrap();
    let replay_path = temp_dir.path().join("timeout_match.loci");
    let replay_path_str = replay_path.to_str().unwrap().to_string();

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();

    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || {
        run_server(net_socket, intent_tx);
    });

    let loop_socket = Arc::clone(&socket);
    let mut game_loop = GameLoop::new(60);
    // 0-second timeout so it times out immediately on the next sweep
    game_loop.enable_recording(
        1,
        42,
        "timeout_arena".to_string(),
        5,
        replay_path_str,
        "".to_string(),
        "".to_string(),
    );
    let running: Arc<AtomicBool> = game_loop.running_handle();

    let loop_handle = thread::spawn(move || {
        let instance = Instance::new(1, 60, 0, 42); // 0s timeout
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();

    // Client joins
    let join_packet = GamePacket {
        sequence_id: 1,
        timestamp: 0,
        intent: Some(ClientIntent {
            intent: Some(client_intent::Intent::Join(JoinIntent {
                player_name: "TimeoutPlayer".to_string(),
            schema_version: 1, session_token: String::new() , client_capabilities: 0, access_token: String::new()})),
        }),
        room_id: 0,
        session_epoch: 0,
        ack_snapshot_tick: 0,
        request_keyframe: false,
    };
    let mut buf = Vec::new();
    join_packet.encode(&mut buf).unwrap();
    client_sock.send_to(&buf, server_addr).unwrap();

    // Wait for server to process join and time out the client on subsequent ticks
    thread::sleep(Duration::from_millis(150));

    // Shutdown loop
    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    assert!(replay_path.exists());
    let mut player = ReplayPlayer::load_from_file(&replay_path).unwrap();
    let report = player
        .verify_determinism()
        .expect("Timeout disconnect replay must verify with 0 desyncs");
    assert!(report.total_ticks > 0);
}

#[test]
fn test_desync_diagnostic_report_on_tampered_frame() {
    let mut recorder = ReplayRecorder::new(1, 30, 42, "test_arena".to_string(), 10, "".to_string(), "".to_string());
    let mut instance = Instance::new(1, 30, 60, 42);

    instance.handle_join("127.0.0.1:5000".parse().unwrap(), "Alice".to_string());
    recorder.record_tick(
        1,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: "Alice".to_string(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Alice".to_string(),
                schema_version: 1, session_token: String::new() , client_capabilities: 0, access_token: String::new()})),
            }),
            engine_event: None,
        }],
    );
    instance.tick(1);

    for t in 2..=10 {
        instance.tick(t);
    }

    // Tamper with checkpoint state hash
    recorder.record_checkpoint(10, [0xEE; 32], 1);

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();

    let loci2d::replay::ReplayError::Desync(desync) = player
        .verify_determinism()
        .expect_err("Desync must be detected")
    else {
        panic!("Expected ReplayError::Desync");
    };
    assert_eq!(desync.tick, 10);
    assert_eq!(
        desync.expected_hash,
        loci2d::replay::hex_encode(&[0xEE; 32])
    );
    assert_ne!(desync.actual_hash, desync.expected_hash);
    assert!(!desync.entity_summary.is_empty());
    assert!(desync.entity_summary[0].contains("Alice"));
}

#[test]
fn test_corrupted_header_magic_fails_gracefully() {
    let recorder = ReplayRecorder::new(1, 30, 42, "test_arena".to_string(), 10, "".to_string(), "".to_string());
    let bytes = recorder.to_bytes().unwrap();

    // Tamper with bytes to alter magic string
    let mut tampered = bytes;
    if let Some(pos) = tampered.windows(11).position(|w| w == b"LOCI_REPLAY") {
        tampered[pos] = b'X';
    }

    let result = ReplayPlayer::from_bytes(&tampered);
    assert!(result.is_err(), "Corrupted magic must return error");
}

#[test]
fn test_click_to_move_replay_determinism() {
    use fixed::types::I16F16;

    let tick_rate = 30u32;
    let total_ticks = 500u64;
    let checkpoint_interval = 25u64;
    let seed = 123456789u64;

    let mut author_instance = Instance::new(1, tick_rate, 60, 42);
    let script = common::PASSTHROUGH_MOVEMENT_SCRIPT;
    author_instance.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        seed,
        "nav_replay_arena".to_string(),
        checkpoint_interval,
        author_instance.script_hash.clone(),
        author_instance.script_payload.clone(),
    );

    let player_count = 5;

    // Join 5 players at tick 1
    let mut join_entries = Vec::new();
    for pid in 1..=player_count {
        let name = format!("NavPlayer_{}", pid);
        let addr = format!("127.0.0.1:{}", 15000 + pid).parse().unwrap();
        author_instance.handle_join(addr, name.clone());

        join_entries.push(ReplayIntentEntry {
            entity_id: pid,
            player_name: name.clone(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: name,
                schema_version: 1, session_token: String::new() , client_capabilities: 0, access_token: String::new()})),
            }),
            engine_event: None,
        });
    }
    recorder.record_tick(1, join_entries);
    author_instance.tick(1);

    for tick in 2..=total_ticks {
        let mut tick_entries = Vec::new();

        // Every 50 ticks, issue new destination MoveToPos commands to players
        if tick % 50 == 0 {
            for pid in 1..=player_count {
                let target_x = I16F16::from_num(((tick * pid) % 160) as i16 - 80);
                let target_y = I16F16::from_num(((tick * (pid + 3)) % 160) as i16 - 80);

                let move_to_pos_intent = ClientIntent {
                    intent: Some(client_intent::Intent::MoveToPos(MoveToPositionIntent {
                        target_position: Some(Vector2 {
                            x_bits: target_x.to_bits(),
                            y_bits: target_y.to_bits(),
                        }),
                    })),
                };

                let addr = format!("127.0.0.1:{}", 15000 + pid).parse().unwrap();
                author_instance.apply_intent(addr, move_to_pos_intent.clone());

                tick_entries.push(ReplayIntentEntry {
                    entity_id: pid,
                    player_name: String::new(),
                    intent: Some(move_to_pos_intent),
                    engine_event: None,
                });
            }
        }

        // At tick 175, player 2 issues a manual WASD preemption
        if tick == 175 {
            let wasd_intent = ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(
                        DeterministicVector2::new(I16F16::from_num(1), I16F16::from_num(-1))
                            .to_proto(),
                    ),
                })),
            };
            let addr = "127.0.0.1:15002".parse().unwrap();
            author_instance.apply_intent(addr, wasd_intent.clone());
            tick_entries.push(ReplayIntentEntry {
                entity_id: 2,
                player_name: String::new(),
                intent: Some(wasd_intent),
                engine_event: None,
            });
        }

        recorder.record_tick(tick, tick_entries);
        author_instance.tick(tick);

        if tick % checkpoint_interval == 0 {
            let hash = loci2d::replay::compute_canonical_state_hash(&author_instance, tick);
            recorder.record_checkpoint(tick, hash, author_instance.entities.len() as u32);
        }
    }

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    let mut verify_instance = Instance::new(1, tick_rate, 60, 42);
    let script = common::PASSTHROUGH_MOVEMENT_SCRIPT;
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Click-to-move replay playback must match author checksums exactly");

    assert_eq!(report.total_ticks, total_ticks);
    assert_eq!(
        report.verified_checkpoints,
        (total_ticks / checkpoint_interval) as usize
    );
}

#[test]
fn test_static_obstacles_and_crates_replay_determinism() {
    use loci2d::network::ActionIntent;

    let tick_rate = 30u32;
    let total_ticks = 60u64;
    let checkpoint_interval = 20u64;

    let script = r#"
        function on_init()
            Loci.Commands.set_map_bounds({ x = -200, y = -200 }, { x = 200, y = 200 })
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall",
                position = { x = 40, y = 0 },
                width = 10,
                height = 40,
                collision_type = "solid"
            })
            Loci.Commands.spawn_static_obstacle({
                blueprint = "crate",
                position = { x = 10, y = 0 },
                width = 4,
                height = 4,
                collision_type = "destructible",
                properties = { hp = 1 }
            })
        end

        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
        end

        function on_action(entity_id, ability_id, dir_x, dir_y)
            local pos = Loci.get_entity_position(entity_id)
            if not pos then return end
            for _, obs_id in ipairs(Loci.Physics.get_obstacles_in_radius(pos, 15.0)) do
                local obs = Loci.get_obstacle(obs_id)
                if obs and obs.collision_type == "destructible" then
                    Loci.Commands.destroy_static_obstacle(obs_id)
                end
            end
        end
    "#;

    let mut author_instance = Instance::new(1, tick_rate, 60, 42);
    author_instance.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        42,
        "obstacle_arena".to_string(),
        checkpoint_interval,
        author_instance.script_hash.clone(),
        author_instance.script_payload.clone(),
    );

    let addr = "127.0.0.1:16001".parse().unwrap();

    for tick in 1..=total_ticks {
        let mut tick_entries = Vec::new();
        if tick == 1 {
            let join = ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Hero".to_string(),
                    schema_version: 1, session_token: String::new(), client_capabilities: 0
                , access_token: String::new()})),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, join)
            {
                tick_entries.push(entry);
            }
        } else if tick == 5 {
            let mv = ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(DeterministicVector2::from_f32(2.0, 0.0).to_proto()),
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, mv)
            {
                tick_entries.push(entry);
            }
        } else if tick == 25 {
            // Destroy crate blocking at x=10
            let act = ClientIntent {
                intent: Some(client_intent::Intent::Action(ActionIntent {
                    ability_id: 1,
                    target_direction: None,
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, act)
            {
                tick_entries.push(entry);
            }
        }

        recorder.record_tick(tick, tick_entries);
        author_instance.tick(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &author_instance);
    }

    // Crate was destroyed; only wall remains
    assert_eq!(author_instance.static_obstacles.len(), 1);
    assert_eq!(recorder.checkpoint_count(), 3);

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    let mut verify_instance = Instance::new(1, tick_rate, 60, 42);
    verify_instance.load_script(script).unwrap();

    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Replay with Lua-created/destroyed static obstacles must verify cleanly");
    assert_eq!(report.total_ticks, total_ticks);
    assert_eq!(report.verified_checkpoints, 3);
}

#[test]
fn test_projectiles_ccd_and_ricochet_replay_determinism() {
    use loci2d::network::ActionIntent;

    let tick_rate = 30u32;
    let total_ticks = 60u64;
    let checkpoint_interval = 15u64;

    let script = r#"
        function on_init()
            Loci.Commands.set_map_bounds({ x = -100, y = -100 }, { x = 100, y = 100 })
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall",
                position = { x = 40, y = 0 },
                width = 4,
                height = 60,
                collision_type = "solid"
            })
        end

        function on_action(entity_id, ability_id, dir_x, dir_y)
            local pos = Loci.get_entity_position(entity_id)
            if not pos then return end
            Loci.Commands.spawn_entity({
                blueprint = "ricochet_blade",
                entity_type = "Projectile",
                position = pos,
                velocity = { x = dir_x * 25, y = dir_y * 25 },
                radius = 1.0,
                lifetime_ticks = 20
            })
        end

        function on_static_collision(entity_id, obstacle_id, nx, ny)
            local v = Loci.get_velocity(entity_id)
            if v then
                local dot = v.x * nx + v.y * ny
                Loci.Commands.set_velocity(entity_id, {
                    x = v.x - 2 * dot * nx,
                    y = v.y - 2 * dot * ny
                })
            end
        end

        function on_boundary_collision(entity_id, nx, ny)
            Loci.Commands.destroy_entity(entity_id)
        end
    "#;

    let mut author_instance = Instance::new(1, tick_rate, 60, 42);
    author_instance.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        42,
        "projectile_arena".to_string(),
        checkpoint_interval,
        author_instance.script_hash.clone(),
        author_instance.script_payload.clone(),
    );

    let addr = "127.0.0.1:16002".parse().unwrap();

    for tick in 1..=total_ticks {
        let mut tick_entries = Vec::new();
        if tick == 1 {
            let join = ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Archer".to_string(),
                    schema_version: 1,
                    session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, join)
            {
                tick_entries.push(entry);
            }
        } else if tick == 3 || tick == 18 {
            let act = ClientIntent {
                intent: Some(client_intent::Intent::Action(ActionIntent {
                    ability_id: 1,
                    target_direction: Some(DeterministicVector2::from_f32(1.0, 0.25).to_proto()),
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, act)
            {
                tick_entries.push(entry);
            }
        }

        recorder.record_tick(tick, tick_entries);
        author_instance.tick(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &author_instance);
    }

    assert_eq!(recorder.checkpoint_count(), 4);

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    let mut verify_instance = Instance::new(1, tick_rate, 60, 42);
    verify_instance.load_script(script).unwrap();

    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Replay with CCD projectiles and ricochets must verify cleanly");
    assert_eq!(report.total_ticks, total_ticks);
    assert_eq!(report.verified_checkpoints, 4);
}

#[test]
fn test_runtime_collider_radius_replay_determinism() {
    use loci2d::network::ActionIntent;
    use std::process::Command;

    let tick_rate = 30u32;
    let total_ticks = 40u64;
    let checkpoint_interval = 10u64;

    let script = r#"
        function on_init()
            Loci.Commands.set_map_bounds({ x = -30, y = -30 }, { x = 30, y = 30 })
            Loci.Commands.spawn_static_obstacle({
                blueprint = "wall",
                position = { x = 18, y = 0 },
                width = 4,
                height = 20,
                collision_type = "solid"
            })
            Loci.Commands.spawn_static_obstacle({
                blueprint = "pillar",
                shape = "circle",
                position = { x = 0, y = 18 },
                radius = 2.0,
                collision_type = "solid"
            })
        end

        function on_player_join(entity_id)
            Loci.Commands.set_collider_radius(entity_id, 3.5)
        end

        function on_move_intent(entity_id, dx, dy)
            Loci.Commands.set_velocity(entity_id, { x = dx, y = dy })
        end

        function on_action(entity_id, ability_id, dir_x, dir_y)
            Loci.Commands.set_collider_radius(entity_id, 4.5)
            Loci.Commands.spawn_entity({
                blueprint = "bolt",
                entity_type = "Projectile",
                position = { x = -15, y = 0 },
                velocity = { x = 35, y = 0 },
                radius = 1.0,
                lifetime_ticks = 10
            })
        end

        function on_collision(id_a, id_b)
            local a = Loci.get_entity(id_a)
            local b = Loci.get_entity(id_b)
            if a and a.entity_type == "Projectile" then
                Loci.Commands.destroy_entity(id_a)
            elseif b and b.entity_type == "Projectile" then
                Loci.Commands.destroy_entity(id_b)
            end
        end
    "#;

    let mut author_instance = Instance::new(1, tick_rate, 60, 42);
    author_instance.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        42,
        "collider_radius_arena".to_string(),
        checkpoint_interval,
        author_instance.script_hash.clone(),
        author_instance.script_payload.clone(),
    );

    let addr = "127.0.0.1:16003".parse().unwrap();

    for tick in 1..=total_ticks {
        let mut tick_entries = Vec::new();
        if tick == 1 {
            let join = ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Juggernaut".to_string(),
                    schema_version: 1,
                    session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, join)
            {
                tick_entries.push(entry);
            }
        } else if tick == 5 {
            let mv = ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(DeterministicVector2::from_f32(3.0, 0.0).to_proto()),
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, mv)
            {
                tick_entries.push(entry);
            }
        } else if tick == 20 {
            let act = ClientIntent {
                intent: Some(client_intent::Intent::Action(ActionIntent {
                    ability_id: 1,
                    target_direction: None,
                })),
            };
            if let loci2d::world::instance::ApplyIntentResult::Ok(Some(entry)) =
                author_instance.apply_intent(addr, act)
            {
                tick_entries.push(entry);
            }
        }

        recorder.record_tick(tick, tick_entries);
        author_instance.tick(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &author_instance);
    }

    assert_eq!(recorder.checkpoint_count(), 4);

    let bytes = recorder.to_bytes().unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    let replay_path = temp_dir.path().join("collider_radius_match.loci");
    std::fs::write(&replay_path, &bytes).unwrap();

    let mut player = ReplayPlayer::load_from_file(&replay_path).unwrap();
    let mut verify_instance = Instance::new(1, tick_rate, 60, 42);
    verify_instance.load_script(script).unwrap();

    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Replay with runtime collider radius changes must verify cleanly");
    assert_eq!(report.total_ticks, total_ticks);
    assert_eq!(report.verified_checkpoints, 4);

    // End-to-end CLI --verify check
    let bin = env!("CARGO_BIN_EXE_loci2d");
    let output = Command::new(bin)
        .args(["--replay", replay_path.to_str().unwrap(), "--verify"])
        .output()
        .expect("Failed to execute loci2d --verify");
    assert!(
        output.status.success(),
        "loci2d --verify failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_rejected_lua_intents_preserve_replay_determinism() {
    use loci2d::network::packets::{ActionIntent, MoveIntent, ServerPacket, Vector2, server_packet};
    use sha2::{Digest, Sha256};

    let script = r#"
        local intents = {}
        local stunned = {}
        local rejected_count = {}

        function on_player_join(entity_id)
            intents[entity_id] = { dx = 0, dy = 0 }
            stunned[entity_id] = false
            rejected_count[entity_id] = 0
        end

        function on_move_intent(entity_id, dx, dy)
            if stunned[entity_id] then
                -- Mutates Lua VM state before returning false (mirrors loci-arena stun guard)
                intents[entity_id] = nil
                rejected_count[entity_id] = (rejected_count[entity_id] or 0) + 1
                return false, "Stunned"
            end
            intents[entity_id] = { dx = dx, dy = dy }
            return true
        end

        function on_action(entity_id, ability_id, _ax, _ay)
            if ability_id == 1 then
                stunned[entity_id] = true
                return true
            elseif ability_id == 2 then
                stunned[entity_id] = false
                return true
            elseif stunned[entity_id] then
                rejected_count[entity_id] = (rejected_count[entity_id] or 0) + 1
                return false, "Stunned"
            end
            return true
        end

        function on_tick(tick)
            for id = 1, 4 do
                local it = intents[id]
                if it then
                    Loci.Commands.set_velocity(id, { x = it.dx * 2, y = it.dy * 2 })
                else
                    local rc = rejected_count[id] or 0
                    if rc > 0 then
                        Loci.Commands.set_velocity(id, { x = 0, y = 0.25 * rc })
                    end
                end
            end
        end
    "#;

    let mut hasher = Sha256::new();
    hasher.update(script.as_bytes());
    let script_hash: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();

    let temp_dir = tempfile::tempdir().unwrap();
    let replay_path = temp_dir.path().join("rejected_lua_intents.loci");
    let replay_path_str = replay_path.to_str().unwrap().to_string();

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let server_addr = socket.local_addr().unwrap();

    let (intent_tx, intent_rx) = mpsc::channel();
    let net_socket = Arc::clone(&socket);
    thread::spawn(move || {
        run_server(net_socket, intent_tx);
    });

    let loop_socket = Arc::clone(&socket);
    let mut game_loop = GameLoop::new(30);
    game_loop.enable_recording(
        1,
        42,
        "stun_arena".to_string(),
        5,
        replay_path_str,
        script_hash,
        script.to_string(),
    );
    let running = game_loop.running_handle();

    let script_clone = script.to_string();
    let loop_handle = thread::spawn(move || {
        let mut instance = Instance::new(1, 30, 60, 42);
        instance.load_script(&script_clone).unwrap();
        game_loop.start(instance, intent_rx, loop_socket);
    });

    let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    client_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();

    let send_intent = |seq: u64, intent: client_intent::Intent| {
        let pkt = GamePacket {
            sequence_id: seq,
            timestamp: 0,
            intent: Some(ClientIntent {
                intent: Some(intent),
            }),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        };
        let mut buf = Vec::new();
        pkt.encode(&mut buf).unwrap();
        client_sock.send_to(&buf, server_addr).unwrap();
    };

    // 1. Join
    send_intent(
        1,
        client_intent::Intent::Join(JoinIntent {
            player_name: "Arya".to_string(),
            schema_version: 1,
            session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
        }),
    );
    thread::sleep(Duration::from_millis(50));

    // 2. Walk +X
    send_intent(
        2,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: 65536,
                y_bits: 0,
            }),
        }),
    );
    thread::sleep(Duration::from_millis(80));

    // 3. Stun self (ability 1) then send Move + Action that get rejected by Lua
    send_intent(
        3,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: None,
        }),
    );
    thread::sleep(Duration::from_millis(40));

    send_intent(
        4,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(Vector2 {
                x_bits: 65536,
                y_bits: 0,
            }),
        }),
    );
    send_intent(
        5,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 3,
            target_direction: None,
        }),
    );

    // Verify client still receives rejected: Stunned responses
    let mut saw_rejected = false;
    let mut recv_buf = [0u8; 4096];
    let deadline = std::time::Instant::now() + Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if let Ok((len, _)) = client_sock.recv_from(&mut recv_buf)
            && let Ok(sp) = ServerPacket::decode(&recv_buf[..len])
            && let Some(server_packet::Payload::Response(resp)) = sp.payload
            && resp.status == "rejected: Stunned"
        {
            saw_rejected = true;
            break;
        }
    }
    assert!(saw_rejected, "Client must still receive 'rejected: Stunned' response");

    thread::sleep(Duration::from_millis(150));
    running.store(false, Ordering::Relaxed);
    loop_handle.join().unwrap();

    let mut player = ReplayPlayer::load_from_file(&replay_path).unwrap();
    let mut verify_instance = Instance::new(1, 30, 60, 42);
    verify_instance.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_instance)
        .expect("Replay with Lua-rejected intents must verify with 0 desyncs");
    assert!(report.verified_checkpoints >= 1);
}

#[test]
fn test_same_tick_intents_and_timeout_merge_determinism() {
    use loci2d::network::packets::{DisconnectIntent, MoveIntent, Vector2};

    let script = r#"
        local left = {}
        function on_player_leave(entity_id)
            left[entity_id] = true
        end
    "#;

    let mut sim = Instance::new(1, 30, 60, 42);
    sim.load_script(script).unwrap();

    let mut recorder = ReplayRecorder::new(
        1,
        30,
        42,
        "test".to_string(),
        5,
        sim.script_hash.clone(),
        sim.script_payload.clone(),
    );
    // Simulate two record_tick calls for the same tick (e.g. normal intents + timeout disconnect)
    recorder.record_tick(
        1,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: "P1".to_string(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "P1".to_string(),
                    schema_version: 1,
                    session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
                })),
            }),
            engine_event: None,
        }],
    );
    recorder.record_tick(
        2,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: String::new(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(Vector2 {
                        x_bits: 65536,
                        y_bits: 0,
                    }),
                })),
            }),
            engine_event: None,
        }],
    );
    recorder.record_tick(
        2,
        vec![ReplayIntentEntry {
            entity_id: 1,
            player_name: "P1".to_string(),
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Disconnect(DisconnectIntent {
                    reason: "Inactivity timeout".to_string(),
                })),
            }),
            engine_event: None,
        }],
    );

    // Recorder must merge frames for tick 2 into a single frame with 2 entries
    assert_eq!(recorder.frame_count(), 2);
    assert_eq!(recorder.frames()[1].entries.len(), 2);

    for t in 0..=5 {
        for frame in recorder.frames().iter().filter(|f| f.tick == t) {
            for entry in &frame.entries {
                sim.apply_replay_entry(entry).unwrap();
            }
        }
        sim.tick_without_timeouts(t).unwrap();
        recorder.maybe_record_checkpoint(t, &sim);
    }
    assert_eq!(sim.entities.len(), 0);

    let bytes = recorder.to_bytes().unwrap();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    let mut verify_inst = Instance::new(1, 30, 60, 42);
    verify_inst.load_script(script).unwrap();
    let report = player
        .verify_determinism_with_instance(&mut verify_inst)
        .expect("Merged same-tick intents + timeout must verify with 0 desyncs");
    assert_eq!(report.verified_checkpoints, 1);
}
