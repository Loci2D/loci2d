# Loci2D Server Lua Scripting API Reference

> 🌐 *Leia em [Português (Brasil)](lua-scripting-api.pt-BR.md)*
>
> 🚀 *New to Loci2D? Start with the [15-Minute Quickstart Tutorial](quickstart.md).*

Authoritative game rules in `loci2d` run inside a **sandboxed, deterministic Lua 5.4 VM** (`mlua`) embedded in each `Instance`. Scripts never mutate Rust world state directly; instead, they read canonical snapshots via `Loci.*` and enqueue deferred mutations via `Loci.Commands.*`.

---

## 1. Execution Model, Sandbox & Determinism

- **CommandBuffer Pattern ([ADR-0014](../adr/en/0014-embedded-lua-scripting-and-command-buffer.md)):** Every `Loci.Commands.*` call pushes a command onto a per-callback `CommandBuffer`. Commands are flushed and applied sequentially at deterministic phase boundaries after the Lua callback returns.
- **Sandboxed Standard Libraries:** Only `table`, `string`, and `math` are loaded. `io`, `os`, `package` (host filesystem), and `debug` are excluded.
- **Deterministic Iteration (`dpairs`):** Global `pairs` is disabled (`nil`) because Lua hash-table iteration order is non-deterministic. Use `dpairs(tbl)` to iterate over table keys in deterministic sorted order (`ipairs` remains available for 1-based arrays).
- **Deterministic PRNG:** `math.random([min, [max]])` is overridden with a seeded Knuth 64-bit LCG PRNG initialized from `--seed` (default `42`).
- **Instruction Limit (DoS Guard):** Each callback invocation is capped at `100,000` Lua instructions.
- **Multi-File VFS (`require`):** When `--scripts-dir` / `--map` points to a directory with `main.lua`, all `.lua` files in that directory are bundled into a JSON Virtual Filesystem (up to 256 files / 10 MB) and embedded in `.loci` replays. Use `require("modules.combat")` to load `modules/combat.lua` (circular requires are rejected).

---

## 2. Core Types & Logging

### `Loci.Vector2(x, y)`
Constructs a deterministic fixed-point 2D vector (`I16F16`, range `-32,768` to `+32,767.99998`).

Any API function expecting a vector accepts **either** a `Loci.Vector2` userdata or a plain Lua table `{ x = number, y = number }`.

| Method / Operator | Returns | Description |
|---|---|---|
| `v:x_float()` | `number` | X component converted to `f64` |
| `v:y_float()` | `number` | Y component converted to `f64` |
| `v:distance_to(other)` | `number` | Deterministic Euclidean distance to `other` (`Vector2`) |
| `v:length()` | `number` | Deterministic Euclidean length |
| `v:normalize()` | `Vector2` | Normalized unit `Vector2` (or `(0, 0)` if zero-length) |
| `v1 + v2` / `v1 - v2` | `Vector2` | Fixed-point vector addition / subtraction |

### `Loci.Log`
Structured server logging routed through the engine's `LOCI_LOG` / `--log-level` filter (`[Lua]` subsystem):
- `Loci.Log.info(msg)`
- `Loci.Log.warn(msg)`
- `Loci.Log.error(msg)`

---

## 3. Read Queries (`Loci.*`)

Read functions inspect the canonical `Instance` state **before** queued `CommandBuffer` mutations are flushed.

### Entities
| Function | Returns | Description |
|---|---|---|
| `Loci.get_entity(id)` | `table \| nil` | Full entity snapshot table (see fields below) |
| `Loci.get_entity_by_name(name)` | `number \| nil` | First entity ID matching `name` |
| `Loci.get_entity_name(id)` | `string \| nil` | Entity `name` / blueprint |
| `Loci.get_entity_type(id)` | `string \| nil` | `"Player"`, `"NPC"`, `"Prop"`, or `"Projectile"` |
| `Loci.get_entity_position(id)` | `Vector2 \| nil` | Current world position (`Loci.Vector2` userdata) |
| `Loci.get_velocity(id)` | `{ x = number, y = number } \| nil` | Current velocity vector |
| `Loci.get_move_speed(id)` | `number \| nil` | Navigation `move_speed` (if `NavigationComponent` is present) |
| `Loci.get_entity_radius(id)` | `number \| nil` | Circle collider radius (or `nil` if no circle collider) |
| `Loci.get_entity_property(id, key)` | `string \| nil` | Custom property value (all entity properties are stored as strings) |
| `Loci.get_entities_in_radius(pos, radius, [include_collider_radius])` | `number[]` | Array of entity IDs within `radius` of `pos` (`radius >= 0`, finite). When `include_collider_radius == true`, tests against each entity's collider edge instead of its center. |

**`Loci.get_entity(id)` Table Fields:**
`id` (`number`), `name` (`string`), `blueprint` (`string`), `entity_type` (`"Player" | "NPC" | "Prop" | "Projectile"`), `position` (`Vector2`), `velocity` (`{ x, y }`), `is_sensor` (`boolean`), `radius` (`number`, present if entity has a circle collider), `lifetime_ticks` (`number`, present if TTL is active), `properties` (`table<string, string>`).

### Globals & Static Obstacles
| Function | Returns | Description |
|---|---|---|
| `Loci.get_global(key)` | `string \| nil` | Global match property value |
| `Loci.get_obstacle(id)` | `table \| nil` | Full obstacle snapshot (`id`, `blueprint`, `is_solid`, `collision_type`, `position`, `shape`, `width`/`height` for `"aabb"` or `radius` for `"circle"`, `properties`) |
| `Loci.get_obstacle_position(id)` | `Vector2 \| nil` | Center position of static obstacle |
| `Loci.get_obstacle_property(id, key)` | `string \| nil` | Custom obstacle property value |
| `Loci.get_obstacles_by_blueprint(blueprint)` | `number[]` | Array of obstacle IDs matching `blueprint` |

---

## 4. Authoritative Commands (`Loci.Commands.*`)

### Entities & Projectiles
| Function | Returns | Description |
|---|---|---|
| `Loci.Commands.spawn_entity(opts)` | `number` (`entity_id`) | Pre-allocates and returns the new `entity_id` immediately so you can chain commands in the same tick. Required: `blueprint` (non-empty `string`), `position` (`Vector2` or `{x, y}`). Optional: `entity_type` (`"Player" \| "NPC" \| "Enemy" \| "Prop" \| "Projectile"`, default `"Prop"`), `velocity`, `move_speed` (default `1.0`), `radius` (finite `> 0`, default `2.0`), `is_sensor` (defaults `true` for `"Projectile"`, `false` otherwise), `lifetime_ticks` (`> 0`), `collision_layer` (`u16`), `collision_mask` (`u16`), `properties` (`table` of string/number/boolean values). |
| `Loci.Commands.destroy_entity(id)` | `nil` | Despawns the entity and cleans up its session mapping if applicable |
| `Loci.Commands.set_position(id, pos)` | `nil` | Teleports entity to `pos` (clamped to `MapBounds`) |
| `Loci.Commands.set_velocity(id, vel)` | `nil` | Sets linear velocity vector (`vel`) |
| `Loci.Commands.set_navigation_target(id, target)` | `nil` | Sets click-to-move destination target |
| `Loci.Commands.set_move_speed(id, speed)` | `nil` | Updates `NavigationComponent.move_speed` |
| `Loci.Commands.set_collider_radius(id, radius)` | `nil` | Updates a circle collider's radius at runtime (`radius` finite, `> 0`, `<= 32767.99998`); clamps entity to `MapBounds` and replicates via `WorldState` snapshots |
| `Loci.Commands.set_property(id, key, value)` | `nil` | Sets a replicated string property on `entity.properties` (`value` is `string`) |
| `Loci.Commands.set_collision_filter(id, layer, mask)` | `nil` | Sets 16-bit collision `layer` and `mask` bitmasks |
| `Loci.Commands.set_sensor(id, is_sensor)` | `nil` | Toggles non-pushback sensor collision mode (`boolean`) |
| `Loci.Commands.set_lifetime(id, ticks)` | `nil` | Sets remaining TTL in ticks (`> 0`), or pass `nil` / `<= 0` to clear auto-despawn |

### Match Lifecycle, Globals & Timers
| Function | Returns | Description |
|---|---|---|
| `Loci.Commands.set_global(key, value)` | `nil` | Sets a replicated global match property (`string`, `string`) |
| `Loci.Commands.send_event(event_name, data)` | `nil` | Emits an engine event |
| `Loci.Commands.start_match()` | `nil` | Transitions `MatchState` to `Running` |
| `Loci.Commands.pause_match()` | `nil` | Transitions `MatchState` to `Paused` |
| `Loci.Commands.end_match(winner_data)` | `nil` | Transitions `MatchState` to `Ended` with `winner_data` (`string`) |
| `Loci.Commands.start_timer(timer_id, delay_ticks)` | `nil` | Starts a deterministic tick timer (`delay_ticks > 0`); overwrites any active timer with the same `timer_id` |

### Map Bounds & Static Obstacles
| Function | Returns | Description |
|---|---|---|
| `Loci.Commands.spawn_static_obstacle(opts)` | `number` (`obstacle_id`) | Pre-allocates and returns `obstacle_id`. **AABB:** `position` + `width` + `height` (both `> 0`), or `min` + `max` (`min < max`). **Circle:** `position` + `radius` (`> 0`, `shape = "circle"` or inferred when `radius` is set without `width`/`height`). Optional: `blueprint`, `collision_type` (`"solid" \| "destructible" \| "trigger"`), `is_solid` (`boolean`), `layer` (`u16`), `mask` (`u16`), `properties`. |
| `Loci.Commands.destroy_static_obstacle(obstacle_id)` | `nil` | Removes a static obstacle or trigger zone |
| `Loci.Commands.set_obstacle_property(obstacle_id, key, value)` | `nil` | Sets a replicated string property on the obstacle |
| `Loci.Commands.set_map_bounds(min_pos, max_pos)` | `nil` | Sets rectangular arena `MapBounds` (`min.x <= max.x` and `min.y <= max.y`) |

---

## 5. Physics Queries & Collision Layers (`Loci.Physics.*`)

### `Loci.Physics.raycast(origin, direction, max_distance)`
Casts a deterministic fixed-point ray against **solid `StaticObstacle` colliders only** (does not test dynamic entities). `direction` is normalized internally by the engine.

Returns `nil` on miss, or a hit table:
- `fraction` (`number`): Normalized hit distance along `[0, max_distance]`
- `obstacle_id` (`number`): Hit obstacle ID
- `point_x`, `point_y` (`number`): World-space hit coordinates
- `normal_x`, `normal_y` (`number`): Outward surface normal

### `Loci.Physics.get_obstacles_in_radius(pos, radius)`
Returns an array of `obstacle_id` values intersecting a circle of `radius` (`>= 0`, finite) centered at `pos`.

### `Loci.Physics.Layer`
16-bit bitmask constants for `collision_layer` / `collision_mask`:

| Constant | Value |
|---|---|
| `Loci.Physics.Layer.NONE` | `0` |
| `Loci.Physics.Layer.SOLID_WALL` | `1` (`1 << 0`) |
| `Loci.Physics.Layer.PLAYER` | `2` (`1 << 1`) |
| `Loci.Physics.Layer.TRIGGER_ZONE` | `4` (`1 << 2`) |
| `Loci.Physics.Layer.PROJECTILE` | `8` (`1 << 3`) |

Default filters:
- **Player / NPC / Prop:** `layer = PLAYER`, `mask = SOLID_WALL | PLAYER | TRIGGER_ZONE | PROJECTILE`
- **Projectile:** `layer = PROJECTILE`, `mask = SOLID_WALL | PLAYER`
- **Solid Wall:** `layer = SOLID_WALL`, `mask = PLAYER | PROJECTILE`
- **Trigger Zone:** `layer = TRIGGER_ZONE`, `mask = PLAYER`

---

## 6. Lifecycle & Intent Callbacks

Define these global functions in `main.lua` (all are optional).

### Match & Timers
- `on_init()` — Called once when the script is loaded into the `Instance`.
- `on_tick(tick)` — Called once per running simulation tick (`tick` starts at `0`).
- `on_timer_complete(timer_id)` — Called when a timer started with `Loci.Commands.start_timer` expires.

### Players & Client Intents
The four **rejectable** callbacks below can reject an intent by returning `false, "reason"` (which sends a `ServerResponse` with `"rejected: <reason>"` and the originating `sequence_id` back to the client):
- `on_player_join(entity_id)` *(rejectable)* — Called when a new player entity joins (not re-invoked on token-based Session Resume).
- `on_player_leave(entity_id)` — Called when a player disconnects or times out after the grace period (return value ignored).
- `on_move_intent(entity_id, dir_x, dir_y)` *(rejectable)* — Called when a `MoveIntent` arrives.
- `on_nav_intent(entity_id, target_x, target_y)` *(rejectable)* — Called when a `MoveToPositionIntent` arrives.
- `on_action(entity_id, ability_id, dir_x, dir_y)` *(rejectable)* — Called when an `ActionIntent` arrives.

### Collisions & Trigger Zones
- `on_collision(entity_a, entity_b)` — Dynamic entity-vs-entity collision (`entity_a < entity_b`). Rigid entities receive 50/50 pushback; pairs involving `is_sensor == true` skip pushback.
- `on_static_collision(entity_id, obstacle_id, normal_x, normal_y)` — Solid `StaticObstacle` impact with outward contact normal `(normal_x, normal_y)`.
- `on_boundary_collision(entity_id, normal_x, normal_y)` — `MapBounds` perimeter impact with inward contact normal `(normal_x, normal_y)`.
- `on_trigger_enter(entity_id, trigger_id)` — Entity entered a non-solid trigger obstacle.
- `on_trigger_stay(entity_id, trigger_id)` — Entity remains inside a non-solid trigger obstacle.
- `on_trigger_exit(entity_id, trigger_id)` — Entity exited a non-solid trigger obstacle.

---

## 7. Minimal Arena Example (`main.lua`)

```lua
function on_init()
    Loci.Commands.set_map_bounds({ x = -20, y = -20 }, { x = 20, y = 20 })
    Loci.Commands.spawn_static_obstacle({
        blueprint = "pillar",
        position = { x = 0, y = 0 },
        shape = "circle",
        radius = 2.5,
        is_solid = true,
    })
end

function on_player_join(entity_id)
    Loci.Commands.set_property(entity_id, "hp", "100")
    Loci.Commands.set_move_speed(entity_id, 6.0)
end

function on_move_intent(entity_id, dir_x, dir_y)
    Loci.Commands.set_velocity(entity_id, { x = dir_x * 6, y = dir_y * 6 })
end

function on_action(entity_id, ability_id, dir_x, dir_y)
    if ability_id ~= 1 then
        return false, "Unknown ability"
    end
    local pos = Loci.get_entity_position(entity_id)
    if not pos then return end

    Loci.Commands.spawn_entity({
        blueprint = "fireball",
        entity_type = "Projectile",
        position = { x = pos:x_float() + dir_x * 2.5, y = pos:y_float() + dir_y * 2.5 },
        velocity = { x = dir_x * 1.5, y = dir_y * 1.5 },
        radius = 0.5,
        lifetime_ticks = 45,
        properties = { owner = tostring(entity_id) },
    })
end

function on_static_collision(entity_id, obstacle_id, nx, ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

function on_collision(entity_a, entity_b)
    if Loci.get_entity_type(entity_a) == "Projectile" then
        Loci.Commands.destroy_entity(entity_a)
    elseif Loci.get_entity_type(entity_b) == "Projectile" then
        Loci.Commands.destroy_entity(entity_b)
    end
end
```
