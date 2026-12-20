-- src/skills.lua
-- Ability casting, deterministic cooldown timers, projectile collisions, and trigger zones.
--
-- Features demonstrated:
--   - Dynamic entity spawning (Loci.Commands.spawn_entity with velocity & lifetime_ticks)
--   - Spatial queries (Loci.get_entities_in_radius)
--   - Deterministic tick timers (Loci.Commands.start_timer + on_timer_complete)
--   - Collision & trigger callbacks (on_collision, on_static_collision, on_trigger_*)

local config = require("src.config")
local movement = require("src.movement")
local player = require("src.player")

local skills = {}

local active_cooldowns = {}

local function cooldown_key(entity_id, ability_id)
    return "cd:" .. tostring(entity_id) .. ":" .. tostring(ability_id)
end

--- Clears a cooldown when its deterministic tick timer expires.
function skills.handle_timer_complete(timer_id)
    if active_cooldowns[timer_id] then
        active_cooldowns[timer_id] = nil
    end
end

--- Cleans up any pending cooldown entries for a disconnected player.
function skills.cleanup_player(entity_id)
    local prefix = "cd:" .. tostring(entity_id) .. ":"
    for timer_id, _ in dpairs(active_cooldowns) do
        if string.sub(timer_id, 1, #prefix) == prefix then
            active_cooldowns[timer_id] = nil
        end
    end
end

--- Casts an ability requested via ActionIntent.
--- Returns false, "reason" to reject the intent (sent back to the client in ServerResponse).
function skills.cast(entity_id, ability_id, dir_x, dir_y)
    local cd_key = cooldown_key(entity_id, ability_id)
    if active_cooldowns[cd_key] then
        return false, "Ability on cooldown"
    end

    local caster_pos = Loci.get_entity_position(entity_id)
    if not caster_pos then
        return false, "Caster entity not found"
    end

    if ability_id == config.ABILITY_FIREBALL then
        -- Normalize aim direction safely without I16F16 saturation on extreme inputs
        local aim = movement.normalize_direction(dir_x, dir_y)
        local caster_team = Loci.get_entity_property(entity_id, "team") or ""

        -- Spawn projectile just outside the caster's collider radius
        local offset = config.PLAYER_RADIUS + config.PROJECTILE_RADIUS + 0.5
        local spawn_pos = Loci.Vector2(
            caster_pos:x_float() + aim:x_float() * offset,
            caster_pos:y_float() + aim:y_float() * offset
        )
        local proj_vel = Loci.Vector2(
            aim:x_float() * config.PROJECTILE_SPEED,
            aim:y_float() * config.PROJECTILE_SPEED
        )

        local proj_id = Loci.Commands.spawn_entity({
            blueprint = "fireball",
            entity_type = "Projectile",
            position = spawn_pos,
            velocity = proj_vel,
            radius = config.PROJECTILE_RADIUS,
            is_sensor = true,
            lifetime_ticks = config.PROJECTILE_TTL_TICKS,
            properties = {
                owner = tostring(entity_id),
                owner_team = caster_team,
                damage = tostring(config.PROJECTILE_DAMAGE),
            },
        })

        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.FIREBALL_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d cast Fireball -> projectile %d", entity_id, proj_id))
        return true
    elseif ability_id == config.ABILITY_SHOCKWAVE then
        -- Batch damage/kills/score across all targets hit by this AoE in one CommandBuffer
        player.begin_batch()
        local caster_team = Loci.get_entity_property(entity_id, "team")

        -- Spatial query: find all entities within SHOCKWAVE_RADIUS (edge-to-edge)
        local nearby = Loci.get_entities_in_radius(caster_pos, config.SHOCKWAVE_RADIUS, true)
        for _, target_id in ipairs(nearby) do
            if target_id ~= entity_id then
                player.apply_damage(target_id, config.SHOCKWAVE_DAMAGE, entity_id, caster_team)
            end
        end

        -- Clear overlay now that on_action's CommandBuffer is about to flush
        player.begin_batch()

        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.SHOCKWAVE_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d cast Shockwave (%d targets scanned)", entity_id, #nearby))
        return true
    end

    return false, "Unknown ability"
end

--- Handles dynamic entity-vs-entity collisions (e.g., Projectile hitting Player).
function skills.handle_collision(entity_a, entity_b)
    local type_a = Loci.get_entity_type(entity_a)
    local type_b = Loci.get_entity_type(entity_b)

    local proj_id, other_id = nil, nil
    if type_a == "Projectile" then
        proj_id, other_id = entity_a, entity_b
    elseif type_b == "Projectile" then
        proj_id, other_id = entity_b, entity_a
    else
        return
    end

    if Loci.get_entity_type(other_id) ~= "Player" then
        return
    end

    local owner_str = Loci.get_entity_property(proj_id, "owner")
    if owner_str == tostring(other_id) then
        return
    end

    local damage = tonumber(Loci.get_entity_property(proj_id, "damage")) or config.PROJECTILE_DAMAGE
    local owner_id = tonumber(owner_str)
    local owner_team = Loci.get_entity_property(proj_id, "owner_team")
    player.apply_damage(other_id, damage, owner_id, owner_team)
    Loci.Commands.destroy_entity(proj_id)
end

--- Destroys projectiles when they hit a solid static obstacle.
function skills.handle_static_collision(entity_id, _obstacle_id, _nx, _ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

--- Destroys projectiles when they reach the arena perimeter.
function skills.handle_boundary_collision(entity_id, _nx, _ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

--- Tracks players entering the healing trigger zone.
function skills.handle_trigger_enter(entity_id, trigger_id)
    local obs = Loci.get_obstacle(trigger_id)
    if obs and obs.blueprint == "healing_zone" then
        player.set_in_heal_zone(entity_id, true)
    end
end

--- Optional per-tick hook while an entity remains inside a trigger zone.
function skills.handle_trigger_stay(_entity_id, _trigger_id)
    -- Healing is handled at a fixed interval in player.tick_healing(tick).
end

--- Tracks players leaving the healing trigger zone.
function skills.handle_trigger_exit(entity_id, trigger_id)
    local obs = Loci.get_obstacle(trigger_id)
    if obs and obs.blueprint == "healing_zone" then
        player.set_in_heal_zone(entity_id, false)
    end
end

return skills
