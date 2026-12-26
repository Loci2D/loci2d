# Phase 7 Specification: Multi-Instance Room Manager & WAN Playtest Readiness

> **Status:** Accepted — Step 1 Protocol Contract Frozen via [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) & [ADR-0009 (2026-12-20 Amendment)](../adr/en/0009-simplified-authentication-and-auto-join-strategy.md)
> **Server baseline** — `loci2d v0.7.0` delivered Block 1. [PR #93](https://github.com/Loci2D/loci2d/pull/93) implements the [B2-01 amendment](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md#b2-01) for server `v0.7.1`. The [correction plan](phase7-b2-01-authoritative-entity-id-plan.md) defines the SDK acceptance criteria for Block 2. Arena integration follows in Block 3.
> **Prerequisite:** [Phase 6.5 Validation Report](../phase6.5-validation-report.md) (ADR-0015 pause lifted with documented caveats)
> **Related Roadmap:** [roadmap.md](../roadmap.md#phase-7-multi-instance--room-management)

---

## 1. Objective & Strategic Context

During Phase 6.5, physical LAN playtesting with students (`loci-arena` 3v3) surfaced actionable UX/DX and engine improvements, while the automated `cpu_suite` (`5,000` 3v3 chaos runs, `400` SDK headless torture runs, `12 × 600s` soak segments) validated determinism (`5,412 / 5,412` bit-exact replays) and memory stability. However, raw `.loci` and CSV network logs were not captured during that LAN session, and students are now on school vacation.

Rather than pausing development for months waiting for in-person LAN availability, this specification coordinates **two complementary tracks** in a focused **10–14 day sprint**:

1. **Phase 7 Multi-Room MVP (`loci2d`):** Dynamic concurrent room instances on a single shared UDP port, server-side CLI room management with optional per-room access codes, bounded per-room queues ([ADR-0006](../adr/en/0006-two-thread-network-gameloop-separation.md)), and automatic per-match `.loci` replay + network telemetry recording enabled by default.
2. **WAN Playtest Readiness (`sdk-love2d` + `loci-arena`):** Latency/jitter compensation (`ack_movement_sequence_id` input-replay reconciliation, adaptive interpolation buffer, generic delta snapshots + atomic `<= 1,200 B` fragment reassembly, versioned/chunked obstacle sync, and `Ping`→`Pong` RTT correlation) so students can playtest `loci-arena` from home against a temporary VPS or self-hosted operator machine while automatically generating empirical `.loci` and WAN telemetry datasets.

Locking a **single unified `v0.7` wire contract** upfront via [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) prevents breaking `proto/game_packets.proto` twice across both tracks.

---

## 2. Unified `v0.7` Wire Contract (`proto/game_packets.proto`)

Frozen and formalized in **[ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md)** while preserving `SCHEMA_VERSION = 1`:

### 2.1 Capability Negotiation & Controlled Access (`JoinIntent`)
- `JoinIntent.client_capabilities = 4` (`uint32`):
  - Bit `0` (`CAP_VERSIONED_OBSTACLES = 1 << 0`): compact `WorldState` snapshots without repeated static obstacles + versioned `ObstacleSyncChunk` sync.
  - Bit `1` (`CAP_DELTA_STATE = 1 << 1`): generic `last_changed_tick` delta properties/globals + bounded `<= 1,200 B` `WorldStateFragment` delivery.
  - Legacy `v0.6` clients (`client_capabilities = 0`) continue receiving unfragmented full `WorldState` snapshots with all obstacles and properties.
- `JoinIntent.access_token = 5` (`string`): optional per-room invite code for controlled Internet playtests ([ADR-0009 2026-12-20 Amendment](../adr/en/0009-simplified-authentication-and-auto-join-strategy.md)), validated in constant time before allocating any entity or session.

### 2.2 Shared-Port Room Demultiplexing, Session Epoch Isolation & Credential Hygiene
- `GamePacket`: `room_id = 4` (`0` = default/lobby alias), `session_epoch = 5` (`0` pre-join/legacy), `ack_snapshot_tick = 6` (highest applied snapshot tick in the current `session_epoch`; `0` indicates no valid confirmation and alone preserves an already-established server baseline — while the server baseline is `0`, it emits full keyframes), `request_keyframe = 7` (`true` explicitly resets an established baseline to `0` and advances `keyframe_floor_tick` so delayed pre-reset ACKs cannot re-establish stale delta baselines).
- `ServerResponse` echoes `room_id = 4` and `session_epoch = 5` on `joined` and `resumed`. B2-01 adds `uint64 entity_id = 6;` on those successes in `v0.7.1`, with zero on all other responses. Fields 1–5, capabilities and `SCHEMA_VERSION = 1` remain stable.
- `ServerPacket`: `room_id = 8`, `session_epoch = 9` on every outbound envelope (`WorldState`, `WorldStateFragment`, `ServerResponse`, `ObstacleSyncChunk`, `Pong`).
- **Isolation & Hygiene Rules:**
  - A process-wide non-zero `u32` epoch allocator guarantees distinct epochs across fresh joins, grace-period resumes, active `SocketAddr` rebinds, and recycled `room_id` instances (same-address active rejoins preserve `session_epoch` and `last_movement_sequence_id` while resetting `last_acked_snapshot_tick` to `0`).
  - Non-handshake packets validate `room_id` (`0` or `instance_id`) and `session_epoch` (established `v0.7` sessions with `client_capabilities != 0 || seen_nonzero_epoch` reject `session_epoch == 0` as well as mismatched epochs) **before** touching session activity, ACKs, Lua, or replay logs.
  - Empty/whitespace `--access-token` values and conflicting `--access-token` + `--generate-access-token` flags are rejected at startup; `.loci` `ReplayIntentEntry` records strip `access_token`, `session_token`, and `client_capabilities`, and secrets are never emitted to `--log-file`.

### 2.3 Movement-Specific Input ACK (`ServerPacket.ack_movement_sequence_id = 4`)
1. Represents the highest non-zero movement sequence (`MoveIntent` or `MoveToPositionIntent`) consumed by the simulation reflected in that `WorldState` / `WorldStateFragment` snapshot, **including movement intents deliberately rejected by authoritative Lua logic**.
2. Remains unchanged after `PingIntent`, `ActionIntent`, `ObstacleSyncRequest`, and administrative traffic.
3. Resets on grace-period resume or active `SocketAddr` rebind; preserved on same-address active rejoin.
4. Set to `0` on non-snapshot envelopes (`ServerResponse`, `ObstacleSyncChunk`, `Pong`).

### 2.4 Generic Delta Snapshots & Atomic `<= 1,200 B` Fragmentation (`CAP_DELTA_STATE`)
Empirical measurement on `loci-arena` 6-player Round 2 replays (`mata_mata` `681` ticks and `mata_mata_grande` `876` ticks, 44 properties/player) showed compact snapshots still reaching `5,779–7,039 B` (`1,557/1,557` ticks `> 1,200 B`) due to unchanged string properties. With `last_changed_tick` delta tracking (max steady-state delta `1,198 B <= 1,200 B`), single-datagram fit reaches `99.55%` at 1-tick ACK lag, `98.97%` at 3-tick lag, `98.39%` at 6-tick lag, and `83.69%` at 60-tick periodic ACK:
1. **ADR-0016 Agnostic Change Tracking:** `Entity` tracks `name_changed_tick` and `property_changed_tick`, and `Instance` tracks `global_changed_tick` (excluded from canonical hashing).
2. **Self-Healing Delta Delivery:** `WorldState.is_delta = 10` and `WorldState.baseline_tick = 11`. When `0 < baseline_tick < tick`, the server sends all active entities (`id`, `position`, `velocity`, `entity_type`, `radius_bits`) plus only names, properties, and globals with `changed_tick > baseline_tick`. Dropped delta packets never advance `ack_snapshot_tick`, so the next tick automatically self-heals without server-side history ring buffers. Clients that receive a delta without a matching local baseline set `GamePacket.request_keyframe = true` until a keyframe arrives, and emit snapshot ACKs (`ack_snapshot_tick` via `PingIntent` or heartbeat) at least every `<= 150–200 ms` even when idle.
3. **Atomic Fragmentation:** Any `CAP_DELTA_STATE` `WorldState` exceeding `MAX_UDP_DATAGRAM_BYTES = 1200` (initial keyframe or rare combat spike) is split into `ServerPacket.world_state_fragment = 6` (`WorldStateFragment { tick, fragment_index, fragment_count, payload }`) datagrams strictly `<= 1,200 B`. Both server and client enforce `MAX_WORLD_STATE_FRAGMENTS = 64` (`MAX_LOGICAL_WORLD_STATE_BYTES = 72,192 B`); clients cap in-flight fragment memory (max 2 ticks), never mix ticks, and apply atomically.

### 2.5 MTU-Safe Static Obstacle Sync & Strict Budget Rejection
1. **Version Detection:** `WorldState.obstacles_version = 9` (`uint32`), bumped (`wrapping_add(1).max(1)`) on `try_add_static_obstacle`, `remove_static_obstacle`, and value-changing `try_set_obstacle_property`.
2. **Strict `<= 1,200 B` Single-Obstacle Validation (R7):** Individual obstacles or property mutations exceeding `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES - OBSTACLE_CHUNK_FIXED_OVERHEAD` are explicitly rejected without mutating state or bumping `obstacles_version`. Empty obstacle sets emit one clear chunk (`chunk_index: 0, chunk_count: 1, obstacles: []`).
3. **Loss Recovery & Anti-Amplification (R4/R5/R6):** `ObstacleSyncRequest` is accepted only from active `CAP_VERSIONED_OBSTACLES` sessions. Empty `missing_chunks` or `expected_version != current` resends all chunks and updates `last_pushed_obstacles_version`; partial/invalid `missing_chunks` deduplicates via `BTreeSet` and **never** suppresses pending full pushes. Clients use modular `is_u32_version_newer` (`u32::MAX -> 1` wrap-safe) and throttled automatic retries.

### 2.6 Explicit RTT Correlation (`PingIntent` → `ServerPacket.pong = 7`)
- `PingIntent { client_rtt_us = 1 }` reports the client's latest transport RTT in microseconds to the server.
- `Pong { client_sequence_id = 1, client_timestamp = 2, server_tick = 3, server_hold_us = 4 }` is returned for active-session `PingIntent` packets, exposing server hold time from UDP receipt to `Pong` emission so clients separate transport RTT from tick-wait jitter and avoid false RTT samples when `WorldState.tick` coincides with an outbound intent sequence.

---

## 3. Execution Blocks, Roadmap Mapping & Validation Ownership (10–14 Day Sprint)

### Block 1 — Days 1–5: `loci2d` Phase 7 Multi-Room MVP
- **Step 1 (Current Branch — `feat/phase7-adr0022-and-v07-protocol`):**
  - Formalize [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) + [ADR-0009 (2026-12-20 Amendment)](../adr/en/0009-simplified-authentication-and-auto-join-strategy.md) in English and Portuguese.
  - Implement and test the `v0.7` wire contract, generic `last_changed_tick` delta + `WorldStateFragment` (`R1`), `(room_id, session_epoch)` isolation (`R2`), `JoinIntent.access_token` + server `--access-token` / `--generate-access-token` (`R3`), CLI monotonic chunk assembly + automatic retries (`R4`, `R5`), server partial-sync guard (`R6`), strict `<= 1,200 B` obstacle rejection (`R7`), and `Ping`→`Pong` RTT (`R8`).
- **Step 2 (Next Branch — `RoomManager` & Server Ops):**
  - Implement `RoomManager` to allocate, configure (map, script, tick rate, max players, per-room `access_token`), run concurrently, and tear down/recycle isolated `Instance` rooms over one shared UDP port (`room_id = 0` lobby/default compatibility).
  - Satisfy main roadmap items: CLI/admin commands for server-side room creation (printing random invite code), active room listing, player counts, and tick-health metrics (`tick_duration`, `overrun_count`); bounded per-room ingress queues per [ADR-0006](../adr/en/0006-two-thread-network-gameloop-separation.md) so one overloaded room cannot stall others.
  - Enable automatic per-room `.loci` replay recording and per-session `NetworkDiagnostics` + `Pong` RTT/jitter/drop telemetry summaries.
  - Add VPS/self-hosted edge guardrails: per-IP UDP rate-limiting, malformed-packet drop counters, and hard caps on max concurrent rooms and max sessions per room.
- **Block 1 Acceptance Criteria:** Multiple concurrent rooms run on one UDP port with proven cross-room/cross-epoch isolation (`A → B` socket reuse, recycled IDs), bounded queues under load, rate-limit/cap enforcement, authorized-only join tests, and bit-exact `.loci` verification per room.

### Block 2 — Days 6–10: `sdk-love2d` WAN Netcode over `v0.7`
- **B2-01 · Local player identity.** Follow the [server correction plan](phase7-b2-01-authoritative-entity-id-plan.md) before enabling strict WAN mode. Correlate the successful handshake with the pending request, then bind the confirmed entity only when a complete state contains that player. Verify two clients with identical display names, reconnection and legacy behavior against the published server versions.
- **Controlled Schema Sync:** Propagate `proto/game_packets.proto` via `tools/sync_sdk_proto.sh`, verify the loaded runtime Lua protobuf descriptor, and pin the `sdk-love2d` commit/tag consumed by `loci-arena`.
- **WAN Sync & Reconciliation:** Implement `CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE`, `WorldStateFragment` atomic reassembly, delta property/global merge, `GamePacket.request_keyframe = true` missing-baseline recovery, periodic `ack_snapshot_tick` / `PingIntent` cadence (`<= 150–200 ms` even when idle), `(room_id, session_epoch)` filtering, `ack_movement_sequence_id` input reconciliation (`netcode/reconciler.lua`), jitter-adaptive `interpolation_delay` (`66–120 ms`), monotonic `ObstacleSyncChunk` recovery, and `Pong` (`server_hold_us` + `client_rtt_us`) RTT/loss/jitter CSV telemetry (`R8`).
- **Block 2 Acceptance Criteria:** Headless SDK torture suite passes under simulated WAN (`80–120 ms` RTT, jitter, loss/reorder) with bounded reconciliation error, `Pong`-only RTT accuracy, and full obstacle/delta recovery after simulated packet drops.

### Block 3 — Days 11–14: `loci-arena` Integration, Round 3 QA & Controlled Playtest
- **Client Room & Invite Code UI:** Add room ID + invite `access_token` + host/port selection in `loci-arena`.
- **Round 3 Automated QA & Carryover Gate:** Run `loci-arena` `cpu_suite` on both `mata_mata` and `mata_mata_grande` (including `rough` profile: `90 ms` delay, `45 ms` jitter, `12%` loss, `5%` reorder, `1%` burst, `6,200 ms` stall) with strict Round 3 targets:
  - `out_of_bounds`: `0` occurrences (down from `25/5,000`)
  - `sdk_server_kept_moving`: `0` occurrences (down from `7/400`)
  - Replay divergence: `0`
  - Empirical capture: automatic `.loci` (`--verify` passing) + valid `Pong` RTT CSV telemetry
- **Controlled Remote 3v3 Playtest:** Host `loci2d` during a scheduled playtest window (temporary VPS or self-hosted operator machine with port-forwarding) using server-created rooms + random `access_token`s (`R3`), collecting real `.loci` replays and WAN telemetry logs.

---

## 4. Explicit Non-Goals for This Sprint

- Server-side hitbox rollback / lag compensation (top-down 3v3 at 50–120 ms RTT is served well by client prediction + `ack_movement_sequence_id` reconciliation + adaptive interpolation).
- Full Phase 8 production security (persistent user accounts, OAuth/JWT webhooks, DTLS encryption, Lua memory OOM sandboxing, Prometheus/Grafana stack).
