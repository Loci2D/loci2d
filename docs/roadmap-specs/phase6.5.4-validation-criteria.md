# Validation Criteria — Phase 6.5.4: Engine MVP Acceptance
> **Status:** Validated (`loci-arena` 3v3 MVP + `examples/lua-template/`)
> **Roadmap Phase:** Phase 6.5.4
> **Goal:** Establish the technical criteria that the student-built 3v3 Arena MVP must exercise to successfully validate the core engine's capabilities.

---

## 1. Context & Purpose

The **3v3 Arena MVP** is the first fully functional game to be built on top of the loci2d engine. Because the game itself will be developed by high school students using the Love2D SDK (`loci_client.lua`), this document does not specify game design, classes, or art assets. 

Instead, this document serves as an **Engine Acceptance Checklist**. It defines the core engine features that the MVP *must* utilize. If the MVP successfully implements these features without requiring modifications to the Rust core, the engine's architecture for Phase 6.5 is considered validated.

---

## 2. Core Validation Requirements

The student-built MVP must implement gameplay mechanics that explicitly test the following engine systems:

### 2.1. Network & Session Lifecycle
- [x] **Connection & Disconnection:** Validated in `loci-arena` 3v3 playtest and `tests/session_integration_test.rs`.
- [x] **Timeout Handling:** Validated with `CLIENT_TIMEOUT_SECS` and `SessionState::GracePeriod` in `loci-arena` and `tests/session_resume_test.rs`.

### 2.2. Physics & Movement
- [x] **Client-Side Interpolation:** Validated in `loci-arena` using `loci.send_move()` and `sdk-love2d` interpolation.
- [x] **Static Collisions:** Validated in `loci-arena` (`arena_obstacles.lua`) and `tests/physics_collision_resolution_test.rs` (including solid obstacle invariant #152).
- [x] **Dynamic Collisions:** Validated in `loci-arena` (6.5u bodyblock) and `tests/physics_collision_resolution_test.rs`.

### 2.3. Entity Properties & Auto-Casting
- [x] **Property Sync:** Validated in `loci-arena` (`hp`, `team`, `score`, etc.).
- [x] **Ergonomic Access:** Validated in `loci-arena` and `examples/love2d/main.lua` via `Entity` metatable auto-casting.
- [x] **Reactive UI:** Validated in `loci-arena` (`client/main.lua` `loci.on_property_changed`).

### 2.4. Actions & Abilities (Spatial Queries)
- [x] **Skillshots (Projectiles):** Validated in `loci-arena` and `examples/lua-template/`.
- [x] **Area of Effect (AoE) Skills:** Validated in `loci-arena` (`team_utils.lua` / `Loci.get_entities_in_radius`) and `examples/lua-template/`.
- [x] **Action Broadcasts:** Validated in `loci-arena` (`client/main.lua` `loci.on_action_cast`).

### 2.5. Match Lifecycle
> **Acceptance Scope Amendment:** The external `loci-arena` 3v3 MVP currently manages its match scoring and flow via entity properties rather than `Loci.Commands.set_global` / `end_match`. Therefore, `loci.globals`, `MatchState::Ended`, and `on_match_state_changed` are explicitly accepted via `examples/lua-template/`, `examples/love2d/main.lua`, `tests/lua_template_test.rs` (including full victory-to-3-points snapshot verification), and `tests/lua_api_test.rs`.

- [x] **Global Properties:** Validated in `examples/lua-template/` (`score_team_1`, `score_team_2`, `server_name`), `tests/lua_template_test.rs`, and `tests/lua_api_test.rs`.
- [x] **Match States:** Validated in `examples/lua-template/` (`start_match` / `end_match` on reaching `WIN_SCORE=3`), `examples/love2d/main.lua` (`on_match_state_changed`), and `tests/lua_template_test.rs` (verifying `MatchLifecycleState::MatchEnded` and `match_winner` in the outbound `WorldState` snapshot).

---

## 3. The "Standard Lua Game Template"

To assist the students in meeting these validation criteria, the core engine team provides the **Standard Lua Game Template** in [`examples/lua-template/`](../../examples/lua-template/README.md) (server-side modular Lua architecture) alongside [`examples/love2d/`](../../examples/love2d/README.md) (Love2D client boilerplate).

**Success Metric:** The students should be able to build the 3v3 Arena MVP by only modifying the Lua template and server-side Lua scripts, without ever needing to compile Rust code or touch protobuf definitions.
