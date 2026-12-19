# Phase 7 Draft Specification: Multi-Instance Room Manager & WAN Playtest Readiness

> **Status:** Draft — Proposed 7–10 Day Multi-Room MVP + WAN Readiness Plan  
> **Target Versions:** `loci2d v0.7.0-alpha` · `sdk-love2d v0.7.0-alpha` · `loci-arena`  
> **Prerequisite:** [Phase 6.5 Validation Report](../phase6.5-validation-report.md) (ADR-0015 pause lifted with documented caveats)
> **Related Roadmap:** [roadmap.md](../roadmap.md#phase-7-multi-instance--room-management)

---

## 1. Objective & Strategic Context

During Phase 6.5, physical LAN playtesting with students (`loci-arena` 3v3) surfaced actionable UX/DX and engine improvements, while the automated `cpu_suite` (`5,000` 3v3 chaos runs, `400` SDK headless torture runs, `12 × 600s` soak segments) validated determinism (`5,412 / 5,412` bit-exact replays) and memory stability. However, raw `.loci` and CSV network logs were not captured during that LAN session, and students are now on school vacation.

Rather than pausing development for months waiting for in-person LAN availability, this specification coordinates **two complementary tracks** in a focused **7–10 day sprint**:

1. **Phase 7 Multi-Room MVP (`loci2d`):** Dynamic concurrent room instances on a single shared UDP port, with automatic per-match `.loci` replay and network telemetry recording enabled by default.
2. **WAN Playtest Readiness (`sdk-love2d` + `loci-arena`):** Latency/jitter compensation (`ack_movement_sequence_id` input-replay reconciliation, adaptive interpolation buffer, and versioned/chunked obstacle sync) so students can playtest `loci-arena` from home against a public VPS while automatically generating empirical `.loci` and WAN telemetry datasets.

Locking a **single unified `v0.7` wire contract** upfront prevents breaking `proto/game_packets.proto` twice across both tracks.

---

## 2. Unified `v0.7` Wire Contract (`proto/game_packets.proto`)

> **Governance Note:** Both the `ack_movement_sequence_id` contract (§2.2) and the `obstacles_version` loss-recovery / chunking protocol (§2.3) **must be formalized in `ADR-0022`** before freezing the `v0.7` Protobuf schema.

### 2.1 Shared-Port Room Demultiplexing (`GamePacket`)
- Add `uint64 room_id = 4;` on `GamePacket` so all active rooms share a single UDP port (VPS firewall-friendly).
- Default `room_id = 0` routes to the default/lobby room for backwards compatibility with single-room clients and CLI tools.

### 2.2 Movement-Specific Input ACK (`ServerPacket`)
Use a movement-specific acknowledgment field on `ServerPacket` rather than a generic packet sequence ACK:

```protobuf
message ServerPacket {
  uint64 sequence_id = 1;

  oneof payload {
    WorldState world_state = 2;
    ServerResponse response = 3;
  }

  uint64 ack_movement_sequence_id = 4;
}
```

**Contract Guarantees for `ack_movement_sequence_id`:**
1. Represents the highest non-zero movement sequence (`MoveIntent` or `MoveToPositionIntent`) consumed by the simulation reflected in that `WorldState` snapshot, **including movement intents deliberately rejected by authoritative Lua logic**.
2. Remains unchanged after `Ping`, `Action`, and administrative intents — preventing independent heartbeat counters (such as `src/bin/client.rs`'s `50000+` heartbeat sequence) from falsely pruning pending movement inputs on the client.
3. Follows the exact same session reset rules and movement scope as `ClientSession::last_movement_sequence_id` (reset on grace-period resume or active `SocketAddr` rebind; preserved on same-address active re-join).
4. Allows clients to safely prune only pending movement inputs with `sequence_id <= ack_movement_sequence_id` within the same connection epoch.

### 2.3 MTU-Safe Static Obstacle Sync, Loss Recovery & Chunking (`WorldState`)
The isolated 30 Hz 6-player benchmark measured `WorldState` packets up to `1,430 B` when static obstacles were included on every tick, exceeding a safe `~1,200 B` Internet UDP MTU budget. Removing static map geometry from recurring 30 Hz snapshots requires explicit recovery when packets are lost:

1. **Version Detection:** Add `uint32 obstacles_version = 9;` to `WorldState`. Send `StaticObstacleState` entries only on initial join/reconnect or when `obstacles_version` changes (or out-of-band via dedicated sync responses).
2. **Client-Driven Loss Recovery:** On every `WorldState`, the client compares `world_state.obstacles_version` against its local applied version. On mismatch, the client sends an `ObstacleSyncRequest(expected_version)` intent.
3. **Datagram Budgeting & Chunking:** When responding to `ObstacleSyncRequest`, the server partitions `StaticObstacleState` into bounded chunks (`obstacles_version`, `chunk_index`, `chunk_count`, subset of obstacles) sized to stay within the `~1,200 B` UDP payload budget.
4. **Reassembly & Timeout Retry:** The client buffers incoming chunks for `obstacles_version`, validates that all `0..chunk_count` chunks arrived before atomically applying the new geometry and acknowledging receipt, and retries `ObstacleSyncRequest` after a timeout if any chunk is dropped.

---

## 3. Execution Blocks & Independent Acceptance Criteria (7–10 Day Sprint)

Each block has **independent acceptance criteria** so `RoomManager` can be validated and signed off even if client-side WAN reconciliation requires extra iteration.

### Block 1 — Days 1–3: `loci2d` Phase 7 Multi-Room MVP
- **`RoomManager` & Concurrent Instances:** Allocate, configure (map, script, tick rate, max players), run, and tear down/recycle isolated `Instance` rooms concurrently; route inbound UDP `GamePacket`s by `room_id`.
- **Mandatory Empirical Telemetry Capture:** Enable automatic per-room `.loci` replay recording (saved on match end or room teardown) and per-session `NetworkDiagnostics` / RTT / tick-jitter summaries.
- **Minimal VPS Edge Guardrails (early Phase 8 subset):** Basic per-IP UDP packet rate-limiting, malformed-packet drop counters, and hard caps on max concurrent rooms and max sessions per room.
- **Block 1 Acceptance Criteria:** Multiple concurrent rooms execute on one UDP port with zero cross-room state leakage, independent `.loci` replays verify deterministically, and rate-limit/cap guards pass integration tests.

### Block 2 — Days 4–7: `sdk-love2d` WAN Netcode over `v0.7`
- **ACK-Driven Input Reconciliation:** Buffer sequenced local movement inputs (`pending_inputs`), prune inputs `<= ack_movement_sequence_id` on snapshot arrival, and re-simulate remaining inputs in `netcode/reconciler.lua`.
- **Jitter-Adaptive Interpolation & WAN Timeouts:** Scale `interpolation_delay` dynamically from measured jitter (e.g., `66–120 ms` range) and tune `prediction_timeout` / `connection_timeout` defaults for residential Wi-Fi / 4G connections.
- **Obstacle Sync & Client Telemetry:** Implement `ObstacleSyncRequest` recovery + chunk reassembly and ensure `network_stats` CSV export is enabled cleanly during playtests. Evaluate lightweight deduplicated retry for `ActionIntent` as a fast-follow if needed.
- **Block 2 Acceptance Criteria:** Headless SDK torture tests pass under simulated WAN (`80–120 ms` RTT, jitter, packet loss/reorder) with bounded reconciliation error and complete obstacle recovery after simulated packet drop.

### Block 3 — Days 8–10: `loci-arena` Integration, WAN QA & VPS Playtest
- **Client Room Selection & VPS Endpoint:** Add a room selector and configurable VPS host/port in `loci-arena`.
- **Automated WAN QA & External Review:** Run `loci-arena`'s `cpu_suite` under WAN latency/jitter/loss profiles and submit changes for external review (GPT Astra 6.3).
- **Docker VPS Deployment:** Deploy `loci2d` via Docker on a public VPS for remote 3v3 playtesting with students during vacation, collecting real `.loci` replays and WAN latency/jitter/loss logs.
- **Block 3 Acceptance Criteria:** At least one completed remote 3v3 VPS session with preserved `.loci` replays (`--verify` passing) and non-empty WAN network telemetry logs.

---

## 4. Explicit Non-Goals for This Sprint

To protect the 7–10 day timeline, the following items remain deferred to later milestones:
- Server-side hitbox rollback / lag compensation (top-down 3v3 at 50–100 ms RTT is served well by client prediction + `ack_movement_sequence_id` reconciliation + adaptive interpolation).
- Complex binary delta compression for dynamic `EntityState` fields (versioned/chunked `StaticObstacleState` keeps 3v3 packets well below MTU).
- Full Phase 8 production hardening (external OAuth/JWT webhooks, Lua memory OOM sandboxing, Prometheus/Grafana stack).
