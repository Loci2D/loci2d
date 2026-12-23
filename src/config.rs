use crate::game_loop::tick::DEFAULT_MAX_PACKETS_PER_TICK;
use crate::network::edge::{
    DEFAULT_ROOM_QUEUE_CAPACITY, MAX_ROOM_QUEUE_CAPACITY, PROVISIONAL_MAX_TRACKED_IPS, PROVISIONAL_RATE_LIMIT_BURST,
    PROVISIONAL_RATE_LIMIT_PPS,
};

pub const DEFAULT_SESSION_GRACE_PERIOD_SECS: u64 = 30;
/// Administrative initial room cap (not a per-host capacity guarantee; ADR-0023 §1).
pub const DEFAULT_MAX_ROOMS: usize = 16;
/// Engine-agnostic default player cap per room (ADR-0016, ADR-0023 §3).
pub const DEFAULT_MAX_PLAYERS_PER_ROOM: usize = 16;
pub const DEFAULT_REPLAYS_DIR: &str = "./replays";

fn parse_env_bool(key: &str) -> bool {
    std::env::var(key).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Configuration loaded once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub tick_rate: u32,
    pub client_timeout_secs: u64,
    pub grace_period_secs: u64,
    pub max_spectators: usize,
    pub scripts_dir: String,
    pub script_path: Option<String>,
    // Phase 7 Step 2 administrative bounds (ADR-0023 §§1, 3)
    pub multi_room: bool,
    pub playtest_mode: bool,
    pub max_rooms: usize,
    pub max_players_per_room: usize,
    pub room_queue_capacity: usize,
    pub max_packets_per_tick: usize,
    pub replays_dir: Option<String>,
    // Provisional per-IP edge rate limits — require empirical NAT sizing on target host (§7B)
    pub rate_limit_pps: u32,
    pub rate_limit_burst: u32,
    pub max_tracked_ips: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_string(),
            tick_rate: 30,
            client_timeout_secs: 10,
            grace_period_secs: DEFAULT_SESSION_GRACE_PERIOD_SECS,
            max_spectators: 128,
            scripts_dir: "scripts".to_string(),
            script_path: None,
            multi_room: false,
            playtest_mode: false,
            max_rooms: DEFAULT_MAX_ROOMS,
            max_players_per_room: DEFAULT_MAX_PLAYERS_PER_ROOM,
            room_queue_capacity: DEFAULT_ROOM_QUEUE_CAPACITY,
            max_packets_per_tick: DEFAULT_MAX_PACKETS_PER_TICK,
            replays_dir: None,
            rate_limit_pps: PROVISIONAL_RATE_LIMIT_PPS,
            rate_limit_burst: PROVISIONAL_RATE_LIMIT_BURST,
            max_tracked_ips: PROVISIONAL_MAX_TRACKED_IPS,
        }
    }
}

impl ServerConfig {
    /// Normalizes coupled profile flags so CLI and env vars are strictly equivalent (R-04):
    /// `--playtest` / `PLAYTEST_MODE=1` always implies multi-room mode.
    pub fn normalize_modes(&mut self) {
        if self.playtest_mode {
            self.multi_room = true;
        }
    }

    pub fn from_env() -> Self {
        // dotenvy::dotenv() is a no-op if .env does not exist — safe in production
        let _ = dotenvy::dotenv();
        let d = Self::default();

        let mut cfg = Self {
            bind_addr: std::env::var("BIND_ADDR").unwrap_or(d.bind_addr),
            tick_rate: std::env::var("TICK_RATE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.tick_rate),
            client_timeout_secs: std::env::var("CLIENT_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.client_timeout_secs),
            grace_period_secs: std::env::var("SESSION_GRACE_PERIOD_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.grace_period_secs),
            max_spectators: std::env::var("MAX_SPECTATORS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_spectators),
            scripts_dir: std::env::var("SCRIPTS_DIR").unwrap_or(d.scripts_dir),
            script_path: std::env::var("SCRIPT_PATH")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            multi_room: parse_env_bool("MULTI_ROOM"),
            playtest_mode: parse_env_bool("PLAYTEST_MODE"),
            max_rooms: std::env::var("MAX_ROOMS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_rooms),
            max_players_per_room: std::env::var("MAX_PLAYERS_PER_ROOM")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_players_per_room),
            room_queue_capacity: std::env::var("ROOM_QUEUE_CAPACITY")
                .ok()
                .map(|v| v.parse().unwrap_or(0))
                .unwrap_or(d.room_queue_capacity),
            max_packets_per_tick: std::env::var("MAX_PACKETS_PER_TICK")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_packets_per_tick),
            replays_dir: std::env::var("REPLAYS_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            rate_limit_pps: std::env::var("RATE_LIMIT_PPS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.rate_limit_pps),
            rate_limit_burst: std::env::var("RATE_LIMIT_BURST")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.rate_limit_burst),
            max_tracked_ips: std::env::var("MAX_TRACKED_IPS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_tracked_ips),
        };
        cfg.normalize_modes();
        cfg
    }

    /// Validates all positive server limits before socket bind or room reservation (shared #83 rule).
    pub fn validate_live(&self) -> Result<(), String> {
        if self.tick_rate == 0 {
            return Err("TICK_RATE / --tick-rate must be at least 1 Hz".to_string());
        }
        if self.max_rooms == 0 {
            return Err("MAX_ROOMS / --max-rooms must be at least 1".to_string());
        }
        if self.max_players_per_room == 0 {
            return Err("MAX_PLAYERS_PER_ROOM / --max-players must be at least 1".to_string());
        }
        if !(1..=MAX_ROOM_QUEUE_CAPACITY).contains(&self.room_queue_capacity) {
            return Err(format!("ROOM_QUEUE_CAPACITY / --room-queue-capacity must be in 1..={MAX_ROOM_QUEUE_CAPACITY}"));
        }
        if self.max_packets_per_tick == 0 {
            return Err("MAX_PACKETS_PER_TICK / --max-packets-per-tick must be at least 1".to_string());
        }
        if self.rate_limit_pps == 0 {
            return Err("RATE_LIMIT_PPS / --rate-limit-pps must be at least 1".to_string());
        }
        if self.rate_limit_burst == 0 {
            return Err("RATE_LIMIT_BURST / --rate-limit-burst must be at least 1".to_string());
        }
        if self.max_tracked_ips == 0 {
            return Err("MAX_TRACKED_IPS must be at least 1".to_string());
        }
        Ok(())
    }

    /// Resolves the authoritative Lua script path for a given map name.
    ///
    /// If `script_path` is explicitly configured, it is returned directly.
    /// Otherwise, it resolves to `{scripts_dir}/{map_name}/main.lua` (defaulting to `scripts/{map_name}/main.lua`).
    pub fn resolve_script_path(&self, map_name: &str) -> String {
        if let Some(ref path) = self.script_path {
            path.clone()
        } else {
            format!("{}/{}/main.lua", self.scripts_dir, map_name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_script_path_default() {
        let cfg = ServerConfig::default();

        assert_eq!(
            cfg.resolve_script_path("default_arena"),
            "scripts/default_arena/main.lua"
        );
        assert_eq!(
            cfg.resolve_script_path("custom_map"),
            "scripts/custom_map/main.lua"
        );
    }

    #[test]
    fn test_resolve_script_path_custom_dir() {
        let cfg = ServerConfig {
            scripts_dir: "server/scripts".to_string(),
            ..Default::default()
        };

        assert_eq!(
            cfg.resolve_script_path("default_arena"),
            "server/scripts/default_arena/main.lua"
        );
    }

    #[test]
    fn test_resolve_script_path_explicit_override() {
        let cfg = ServerConfig {
            script_path: Some("/custom/path/rules.lua".to_string()),
            ..Default::default()
        };

        assert_eq!(
            cfg.resolve_script_path("default_arena"),
            "/custom/path/rules.lua"
        );
    }

    #[test]
    fn test_validate_live_rejects_zero_limits() {
        assert!(ServerConfig::default().validate_live().is_ok());

        assert!(
            (ServerConfig {
                tick_rate: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                max_rooms: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                max_players_per_room: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                room_queue_capacity: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                max_packets_per_tick: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                rate_limit_pps: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                rate_limit_burst: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
        assert!(
            (ServerConfig {
                max_tracked_ips: 0,
                ..Default::default()
            })
            .validate_live()
            .is_err()
        );
    }
}
