use loci2d::network::{
    ActionIntent, ClientIntent, DisconnectIntent, GamePacket, JoinIntent, MatchLifecycleState,
    MoveIntent, MoveToPositionIntent, PingIntent, ReplayIntentEntry, Vector2, client_intent,
};
use loci2d::replay::{ReplayPlayer, ReplayRecorder};
use loci2d::world::entity::EntityType;
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, MatchState, SCHEMA_VERSION};
use prost::Message;
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
            ..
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
                client_capabilities: 0,
                access_token: String::new(),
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
                client_capabilities: 0,
                access_token: String::new(),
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
                client_capabilities: 0,
                access_token: String::new(),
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
                client_capabilities: 0,
                access_token: String::new(),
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

fn join_player(instance: &mut Instance, port: u16, name: &str) -> (SocketAddr, u64) {
    let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
    let mut unused = Vec::new();
    apply_and_collect(
        instance,
        addr,
        client_intent::Intent::Join(JoinIntent {
            player_name: name.to_string(),
            schema_version: SCHEMA_VERSION,
            session_token: String::new(),
                client_capabilities: 0,
                access_token: String::new(),
        }),
        &mut unused,
    )
    .expect("join should succeed");
    let eid = instance.sessions[&addr].entity_id;
    (addr, eid)
}

#[test]
fn test_simultaneous_shockwave_double_kill_reaches_win_score_and_ends_match() {
    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(template_main_path())
        .expect("load lua-template");

    // Join 4 players: Alice (team 1), Bob (team 2), Carol (team 1), Dave (team 2)
    let (addr_a, alice_id) = join_player(&mut instance, 30001, "Alice");
    let (_, bob_id) = join_player(&mut instance, 30002, "Bob");
    let (_, _carol_id) = join_player(&mut instance, 30003, "Carol");
    let (_, dave_id) = join_player(&mut instance, 30004, "Dave");

    // Set team 1 score to 1, and Bob & Dave HP to 10 inside Shockwave range of Alice
    instance
        .globals
        .insert("score_team_1".to_string(), "1".to_string());
    instance
        .entities
        .get_mut(&alice_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-10.0, 0.0);
    instance.entities.get_mut(&bob_id).unwrap().position =
        DeterministicVector2::from_f32(-8.0, 0.0);
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .properties
        .insert("hp".to_string(), "10".to_string());
    instance.entities.get_mut(&dave_id).unwrap().position =
        DeterministicVector2::from_f32(-8.0, 2.0);
    instance
        .entities
        .get_mut(&dave_id)
        .unwrap()
        .properties
        .insert("hp".to_string(), "10".to_string());

    let mut unused = Vec::new();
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

    // Both kills counted, score reached 3, match ended with team_1 winner
    assert_eq!(
        instance.entities[&alice_id]
            .properties
            .get("kills")
            .map(String::as_str),
        Some("2")
    );
    assert_eq!(
        instance.globals.get("score_team_1").map(String::as_str),
        Some("3")
    );
    assert_eq!(
        instance.state,
        MatchState::Ended {
            winner_data: "team_1".to_string()
        }
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("100")
    );
    assert_eq!(
        instance.entities[&dave_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("100")
    );

    // Verify outbound WorldState snapshot exposes Ended + winner + score_team_1=3
    let snapshot = instance.create_snapshot(1);
    assert_eq!(snapshot.match_state, MatchLifecycleState::MatchEnded as i32);
    assert_eq!(snapshot.match_winner, "team_1");
    assert!(
        snapshot
            .globals
            .iter()
            .any(|g| g.key == "score_team_1" && g.value == "3")
    );
}

#[test]
fn test_two_projectiles_same_tick_non_lethal_lethal_and_heal_order() {
    // 1. Non-lethal: two 25-dmg fireballs hit Bob (100 HP) on the same tick -> 50 HP
    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(template_main_path())
        .expect("load lua-template");

    let (addr_a, alice_id) = join_player(&mut instance, 30101, "Alice");
    let (_, bob_id) = join_player(&mut instance, 30102, "Bob");
    let (addr_c, carol_id) = join_player(&mut instance, 30103, "Carol");

    // Position Alice & Carol symmetrically on either side of Bob at (-10, -10)
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-10.0, -10.0);
    instance
        .entities
        .get_mut(&alice_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-15.5, -10.0);
    instance
        .entities
        .get_mut(&carol_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-4.5, -10.0);

    let mut unused = Vec::new();
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();
    apply_and_collect(
        &mut instance,
        addr_c,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(-1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();

    // Advance 2 ticks so both fireballs impact Bob on the same tick
    for t in 1..=2 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance
            .entities
            .values()
            .filter(|e| e.entity_type == EntityType::Projectile)
            .count(),
        0,
        "Both projectiles must be destroyed on impact"
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("50"),
        "Two 25-dmg fireballs on the same tick must deal 50 total damage"
    );

    // 2. Lethal: Bob at 20 HP hit by two 25-dmg fireballs on the same tick -> 1 elimination only
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-10.0, -10.0);
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .properties
        .insert("hp".to_string(), "20".to_string());

    for t in 3..=17 {
        instance.tick_without_timeouts(t).unwrap();
    }

    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();
    apply_and_collect(
        &mut instance,
        addr_c,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(-1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();

    for t in 18..=19 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance.globals.get("score_team_1").map(String::as_str),
        Some("1"),
        "Double lethal impact on same tick must count strictly 1 elimination"
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("100"),
        "Bob must respawn with full 100 HP"
    );

    // 3. Heal + Damage on tick 60 (HEAL_INTERVAL_TICKS=30): min(100, 98 + 5) - 25 = 75 HP
    // (Inverted order would yield 78 HP; stale pre-flush read would yield 73 HP.)
    // Place Bob in healing_zone (0, 10) and Alice at (-7.5, 10.0) so fireball hits strictly on tick 60
    instance.entities.get_mut(&bob_id).unwrap().position =
        DeterministicVector2::from_f32(0.0, 10.0);
    instance
        .entities
        .get_mut(&alice_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-7.5, 10.0);

    for t in 20..=58 {
        instance.tick_without_timeouts(t).unwrap();
    }
    instance
        .entities
        .get_mut(&bob_id)
        .unwrap()
        .properties
        .insert("hp".to_string(), "98".to_string());
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("in_heal_zone")
            .map(String::as_str),
        Some("true")
    );

    // Fire at tick 58: projectile spawns at (-5.0, 10.0), reaches (-3.0, 10.0) on tick 59, impacts Bob on tick 60
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();

    instance.tick_without_timeouts(59).unwrap();
    assert_eq!(
        instance
            .entities
            .values()
            .filter(|e| e.entity_type == EntityType::Projectile)
            .count(),
        1,
        "Projectile must still be in flight at end of tick 59"
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("98"),
        "Bob must remain at 98 HP at end of tick 59"
    );

    instance.tick_without_timeouts(60).unwrap();
    assert_eq!(
        instance
            .entities
            .values()
            .filter(|e| e.entity_type == EntityType::Projectile)
            .count(),
        0,
        "Projectile must impact and be destroyed on tick 60"
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("75"),
        "Same-tick heal (min(100, 98+5)=100) and fireball (-25) on tick 60 must yield 75 HP"
    );
}

#[test]
fn test_extreme_vector_normalization_clamps_move_and_fireball_speed() {
    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(template_main_path())
        .expect("load lua-template");

    let (addr_a, alice_id) = join_player(&mut instance, 30201, "Alice");
    let mut unused = Vec::new();

    // Extreme diagonal MoveIntent (32767, 32767)
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(32767.0, 32767.0)),
        }),
        &mut unused,
    )
    .unwrap();
    let speed = instance.entities[&alice_id].velocity.length().to_num::<f32>();
    assert!(
        (0.79..=0.805).contains(&speed),
        "Extreme diagonal speed must clamp to ~0.8, got {}",
        speed
    );

    // Extreme negative MoveIntent (-32768, -32768)
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(-32768.0, -32768.0)),
        }),
        &mut unused,
    )
    .unwrap();
    let neg_speed = instance.entities[&alice_id].velocity.length().to_num::<f32>();
    assert!(
        (0.79..=0.805).contains(&neg_speed),
        "Extreme negative diagonal speed must clamp to ~0.8, got {}",
        neg_speed
    );

    // Analog input < 1.0 preserves intensity (|(0.3, 0.4)| = 0.5 -> 0.5 * 0.8 = 0.4)
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(0.3, 0.4)),
        }),
        &mut unused,
    )
    .unwrap();
    let analog_speed = instance.entities[&alice_id].velocity.length().to_num::<f32>();
    assert!(
        (0.38..=0.42).contains(&analog_speed),
        "Analog input < 1.0 must preserve magnitude (~0.40), got {}",
        analog_speed
    );

    // Extreme Fireball aim (32767, 32767)
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(32767.0, 32767.0)),
        }),
        &mut unused,
    )
    .unwrap();
    let proj = instance
        .entities
        .values()
        .find(|e| e.entity_type == EntityType::Projectile)
        .expect("Fireball must spawn");
    let proj_speed = proj.velocity.length().to_num::<f32>();
    assert!(
        (1.98..=2.01).contains(&proj_speed),
        "Extreme Fireball aim must normalize to speed ~2.0, got {}",
        proj_speed
    );
}

#[test]
fn test_fireball_does_not_damage_ally_after_caster_disconnects() {
    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(template_main_path())
        .expect("load lua-template");

    let (addr_a, alice_id) = join_player(&mut instance, 30301, "Alice"); // team 1
    let (_, _bob_id) = join_player(&mut instance, 30302, "Bob"); // team 2
    let (_, carol_id) = join_player(&mut instance, 30303, "Carol"); // team 1

    instance
        .entities
        .get_mut(&alice_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-18.0, -10.0);
    instance
        .entities
        .get_mut(&carol_id)
        .unwrap()
        .position = DeterministicVector2::from_f32(-10.0, -10.0);

    let mut unused = Vec::new();
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 1,
            target_direction: Some(to_vec2(1.0, 0.0)),
        }),
        &mut unused,
    )
    .unwrap();

    // Caster disconnects before projectile reaches ally Carol
    apply_and_collect(
        &mut instance,
        addr_a,
        client_intent::Intent::Disconnect(DisconnectIntent {
            reason: "ragequit".to_string(),
        }),
        &mut unused,
    )
    .unwrap();

    for t in 1..=6 {
        instance.tick_without_timeouts(t).unwrap();
    }

    assert_eq!(
        instance.entities[&carol_id]
            .properties
            .get("hp")
            .map(String::as_str),
        Some("100"),
        "Ally Carol must remain at 100 HP even after caster Alice disconnects"
    );
}

#[test]
fn test_readme_cli_record_and_verify_with_lua_template_map() {
    let probe = UdpSocket::bind("127.0.0.1:0").expect("bind probe UDP socket");
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let bind_addr = format!("127.0.0.1:{}", port);
    let temp_dir = tempfile::tempdir().expect("create tempdir");
    let replay_path = temp_dir.path().join("template.loci");
    let bin_path = env!("CARGO_BIN_EXE_loci2d");
    let script_path = template_main_path();

    let mut server = Command::new(bin_path)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("BIND_ADDR", &bind_addr)
        .args([
            "--script-path",
            script_path.to_str().unwrap(),
            "--map",
            "lua_template",
            "--checkpoint-interval",
            "10",
            "--record",
            replay_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn loci2d server");

    std::thread::sleep(Duration::from_millis(300));

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let packets = [
        GamePacket {
            sequence_id: 1,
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
        },
        GamePacket {
            sequence_id: 2,
            timestamp: 0,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Move(MoveIntent {
                    direction: Some(to_vec2(1.0, 0.0)),
                })),
            }),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        },
        GamePacket {
            sequence_id: 3,
            timestamp: 0,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Action(ActionIntent {
                    ability_id: 1,
                    target_direction: Some(to_vec2(1.0, 0.0)),
                })),
            }),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        },
        GamePacket {
            sequence_id: 4,
            timestamp: 0,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
            }),
            room_id: 0,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
        },
    ];
    for pkt in &packets {
        let mut buf = Vec::new();
        pkt.encode(&mut buf).unwrap();
        client.send_to(&buf, &bind_addr).unwrap();
        std::thread::sleep(Duration::from_millis(60));
    }
    std::thread::sleep(Duration::from_millis(450));

    if let Some(mut stdin) = server.stdin.take() {
        let _ = stdin.write_all(b"stop\n");
        let _ = stdin.flush();
    }
    let output = server.wait_with_output().expect("wait server stop");
    assert!(
        output.status.success(),
        "Server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(replay_path.exists(), "template.loci must be written");

    // Run --replay --verify from repo root (where scripts/default_arena/main.lua exists)
    let verify_out = Command::new(bin_path)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["--replay", replay_path.to_str().unwrap(), "--verify"])
        .output()
        .expect("run --replay --verify");

    assert!(
        verify_out.status.success(),
        "Verify failed (stdout={}, stderr={})",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
}
