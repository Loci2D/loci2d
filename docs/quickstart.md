# Quickstart: Your First Multiplayer Game in 15 Minutes

> 🌐 *Leia em [Português (Brasil)](quickstart.pt-BR.md)*
>
> 📖 *API Reference: [Server Lua Scripting API](lua-scripting-api.md)*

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

Choose **Option A (Zero-Install Docker)** or **Option B (Local Cargo)**.

### Option A — Zero-Install with Docker (Recommended)

> **Prerequisite:** Docker with Docker Compose (`docker compose`). No Rust or Lua installation required.

**Terminal 1 — Start the server:**
```bash
docker compose up --build
```
The server starts on `0.0.0.0:8080/udp` running [`examples/lua-template/main.lua`](../examples/lua-template/main.lua) (`--map lua_template`).

**Terminal 2 — Connect Player 1 (CLI Client):**
```bash
docker compose run --rm client
```
Try these commands:
```text
join Alice
move 1 0
action 1 1 0
status
```

**Terminal 3 — Connect Player 2 (CLI Client):**
```bash
docker compose run --rm client
```
Try:
```text
join Bob
action 2
status
```

*(Optional)* If you have [Love2D](https://love2d.org/) and `sdk-love2d` installed on your host, you can also launch `love examples/love2d` and it will connect to `127.0.0.1:8080` alongside the CLI players.

### Option B — Local Cargo (No Docker)

**Terminal 1 — Start the server:**
```bash
cargo run -- --script-path examples/lua-template/main.lua --map lua_template
```

**Terminal 2 & Terminal 3 — Connect two clients:**
```bash
cargo run --bin client
```
*(Or connect over LAN with `cargo run --bin client -- --server <SERVER_IP>:8080`.)*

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

Look at [`examples/lua-template/`](../examples/lua-template/):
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

### 3.2. Read Runtime Move Speed in `my_arena/src/movement.lua`

Update `movement.apply_move` so directional movement reads `Loci.get_move_speed(entity_id)` instead of hardcoding `config.PLAYER_MOVE_SPEED`:

```lua
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = movement.clamp_unit_vector(dir_x, dir_y)
    local speed = Loci.get_move_speed(entity_id) or config.PLAYER_MOVE_SPEED

    local vel = Loci.Vector2(
        dir:x_float() * speed,
        dir:y_float() * speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
    return true
end
```

### 3.3. Implement Ability 3 & Timer Expiry in `my_arena/src/skills.lua`

1. Update `skills.handle_timer_complete(timer_id)` so it handles both cooldowns and `"boost_end:<entity_id>"` timers:

```lua
function skills.handle_timer_complete(timer_id)
    if active_cooldowns[timer_id] then
        active_cooldowns[timer_id] = nil
        return
    end

    if string.sub(timer_id, 1, 10) == "boost_end:" then
        local entity_id = tonumber(string.sub(timer_id, 11))
        if entity_id and Loci.get_entity(entity_id) then
            Loci.Commands.set_move_speed(entity_id, config.PLAYER_MOVE_SPEED)
            Loci.Commands.set_property(entity_id, "is_boosting", "false")
            Loci.Log.info(string.format("[Skills] Entity %d Speed Boost ended", entity_id))
        end
    end
end
```

2. Add the `config.ABILITY_BOOST` branch inside `skills.cast` right before `return false, "Unknown ability"`:

```lua
    elseif ability_id == config.ABILITY_BOOST then
        Loci.Commands.set_move_speed(entity_id, config.BOOST_SPEED)
        Loci.Commands.set_property(entity_id, "is_boosting", "true")

        Loci.Commands.start_timer("boost_end:" .. tostring(entity_id), config.BOOST_DURATION_TICKS)
        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.BOOST_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d activated Speed Boost!", entity_id))
        return true
```

### 3.4. Run and Test Your Custom Arena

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

In the CLI client, run:
```text
join Alice
action 3
move 1 0
status
```
You will see `vel=(1.6, 0.0)` and `is_boosting=true`. Wait 2 seconds and run `status` again — `is_boosting` flips back to `false` automatically!

*(In a Love2D client using [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d), `entity.is_boosting` is automatically cast to a Lua `boolean`, so you can draw a trail effect with `if entity.is_boosting then ... end` and trigger sound FX inside `loci.on_action_cast`.)*

---

## Step 4 — Record, Verify & Spectate a Deterministic Replay (~3 min)

Because `loci2d` embeds the entire VFS bundle of `my_arena/` inside the `.loci` header, any machine (x86_64 or ARM64) can verify the match without external scripts.

> **Important:** Always pass a distinct `--map` name (e.g. `--map my_arena`, not `default_arena`) so `--verify` loads the embedded VFS payload instead of `scripts/default_arena/main.lua`.

### With Docker
```bash
# 1. Start server with recording enabled
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena --record /replays/my_match.loci

# 2. Play in another terminal with: docker compose run --rm client
# 3. Type 'stop' in the server terminal to flush and close the .loci file cleanly

# 4. Verify determinism headlessly
docker compose run --rm server --replay /replays/my_match.loci --verify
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

---

## Next Steps

- [Server Lua Scripting API Reference](lua-scripting-api.md) — Complete list of `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*`, and callbacks.
- [Lua Template README](../examples/lua-template/README.md) — Reference modular template details.
- [Love2D Client Example](../examples/love2d/README.md) & [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) — Build a graphical client with prediction and interpolation.
- [`Loci2D/loci-arena`](https://github.com/Loci2D/loci-arena) — Full 3v3 Arena game built on `loci2d` + `sdk-love2d`.
