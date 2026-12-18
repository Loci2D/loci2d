# Implementation Spec — Phase 6.5.4: Lua Standard Game Template
> **Status:** Implemented (`examples/lua-template/`)
> **Roadmap Phase:** Phase 6.5.4
> **Reference ADRs:** [ADR-0014](../adr/pt/0014-scripting-embutido-lua-e-command-buffer.md), [ADR-0015](../adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md)

---

## 1. Context & Technical Motivation

With the introduction of multi-file module loading (`require`) via Virtual Filesystem (VFS) in Issue #31 and safer entity access in Issue #19, it's now possible to build complex games using `loci2d` without cramming all logic into a monolithic `main.lua` file. 

To guide students and developers towards the pit of success, we need a standard boilerplate (template). This template establishes the official multi-file architecture to decouple game logic (lifecycle, config, skills, math) while demonstrating best practices in fixed-point math and state immutability.

---

## 2. Technical Implementation Modules

### 2.1 Directory Structure & Entry Point

The template will be hosted at `examples/lua-template/` and should follow a modular hierarchy:

```text
examples/lua-template/
├── main.lua          # Entry point. Receives engine hooks and delegates them.
├── README.md         # Usage, CLI/Love2D testing, and replay verification guide.
└── src/
    ├── config.lua    # Global properties, map info, and initial setups.
    ├── player.lua    # Handles on_player_join, on_player_leave, and disconnects.
    ├── movement.lua  # Logic for handling Move/MoveToPos intents.
    └── skills.lua    # Logic for handling ActionIntents and projectile/skill spawning.
```

* **Rationale:** A modular structure keeps files small, isolated, and easy to maintain. `main.lua` becomes merely a router for the engine callbacks.

### 2.2 Developer Experience (DX): Local Runner & Deferred Docker Quickstart

> **Phase 6.5.4 Note:** Containerizing a zero-install quickstart image (`Dockerfile` / `docker-compose.yml`) is deferred to the end of Phase 6.5 (together with the Quickstart tutorial) once all validation checks pass. In the current milestone, the template runs directly via `cargo run -- --script-path examples/lua-template/main.lua` or a standalone release binary (`./loci2d --script-path examples/lua-template/main.lua`), listening on UDP port `8080`.

### 2.3 Documentation Portal & Ecosystem Separation

As the Loci2D project expands into an ecosystem (Engine + Arena MVP + Client SDKs), the comprehensive documentation will be extracted into a dedicated repository (e.g., `loci2d-docs`). This portal will use a static site generator (like VitePress or Docusaurus) to host the exhaustive Lua API Reference, Client SDK setup guides, and a case study of the `loci-arena` MVP. The `lua-template` described in this spec will serve as the official foundational boilerplate that the documentation portal references in its quickstarts.

### 2.4 Best Practices Documented (Inline Comments)

The code within these files must serve as living documentation. Crucial topics to cover via inline comments:

1. **Fixed-Point Arithmetic & Determinism:** Explain why developers must use `Loci.Vector2(x, y)` and deterministic fixed-point math considerations (instead of non-deterministic OS floats or unseeded random) to preserve `.loci` replay determinism.
2. **Safe Entity Retrieval:** Demonstrate the proper use of read-only queries such as `Loci.get_entity_position(id)` and `Loci.get_entities_in_radius(pos, radius)` without mutating internal state directly.
3. **Command Buffer (Mutations):** Emphasize that state must only be altered via `Loci.Commands` (e.g., `Loci.Commands.set_property`, `Loci.Commands.set_velocity`, `Loci.Commands.spawn_entity`) rather than mutating local Lua tables, ensuring the Rust engine serializes all mutations into the authoritative `WorldState` snapshot.

---

## 3. Template Submodules Specification

### 3.1 `main.lua` (The Router)

The entry point delegates all 14 lifecycle, intent, collision, and trigger callbacks directly to specialized submodules (`src/config.lua`, `src/player.lua`, `src/movement.lua`, `src/skills.lua`):
- Match & lifecycle: `on_init`, `on_tick`, `on_timer_complete`
- Sessions & intents: `on_player_join`, `on_player_leave`, `on_move_intent`, `on_nav_intent`, `on_action`
- Collisions & triggers: `on_collision`, `on_static_collision`, `on_boundary_collision`, `on_trigger_enter`, `on_trigger_stay`, `on_trigger_exit`

*(See [`examples/lua-template/main.lua`](../../examples/lua-template/main.lua) for the full documented implementation.)*

### 3.2 `src/config.lua` (Globals & Setup)

Exposes configuration constants and initializes global world state via `Loci.Commands.set_global`:

```lua
-- src/config.lua
local config = {}

config.MOVE_SPEED = 5.0
config.INITIAL_HP = "100"
config.DEFAULT_TEAM = "1"
config.PROJECTILE_SPEED = 12.0
config.PROJECTILE_RADIUS = 0.5
config.PROJECTILE_DAMAGE = "25"

function config.setup()
    Loci.Log.info("[Config] Initializing game world...")
    Loci.Commands.set_global("match_state", "active")
    Loci.Commands.set_global("server_name", "Loci2D Standard Template Arena")
end

return config
```

### 3.3 `src/player.lua` (Lifecycle)

Handles player joining and disconnecting, initializing base properties and cleaning up entities:

```lua
-- src/player.lua
local config = require("src.config")

local player = {}

function player.handle_join(entity_id)
    Loci.Log.info("[Player] Player connected with entity ID: " .. tostring(entity_id))

    -- Assign initial baseline properties and navigation move speed
    Loci.Commands.set_property(entity_id, "hp", config.INITIAL_HP)
    Loci.Commands.set_property(entity_id, "team", config.DEFAULT_TEAM)
    Loci.Commands.set_move_speed(entity_id, config.MOVE_SPEED)

    return true
end

function player.handle_leave(entity_id)
    Loci.Log.info("[Player] Player disconnected: " .. tostring(entity_id))
    Loci.Commands.destroy_entity(entity_id)
end

return player
```

### 3.4 `src/movement.lua` (Movement & Intent Handling)

Validates directional (`on_move_intent`) and navigation (`on_nav_intent`) inputs using fixed-point `Loci.Vector2` methods (`:length()`, `:normalize()`, `:x_float()`, `:y_float()` — avoiding `math.sqrt` and `.x`/`.y` field access):

*(See [`examples/lua-template/src/movement.lua`](../../examples/lua-template/src/movement.lua).)*

### 3.5 `src/skills.lua` (Actions, Timers, Collisions & Triggers)

Demonstrates `Loci.get_entity_position`, `Loci.get_entities_in_radius`, `Loci.Commands.spawn_entity` (with `velocity` and `lifetime_ticks`), `Loci.Commands.start_timer` / `on_timer_complete` cooldowns, projectile collisions, and trigger zones.

*(See [`examples/lua-template/src/skills.lua`](../../examples/lua-template/src/skills.lua).)*

---

## 4. Verification

1. **Automated Integration & Replay Determinism Suite:**
   ```bash
   cargo test --test lua_template_test
   ```
   Verifies VFS multi-file loading, full gameplay loop (join, normalized movement, nav rejection, fireball + cooldown timer, shockwave AoE, wall collision, healing trigger zone, leave), and deterministic `.loci` replay verification from embedded VFS payload.
2. **Manual Interactive Run:**
   ```bash
   cargo run -- --script-path examples/lua-template/main.lua
   ```
   Connect with `cargo run --bin client` or `love examples/love2d`.
