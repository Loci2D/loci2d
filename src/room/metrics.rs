use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

/// Lifecycle state of a managed room generation (ADR-0023 §4.1, R4-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum RoomLifecycleState {
    Starting = 0,
    Running = 1,
    Stopping = 2,
    Finished = 3,
}

impl RoomLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            RoomLifecycleState::Starting => "Starting",
            RoomLifecycleState::Running => "Running",
            RoomLifecycleState::Stopping => "Stopping",
            RoomLifecycleState::Finished => "Finished",
        }
    }

    pub fn from_u8(val: u8) -> Self {
        match val {
            0 => RoomLifecycleState::Starting,
            1 => RoomLifecycleState::Running,
            2 => RoomLifecycleState::Stopping,
            _ => RoomLifecycleState::Finished,
        }
    }
}

impl fmt::Display for RoomLifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lock-free atomic metrics for a single room generation (ADR-0023 §§1, 4.3, 4.4, 5).
/// Updated on hot paths using atomics only — zero mutex contention.
#[derive(Debug)]
pub struct RoomMetrics {
    pub lifecycle_state: AtomicU8,
    pub current_tick: AtomicU64,
    pub ticks_executed: AtomicU64,
    pub active_players: AtomicUsize,
    pub grace_players: AtomicUsize,
    pub entity_count: AtomicUsize,
    pub last_tick_duration_us: AtomicU64,
    pub total_tick_duration_us: AtomicU64,
    pub max_tick_duration_us: AtomicU64,
    pub overrun_count: AtomicU64,
    pub last_tick_interval_us: AtomicU64,
    pub max_tick_interval_us: AtomicU64,
    pub ingress_queue_dropped: AtomicU64,
    pub ingress_wait_count: AtomicU64,
    pub ingress_wait_total_us: AtomicU64,
    pub ingress_wait_max_us: AtomicU64,
    pub pongs_queued: AtomicU64,
    pub pongs_sent: AtomicU64,
    pub pongs_failed: AtomicU64,
    pub pongs_abandoned: AtomicU64,
    pub client_reported_rtt_count: AtomicU64,
    pub client_reported_rtt_total_us: AtomicU64,
    pub client_reported_rtt_min_us: AtomicU64,
    pub client_reported_rtt_max_us: AtomicU64,
    pub capture_failed: AtomicBool,
}

impl Default for RoomMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl RoomMetrics {
    pub fn new() -> Self {
        Self {
            lifecycle_state: AtomicU8::new(RoomLifecycleState::Starting as u8),
            current_tick: AtomicU64::new(0),
            ticks_executed: AtomicU64::new(0),
            active_players: AtomicUsize::new(0),
            grace_players: AtomicUsize::new(0),
            entity_count: AtomicUsize::new(0),
            last_tick_duration_us: AtomicU64::new(0),
            total_tick_duration_us: AtomicU64::new(0),
            max_tick_duration_us: AtomicU64::new(0),
            overrun_count: AtomicU64::new(0),
            last_tick_interval_us: AtomicU64::new(0),
            max_tick_interval_us: AtomicU64::new(0),
            ingress_queue_dropped: AtomicU64::new(0),
            ingress_wait_count: AtomicU64::new(0),
            ingress_wait_total_us: AtomicU64::new(0),
            ingress_wait_max_us: AtomicU64::new(0),
            pongs_queued: AtomicU64::new(0),
            pongs_sent: AtomicU64::new(0),
            pongs_failed: AtomicU64::new(0),
            pongs_abandoned: AtomicU64::new(0),
            client_reported_rtt_count: AtomicU64::new(0),
            client_reported_rtt_total_us: AtomicU64::new(0),
            client_reported_rtt_min_us: AtomicU64::new(u64::MAX),
            client_reported_rtt_max_us: AtomicU64::new(0),
            capture_failed: AtomicBool::new(false),
        }
    }

    pub fn set_lifecycle_state(&self, state: RoomLifecycleState) {
        self.lifecycle_state.store(state as u8, Ordering::Release);
    }

    pub fn lifecycle_state(&self) -> RoomLifecycleState {
        RoomLifecycleState::from_u8(self.lifecycle_state.load(Ordering::Acquire))
    }

    pub fn set_population(&self, active_players: usize, grace_players: usize, entity_count: usize) {
        self.active_players.store(active_players, Ordering::Relaxed);
        self.grace_players.store(grace_players, Ordering::Relaxed);
        self.entity_count.store(entity_count, Ordering::Relaxed);
    }

    pub fn record_tick_duration(&self, duration_us: u64, overrun: bool) {
        self.last_tick_duration_us.store(duration_us, Ordering::Relaxed);
        self.total_tick_duration_us.fetch_add(duration_us, Ordering::Relaxed);
        self.max_tick_duration_us.fetch_max(duration_us, Ordering::Relaxed);
        if overrun {
            self.overrun_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_tick_interval(&self, interval_us: u64) {
        self.last_tick_interval_us.store(interval_us, Ordering::Relaxed);
        self.max_tick_interval_us.fetch_max(interval_us, Ordering::Relaxed);
    }

    pub fn record_ingress_queue_drop(&self) {
        self.ingress_queue_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_ingress_wait(&self, wait_us: u64) {
        self.ingress_wait_count.fetch_add(1, Ordering::Relaxed);
        self.ingress_wait_total_us.fetch_add(wait_us, Ordering::Relaxed);
        self.ingress_wait_max_us.fetch_max(wait_us, Ordering::Relaxed);
    }

    pub fn record_pong_queued(&self) {
        self.pongs_queued.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_pong_sent(&self) {
        self.pongs_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_pong_failed(&self) {
        self.pongs_failed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_pong_abandoned(&self) {
        self.pongs_abandoned.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_rtt_report(&self, rtt_us: u32) {
        if rtt_us == 0 {
            return;
        }
        let val = rtt_us as u64;
        self.client_reported_rtt_count.fetch_add(1, Ordering::Relaxed);
        self.client_reported_rtt_total_us.fetch_add(val, Ordering::Relaxed);
        self.client_reported_rtt_min_us.fetch_min(val, Ordering::Relaxed);
        self.client_reported_rtt_max_us.fetch_max(val, Ordering::Relaxed);
    }

    /// Permanently marks capture failure on this room generation (never cleared by recovery).
    pub fn mark_capture_failed(&self) {
        self.capture_failed.store(true, Ordering::Release);
    }

    pub fn snapshot(&self) -> RoomMetricsSnapshot {
        RoomMetricsSnapshot {
            lifecycle_state: self.lifecycle_state(),
            current_tick: self.current_tick.load(Ordering::Relaxed),
            ticks_executed: self.ticks_executed.load(Ordering::Relaxed),
            active_players: self.active_players.load(Ordering::Relaxed),
            grace_players: self.grace_players.load(Ordering::Relaxed),
            entity_count: self.entity_count.load(Ordering::Relaxed),
            last_tick_duration_us: self.last_tick_duration_us.load(Ordering::Relaxed),
            total_tick_duration_us: self.total_tick_duration_us.load(Ordering::Relaxed),
            max_tick_duration_us: self.max_tick_duration_us.load(Ordering::Relaxed),
            overrun_count: self.overrun_count.load(Ordering::Relaxed),
            last_tick_interval_us: self.last_tick_interval_us.load(Ordering::Relaxed),
            max_tick_interval_us: self.max_tick_interval_us.load(Ordering::Relaxed),
            ingress_queue_dropped: self.ingress_queue_dropped.load(Ordering::Relaxed),
            ingress_wait_count: self.ingress_wait_count.load(Ordering::Relaxed),
            ingress_wait_total_us: self.ingress_wait_total_us.load(Ordering::Relaxed),
            ingress_wait_max_us: self.ingress_wait_max_us.load(Ordering::Relaxed),
            pongs_queued: self.pongs_queued.load(Ordering::Relaxed),
            pongs_sent: self.pongs_sent.load(Ordering::Relaxed),
            pongs_failed: self.pongs_failed.load(Ordering::Relaxed),
            pongs_abandoned: self.pongs_abandoned.load(Ordering::Relaxed),
            client_reported_rtt_count: self.client_reported_rtt_count.load(Ordering::Relaxed),
            client_reported_rtt_total_us: self.client_reported_rtt_total_us.load(Ordering::Relaxed),
            client_reported_rtt_min_raw_us: self.client_reported_rtt_min_us.load(Ordering::Relaxed),
            client_reported_rtt_max_raw_us: self.client_reported_rtt_max_us.load(Ordering::Relaxed),
            capture_failed: self.capture_failed.load(Ordering::Acquire),
        }
    }
}

/// Immutable point-in-time snapshot of [`RoomMetrics`] for console/test inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomMetricsSnapshot {
    pub lifecycle_state: RoomLifecycleState,
    pub current_tick: u64,
    pub ticks_executed: u64,
    pub active_players: usize,
    pub grace_players: usize,
    pub entity_count: usize,
    pub last_tick_duration_us: u64,
    pub total_tick_duration_us: u64,
    pub max_tick_duration_us: u64,
    pub overrun_count: u64,
    pub last_tick_interval_us: u64,
    pub max_tick_interval_us: u64,
    pub ingress_queue_dropped: u64,
    pub ingress_wait_count: u64,
    pub ingress_wait_total_us: u64,
    pub ingress_wait_max_us: u64,
    pub pongs_queued: u64,
    pub pongs_sent: u64,
    pub pongs_failed: u64,
    pub pongs_abandoned: u64,
    pub client_reported_rtt_count: u64,
    pub client_reported_rtt_total_us: u64,
    client_reported_rtt_min_raw_us: u64,
    client_reported_rtt_max_raw_us: u64,
    pub capture_failed: bool,
}

impl RoomMetricsSnapshot {
    pub fn avg_tick_duration_us(&self) -> Option<u64> {
        (self.ticks_executed > 0).then(|| self.total_tick_duration_us / self.ticks_executed)
    }

    pub fn avg_ingress_wait_us(&self) -> Option<u64> {
        (self.ingress_wait_count > 0).then(|| self.ingress_wait_total_us / self.ingress_wait_count)
    }

    pub fn max_ingress_wait_us(&self) -> Option<u64> {
        (self.ingress_wait_count > 0).then_some(self.ingress_wait_max_us)
    }

    pub fn avg_client_reported_rtt_us(&self) -> Option<u64> {
        (self.client_reported_rtt_count > 0)
            .then(|| self.client_reported_rtt_total_us / self.client_reported_rtt_count)
    }

    pub fn min_client_reported_rtt_us(&self) -> Option<u64> {
        (self.client_reported_rtt_count > 0 && self.client_reported_rtt_min_raw_us != u64::MAX)
            .then_some(self.client_reported_rtt_min_raw_us)
    }

    pub fn max_client_reported_rtt_us(&self) -> Option<u64> {
        (self.client_reported_rtt_count > 0).then_some(self.client_reported_rtt_max_raw_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_metrics_empty_snapshots_return_none_for_averages() {
        let metrics = RoomMetrics::new();
        let snap = metrics.snapshot();
        assert_eq!(snap.lifecycle_state, RoomLifecycleState::Starting);
        assert_eq!(snap.avg_tick_duration_us(), None);
        assert_eq!(snap.avg_ingress_wait_us(), None);
        assert_eq!(snap.max_ingress_wait_us(), None);
        assert_eq!(snap.avg_client_reported_rtt_us(), None);
        assert_eq!(snap.min_client_reported_rtt_us(), None);
        assert_eq!(snap.max_client_reported_rtt_us(), None);
        assert!(!snap.capture_failed);
    }

    #[test]
    fn test_room_metrics_records_wait_tick_pongs_rtt_and_sticky_capture_error() {
        let metrics = RoomMetrics::new();
        metrics.set_lifecycle_state(RoomLifecycleState::Running);
        metrics.set_population(3, 1, 5);
        metrics.ticks_executed.store(2, Ordering::Relaxed);
        metrics.record_tick_duration(1200, false);
        metrics.record_tick_duration(35_000, true);
        metrics.record_tick_interval(33_500);
        metrics.record_tick_interval(34_200);
        metrics.record_ingress_queue_drop();
        metrics.record_ingress_wait(100);
        metrics.record_ingress_wait(300);
        metrics.record_pong_queued();
        metrics.record_pong_queued();
        metrics.record_pong_queued();
        metrics.record_pong_sent();
        metrics.record_pong_failed();
        metrics.record_pong_abandoned();
        metrics.record_rtt_report(0); // ignored
        metrics.record_rtt_report(40_000);
        metrics.record_rtt_report(60_000);
        metrics.mark_capture_failed();

        let snap = metrics.snapshot();
        assert_eq!(snap.lifecycle_state, RoomLifecycleState::Running);
        assert_eq!(snap.active_players, 3);
        assert_eq!(snap.grace_players, 1);
        assert_eq!(snap.entity_count, 5);
        assert_eq!(snap.last_tick_duration_us, 35_000);
        assert_eq!(snap.max_tick_duration_us, 35_000);
        assert_eq!(snap.avg_tick_duration_us(), Some(18_100));
        assert_eq!(snap.overrun_count, 1);
        assert_eq!(snap.last_tick_interval_us, 34_200);
        assert_eq!(snap.max_tick_interval_us, 34_200);
        assert_eq!(snap.ingress_queue_dropped, 1);
        assert_eq!(snap.ingress_wait_count, 2);
        assert_eq!(snap.avg_ingress_wait_us(), Some(200));
        assert_eq!(snap.max_ingress_wait_us(), Some(300));
        assert_eq!(snap.pongs_queued, 3);
        assert_eq!(snap.pongs_sent, 1);
        assert_eq!(snap.pongs_failed, 1);
        assert_eq!(snap.pongs_abandoned, 1);
        assert_eq!(snap.client_reported_rtt_count, 2);
        assert_eq!(snap.min_client_reported_rtt_us(), Some(40_000));
        assert_eq!(snap.avg_client_reported_rtt_us(), Some(50_000));
        assert_eq!(snap.max_client_reported_rtt_us(), Some(60_000));
        assert!(snap.capture_failed);
    }
}
