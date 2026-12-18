-- src/movement.lua
-- Validates directional (WASD/joystick) and click-to-move navigation intents.
--
-- Determinism rule: use Loci.Vector2(x, y) fixed-point userdata for vector math
-- (:length(), :normalize(), :distance_to(), :x_float(), :y_float()) rather than
-- floating-point math.sqrt, ensuring identical physics across ARM64 and x86_64.
-- Note: Loci.Vector2 exposes :x_float() / :y_float() methods (not .x / .y fields).

local config = require("src.config")

local movement = {}

--- Handles MoveIntent (continuous directional input).
--- Clamps input magnitude to <= 1.0 so diagonal movement is never faster than cardinal movement.
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = Loci.Vector2(dir_x, dir_y)
    if dir:length() > 1.0 then
        dir = dir:normalize()
    end

    local vel = Loci.Vector2(
        dir:x_float() * config.PLAYER_MOVE_SPEED,
        dir:y_float() * config.PLAYER_MOVE_SPEED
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

    Loci.Commands.set_navigation_target(entity_id, Loci.Vector2(target_x, target_y))
    return true
end

return movement
