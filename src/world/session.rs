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
}

impl ClientSession {
    pub fn new(
        session_id: u64,
        addr: SocketAddr,
        entity_id: u64,
        player_name: String,
        session_token: String,
    ) -> Self {
        let now = Instant::now();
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
        }
    }

    /// Update the heartbeat timestamp when any valid packet is received.
    pub fn refresh_activity(&mut self) {
        self.last_seen = Instant::now();
    }

    /// Check if an active session has exceeded the inactivity timeout threshold.
    pub fn is_timed_out(&self, timeout_secs: u64) -> bool {
        self.last_seen.elapsed().as_secs() >= timeout_secs
    }

    /// Check if a session waiting in grace period has exceeded `grace_period_secs`.
    pub fn is_grace_expired(&self, grace_period_secs: u64) -> bool {
        match self.state {
            SessionState::GracePeriod { entered_at } => {
                entered_at.elapsed().as_secs() >= grace_period_secs
            }
            _ => false,
        }
    }
}
