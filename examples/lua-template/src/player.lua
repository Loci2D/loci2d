-- src/player.lua
-- Player lifecycle, team assignment, replicated properties, damage, and healing.
--
-- Determinism & CommandBuffer rules demonstrated here:
--   1. Never mutate Rust world state directly; enqueue mutations via Loci.Commands.*.
--   2. Replicated properties (set_property / set_global) must be strings.
--   3. Global pairs() is disabled in the sandbox because Lua hash iteration order
--      is non-deterministic. Always use dpairs() when iterating key-value tables.
--   4. Because CommandBuffer writes are flushed after a callback/tick finishes,
--      this module maintains a per-batch overlay (reset via player.begin_batch())
--      so simultaneous hits, heals, kills, and score updates in the same tick/action
--      read the accumulated values rather than stale pre-flush snapshots.

local config = require("src.config")

local player = {}

local join_count = 0
local players_in_heal_zone = {}

-- Per-CommandBuffer batch overlay state
local pending_hp = {}
local pending_kills = {}
local pending_scores = {}
local eliminated_in_batch = {}
local match_ended_in_batch = false

--- Resets per-batch overlay state at the start of a tick or multi-target action.
function player.begin_batch()
    pending_hp = {}
    pending_kills = {}
    pending_scores = {}
    eliminated_in_batch = {}
    match_ended_in_batch = false
end

local function read_hp(entity_id)
    if pending_hp[entity_id] ~= nil then
        return pending_hp[entity_id]
    end
    return tonumber(Loci.get_entity_property(entity_id, "hp"))
end

local function write_hp(entity_id, value)
    pending_hp[entity_id] = value
    Loci.Commands.set_property(entity_id, "hp", tostring(value))
end

local function read_kills(entity_id)
    if pending_kills[entity_id] ~= nil then
        return pending_kills[entity_id]
    end
    return tonumber(Loci.get_entity_property(entity_id, "kills")) or 0
end

local function write_kills(entity_id, value)
    pending_kills[entity_id] = value
    Loci.Commands.set_property(entity_id, "kills", tostring(value))
end

local function read_score(score_key)
    if pending_scores[score_key] ~= nil then
        return pending_scores[score_key]
    end
    return tonumber(Loci.get_global(score_key)) or 0
end

local function write_score(score_key, value)
    pending_scores[score_key] = value
    Loci.Commands.set_global(score_key, tostring(value))
end

--- Returns the spawn coordinates for a given team number (1 or 2).
function player.get_team_spawn(team)
    return config.TEAM_SPAWNS[team] or config.TEAM_SPAWNS[1]
end

--- Teleports a player back to their team spawn and restores full HP.
function player.respawn(entity_id)
    local team_num = tonumber(Loci.get_entity_property(entity_id, "team")) or 1
    local spawn = player.get_team_spawn(team_num)

    write_hp(entity_id, config.INITIAL_HP)
    Loci.Commands.set_velocity(entity_id, Loci.Vector2(0, 0))
    Loci.Commands.set_position(entity_id, Loci.Vector2(spawn.x, spawn.y))
end

--- Initializes a newly connected player entity.
--- Returning false, "reason" from on_player_join rejects the connection.
function player.handle_join(entity_id)
    join_count = join_count + 1
    local team = ((join_count - 1) % 2) + 1
    local spawn = player.get_team_spawn(team)

    pending_hp[entity_id] = nil
    pending_kills[entity_id] = nil
    eliminated_in_batch[entity_id] = nil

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
    pending_hp[entity_id] = nil
    pending_kills[entity_id] = nil
    eliminated_in_batch[entity_id] = nil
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
--- Runs in on_tick before collision resolution so same-tick damage applies on top of healing.
function player.tick_healing(tick)
    if tick == 0 or (tick % config.HEAL_INTERVAL_TICKS) ~= 0 then
        return
    end

    -- Use dpairs() (deterministic sorted iteration) instead of pairs()
    for entity_id, _ in dpairs(players_in_heal_zone) do
        local hp = read_hp(entity_id)
        if hp and hp < config.INITIAL_HP then
            local new_hp = math.min(config.INITIAL_HP, hp + config.HEAL_ZONE_AMOUNT)
            write_hp(entity_id, new_hp)
        end
    end
end

--- Applies authoritative damage to a Player entity, handling kills, score, and match end.
--- attacker_team_override preserves team identity even if the attacker entity disconnected mid-flight.
function player.apply_damage(target_id, amount, attacker_id, attacker_team_override)
    if match_ended_in_batch then
        return
    end
    if Loci.get_entity_type(target_id) ~= "Player" then
        return
    end
    if eliminated_in_batch[target_id] then
        return
    end
    if attacker_id and target_id == attacker_id then
        return
    end

    -- Friendly fire guard: ignore damage from teammates (even after attacker disconnect)
    local target_team = Loci.get_entity_property(target_id, "team")
    local attacker_team = attacker_team_override
    if not attacker_team or attacker_team == "" then
        attacker_team = attacker_id and Loci.get_entity_property(attacker_id, "team") or nil
    end
    if attacker_team and attacker_team ~= "" and target_team and attacker_team == target_team then
        return
    end

    local current_hp = read_hp(target_id) or config.INITIAL_HP
    local next_hp = current_hp - amount

    if next_hp > 0 then
        write_hp(target_id, next_hp)
        return
    end

    -- Target eliminated (guarded against duplicate kills in the same tick/batch)
    eliminated_in_batch[target_id] = true
    Loci.Log.info(string.format("[Combat] Entity %d eliminated by %s", target_id, tostring(attacker_id)))

    if attacker_id and Loci.get_entity_type(attacker_id) == "Player" then
        local kills = read_kills(attacker_id) + 1
        write_kills(attacker_id, kills)
    end

    if attacker_team == "1" or attacker_team == "2" then
        local score_key = "score_team_" .. attacker_team
        local new_score = read_score(score_key) + 1
        write_score(score_key, new_score)

        if new_score >= config.WIN_SCORE and not match_ended_in_batch then
            match_ended_in_batch = true
            Loci.Commands.end_match("team_" .. attacker_team)
        end
    end

    player.respawn(target_id)
end

return player
