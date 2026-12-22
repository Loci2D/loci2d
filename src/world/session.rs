// Session module - Client connection lifecycle, heartbeats, and identity mapping

use std::net::SocketAddr;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Active,
    GracePeriod { entered_at: Instant },
    TimedOut,
    Disconnected,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ClientSession {
    pub session_id: u64,
    pub addr: SocketAddr,
    pub entity_id: u64,
    pub player_name: String,
    pub session_token: String,
    pub connected_at: Instant,
    pub last_seen: Instant,
    pub state: SessionState,
    /// Highest non-zero movement sequence (`MoveIntent` or `MoveToPositionIntent`)
    /// observed in the current connection epoch, including Lua-rejected intents.
    /// `None` until the first sequenced movement arrives.
    ///
    /// Note: `sequence_id == 0` bypasses sequence filtering for backwards compatibility;
    /// mixing sequenced (`> 0`) and unsequenced (`== 0`) movement intents within the
    /// same session weakens ordering guarantees.
    pub last_movement_sequence_id: Option<u64>,
    /// Bitmask negotiated via `JoinIntent.client_capabilities` (ADR-0022).
    pub client_capabilities: u32,
    /// Last `Instance::obstacles_version` pushed to this session when
    /// `CAP_VERSIONED_OBSTACLES` is enabled.
    pub last_pushed_obstacles_version: u32,
    /// Non-zero connection epoch assigned to this active socket binding (ADR-0022 R2).
    pub session_epoch: u32,
    /// True once the client has sent at least one packet tagged with `session_epoch != 0` (P1.1).
    pub seen_nonzero_epoch: bool,
    /// Highest snapshot tick acknowledged by this session in the current `session_epoch` (ADR-0022 R1).
    pub last_acked_snapshot_tick: u64,
    /// Minimum snapshot tick eligible to advance `last_acked_snapshot_tick` after an explicit
    /// keyframe request or rejoin reset, preventing delayed pre-reset ACKs from cancelling recovery (P1.3).
    pub keyframe_floor_tick: u64,
    /// Most recent client-measured transport RTT in microseconds reported via `PingIntent` (P2.2).
    pub last_reported_rtt_us: Option<u32>,
}

impl ClientSession {
    pub fn new(
        session_id: u64,
        addr: SocketAddr,
        entity_id: u64,
        player_name: String,
        session_token: String,
        session_epoch: u32,
    ) -> Self {
        Self::new_at(
            session_id,
            addr,
            entity_id,
            player_name,
            session_token,
            session_epoch,
            Instant::now(),
        )
    }

    pub fn new_at(
        session_id: u64,
        addr: SocketAddr,
        entity_id: u64,
        player_name: String,
        session_token: String,
        session_epoch: u32,
        now: Instant,
    ) -> Self {
        Self {
            session_id,
            addr,
            entity_id,
            player_name,
            session_token,
            connected_at: now,
            last_seen: now,
            state: SessionState::Active,
            last_movement_sequence_id: None,
            client_capabilities: 0,
            last_pushed_obstacles_version: 0,
            session_epoch,
            seen_nonzero_epoch: false,
            last_acked_snapshot_tick: 0,
            keyframe_floor_tick: 0,
            last_reported_rtt_us: None,
        }
    }

    pub fn supports_versioned_obstacles(&self) -> bool {
        (self.client_capabilities & crate::network::CAP_VERSIONED_OBSTACLES) != 0
    }

    pub fn supports_delta_state(&self) -> bool {
        (self.client_capabilities & crate::network::CAP_DELTA_STATE) != 0
    }

    /// Update the heartbeat timestamp using an explicit monotonic instant `now`.
    pub fn refresh_activity_at(&mut self, now: Instant) {
        self.last_seen = now;
    }

    /// Update the heartbeat timestamp when any valid packet is received.
    pub fn refresh_activity(&mut self) {
        self.refresh_activity_at(Instant::now());
    }

    /// Check if an active session has exceeded the inactivity timeout threshold at `now`.
    pub fn is_timed_out_at(&self, now: Instant, timeout_secs: u64) -> bool {
        now.saturating_duration_since(self.last_seen) >= std::time::Duration::from_secs(timeout_secs)
    }

    /// Check if an active session has exceeded the inactivity timeout threshold.
    pub fn is_timed_out(&self, timeout_secs: u64) -> bool {
        self.is_timed_out_at(Instant::now(), timeout_secs)
    }

    /// Check if a session waiting in grace period has exceeded `grace_period_secs` at `now`.
    pub fn is_grace_expired_at(&self, now: Instant, grace_period_secs: u64) -> bool {
        match self.state {
            SessionState::GracePeriod { entered_at } => {
                now.saturating_duration_since(entered_at)
                    >= std::time::Duration::from_secs(grace_period_secs)
            }
            _ => false,
        }
    }

    /// Check if a session waiting in grace period has exceeded `grace_period_secs`.
    pub fn is_grace_expired(&self, grace_period_secs: u64) -> bool {
        self.is_grace_expired_at(Instant::now(), grace_period_secs)
    }
}
