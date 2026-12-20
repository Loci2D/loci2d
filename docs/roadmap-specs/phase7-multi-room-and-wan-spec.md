# Phase 7 Specification: Multi-Instance Room Manager & WAN Playtest Readiness

> **Status:** Accepted — Step 1 Protocol Contract Frozen via [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md)
> **Target Versions:** `loci2d v0.7.0-alpha` · `sdk-love2d v0.7.0-alpha` · `loci-arena`
> **Prerequisite:** [Phase 6.5 Validation Report](../phase6.5-validation-report.md) (ADR-0015 pause lifted with documented caveats)
> **Related Roadmap:** [roadmap.md](../roadmap.md#phase-7-multi-instance--room-management)

---

## 1. Objective & Strategic Context

During Phase 6.5, physical LAN playtesting with students (`loci-arena` 3v3) surfaced actionable UX/DX and engine improvements, while the automated `cpu_suite` (`5,000` 3v3 chaos runs, `400` SDK headless torture runs, `12 × 600s` soak segments) validated determinism (`5,412 / 5,412` bit-exact replays) and memory stability. However, raw `.loci` and CSV network logs were not captured during that LAN session, and students are now on school vacation.

Rather than pausing development for months waiting for in-person LAN availability, this specification coordinates **two complementary tracks** in a focused **7–10 day sprint**:

1. **Phase 7 Multi-Room MVP (`loci2d`):** Dynamic concurrent room instances on a single shared UDP port, with automatic per-match `.loci` replay and network telemetry recording enabled by default.
2. **WAN Playtest Readiness (`sdk-love2d` + `loci-arena`):** Latency/jitter compensation (`ack_movement_sequence_id` input-replay reconciliation, adaptive interpolation buffer, and versioned/chunked obstacle sync) so students can playtest `loci-arena` from home against a public VPS while automatically generating empirical `.loci` and WAN telemetry datasets.

Locking a **single unified `v0.7` wire contract** upfront via [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) prevents breaking `proto/game_packets.proto` twice across both tracks.

---

## 2. Unified `v0.7` Wire Contract (`proto/game_packets.proto`)

Frozen and formalized in **[ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md)** while preserving `SCHEMA_VERSION = 1`:

### 2.1 Capability Negotiation (`JoinIntent`)
- `JoinIntent.client_capabilities = 4` (`uint32`).
- Bit `0` (`CAP_VERSIONED_OBSTACLES = 1`) opts a client into compact `WorldState` snapshots without repeated static obstacles. Legacy `v0.6` clients (`client_capabilities = 0`) continue receiving full `WorldState.obstacles`.

### 2.2 Shared-Port Room Demultiplexing (`GamePacket` & `ServerResponse`)
- `GamePacket.room_id = 4` (`uint64`) routes all active rooms over a single UDP port (`room_id = 0` routes to the default/lobby room for backwards compatibility).
- `ServerResponse.room_id = 4` (`uint64`) echoes the resolved instance/room identifier on `"joined"` and `"resumed"` responses.

### 2.3 Movement-Specific Input ACK (`ServerPacket`)
```protobuf
message ServerPacket {
  uint64 sequence_id = 1;

  oneof payload {
    WorldState world_state = 2;
    ServerResponse response = 3;
    ObstacleSyncChunk obstacle_sync = 5;
  }

  uint64 ack_movement_sequence_id = 4;
}
```

**Contract Guarantees for `ack_movement_sequence_id`:**
1. Represents the highest non-zero movement sequence (`MoveIntent` or `MoveToPositionIntent`) consumed by the simulation reflected in that `WorldState` snapshot, **including movement intents deliberately rejected by authoritative Lua logic**.
2. Remains unchanged after `Ping`, `Action`, `ObstacleSyncRequest`, and administrative intents — preventing independent heartbeat counters (such as `src/bin/client.rs`'s `50000+` heartbeat sequence) from falsely pruning pending movement inputs on the client.
3. Follows the exact same session reset rules and movement scope as `ClientSession::last_movement_sequence_id` (reset on grace-period resume or active `SocketAddr` rebind; preserved on same-address active re-join).
4. Set to `0` on non-snapshot envelopes (`ServerResponse`, `ObstacleSyncChunk`). Allows clients to safely prune only pending movement inputs with `sequence_id <= ack_movement_sequence_id` within the same connection epoch.

### 2.4 MTU-Safe Static Obstacle Sync, Loss Recovery & Chunking
The isolated 30 Hz 6-player benchmark measured `WorldState` packets up to `1,430 B` when static obstacles were included on every tick, exceeding a safe `~1,200 B` Internet UDP MTU budget:

1. **Version Detection:** `WorldState.obstacles_version = 9` (`uint32`), bumped (`wrapping_add(1).max(1)`) on `add_static_obstacle`, `remove_static_obstacle` (when an entry existed), and value-changing `set_obstacle_property`.
2. **Client-Driven Loss Recovery:** `ClientIntent.obstacle_sync = 7` (`ObstacleSyncRequest { expected_version = 1, repeated missing_chunks = 2 }`). On mismatch or missing chunks, the client requests recovery; empty `missing_chunks` or stale `expected_version != current` resends the full chunk set, while non-empty `missing_chunks` for the matching version is deduplicated via `BTreeSet` (anti-amplification) and ignores out-of-range indices.
3. **Datagram Budgeting & Chunking:** `ServerPacket.obstacle_sync = 5` (`ObstacleSyncChunk { obstacles_version = 1, chunk_index = 2, chunk_count = 3, repeated obstacles = 4 }`), greedily packed within `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES = 1200` bytes (with a single-item fallback if one obstacle exceeds budget). Empty obstacle sets emit one explicit clear chunk (`chunk_index: 0, chunk_count: 1, obstacles: []`).
4. **Canonical Replay Isolation:** `ObstacleSyncRequest` never invokes Lua, never advances `last_movement_sequence_id`, and is never recorded in `.loci` replays. `obstacles_version` and `ack_movement_sequence_id` are excluded from `compute_canonical_state_hash`.

---

## 3. Execution Blocks & Independent Acceptance Criteria (7–10 Day Sprint)

Each block has **independent acceptance criteria** so `RoomManager` can be validated and signed off even if client-side WAN reconciliation requires extra iteration.

### Block 1 — Days 1–3: `loci2d` Phase 7 Multi-Room MVP
- **Step 1 (Current Branch — `feat/phase7-adr0022-and-v07-protocol`):** Formalize [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) and implement the additive `v0.7` wire contract (`room_id`, `client_capabilities`, `ack_movement_sequence_id`, `obstacles_version`, `ObstacleSyncRequest` / `ObstacleSyncChunk`, shared `WorldState` pre-encoding, CLI support, and integration tests).
- **Step 2 (Next Branch):** Implement `RoomManager` to allocate, configure (map, script, tick rate, max players), run, and tear down/recycle isolated `Instance` rooms concurrently; route inbound UDP `GamePacket`s by `room_id`; enable automatic per-room `.loci` replay recording and per-session `NetworkDiagnostics` / RTT / tick-jitter summaries; add minimal VPS edge guardrails (per-IP UDP rate-limiting, malformed-packet drop counters, and hard caps on max concurrent rooms and max sessions per room).
- **Block 1 Acceptance Criteria:** Multiple concurrent rooms execute on one UDP port with zero cross-room state leakage, independent `.loci` replays verify deterministically, and rate-limit/cap guards pass integration tests.

### Block 2 — Days 4–7: `sdk-love2d` WAN Netcode over `v0.7`
- **ACK-Driven Input Reconciliation:** Buffer sequenced local movement inputs (`pending_inputs`), prune inputs `<= ack_movement_sequence_id` on snapshot arrival, and re-simulate remaining inputs in `netcode/reconciler.lua`.
- **Jitter-Adaptive Interpolation & WAN Timeouts:** Scale `interpolation_delay` dynamically from measured jitter (e.g., `66–120 ms` range) and tune `prediction_timeout` / `connection_timeout` defaults for residential Wi-Fi / 4G connections.
- **Obstacle Sync & Client Telemetry:** Opt into `CAP_VERSIONED_OBSTACLES`, implement `ObstacleSyncRequest` recovery + chunk reassembly, and ensure `network_stats` CSV export is enabled cleanly during playtests. Evaluate lightweight deduplicated retry for `ActionIntent` as a fast-follow if needed.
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
