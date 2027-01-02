# Quickstart: Your First Multiplayer Game in 15 Minutes

> 🌐 *Leia em [Português (Brasil)](quickstart.pt-BR.md)*
>
> 📖 *API Reference: [Server Lua Scripting API](lua-scripting-api.md) · Building a custom client without an SDK? See [Custom Client Protocol Guide](custom-client-protocol.md)*

In 15 minutes you will:
1. Boot an authoritative `loci2d` server and connect two players (using **Docker** with zero Rust installation, or **Cargo** locally).
2. Learn the **4 Golden Rules** of deterministic Lua gameplay scripting.
3. Add a custom **Speed Boost** ability (`ability_id = 3`) in Lua with replicated state and a cooldown timer.
4. Record a match, verify its bit-exact determinism (`.loci` replay), and watch it in spectator mode.

---

## Goal & Architecture (~1 min)

`loci2d` separates **simulation** from **rendering**:
- **Server (`loci2d` in Rust):** Runs a deterministic fixed-point (`I16F16`, 30 Hz) game loop, UDP/Protobuf networking, collision detection, and `.loci` replay recording.
- **Game Rules (`main.lua` + `src/*.lua`):** Run inside a sandboxed Lua 5.4 VM embedded in the server. You define teams, health, abilities, obstacles, and win conditions without recompiling Rust.
- **Clients (`loci2d-client` CLI or Love2D `sdk-love2d`):** Send *intents* (`join`, `move`, `action`) and render authoritative `WorldState` snapshots.

---

## Step 1 — Start the Server & Play With 2 Clients (~3 min)

Choose **Option A (Zero-Install Docker)** or **Option B (Local Cargo)** to launch the server and two clients, then run the shared commands below.

### Option A — Zero-Install with Docker (Recommended)

> **Prerequisite:** Docker with Docker Compose (`docker compose`). No Rust or Lua installation required.

**Terminal 1 — Start the server:**
```bash
docker compose up --build
```
The server starts on `0.0.0.0:8080/udp` running [`examples/lua-template/main.lua`](../../examples/lua-template/main.lua) (`--map lua_template`).

**Terminal 2 & Terminal 3 — Open two CLI clients:**
```bash
docker compose run --rm client
```

*(Optional)* If you have [Love2D](https://love2d.org/) and `sdk-love2d` installed on your host, you can also launch `love examples/love2d` and it will connect to `127.0.0.1:8080` alongside the CLI players.

### Option B — Local Cargo (No Docker)

**Terminal 1 — Start the server:**
```bash
cargo run -- --script-path examples/lua-template/main.lua --map lua_template
```

**Terminal 2 & Terminal 3 — Open two CLI clients:**
```bash
cargo run --bin client
```

> **Playing over LAN:** By default, `cargo run` binds to `127.0.0.1:8080` (loopback only). To accept connections from other devices on your local network, set `BIND_ADDR` to the server's LAN IP (or `0.0.0.0:8080` on a trusted network) and allow UDP port `8080` in your firewall:
> ```bash
> BIND_ADDR=0.0.0.0:8080 cargo run -- --script-path examples/lua-template/main.lua --map lua_template
> ```
> Then connect from another machine with `cargo run --bin client -- --server <SERVER_IP>:8080`.

### Play Together in Terminals 2 and 3 (Docker or Cargo)

1. In **Terminal 2**, join as Alice and wait for `New session JOINED`:
   ```text
   join Alice
   ```
2. In **Terminal 3**, join as Bob and wait for `New session JOINED`:
   ```text
   join Bob
   ```
3. Inspect the shared world state and test movement + abilities:
   ```text
   status
   move 1 0
   action 1 1 0
   ```
   In Terminal 3, try Bob's Shockwave (`action 2`) and run `status` again.

### What You Should See in `status`

```text
--- [World State Snapshot | Tick 45 | State: Running | Timestamp: ...] ---
  Globals: score_team_1=0, score_team_2=0, server_name=Loci2D Standard Template Arena
  Active Entities (2):
    - Entity 1 ("Alice", Player) @ (-12.0, 0.0), vel=(0.8, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=1]
    - Entity 2 ("Bob", Player) @ (12.0, 0.0), vel=(0.0, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=2]
  Static Obstacles (2):
    - Obstacle 1 ("center_wall", AABB 4.0x8.0, solid, type=solid) @ (0.0, 0.0)
    - Obstacle 2 ("healing_zone", Circle r=4.0, trigger, type=trigger) @ (0.0, 10.0)
---------------------------------------------------------
```

> **Tip:** The CLI supports compound names (`join Ana Maria`), token resume after a connection drop (`resume`), and `join <name> --token <tok>`.

---

## Step 2 — The 4 Golden Rules of Loci2D Scripting (~3 min)

Look at [`examples/lua-template/`](../../examples/lua-template/):
- `main.lua` — Thin router documenting all 14 engine hooks (`on_init`, `on_tick`, `on_timer_complete`, `on_player_join`, `on_move_intent`, `on_action`, `on_collision`, `on_trigger_enter`, etc.).
- `src/config.lua` — Constants, `set_map_bounds`, static obstacles/triggers, `set_global`, and `start_match()`.
- `src/player.lua` — Lifecycle, replicated properties, damage, healing, scoring, and `end_match()`.
- `src/movement.lua` — Directional (`MoveIntent`) and click-to-move (`MoveToPositionIntent`) validation.
- `src/skills.lua` — Projectiles, AoE (`Loci.get_entities_in_radius`), cooldown timers, collisions, and triggers.

Keep these **4 Golden Rules** in mind when editing any server script:

1. **Authoritative Server + Client Intents:** Clients never set positions or HP directly. They send intents; Lua callbacks validate them and can reject any intent by returning `false, "reason"`.
2. **CommandBuffer + Per-Batch Overlay:** State changes go through `Loci.Commands.*` and are flushed *after* the callback/tick finishes. If multiple hits or kills happen in the same tick/action, keep an in-tick overlay (like `player.begin_batch()` in `src/player.lua`) so you don't read stale pre-flush values.
3. **Deterministic Fixed-Point Math (`Loci.Vector2`):** Use `Loci.Vector2(x, y)` (`:x_float()`, `:y_float()`, `:length()`, `:normalize()`, `:distance_to(other)`) instead of `math.sqrt`. Note that `Loci.Vector2` uses `:x_float()` / `:y_float()` methods (not `.x` / `.y` fields).
4. **Deterministic Iteration (`dpairs`) & String Properties:** Global `pairs` is `nil` in the sandbox because hash-table order is non-deterministic. Always use `dpairs(tbl)` for maps (`ipairs` works for arrays), and pass strings (`tostring(...)`) to `set_property` / `set_global`.

---

## Step 3 — Customize Your Game: Add Ability 3 "Speed Boost" (~5 min)

Let's copy the template into your own arena folder and add a **Speed Boost** (`ability_id = 3`) that doubles a player's speed for 2 seconds (`60` ticks at `30 Hz`), exposes `is_boosting = "true"` to clients, and enforces a 4-second (`120`-tick) cooldown.

```bash
cp -r examples/lua-template my_arena
```

### 3.1. Add Constants in `my_arena/src/config.lua`

Add these constants right after `config.SHOCKWAVE_COOLDOWN_TICKS = 30`:

```lua
-- Ability 3: Speed Boost (temporary move_speed buff + replicated property)
config.ABILITY_BOOST = 3
config.BOOST_SPEED = 1.6
config.BOOST_DURATION_TICKS = 60
config.BOOST_COOLDOWN_TICKS = 120
```

### 3.2. Track Directional Input & Refresh Speed in `my_arena/src/movement.lua`

`Loci.Commands.set_move_speed` updates click-to-move navigation (`moveto`), whereas directional movement (`move`) sets `entity.velocity` explicitly on each `MoveIntent`. To make Speed Boost accelerate **and** decelerate a moving player immediately without cancelling an active `moveto` target (since `set_velocity` clears navigation), replace from `--- Handles MoveIntent` through `return movement` in `my_arena/src/movement.lua` with:

```lua
local last_move_input = {}

--- Handles MoveIntent (continuous directional input).
--- Clamps input magnitude to <= 1.0 so diagonal movement is never faster than cardinal movement.
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = movement.clamp_unit_vector(dir_x, dir_y)
    if dir:length() > 0 then
        last_move_input[entity_id] = dir
    else
        last_move_input[entity_id] = nil
    end

    local speed = Loci.get_move_speed(entity_id) or config.PLAYER_MOVE_SPEED
    local vel = Loci.Vector2(
        dir:x_float() * speed,
        dir:y_float() * speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
    return true
end

--- Handles MoveToPositionIntent (click-to-move / tap-to-move).
--- Rejects targets outside the configured arena bounds.
function movement.apply_nav(entity_id, target_x, target_y)
    if target_x < config.ARENA_MIN.x or target_x > config.ARENA_MAX.x
        or target_y < config.ARENA_MIN.y or target_y > config.ARENA_MAX.y then
        return false, "Target outside arena bounds"
    end

    -- Switch from directional mode to navigation mode so speed buffs do not cancel moveto
    last_move_input[entity_id] = nil
    Loci.Commands.set_navigation_target(entity_id, Loci.Vector2(target_x, target_y))
    return true
end

--- Recalculates active directional velocity with an explicit speed (never re-reads
--- pre-flush CommandBuffer values, and leaves stationary or moveto entities untouched).
function movement.refresh_directional_speed(entity_id, new_speed)
    local dir = last_move_input[entity_id]
    if not dir then
        return
    end
    local vel = Loci.Vector2(
        dir:x_float() * new_speed,
        dir:y_float() * new_speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
end

function movement.cleanup_player(entity_id)
    last_move_input[entity_id] = nil
end

return movement
```

### 3.3. Clear Directional Input on Respawn in `my_arena/src/player.lua`

If a player is eliminated while Speed Boost is active, `player.respawn` resets `entity.velocity` to `(0, 0)`. Without clearing `last_move_input`, expiring the boost timer later would re-apply their pre-death directional velocity. Replace `player.respawn` (from `--- Teleports a player back to their team spawn` through its `end`) with:

```lua
local movement = require("src.movement")

--- Teleports a player back to their team spawn, clears directional input, and restores full HP.
function player.respawn(entity_id)
    local team_num = tonumber(Loci.get_entity_property(entity_id, "team")) or 1
    local spawn = player.get_team_spawn(team_num)

    movement.cleanup_player(entity_id)
    write_hp(entity_id, config.INITIAL_HP)
    Loci.Commands.set_velocity(entity_id, Loci.Vector2(0, 0))
    Loci.Commands.set_position(entity_id, Loci.Vector2(spawn.x, spawn.y))
end
```

### 3.4. Implement Ability 3 & Timer Expiry in `my_arena/src/skills.lua`

1. Replace `skills.handle_timer_complete` and `skills.cleanup_player` so `boost_end:<entity_id>` restores `config.PLAYER_MOVE_SPEED`, refreshes any active directional velocity, and flips `is_boosting` back to `"false"`:

```lua
--- Clears a cooldown or restores base speed when a deterministic tick timer expires.
function skills.handle_timer_complete(timer_id)
    if active_cooldowns[timer_id] then
        active_cooldowns[timer_id] = nil
        return
    end

    if string.sub(timer_id, 1, 10) == "boost_end:" then
        local entity_id = tonumber(string.sub(timer_id, 11))
        if entity_id and Loci.get_entity(entity_id) then
            Loci.Commands.set_move_speed(entity_id, config.PLAYER_MOVE_SPEED)
            movement.refresh_directional_speed(entity_id, config.PLAYER_MOVE_SPEED)
            Loci.Commands.set_property(entity_id, "is_boosting", "false")
            Loci.Log.info(string.format("[Skills] Entity %d Speed Boost ended", entity_id))
        end
    end
end

--- Cleans up any pending cooldowns and movement state for a disconnected player.
function skills.cleanup_player(entity_id)
    movement.cleanup_player(entity_id)
    local prefix = "cd:" .. tostring(entity_id) .. ":"
    for timer_id, _ in dpairs(active_cooldowns) do
        if string.sub(timer_id, 1, #prefix) == prefix then
            active_cooldowns[timer_id] = nil
        end
    end
end
```

2. Replace the end of `skills.cast` (from Shockwave's `Loci.Log.info(...)` through `return false, "Unknown ability"` and `end`) with the block below. Notice that `elseif ability_id == config.ABILITY_BOOST` goes **after Shockwave's `return true` and before the `end` that closes the `if`/`elseif` chain**:

```lua
        Loci.Log.info(string.format("[Skills] Entity %d cast Shockwave (%d targets scanned)", entity_id, #nearby))
        return true
    elseif ability_id == config.ABILITY_BOOST then
        Loci.Commands.set_move_speed(entity_id, config.BOOST_SPEED)
        movement.refresh_directional_speed(entity_id, config.BOOST_SPEED)
        Loci.Commands.set_property(entity_id, "is_boosting", "true")

        Loci.Commands.start_timer("boost_end:" .. tostring(entity_id), config.BOOST_DURATION_TICKS)
        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.BOOST_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d activated Speed Boost!", entity_id))
        return true
    end

    return false, "Unknown ability"
end
```

### 3.5. Run and Test Your Custom Arena

> **Before switching servers (free UDP port `8080`):**
> 1. Exit any open CLI clients with `quit`.
> 2. Stop the Step 1 server: press `Ctrl+C` in Terminal 1 if started with `docker compose up --build` (or run `docker compose stop server` from another terminal), or type `stop` if started with `cargo run`. Wait for it to exit cleanly before launching `my_arena`.

**With Docker:**
```bash
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena
```
And in another terminal:
```bash
docker compose run --rm client
```

**Or with Cargo:**
```bash
cargo run -- --script-path my_arena/main.lua --map my_arena
# In another terminal:
cargo run --bin client
```

In the CLI client, run (using `move 0 0.1` so Alice moves vertically away from the center wall):
```text
join Alice
move 0 0.1
action 3
status
```
The CLI rounds velocities to one decimal place, so you will see `vel=(0.0, 0.2)` (`0.16` internally) and `is_boosting=true`. Wait 2 seconds without sending another `move` and run `status` again — `vel` drops back to `(0.0, 0.1)` (`0.08` internally) and `is_boosting` flips to `false` automatically!

*(In a Love2D client using [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d), `entity.is_boosting` is automatically cast to a Lua `boolean`, so you can draw a trail effect with `if entity.is_boosting then ... end` and trigger sound FX inside `loci.on_action_cast`.)*

---

## Step 4 — Record, Verify & Spectate a Deterministic Replay (~3 min)

Because `loci2d` embeds the entire VFS bundle of `my_arena/` inside the `.loci` header, any machine (x86_64 or ARM64) can verify the match without external scripts.

> **Before recording (free UDP port `8080`):**
> Exit open CLI clients with `quit` and stop the Step 3.5 server by typing `stop` in the server terminal (or pressing `Ctrl+C`) and waiting for `Shutdown complete`.
>
> **Important:** Always pass a distinct `--map` name (e.g. `--map my_arena`, not `default_arena`) so `--verify` loads the embedded VFS payload instead of `scripts/default_arena/main.lua`.

### With Docker
```bash
# 1. Start server with recording enabled
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena --record /replays/my_match.loci

# 2. Play in Terminal 2 with: docker compose run --rm client (try join Alice, move 0 0.1, action 3, quit)
# 3. Type 'stop' in the server terminal to flush and close the .loci file cleanly

# 4. Verify determinism headlessly
docker compose run --rm server --replay /replays/my_match.loci --verify

# 5. Broadcast the replay to spectators (Terminal 1)
docker compose run --rm --use-aliases server \
  --replay /replays/my_match.loci \
  --broadcast 0.0.0.0:8080 \
  --speed 1.0

# 6. Watch live in spectator mode (Terminal 2)
docker compose run --rm client \
  --server server:8080 --spectate
```

### With Local Cargo
```bash
# 1. Record a match
cargo run -- --script-path my_arena/main.lua --map my_arena --record my_match.loci
# Play with 'cargo run --bin client', then type 'stop' in the server terminal

# 2. Verify determinism headlessly
cargo run -- --replay my_match.loci --verify

# 3. Broadcast replay to spectators at 2x speed
cargo run -- --replay my_match.loci --broadcast 127.0.0.1:8080 --speed 2.0
# In another terminal:
cargo run --bin client -- --spectate
```

You should see:
`✅ Replay Verification Passed: ... ticks, ... frames, ... checkpoints verified.`
And in spectator mode you will see live `ActionBroadcast` events (including `ability=3`) and `WorldState` snapshots.

---

## Next Steps

- [Server Lua Scripting API Reference](lua-scripting-api.md) — Complete list of `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*`, and callbacks.
- [Lua Template README](../../examples/lua-template/README.md) — Reference modular template details.
- [Love2D Client Example](../../examples/love2d/README.md) & [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) — Build a graphical client with prediction and interpolation.
- [`Loci2D/loci-arena`](https://github.com/Loci2D/loci-arena) — Full 3v3 Arena game built on `loci2d` + `sdk-love2d`.
