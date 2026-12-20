# Phase 6.5 Roadmap: Validation, DX & API Stabilization

> **Reference ADRs:** [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md)
>
> 🌐 *Read this in [Português (Brasil)](phase6.5-roadmap.pt-BR.md)*

This document details the sub-milestones for Phase 6.5 of the **loci2d** project. Phase 6.5 acts as a "strategic pause" (v0.6.x) to consolidate the engine's core features into a playable, developer-friendly multiplayer ecosystem before introducing multi-room infrastructure.

---

## 6.5.0-1: Entity Data Model & Global Properties
> **Reference ADRs:** [ADR-0014](adr/en/0014-embedded-lua-scripting-and-command-buffer.md) · [ADR-0016](adr/en/0016-data-driven-entity-properties-and-engine-agnosticism.md)
> **Spec:** [phase6.5.0-1-data-model-spec.md](roadmap-specs/phase6.5.0-1-data-model-spec.md)

* [x] **Entity Property System (Data-Driven Design):**
  - Add a flexible key-value property map to the `Entity` struct in Rust.
* [x] **Lua Property Interface:**
  - Expose `Loci.get_entity_property` and `Loci.Commands.set_property` to Lua scripts.
* [x] **Global Match Metadata:**
  - Allow Lua to manage global match variables (e.g., match score, player count) via the generic property system (`globals`).

---

## 6.5.0-2: Match Lifecycle & Timers
> **Spec:** [phase6.5.0-2-match-lifecycle-spec.md](roadmap-specs/phase6.5.0-2-match-lifecycle-spec.md)

* [x] **Match Lifecycle State Machine:**
  - Introduce a `Paused`/`Running`/`Ended` state machine to the server instance.
  - Expose `Loci.Commands.start_match()`, `Loci.Commands.pause_match()`, and `Loci.Commands.end_match()` to Lua scripts.
* [x] **Timer & Cooldown System:**
  - Expose `Loci.Commands.start_timer(timer_id, delay_ticks)` and route expiration to a new Lua callback `on_timer_complete(timer_id)`.

---

## 6.5.0-3: Gameplay Actions & Physics Configuration
> **Spec:** [phase6.5.0-3-gameplay-actions-spec.md](roadmap-specs/phase6.5.0-3-gameplay-actions-spec.md)

* [x] **Action/Ability Dispatch:**
  - Expand `ActionIntent` with a `target_direction` field for directional abilities.
  - Route the intent to a new Lua callback `on_action(entity_id, ability_id, dir_x, dir_y)`.
* [x] **Dynamic Entity Spawning:**
  - Resolve the `SpawnEntity` CommandBuffer stub so scripts can dynamically spawn projectiles.
* [x] **Entity Physics Configuration:**
  - Expose `Loci.Commands.set_move_speed(entity_id, speed)` to allow Lua scripts to configure per-entity movement speed at runtime.

---

## 6.5.1: Architecture, Safety & Determinism Validation

* [x] **Strict State vs. Scripting Separation:**
  - Decouple canonical match state (pure deterministic physics, spatial data) from Lua script execution.
* [x] **Safe Dispatch Layer:**
  - Implement a safe command/intent dispatch layer for Lua scripts to prevent unauthorized state corruption and ensure deterministic replay integrity.
* [x] **Determinism CI Suite & Benchmarks:**
  - Establish a rigorous cross-platform continuous integration (CI) test suite to mathematically prove `I16F16` fixed-point determinism across ARM64 and x86_64 architectures.
  - Update `benchmark.rs` and core tests to stress-test Lua Gameplay Actions and ensure they maintain determinism.

---

## 6.5.2: API Refinement & SDK Preparation

* [x] **Strict Intent Interception (Safe Layer Fix):**
  - Refactor `intent_handler.rs` so `Intent::Move` and `Intent::MoveToPos` do not directly mutate Entity velocity and navigation.
  - Expose new Lua hooks (`on_move_intent(entity_id, dir_x, dir_y)`) allowing scripts to validate and apply movement via `Loci.Commands`.
* [x] **Lua API Consistency & Getters:**
  - Standardize Vector2 arguments across the Lua API (e.g., `on_action`, `set_position`) so they accept consistent formats.
  - Implement basic Getters (`get_velocity`, `get_move_speed`, `get_entity_name`) to prevent state duplication in Lua.
* [x] **Blueprint Extensibility:**
  - Enhance `SpawnEntity` to accept configuration parameters (or integrate a registry) rather than hardcoding EntityType and Components.
* [x] **API Ergonomics for Skills (MOBA Support):**
  - Add `Loci.get_entities_in_radius` for Spatial Queries (AoE skills).
  - Expose fixed-point math methods (`distance_to`, `normalize`, `length`) to `DeterministicVector2` to prevent floating-point determinism loss.

---

## 6.5.3: Client SDKs & Wrappers
> **Specs:** [phase6.5.3-love2d-sdk-spec.md](roadmap-specs/phase6.5.3-love2d-sdk-spec.md) · [phase6.5.3-1-client-sdk-ergonomics-and-events-spec.md](roadmap-specs/phase6.5.3-1-client-sdk-ergonomics-and-events-spec.md)

* [x] **Love2D SDK Spec:** Write `phase6.5.3-love2d-sdk-spec.md` detailing the client architecture, ensuring all netcode is abstracted away from the devs.
* [x] **Love2D Wrapper (`loci_client.lua`):** (PRIORITY)
  - Create a lightweight Lua module for Love2D developers to connect to the engine effortlessly, abstracting UDP sockets and Protobuf completely.
* [x] **Phase 6.5.3-1: High-Level Entity Abstraction & Property Auto-Casting:**
  - Create in-memory `Entity` objects with metatables to automatically cast property strings to numbers/booleans and provide direct field access (`entity.hp`).
* [x] **Phase 6.5.3-1: Action & Match State Broadcasts:**
  - Extend Protobuf with transient `ActionBroadcast` and `MatchLifecycleState`, updating the server and SDK to fire `on_action_cast` and `on_match_state_changed`.

---

## 6.5.4: Reference Examples & Templates

* [x] **3v3 Arena MVP (Love2D):** Built and playtested the external [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena) 3v3 game using `sdk-love2d` to validate the engine.
* [x] **Standard Lua Game Template:** Created the modular boilerplate in [`examples/lua-template/`](../examples/lua-template/README.md) (`main.lua` + `src/`) with all 14 engine callbacks documented and automated VFS/replay tests in [`tests/lua_template_test.rs`](../tests/lua_template_test.rs).
* [x] **Refactor CLI Example:** Updated the headless Rust client ([`src/bin/client.rs`](../src/bin/client.rs)) with `--server`, session token resume, `ActionBroadcast`, `globals`, entity `properties`/`radius`, `StaticObstacleState`, and unit tests.

---

## 6.5.5: User-Friendly Documentation

* [x] **Quickstart Tutorial:**
  - Authored the "Your First Multiplayer Game in 15 Minutes" tutorial ([quickstart.md](guides/quickstart.md) · [quickstart.pt-BR.md](guides/quickstart.pt-BR.md)).
* [x] **Quickstart Container (Docker):**
  - Added [`Dockerfile`](../Dockerfile), [`.dockerignore`](../.dockerignore), and [`docker-compose.yml`](../docker-compose.yml) for zero-install server + CLI client quickstart testing and replay verification.
* [x] **Lua API Reference:**
  - Create a comprehensive, copy-paste-ready Lua scripting API reference guide with clear use cases for every engine callback ([lua-scripting-api.md](guides/lua-scripting-api.md)).

---

## 6.5.6: LAN Playtesting & Empirical Feedback
> **Validation Report:** [phase6.5-validation-report.md](phase6.5-validation-report.md) · **Next Phase Draft:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

* [x] **Multi-Device Sessions:**
  - Ran an extended physical 3v3 LAN playtest with students (`loci-arena`, Trello `#115`) and resolved the surfaced UX/DX/engine bugs. *(Accepted exception: raw `.loci`/CSV telemetry was not preserved from that session and students are on vacation; live empirical capture is transferred to the Phase 7 WAN playtest.)*
* [x] **Network Stability Metrics (Loopback & Automated Mitigation):**
  - Added shared per-session `last_movement_sequence_id` filtering (`MoveIntent` + `MoveToPositionIntent`) and `NetworkDiagnostics` counters (`src/world/session.rs`, `src/world/instance.rs`, `tests/move_sequence_ordering_test.rs`), verified `5,412 / 5,412` bit-exact replays on `loci2d v0.6.5-rev.8` in `loci-arena` Round 2 (`0` divergences), and measured isolated 30 Hz 6-client loopback UDP stability (`450/450` ticks, `tick_dt p99 = 35.605 ms < 45 ms`, `174/174` stale moves dropped). Physical-LAN latency/desync telemetry remains pending and is deferred to Phase 7 WAN collection.

> [!NOTE]
> **Phase 6.5 closed with documented caveats — 2026-12-18:**
>
> Core engine stabilization, API ergonomics, determinism, and functional validation goals have been met.
>
> Quantitative validation on a physical network remained partially pending because telemetry and replay files were not preserved during the in-person LAN playtest (and the integrated `loci-arena` Round 2 gate remains `GATE FAIL` on two sibling-repo items). The team accepted this exception based on available automated and loopback evidence and transferred empirical network collection to the Phase 7 WAN playtest.
>
> Closing this phase lifts the [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md) pause and authorizes structural development for `v0.7`. See [phase6.5-validation-report.md](phase6.5-validation-report.md).

---

## Future Work (Out of Scope for Phase 6.5 MVP)

* [ ] **Godot 4 Wrapper (`LociClient.gd`):** Build an ergonomic GDScript client module to eliminate boilerplate UDP socket/Protobuf parsing for end users.
* [ ] **Python SDK:** Expose a Python SDK for AI training, data analysis, or rapid prototyping.
* [ ] **Refactor Godot Example:** Rebuild the Godot demo using the new `LociClient.gd` SDK.
* [ ] **Refactor Python Example:** Showcase basic interactions using the new Python SDK.
