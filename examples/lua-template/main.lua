-- main.lua
-- Loci2D Standard Modular Game Template (Entry Point / Callback Router)
--
-- Architecture:
--   When loci2d loads this file (--script-path examples/lua-template/main.lua),
--   it bundles all .lua files in this directory into a deterministic Virtual
--   Filesystem (VFS) so require("src.*") works without host filesystem access
--   and replays (.loci) remain 100% self-contained.
--
-- Golden Rules:
--   1. Keep main.lua as a thin router; put game logic in src/*.lua modules.
--   2. Mutate world state ONLY through Loci.Commands.* (CommandBuffer).
--   3. Use Loci.Vector2(...) for deterministic fixed-point math (:x_float(), :y_float()).
--   4. Use dpairs(tbl) instead of pairs(tbl) for deterministic table iteration.

local config = require("src.config")
local player = require("src.player")
local movement = require("src.movement")
local skills = require("src.skills")

-- ==========================================
-- Match & Simulation Lifecycle
-- ==========================================

--- Called once when the script is loaded into the server Instance.
function on_init()
    config.setup()
end

--- Called once per running simulation tick (tick starts at 0).
function on_tick(tick)
    -- Reset per-tick CommandBuffer overlay before healing and collision callbacks run
    player.begin_batch()
    player.tick_healing(tick)
end

--- Called when a deterministic timer started with Loci.Commands.start_timer expires.
function on_timer_complete(timer_id)
    skills.handle_timer_complete(timer_id)
end

-- ==========================================
-- Player Sessions & Client Intents
-- ==========================================

--- Called when a new player joins (not re-invoked on token-based Session Resume).
--- Return false, "reason" to reject the join.
function on_player_join(entity_id)
    return player.handle_join(entity_id)
end

--- Called when a player disconnects or times out after the session grace period.
function on_player_leave(entity_id)
    skills.cleanup_player(entity_id)
    player.handle_leave(entity_id)
end

--- Called when a MoveIntent (directional input) arrives from a client.
--- Return false, "reason" to reject the intent.
function on_move_intent(entity_id, dir_x, dir_y)
    return movement.apply_move(entity_id, dir_x, dir_y)
end

--- Called when a MoveToPositionIntent (click/tap-to-move) arrives from a client.
--- Return false, "reason" to reject the intent.
function on_nav_intent(entity_id, target_x, target_y)
    return movement.apply_nav(entity_id, target_x, target_y)
end

--- Called when an ActionIntent (ability cast + aim direction) arrives from a client.
--- Return false, "reason" to reject the intent.
function on_action(entity_id, ability_id, dir_x, dir_y)
    return skills.cast(entity_id, ability_id, dir_x, dir_y)
end

-- ==========================================
-- Collisions & Trigger Zones
-- ==========================================

--- Called when two dynamic entities collide (entity_a < entity_b).
function on_collision(entity_a, entity_b)
    skills.handle_collision(entity_a, entity_b)
end

--- Called when a dynamic entity collides with a solid static obstacle.
function on_static_collision(entity_id, obstacle_id, normal_x, normal_y)
    skills.handle_static_collision(entity_id, obstacle_id, normal_x, normal_y)
end

--- Called when a dynamic entity touches the MapBounds perimeter.
function on_boundary_collision(entity_id, normal_x, normal_y)
    skills.handle_boundary_collision(entity_id, normal_x, normal_y)
end

--- Called when an entity enters a non-solid trigger obstacle.
function on_trigger_enter(entity_id, trigger_id)
    skills.handle_trigger_enter(entity_id, trigger_id)
end

--- Called each tick while an entity remains inside a non-solid trigger obstacle.
function on_trigger_stay(entity_id, trigger_id)
    skills.handle_trigger_stay(entity_id, trigger_id)
end

--- Called when an entity exits a non-solid trigger obstacle.
function on_trigger_exit(entity_id, trigger_id)
    skills.handle_trigger_exit(entity_id, trigger_id)
end
