use loci2d::network::{
    ActionIntent, ClientIntent, JoinIntent, MoveIntent, MoveToPositionIntent, Vector2,
    client_intent,
};
use loci2d::world::fixed_point::DeterministicVector2;
use loci2d::world::instance::{ApplyIntentResult, Instance, SCHEMA_VERSION};
use std::fs;
use std::net::SocketAddr;
use std::path::Path;

fn to_vec2(x: f32, y: f32) -> Vector2 {
    DeterministicVector2::from_f32(x, y).to_proto()
}

fn extract_lua_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_lua = false;
    let mut current = String::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        if !in_lua && trimmed == "```lua" {
            in_lua = true;
            current.clear();
        } else if in_lua && trimmed == "```" {
            in_lua = false;
            blocks.push(current.clone());
        } else if in_lua {
            current.push_str(line);
            current.push('\n');
        }
    }

    assert!(!in_lua, "Unclosed ```lua fenced block in markdown");
    blocks
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dst dir");
    for entry in fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let ty = entry.file_type().expect("file type");
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy file");
        }
    }
}

fn build_custom_arena_from_doc(doc_rel_path: &str) -> tempfile::TempDir {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let doc_text = fs::read_to_string(repo_root.join(doc_rel_path))
        .unwrap_or_else(|e| panic!("read {}: {}", doc_rel_path, e));
    let blocks = extract_lua_blocks(&doc_text);
    assert_eq!(
        blocks.len(),
        4,
        "{} must contain exactly 4 ```lua code blocks (config, movement, skills timer/cleanup, skills.cast)",
        doc_rel_path
    );

    let temp_dir = tempfile::tempdir().expect("create tempdir");
    let arena_dir = temp_dir.path().join("my_arena");
    copy_dir_recursive(&repo_root.join("examples").join("lua-template"), &arena_dir);

    // 1. Patch src/config.lua
    let cfg_path = arena_dir.join("src").join("config.lua");
    let cfg_src = fs::read_to_string(&cfg_path).unwrap();
    let cfg_anchor = "config.SHOCKWAVE_COOLDOWN_TICKS = 30";
    assert!(cfg_src.contains(cfg_anchor));
    let cfg_patched = cfg_src.replacen(
        cfg_anchor,
        &format!("{}\n\n{}", cfg_anchor, blocks[0].trim_end()),
        1,
    );
    fs::write(&cfg_path, cfg_patched).unwrap();

    // 2. Patch src/movement.lua (from '--- Handles MoveIntent' through 'return movement')
    let mov_path = arena_dir.join("src").join("movement.lua");
    let mov_src = fs::read_to_string(&mov_path).unwrap();
    let mov_start = mov_src
        .find("--- Handles MoveIntent")
        .expect("movement.lua anchor");
    let mov_patched = format!("{}{}\n", &mov_src[..mov_start], blocks[1].trim_end());
    fs::write(&mov_path, mov_patched).unwrap();

    // 3. Patch src/skills.lua (timer/cleanup + end of skills.cast)
    let skills_path = arena_dir.join("src").join("skills.lua");
    let skills_src = fs::read_to_string(&skills_path).unwrap();

    let timer_start = skills_src
        .find("--- Clears a cooldown when its deterministic tick timer expires.")
        .expect("skills.lua timer anchor");
    let cast_start = skills_src
        .find("--- Casts an ability requested via ActionIntent.")
        .expect("skills.lua cast anchor");
    let with_timer = format!(
        "{}{}\n\n{}",
        &skills_src[..timer_start],
        blocks[2].trim_end(),
        &skills_src[cast_start..]
    );

    let shockwave_log = "        Loci.Log.info(string.format(\"[Skills] Entity %d cast Shockwave";
    let end_cast_start = with_timer
        .find(shockwave_log)
        .expect("skills.lua shockwave end anchor");
    let collision_start = with_timer
        .find("--- Handles dynamic entity-vs-entity collisions")
        .expect("skills.lua collision anchor");
    let skills_patched = format!(
        "{}{}\n\n{}",
        &with_timer[..end_cast_start],
        blocks[3].trim_end(),
        &with_timer[collision_start..]
    );
    fs::write(&skills_path, skills_patched).unwrap();

    temp_dir
}

fn send_intent(
    instance: &mut Instance,
    addr: SocketAddr,
    intent: client_intent::Intent,
) -> Result<(), String> {
    match instance.apply_intent(
        addr,
        ClientIntent {
            intent: Some(intent),
        },
    ) {
        ApplyIntentResult::Ok(_) => Ok(()),
        ApplyIntentResult::Rejected { reason, .. } => Err(reason),
        ApplyIntentResult::FatalError(e) => panic!("FatalError: {}", e),
    }
}

fn assert_near(actual: f32, expected: f32, tol: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{}: expected {} +/- {}, got {}",
        label,
        expected,
        tol,
        actual
    );
}

fn verify_doc_speed_boost(doc_rel_path: &str) {
    let temp_dir = build_custom_arena_from_doc(doc_rel_path);
    let main_lua = temp_dir.path().join("my_arena").join("main.lua");

    let mut instance = Instance::new(1, 30, 60, 42).with_grace_period_secs(0);
    instance
        .load_script_from_file(&main_lua)
        .unwrap_or_else(|e| panic!("{} failed to load: {}", doc_rel_path, e));

    // Join Alice (team 1, (-12, 0)), Bob (team 2, (12, 0)), Carol (team 1, (-12, 0))
    let addr_a: SocketAddr = "127.0.0.1:41001".parse().unwrap();
    let addr_b: SocketAddr = "127.0.0.1:41002".parse().unwrap();
    let addr_c: SocketAddr = "127.0.0.1:41003".parse().unwrap();

    for (addr, name) in [(addr_a, "Alice"), (addr_b, "Bob"), (addr_c, "Carol")] {
        send_intent(
            &mut instance,
            addr,
            client_intent::Intent::Join(JoinIntent {
                player_name: name.to_string(),
                schema_version: SCHEMA_VERSION,
                session_token: String::new(),
            }),
        )
        .unwrap();
    }

    let alice_id = instance.sessions[&addr_a].entity_id;
    let bob_id = instance.sessions[&addr_b].entity_id;
    let carol_id = instance.sessions[&addr_c].entity_id;

    // Unknown ability still rejected cleanly
    let unknown_err = send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 99,
            target_direction: None,
        }),
    )
    .unwrap_err();
    assert_eq!(unknown_err, "Unknown ability");

    // -------------------------------------------------------------------------
    // Scenario A: Reviewer's exact table (analog move 0 0.1 -> action 3 -> expiry)
    // -------------------------------------------------------------------------
    // Move Alice away from (-12, 0) vertically so she never hits center_wall
    send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(0.0, 0.1)),
        }),
    )
    .unwrap();
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.08,
        0.005,
        "Pre-boost analog vel.y",
    );

    // Tick 1: activate Speed Boost while moving
    send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 3,
            target_direction: None,
        }),
    )
    .unwrap();

    // Cooldown must reject immediate recast
    let cd_err = send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 3,
            target_direction: None,
        }),
    )
    .unwrap_err();
    assert_eq!(cd_err, "Ability on cooldown");

    instance.tick_without_timeouts(1).unwrap();
    assert_eq!(
        instance.entities[&alice_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("true")
    );
    assert_near(
        instance.entities[&alice_id]
            .navigation
            .as_ref()
            .unwrap()
            .move_speed
            .to_num::<f32>(),
        1.6,
        0.005,
        "Tick 1 move_speed",
    );
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.16,
        0.005,
        "Tick 1 effective vel.y",
    );

    // Tick 2: repeat analog move 0 0.1
    send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(0.0, 0.1)),
        }),
    )
    .unwrap();
    instance.tick_without_timeouts(2).unwrap();
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.16,
        0.005,
        "Tick 2 effective vel.y",
    );

    // Ticks 3..=59: still boosting
    for t in 3..=59 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance.entities[&alice_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("true")
    );
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.16,
        0.005,
        "Tick 59 effective vel.y",
    );

    // Tick 60: boost expires -> is_boosting=false, move_speed=0.8, vel.y=0.08 WITHOUT new input
    instance.tick_without_timeouts(60).unwrap();
    assert_eq!(
        instance.entities[&alice_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("false")
    );
    assert_near(
        instance.entities[&alice_id]
            .navigation
            .as_ref()
            .unwrap()
            .move_speed
            .to_num::<f32>(),
        0.8,
        0.005,
        "Tick 60 move_speed",
    );
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.08,
        0.005,
        "Tick 60 effective vel.y",
    );

    // Tick 61: still no new input -> stays at 0.08
    instance.tick_without_timeouts(61).unwrap();
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.08,
        0.005,
        "Tick 61 effective vel.y",
    );

    // Tick 62: new input -> stays at 0.08
    send_intent(
        &mut instance,
        addr_a,
        client_intent::Intent::Move(MoveIntent {
            direction: Some(to_vec2(0.0, 0.1)),
        }),
    )
    .unwrap();
    instance.tick_without_timeouts(62).unwrap();
    assert_near(
        instance.entities[&alice_id].velocity.y.to_num::<f32>(),
        0.08,
        0.005,
        "Tick 62 effective vel.y",
    );

    // -------------------------------------------------------------------------
    // Scenario B: Stationary player stays stationary on activation and expiry
    // -------------------------------------------------------------------------
    send_intent(
        &mut instance,
        addr_b,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 3,
            target_direction: None,
        }),
    )
    .unwrap();
    instance.tick_without_timeouts(63).unwrap();
    assert_eq!(
        instance.entities[&bob_id].velocity,
        DeterministicVector2::ZERO
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("true")
    );
    for t in 64..=122 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance.entities[&bob_id].velocity,
        DeterministicVector2::ZERO
    );
    assert_eq!(
        instance.entities[&bob_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("false")
    );

    // -------------------------------------------------------------------------
    // Scenario C: moveto navigation target is preserved across boost & expiry
    // -------------------------------------------------------------------------
    instance.entities.get_mut(&carol_id).unwrap().position =
        DeterministicVector2::from_f32(-25.0, -15.0);
    send_intent(
        &mut instance,
        addr_c,
        client_intent::Intent::MoveToPos(MoveToPositionIntent {
            target_position: Some(to_vec2(25.0, -15.0)),
        }),
    )
    .unwrap();
    send_intent(
        &mut instance,
        addr_c,
        client_intent::Intent::Action(ActionIntent {
            ability_id: 3,
            target_direction: None,
        }),
    )
    .unwrap();

    // Navigation target must remain active (not cleared by set_velocity)
    assert_eq!(
        instance.entities[&carol_id]
            .navigation
            .as_ref()
            .and_then(|n| n.target),
        Some(DeterministicVector2::from_f32(25.0, -15.0))
    );
    instance.tick_without_timeouts(123).unwrap();
    assert_near(
        instance.entities[&carol_id].velocity.x.to_num::<f32>(),
        1.6,
        0.005,
        "Carol moveto boosted speed",
    );

    // Advance until boost expires while Carol is still navigating
    for t in 124..=182 {
        instance.tick_without_timeouts(t).unwrap();
    }
    assert_eq!(
        instance.entities[&carol_id]
            .properties
            .get("is_boosting")
            .map(String::as_str),
        Some("false")
    );
    assert_near(
        instance.entities[&carol_id]
            .navigation
            .as_ref()
            .unwrap()
            .move_speed
            .to_num::<f32>(),
        0.8,
        0.005,
        "Carol moveto restored base speed",
    );
}

#[test]
fn test_quickstart_en_and_pt_br_snippets_load_and_pass_speed_boost_scenarios() {
    verify_doc_speed_boost("docs/quickstart.md");
    verify_doc_speed_boost("docs/quickstart.pt-BR.md");
}
