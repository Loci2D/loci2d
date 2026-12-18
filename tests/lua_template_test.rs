use loci2d::network::{
    ActionIntent, ClientIntent, DisconnectIntent, JoinIntent, MoveIntent, MoveToPositionIntent,
    ReplayIntentEntry, Vector2, client_intent,
};
use loci2d::replay::{ReplayPlayer, ReplayRecorder};
use loci2d::world::entity::EntityType;
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

fn template_main_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("lua-template")
        .join("main.lua")
}

fn to_vec2(x: f32, y: f32) -> Vector2 {
    DeterministicVector2::from_f32(x, y).to_proto()
}

fn apply_and_collect(
    instance: &mut Instance,
    addr: SocketAddr,
    intent: client_intent::Intent,
    entries: &mut Vec<ReplayIntentEntry>,
) -> Result<(), String> {
    let res = instance.apply_intent(
        addr,
        ClientIntent {
            intent: Some(intent),
        },
    );
    match res {
        ApplyIntentResult::Ok(opt_entry) => {
            if let Some(e) = opt_entry {
                entries.push(e);
            }
            Ok(())
        }
        ApplyIntentResult::Rejected {
            reason,
            replay_entry,
        } => {
            if let Some(e) = replay_entry {
                entries.push(e);
            }
            Err(reason)
        }
        ApplyIntentResult::FatalError(err) => {
            panic!("Unexpected FatalError applying intent: {}", err);
        }
    }
}

#[test]
fn test_lua_template_loads_via_vfs_and_runs_full_gameplay_loop() {
    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(template_main_path())
        .expect("examples/lua-template/main.lua must load cleanly via VFS");

    // 1. Verify on_init setup: globals, map bounds, and static obstacles
    assert_eq!(
        instance.globals.get("server_name").map(String::as_str),
        Some("Loci2D Standard Template Arena")
    );
    assert_eq!(
        instance.globals.get("score_team_1").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        instance.globals.get("score_team_2").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        instance.map_bounds.min,
        DeterministicVector2::from_f32(-30.0, -20.0)
    );
    assert_eq!(
        instance.map_bounds.max,
        DeterministicVector2::from_f32(30.0, 20.0)
    );
    assert_eq!(instance.static_obstacles.len(), 2);

    // 2. Join two players (team 1 @ x=-12, team 2 @ x=12)
    let addr_a: SocketAddr = "127.0.0.1:10001".parse().unwrap();
    let addr_b: SocketAddr = "127.0.0.1:10002".parse().unwrap();
    let mut unused = Vec::new();

    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Join(JoinIntent {
            player_name: "Alice".to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: String::new(),
        }),
        &mut unused,
    )
    .expect("Alice join should succeed");

    apply_and_collect(
        &mut instance,
        addr_b,
        client_intent::Intent::Join(JoinIntent {
            player_name: "Bob".to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: String::new(),
        }),
        &mut unused,
    )
    .expect("Bob join should succeed");

    let alice_id = instance.sessions[&addr_a].entity_id;
    let bob_id = instance.sessions[&addr_b].entity_id;

    assert_eq!(
        instance.entities[&alice_id].properties.get("team").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        instance.entities[&bob_id].properties.get("team").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        instance.entities[&alice_id].properties.get("hp").map(String::as_str),
        Some("100")
    );
    assert_eq!(
        instance.entities[&alice_id].position,
        DeterministicVector2::from_f32(-12.0, 0.0)
    );
    assert_eq!(
        instance.entities[&bob_id].position,
        DeterministicVector2::from_f32(12.0, 0.0)
    );

    // 3. MoveIntent normalizes diagonal input > 1.0
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(3.0, 4.0)),
        }),
        &mut unused,
    )
    .expect("MoveIntent should be accepted");
    assert!(instance.entities[&alice_id].velocity.length().to_num::<f32>() <= 0.81);

    // Stop Alice before ability checks
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(0.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();

    // 4. MoveToPositionIntent: reject out-of-bounds, accept in-bounds
    let nav_err = apply_and_collect(
        &mut instance,
        addr_b,
        client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(to_vec2(99.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap_err();
    assert!(nav_err.contains("outside arena bounds"));

    apply_and_collect(
        &mut instance,
        addr_b,
        client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(to_vec2(10.0, 0.0)),
        }),
        &mut unused,
    )
    .expect("In-bounds MoveToPos should succeed");

    // 5. ActionIntent Ability 1 (Fireball): spawns projectile & enforces cooldown timer
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .expect("First Fireball should succeed");

    let proj_count = instance
        .entities
        .values()
        .filter(|e| e.entity_type == EntityType::Projectile)
        .count();
    assert_eq!(proj_count, 1, "Fireball must spawn 1 Projectile entity");

    let cd_err = apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap_err();
    assert!(cd_err.contains("cooldown"));

    // Advance ticks until fireball hits center_wall (x=0) and cooldown expires (15 ticks)
    for t in 1..=16 {
        instance.tick_without_timeouts(t).unwrap();
    }
    let proj_count_after_wall = instance
        .entities
        .values()
        .filter(|e| e.entity_type == EntityType::Projectile)
        .count();
    assert_eq!(
        proj_count_after_wall, 0,
        "Projectile must be destroyed when hitting center_wall"
    );

    // Cooldown expired -> Fireball works again
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(0.0, 1.0)),
        }),
        &mut unused,
    )
    .expect("Fireball should succeed after cooldown timer expires");

    // 6. ActionIntent Ability 2 (Shockwave): AoE damage via Loci.get_entities_in_radius
    // Move Bob next to Alice (within SHOCKWAVE_RADIUS=6.0)
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-9.0, 0.0);

    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 2,
            target_direction: None,
        }),
        &mut unused,
    )
    .expect("Shockwave should succeed");
    assert_eq!(
        instance.entities[&bob_id].properties.get("hp").map(String::as_str),
        Some("85"),
        "Shockwave must deal 15 damage to nearby enemy"
    );

    // 7. Trigger zone (healing_zone at (0, 10), radius 4.0) heals Bob on HEAL_INTERVAL_TICKS=30
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(0.0, 10.0);
    for t in 17..=31 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("in_heal_zone")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        instance.entities[&bob_id].properties.get("hp").map(String::as_str),
        Some("90"),
        "Healing zone must heal Bob from 85 to 90 on tick 30"
    );

    // Exit trigger zone
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(20.0, 10.0);
    instance.tick_without_timeouts(32).unwrap();
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("in_heal_zone")
            .map(String::as_str),
        Some("false")
    );

    // 8. Disconnect cleans up entities
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Disconnect(DisconnectIntent {
            reason: "done".to_string(),
        }),
        &mut unused,
    )
    .unwrap();
    apply_and_collect(
        &mut instance,
        addr_b,
        client_intent::Intent::Disconnect(DisconnectIntent {
            reason: "done".to_string(),
        }),
        &mut unused,
    )
    .unwrap();
    assert_eq!(instance.entities.len(), 0);
}

#[test]
fn test_lua_template_replay_determinism_with_embedded_vfs() {
    let tick_rate = 30u32;
    let checkpoint_interval = 10u64;
    let seed = 42u64;

    let mut sim = Instance::new(1, tick_rate, 60, seed).with_grace_period_secs(0);
    sim.load_script_from_file(template_main_path())
        .expect("Failed to load lua-template");

    let mut recorder = ReplayRecorder::new(
        1,
        tick_rate,
        seed,
        "lua_template".to_string(),
        checkpoint_interval,
        sim.script_hash.clone(),
        sim.script_payload.clone(),
    );

    let addr_a: SocketAddr = "127.0.0.1:20001".parse().unwrap();
    let addr_b: SocketAddr = "127.0.0.1:20002".parse().unwrap();

    for tick in 0..=40u64 {
        let mut entries = Vec::new();
        match tick {
            1 => {
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Join(JoinIntent {
                        player_name: "Alice".to_string(),
                        schema_version: SCHEMA_VERSION,
                        session_token: String::new(),
                    }),
                    &mut entries,
                );
                let _ = apply_and_collect(
                    &mut sim,
                    addr_b,
                    client_intent::Intent::Join(JoinIntent {
                        player_name: "Bob".to_string(),
                        schema_version: SCHEMA_VERSION,
                        session_token: String::new(),
                    }),
                    &mut entries,
                );
            }
            3 => {
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Move(MoveIntent {
                        direction: Some(to_vec2(1.0, 0.25)),
                    }),
                    &mut entries,
                );
                let _ = apply_and_collect(
                    &mut sim,
                    addr_b,
                    client_intent::Intent::MoveToPos(MoveToPositionIntent {
                        target_position: Some(to_vec2(0.0, 10.0)),
                    }),
                    &mut entries,
                );
            }
            5 => {
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Action(ActionIntent {
                        ability_id: 1,
                        target_direction: Some(to_vec2(1.0, 0.0)),
                    }),
                    &mut entries,
                );
                // Rejected cooldown cast on same tick
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Action(ActionIntent {
                        ability_id: 1,
                        target_direction: Some(to_vec2(1.0, 0.0)),
                    }),
                    &mut entries,
                );
            }
            10 => {
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Action(ActionIntent {
                        ability_id: 2,
                        target_direction: None,
                    }),
                    &mut entries,
                );
            }
            35 => {
                let _ = apply_and_collect(
                    &mut sim,
                    addr_a,
                    client_intent::Intent::Disconnect(DisconnectIntent {
                        reason: "end".to_string(),
                    }),
                    &mut entries,
                );
            }
            _ => {}
        }

        recorder.record_tick(tick, entries);
        sim.tick_without_timeouts(tick).unwrap();
        recorder.maybe_record_checkpoint(tick, &sim);
    }

    let bytes = recorder.to_bytes().expect("Replay serialization failed");
    let mut player = ReplayPlayer::from_bytes(&bytes).expect("ReplayPlayer::from_bytes failed");

    let mut verify_inst = Instance::new(1, tick_rate, 60, seed).with_grace_period_secs(0);
    verify_inst
        .load_script(&player.header().script_payload)
        .expect("Embedded VFS payload from replay header must load cleanly");

    let report = player
        .verify_determinism_with_instance(&mut verify_inst)
        .expect("lua-template replay must verify with 0 desyncs");

    assert_eq!(report.total_ticks, 40);
    assert_eq!(report.verified_checkpoints, 4);
}
