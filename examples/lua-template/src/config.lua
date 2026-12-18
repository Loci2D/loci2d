-- src/config.lua
-- Central configuration, arena geometry, and match initialization.
--
-- Best practice: keep tunable gameplay constants in one module so designers
-- can adjust balance without touching combat or movement logic.

local config = {}

-- Arena boundaries in world units (clamps all entities via MapBounds).
config.ARENA_MIN = { x = -30, y = -20 }
config.ARENA_MAX = { x = 30, y = 20 }

-- Movement & collider tuning (velocities are in world units per tick; default 30 Hz).
config.PLAYER_MOVE_SPEED = 0.8
config.PLAYER_RADIUS = 1.5
config.INITIAL_HP = 100
config.WIN_SCORE = 3

-- Ability 1: Fireball (linear skillshot projectile)
config.ABILITY_FIREBALL = 1
config.PROJECTILE_SPEED = 2.0
config.PROJECTILE_RADIUS = 0.5
config.PROJECTILE_DAMAGE = 25
config.PROJECTILE_TTL_TICKS = 45
config.FIREBALL_COOLDOWN_TICKS = 15

-- Ability 2: Shockwave (area-of-effect spatial query around caster)
config.ABILITY_SHOCKWAVE = 2
config.SHOCKWAVE_RADIUS = 6.0
config.SHOCKWAVE_DAMAGE = 15
config.SHOCKWAVE_COOLDOWN_TICKS = 30

-- Healing trigger zone tuning
config.HEAL_ZONE_AMOUNT = 5
config.HEAL_INTERVAL_TICKS = 30

-- Team spawn positions
config.TEAM_SPAWNS = {
    [1] = { x = -12, y = 0 },
    [2] = { x = 12, y = 0 },
}

--- Initializes arena bounds, static obstacles, global properties, and match state.
--- Called once from on_init() when the server loads main.lua.
function config.setup()
    Loci.Log.info("[Config] Initializing Loci2D Standard Template Arena...")

    -- 1. Define rectangular arena bounds
    Loci.Commands.set_map_bounds(config.ARENA_MIN, config.ARENA_MAX)

    -- 2. Spawn a solid AABB cover wall in the center of the arena
    Loci.Commands.spawn_static_obstacle({
        blueprint = "center_wall",
        position = { x = 0, y = 0 },
        width = 4,
        height = 8,
        is_solid = true,
        collision_type = "solid",
    })

    -- 3. Spawn a non-solid circular trigger zone for passive healing
    Loci.Commands.spawn_static_obstacle({
        blueprint = "healing_zone",
        position = { x = 0, y = 10 },
        shape = "circle",
        radius = 4.0,
        is_solid = false,
        collision_type = "trigger",
    })

    -- 4. Publish replicated global match properties (always strings)
    Loci.Commands.set_global("server_name", "Loci2D Standard Template Arena")
    Loci.Commands.set_global("score_team_1", "0")
    Loci.Commands.set_global("score_team_2", "0")

    -- 5. Ensure the match lifecycle state is Running
    Loci.Commands.start_match()
end

return config
