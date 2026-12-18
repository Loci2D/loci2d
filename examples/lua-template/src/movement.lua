-- src/movement.lua
-- Validates directional (WASD/joystick) and click-to-move navigation intents.
--
-- Determinism rule: use Loci.Vector2(x, y) fixed-point userdata for vector math
-- (:length(), :normalize(), :distance_to(), :x_float(), :y_float()) rather than
-- floating-point math.sqrt, ensuring identical physics across ARM64 and x86_64.
-- Note: Loci.Vector2 exposes :x_float() / :y_float() methods (not .x / .y fields).

local config = require("src.config")

local movement = {}

-- I16F16 max representable coordinate is ~32767.99998; keeping |x|, |y| <= 16384
-- guarantees Euclidean length <= 23170.5 so length() never saturates before normalize().
local MAX_FIXED_SAFE_COMPONENT = 16384.0

local function prescale_for_fixed_point(x, y)
    -- Reject NaN or +/-inf deterministically
    if x ~= x or y ~= y or math.abs(x) == math.huge or math.abs(y) == math.huge then
        return 0.0, 0.0
    end

    local max_abs = math.max(math.abs(x), math.abs(y))
    while max_abs > MAX_FIXED_SAFE_COMPONENT do
        x = x * 0.5
        y = y * 0.5
        max_abs = max_abs * 0.5
    end
    return x, y
end

--- Clamps an input vector to magnitude <= 1.0 using deterministic fixed-point math.
--- Analog inputs with length <= 1.0 preserve their magnitude; larger vectors are normalized.
function movement.clamp_unit_vector(dir_x, dir_y)
    local sx, sy = prescale_for_fixed_point(dir_x, dir_y)
    local dir = Loci.Vector2(sx, sy)
    if dir:length() > 1.0 then
        dir = dir:normalize()
    end
    return dir
end

--- Normalizes an aim direction vector safely, avoiding I16F16 saturation on extreme values
--- and quantization loss on tiny non-zero inputs. Falls back to (1.0, 0.0) if zero.
function movement.normalize_direction(dir_x, dir_y)
    local sx, sy = prescale_for_fixed_point(dir_x, dir_y)
    local max_abs = math.max(math.abs(sx), math.abs(sy))
    if max_abs == 0.0 then
        return Loci.Vector2(1.0, 0.0)
    end

    while max_abs < 1.0 do
        sx = sx * 2.0
        sy = sy * 2.0
        max_abs = max_abs * 2.0
    end

    local vec = Loci.Vector2(sx, sy)
    if vec:length() > 0 then
        return vec:normalize()
    end
    return Loci.Vector2(1.0, 0.0)
end

--- Handles MoveIntent (continuous directional input).
--- Clamps input magnitude to <= 1.0 so diagonal movement is never faster than cardinal movement.
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = movement.clamp_unit_vector(dir_x, dir_y)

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
