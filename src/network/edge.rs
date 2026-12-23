use super::packets::GamePacket;
use super::server::InboundClientPacket;
use crate::room::metrics::RoomMetrics;
use prost::Message;
use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Approved initial bounded per-room ingress queue capacity (ADR-0023 §1).
pub const DEFAULT_ROOM_QUEUE_CAPACITY: usize = 1_024;
pub const MAX_ROOM_QUEUE_CAPACITY: usize = 65_536;

/// Provisional per-IP rate-limit defaults — require empirical 6-client shared-NAT
/// measurement on target playtest hosts before freezing (ADR-0023 §3, Plan §7B).
pub const PROVISIONAL_RATE_LIMIT_PPS: u32 = 300;
pub const PROVISIONAL_RATE_LIMIT_BURST: u32 = 120;
pub const PROVISIONAL_MAX_TRACKED_IPS: usize = 4096;

/// Idle threshold for lazy eviction in [`IpRateLimiter`] (ADR-0023 §3).
pub const RATE_LIMIT_IDLE_EVICT_SECS: u64 = 60;

/// Short UDP read timeout so `run_demux_server` joins cleanly on shutdown (ADR-0023 §1).
pub const DEMUX_READ_TIMEOUT_MS: u64 = 50;

const MALFORMED_LOG_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone)]
struct BucketEntry {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

/// Bounded per-IP token-bucket rate limiter applied BEFORE Protobuf decoding (ADR-0023 §3).
/// Evicts idle (`>= 60 s`) entries lazily at capacity, falling back to LRU eviction so memory
/// never exceeds `max_tracked_ips`.
#[derive(Debug)]
pub struct IpRateLimiter {
    pps: f64,
    burst: f64,
    max_tracked_ips: usize,
    entries: HashMap<IpAddr, BucketEntry>,
}

impl IpRateLimiter {
    pub fn new(pps: u32, burst: u32, max_tracked_ips: usize) -> Result<Self, String> {
        if pps == 0 {
            return Err("rate_limit_pps must be at least 1".to_string());
        }
        if burst == 0 {
            return Err("rate_limit_burst must be at least 1".to_string());
        }
        if max_tracked_ips == 0 {
            return Err("max_tracked_ips must be at least 1".to_string());
        }
        Ok(Self {
            pps: pps as f64,
            burst: burst as f64,
            max_tracked_ips,
            entries: HashMap::new(),
        })
    }

    /// Evaluates whether a datagram from `ip` at monotonic instant `now` is permitted.
    pub fn allow_at(&mut self, ip: IpAddr, now: Instant) -> bool {
        if let Some(entry) = self.entries.get_mut(&ip) {
            let elapsed = now.saturating_duration_since(entry.last_refill).as_secs_f64();
            entry.tokens = (entry.tokens + elapsed * self.pps).min(self.burst);
            entry.last_refill = now;
            entry.last_seen = now;
            if entry.tokens >= 1.0 {
                entry.tokens -= 1.0;
                return true;
            }
            return false;
        }

        if self.entries.len() >= self.max_tracked_ips {
            let idle_threshold = Duration::from_secs(RATE_LIMIT_IDLE_EVICT_SECS);
            self.entries
                .retain(|_, e| now.saturating_duration_since(e.last_seen) < idle_threshold);
        }
        if self.entries.len() >= self.max_tracked_ips
            && let Some((&lru_ip, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
        {
            self.entries.remove(&lru_ip);
        }

        self.entries.insert(
            ip,
            BucketEntry {
                tokens: (self.burst - 1.0).max(0.0),
                last_refill: now,
                last_seen: now,
            },
        );
        true
    }

    pub fn allow(&mut self, ip: IpAddr) -> bool {
        self.allow_at(ip, Instant::now())
    }

    pub fn tracked_len(&self) -> usize {
        self.entries.len()
    }
}

/// Lock-free global UDP demux counters (ADR-0023 §§1, 3, 5).
#[derive(Debug, Default)]
pub struct EdgeMetrics {
    pub packets_received: AtomicU64,
    pub rate_limited_dropped: AtomicU64,
    pub malformed_dropped: AtomicU64,
    pub unknown_room_dropped: AtomicU64,
    pub queue_full_dropped: AtomicU64,
    pub packets_routed: AtomicU64,
}

impl EdgeMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> EdgeMetricsSnapshot {
        EdgeMetricsSnapshot {
            packets_received: self.packets_received.load(Ordering::Relaxed),
            rate_limited_dropped: self.rate_limited_dropped.load(Ordering::Relaxed),
            malformed_dropped: self.malformed_dropped.load(Ordering::Relaxed),
            unknown_room_dropped: self.unknown_room_dropped.load(Ordering::Relaxed),
            queue_full_dropped: self.queue_full_dropped.load(Ordering::Relaxed),
            packets_routed: self.packets_routed.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EdgeMetricsSnapshot {
    pub packets_received: u64,
    pub rate_limited_dropped: u64,
    pub malformed_dropped: u64,
    pub unknown_room_dropped: u64,
    pub queue_full_dropped: u64,
    pub packets_routed: u64,
}

/// Cloned handle pointing to one specific room generation `(room_id, match_seq)`.
/// Holding a stale copy can only address the old queue — never a recycled generation.
#[derive(Clone)]
pub struct RoomRoute {
    pub room_id: u64,
    pub match_seq: u64,
    pub tx: SyncSender<InboundClientPacket>,
    pub metrics: Arc<RoomMetrics>,
}

/// O(1) generation-checked routing table for the shared UDP port (ADR-0023 §2).
#[derive(Default)]
pub struct RoutingTable {
    routes: HashMap<u64, RoomRoute>,
    /// `(room_id, match_seq)` target for alias `room_id == 0`.
    default_room: Option<(u64, u64)>,
}

impl RoutingTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_route(&mut self, route: RoomRoute, set_default: bool) {
        let key = (route.room_id, route.match_seq);
        self.routes.insert(route.room_id, route);
        if set_default {
            self.default_room = Some(key);
        }
    }

    /// Removes the route ONLY if it still belongs to `(room_id, match_seq)`.
    /// Clears `default_room` only when it pointed to that exact generation — never redirects.
    pub fn remove_route_if_match(&mut self, room_id: u64, match_seq: u64) -> bool {
        let matches = self
            .routes
            .get(&room_id)
            .is_some_and(|r| r.match_seq == match_seq);
        if !matches {
            return false;
        }
        self.routes.remove(&room_id);
        if self.default_room == Some((room_id, match_seq)) {
            self.default_room = None;
        }
        true
    }

    pub fn set_default_if_match(&mut self, room_id: u64, match_seq: u64) -> bool {
        let matches = self
            .routes
            .get(&room_id)
            .is_some_and(|r| r.match_seq == match_seq);
        if matches {
            self.default_room = Some((room_id, match_seq));
        }
        matches
    }

    pub fn clear_default(&mut self) {
        self.default_room = None;
    }

    pub fn default_room_id(&self) -> Option<u64> {
        self.default_room.map(|(id, _)| id)
    }

    pub fn default_generation(&self) -> Option<(u64, u64)> {
        self.default_room
    }

    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    pub fn clear_all(&mut self) {
        self.routes.clear();
        self.default_room = None;
    }

    /// Resolves alias `0` strictly to `default_room` and clones the route under one short read lock.
    pub fn resolve_route(&self, pkt_room_id: u64) -> Option<RoomRoute> {
        if pkt_room_id == 0 {
            let (def_id, def_seq) = self.default_room?;
            let route = self.routes.get(&def_id)?;
            (route.match_seq == def_seq).then(|| route.clone())
        } else {
            self.routes.get(&pkt_room_id).cloned()
        }
    }
}

/// Shared-port UDP demultiplexer thread entry point (ADR-0023 §§1–3).
///
/// Order on every received datagram:
/// 1. Check `running` on every iteration (under both idle timeout and sustained traffic).
/// 2. Stamp `received_at = Instant::now()` immediately after `recv_from`.
/// 3. Apply per-IP `IpRateLimiter` BEFORE Protobuf decoding.
/// 4. Silently drop malformed packets / missing `intent` (0 bytes sent).
/// 5. Resolve alias `0` and clone `RoomRoute` under one short read lock, then release the lock.
/// 6. Silently drop unknown rooms (including `JoinIntent`, 0 bytes sent).
/// 7. Call non-blocking `try_send` outside the lock (never retries against a new generation).
pub fn run_demux_server(
    socket: Arc<UdpSocket>,
    routing_table: Arc<RwLock<RoutingTable>>,
    edge_metrics: Arc<EdgeMetrics>,
    mut rate_limiter: IpRateLimiter,
    running: Arc<AtomicBool>,
) {
    let _ = socket.set_read_timeout(Some(Duration::from_millis(DEMUX_READ_TIMEOUT_MS)));
    let mut buf = [0u8; 2048];
    let mut last_malformed_log: Option<Instant> = None;

    while running.load(Ordering::Acquire) {
        match socket.recv_from(&mut buf) {
            Ok((num_bytes, src_addr)) => {
                let received_at = Instant::now();
                edge_metrics.packets_received.fetch_add(1, Ordering::Relaxed);

                // Rate limit BEFORE decoding Protobuf to minimize CPU work under flood.
                if !rate_limiter.allow_at(src_addr.ip(), received_at) {
                    edge_metrics
                        .rate_limited_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                let packet = match GamePacket::decode(&buf[..num_bytes]) {
                    Ok(pkt) => pkt,
                    Err(e) => {
                        edge_metrics
                            .malformed_dropped
                            .fetch_add(1, Ordering::Relaxed);
                        let should_log = last_malformed_log.is_none_or(|last| {
                            received_at.saturating_duration_since(last)
                                >= Duration::from_secs(MALFORMED_LOG_INTERVAL_SECS)
                        });
                        if should_log {
                            last_malformed_log = Some(received_at);
                            crate::log_warn!(
                                "Network",
                                "Dropped malformed GamePacket from {}: {}",
                                src_addr,
                                e
                            );
                        }
                        continue;
                    }
                };

                let Some(intent) = packet.intent else {
                    edge_metrics
                        .malformed_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                };

                // Resolve alias 0 and copy the route handle under ONE short read lock.
                let route_opt = {
                    let guard = routing_table
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.resolve_route(packet.room_id)
                };

                let Some(route) = route_opt else {
                    // Anti-amplification: silent drop for unknown/closed rooms, including JoinIntent.
                    edge_metrics
                        .unknown_room_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                };

                let inbound = InboundClientPacket {
                    addr: src_addr,
                    sequence_id: packet.sequence_id,
                    timestamp: packet.timestamp,
                    room_id: packet.room_id,
                    session_epoch: packet.session_epoch,
                    ack_snapshot_tick: packet.ack_snapshot_tick,
                    request_keyframe: packet.request_keyframe,
                    received_at,
                    intent,
                };

                // Non-blocking send strictly OUTSIDE any routing lock.
                match route.tx.try_send(inbound) {
                    Ok(()) => {
                        edge_metrics.packets_routed.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Full(_)) => {
                        route.metrics.record_ingress_queue_drop();
                        edge_metrics
                            .queue_full_dropped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        edge_metrics
                            .unknown_room_dropped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                // Loop back and re-check `running`.
                continue;
            }
            Err(e) => {
                if running.load(Ordering::Acquire) {
                    crate::log_error!("Network", "Error receiving UDP data: {}", e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packets::{ClientIntent, JoinIntent, client_intent};
    use std::net::Ipv4Addr;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn test_ip_rate_limiter_validation_burst_refill_and_eviction() {
        assert!(IpRateLimiter::new(0, 10, 10).is_err());
        assert!(IpRateLimiter::new(10, 0, 10).is_err());
        assert!(IpRateLimiter::new(10, 10, 0).is_err());

        let mut rl = IpRateLimiter::new(10, 2, 2).unwrap();
        let t0 = Instant::now();
        let ip1 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        let ip3 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));

        // Burst of 2 allowed, 3rd dropped.
        assert!(rl.allow_at(ip1, t0));
        assert!(rl.allow_at(ip1, t0));
        assert!(!rl.allow_at(ip1, t0));

        // Refills after 100ms at 10 pps.
        assert!(rl.allow_at(ip1, t0 + Duration::from_millis(100)));

        // Capacity bound (2) with LRU eviction.
        assert!(rl.allow_at(ip2, t0 + Duration::from_millis(200)));
        assert_eq!(rl.tracked_len(), 2);
        assert!(rl.allow_at(ip3, t0 + Duration::from_millis(300)));
        assert_eq!(rl.tracked_len(), 2);

        // Idle eviction after 60s.
        let ip4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4));
        assert!(rl.allow_at(ip4, t0 + Duration::from_secs(61)));
        assert_eq!(rl.tracked_len(), 1);
    }

    #[test]
    fn test_routing_table_alias_zero_and_generation_checks() {
        let mut table = RoutingTable::new();
        let (tx1, _rx1) = sync_channel(4);
        let (tx2, _rx2) = sync_channel(4);
        let m1 = Arc::new(RoomMetrics::new());
        let m2 = Arc::new(RoomMetrics::new());

        table.insert_route(
            RoomRoute {
                room_id: 1,
                match_seq: 1,
                tx: tx1,
                metrics: m1,
            },
            true,
        );
        table.insert_route(
            RoomRoute {
                room_id: 2,
                match_seq: 2,
                tx: tx2,
                metrics: m2,
            },
            false,
        );

        assert_eq!(table.resolve_route(0).unwrap().room_id, 1);
        assert!(!table.remove_route_if_match(1, 999)); // stale gen ignored
        assert!(table.remove_route_if_match(1, 1));
        assert!(table.resolve_route(0).is_none()); // never redirects to room 2
        assert_eq!(table.resolve_route(2).unwrap().match_seq, 2);
    }

    #[test]
    fn test_demux_silent_drops_and_queue_full_vs_rate_limit() {
        let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let server_addr = server_sock.local_addr().unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();

        let (tx, rx) = sync_channel(1);
        let room_metrics = Arc::new(RoomMetrics::new());
        let mut table = RoutingTable::new();
        table.insert_route(
            RoomRoute {
                room_id: 7,
                match_seq: 1,
                tx,
                metrics: Arc::clone(&room_metrics),
            },
            false,
        );
        let routing_table = Arc::new(RwLock::new(table));
        let edge_metrics = Arc::new(EdgeMetrics::new());
        let rl = IpRateLimiter::new(1000, 1000, 64).unwrap();
        let running = Arc::new(AtomicBool::new(true));

        let demux_handle = {
            let s = Arc::clone(&server_sock);
            let rt = Arc::clone(&routing_table);
            let em = Arc::clone(&edge_metrics);
            let run = Arc::clone(&running);
            std::thread::spawn(move || run_demux_server(s, rt, em, rl, run))
        };

        // 1. Malformed datagram -> silent drop
        client_sock.send_to(b"\xff\xff\xff", server_addr).unwrap();

        // 2. JoinIntent targeting unknown room -> silent drop (0 outbound bytes)
        let unknown_join = GamePacket {
            sequence_id: 1,
            timestamp: 0,
            room_id: 999,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Ghost".into(),
                    schema_version: 1,
                    session_token: String::new(),
                    client_capabilities: 0,
                    access_token: String::new(),
                })),
            }),
        }
        .encode_to_vec();
        client_sock.send_to(&unknown_join, server_addr).unwrap();

        // 3. Valid packets to room 7 with queue capacity 1 -> 1 routed, 1 full-dropped
        let mut valid = GamePacket {
            sequence_id: 2,
            timestamp: 0,
            room_id: 7,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "A".into(),
                    schema_version: 1,
                    session_token: String::new(),
                    client_capabilities: 0,
                    access_token: String::new(),
                })),
            }),
        }
        .encode_to_vec();
        client_sock.send_to(&valid, server_addr).unwrap();
        valid[0] ^= 0; // second identical packet
        client_sock.send_to(&valid, server_addr).unwrap();

        // Wait briefly and confirm zero replies sent for malformed/unknown room drops.
        let mut reply_buf = [0u8; 256];
        assert!(client_sock.recv_from(&mut reply_buf).is_err());

        running.store(false, Ordering::Release);
        demux_handle.join().unwrap();

        let snap = edge_metrics.snapshot();
        assert_eq!(snap.malformed_dropped, 1);
        assert_eq!(snap.unknown_room_dropped, 1);
        assert_eq!(snap.packets_routed, 1);
        assert_eq!(snap.queue_full_dropped, 1);
        assert_eq!(snap.rate_limited_dropped, 0);
        assert_eq!(room_metrics.snapshot().ingress_queue_dropped, 1);
        assert!(rx.try_recv().is_ok());
    }
}
