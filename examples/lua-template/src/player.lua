-- src/player.lua
-- Player lifecycle, team assignment, replicated properties, damage, and healing.
--
-- Determinism & CommandBuffer rules demonstrated here:
--   1. Never mutate Rust world state directly; enqueue mutations via Loci.Commands.*.
--   2. Replicated properties (set_property / set_global) must be strings.
--   3. Global pairs() is disabled in the sandbox because Lua hash iteration order
--      is non-deterministic. Always use dpairs() when iterating key-value tables.

local config = require("src.config")

local player = {}

local join_count = 0
local players_in_heal_zone = {}

--- Returns the spawn coordinates for a given team number (1 or 2).
function player.get_team_spawn(team)
    return config.TEAM_SPAWNS[team] or config.TEAM_SPAWNS[1]
end

--- Teleports a player back to their team spawn and restores full HP.
function player.respawn(entity_id)
    local team_num = tonumber(Loci.get_entity_property(entity_id, "team")) or 1
    local spawn = player.get_team_spawn(team_num)

    Loci.Commands.set_property(entity_id, "hp", tostring(config.INITIAL_HP))
    Loci.Commands.set_velocity(entity_id, Loci.Vector2(0, 0))
    Loci.Commands.set_position(entity_id, Loci.Vector2(spawn.x, spawn.y))
end

--- Initializes a newly connected player entity.
--- Returning false, "reason" from on_player_join rejects the connection.
function player.handle_join(entity_id)
    join_count = join_count + 1
    local team = ((join_count - 1) % 2) + 1
    local spawn = player.get_team_spawn(team)

    Loci.Log.info(string.format("[Player] Entity %d joined on Team %d", entity_id, team))

    -- Replicated custom properties (clients read these as auto-casted fields, e.g. entity.hp)
    Loci.Commands.set_property(entity_id, "hp", tostring(config.INITIAL_HP))
    Loci.Commands.set_property(entity_id, "max_hp", tostring(config.INITIAL_HP))
    Loci.Commands.set_property(entity_id, "team", tostring(team))
    Loci.Commands.set_property(entity_id, "kills", "0")
    Loci.Commands.set_property(entity_id, "in_heal_zone", "false")

    -- Configure authoritative physics & collider radius
    Loci.Commands.set_move_speed(entity_id, config.PLAYER_MOVE_SPEED)
    Loci.Commands.set_collider_radius(entity_id, config.PLAYER_RADIUS)
    Loci.Commands.set_position(entity_id, Loci.Vector2(spawn.x, spawn.y))

    return true
end

--- Cleans up Lua-side tracking and removes the entity when a player disconnects or times out.
function player.handle_leave(entity_id)
    Loci.Log.info("[Player] Entity " .. tostring(entity_id) .. " left the match")
    players_in_heal_zone[entity_id] = nil
    Loci.Commands.destroy_entity(entity_id)
end

--- Tracks whether a player is currently inside the healing trigger zone.
function player.set_in_heal_zone(entity_id, inside)
    if Loci.get_entity_type(entity_id) ~= "Player" then
        return
    end
    if inside then
        players_in_heal_zone[entity_id] = true
        Loci.Commands.set_property(entity_id, "in_heal_zone", "true")
    else
        players_in_heal_zone[entity_id] = nil
        Loci.Commands.set_property(entity_id, "in_heal_zone", "false")
    end
end

--- Periodically heals players standing inside the healing trigger zone.
function player.tick_healing(tick)
    if tick == 0 or (tick % config.HEAL_INTERVAL_TICKS) ~= 0 then
        return
    end

    -- Use dpairs() (deterministic sorted iteration) instead of pairs()
    for entity_id, _ in dpairs(players_in_heal_zone) do
        local hp = tonumber(Loci.get_entity_property(entity_id, "hp"))
        if hp and hp < config.INITIAL_HP then
            local new_hp = math.min(config.INITIAL_HP, hp + config.HEAL_ZONE_AMOUNT)
            Loci.Commands.set_property(entity_id, "hp", tostring(new_hp))
        end
    end
end

--- Applies authoritative damage to a Player entity, handling kills, score, and match end.
function player.apply_damage(target_id, amount, attacker_id)
    if Loci.get_entity_type(target_id) ~= "Player" then
        return
    end
    if attacker_id and target_id == attacker_id then
        return
    end

    -- Friendly fire guard: ignore damage from teammates
    local target_team = Loci.get_entity_property(target_id, "team")
    local attacker_team = attacker_id and Loci.get_entity_property(attacker_id, "team") or nil
    if attacker_team and target_team and attacker_team == target_team then
        return
    end

    local current_hp = tonumber(Loci.get_entity_property(target_id, "hp")) or config.INITIAL_HP
    local next_hp = current_hp - amount

    if next_hp > 0 then
        Loci.Commands.set_property(target_id, "hp", tostring(next_hp))
        return
    end

    -- Target eliminated: award kill/score and respawn target
    Loci.Log.info(string.format("[Combat] Entity %d eliminated by %s", target_id, tostring(attacker_id)))

    if attacker_id and Loci.get_entity_type(attacker_id) == "Player" then
        local kills = (tonumber(Loci.get_entity_property(attacker_id, "kills")) or 0) + 1
        Loci.Commands.set_property(attacker_id, "kills", tostring(kills))
    end

    if attacker_team == "1" or attacker_team == "2" then
        local score_key = "score_team_" .. attacker_team
        local new_score = (tonumber(Loci.get_global(score_key)) or 0) + 1
        Loci.Commands.set_global(score_key, tostring(new_score))

        if new_score >= config.WIN_SCORE then
            Loci.Commands.end_match("team_" .. attacker_team)
        end
    end

    player.respawn(target_id)
end

return player
