# ADR 0022: Unified `v0.7` Wire Protocol for Multi-Room Routing and WAN Synchronization

## Status

Accepted (Revised `2026-12-20` after PR #74 empirical Arena measurement)

The [B2-01 amendment](#b2-01) and [correction plan](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md) were approved for implementation on `2026-12-25`. The published `v0.7.0` contract remains the compatibility baseline. A separate PR will implement the server change for `v0.7.1`.

## Context

Phase 6.5 closed with documented caveats (`v0.6.5-rev.9`), establishing deterministic Lua scripting, modular templates, onboarding docs, and per-session monotonic movement sequence filtering (`ClientSession::last_movement_sequence_id`). Moving into Phase 7 (`v0.7`) requires solving three concurrent architectural needs that share the Protobuf wire contract (`proto/game_packets.proto`):

1. **Multi-Instance Room Routing & Epoch Isolation ([ADR-0002](0002-instance-based-architecture.md), [ADR-0009](0009-simplified-authentication-and-auto-join-strategy.md)):**
   - Multiple concurrent `Instance` rooms must share a single UDP port to keep hosting simple on a temporary VPS or self-hosted operator machine.
   - Inbound `GamePacket` and outbound `ServerPacket` envelopes must identify both the resolved `room_id` and a non-zero `session_epoch` so late packets from a previous room, recycled room ID, or prior socket binding cannot corrupt the current session's entities, geometry, or ACK state.
   - Controlled ephemeral Internet playtests require server-side room creation with an optional per-room `JoinIntent.access_token` (per the `2026-12-20` Amendment to [ADR-0009](0009-simplified-authentication-and-auto-join-strategy.md)).

2. **WAN Playtest Readiness Under Real `loci-arena` Load (40–120 ms RTT, Jitter, and Packet Loss):**
   - Client-side prediction reconciliation needs an authoritative **movement-specific** ACK (`ack_movement_sequence_id`) on every `WorldState` snapshot so clients only prune movement inputs (`MoveIntent` and `MoveToPositionIntent`) actually consumed by the simulation — never heartbeats (`PingIntent`), actions, or sync traffic.
   - Empirical measurement on two 6-player `loci-arena` Round 2 replays (`mata_mata` and `mata_mata_grande`, 44 string properties per player) showed that omitting static obstacles alone still produced compact `WorldState` packets of `5,779–7,039 B` (`1,557/1,557` ticks above `1,200 B`). Over 96% of those bytes came from re-sending unchanged key-value `properties` 30 times per second.
   - In accordance with [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md), Rust must remain completely agnostic of game-specific fields (`hp`, `mana`, `team`, etc.), so bandwidth reduction must be achieved generically via per-property/global change ticks (`last_changed_tick`) paired with bounded `<= 1,200 B` atomic `WorldStateFragment` delivery for keyframes and rare combat spikes.
   - Static obstacle chunks must strictly enforce the `<= 1,200 B` UDP datagram budget (explicitly rejecting oversized single obstacles rather than silently overflowing MTU), and RTT telemetry must use an explicit `PingIntent` → `Pong` exchange rather than colliding with `WorldState.tick`.

Evolving the wire contract in separate breaking passes would force duplicate updates across `loci2d`, `sdk-love2d`, and `loci-arena`. Consistent with [ADR-0005](0005-cross-language-binary-serialization.md) (which superseded [ADR-0004](0004-packet-serialization-format.md)), [ADR-0010](0010-event-sourced-replay-format.md), and [ADR-0013](0013-server-authoritative-destination-steering-and-navigation.md), we freeze a single additive `v0.7` Protobuf contract before implementing `RoomManager` and WAN SDK features.

## Decision

We extend `proto/game_packets.proto` with an additive, backwards-compatible `v0.7` wire contract built on seven pillars:

### 1. Additive Capability Negotiation (`SCHEMA_VERSION = 1` + `JoinIntent.client_capabilities`)
- `SCHEMA_VERSION` remains `1` so existing `v0.6` clients and SDKs continue to connect without immediate upgrades.
- `JoinIntent` gains `uint32 client_capabilities = 4;` and `string access_token = 5;`.
- Capability bits:
  - Bit `0` (`CAP_VERSIONED_OBSTACLES = 1 << 0`): opts a client into compact `WorldState` snapshots without repeated `obstacles` arrays, using versioned `ObstacleSyncChunk` delivery instead.
  - Bit `1` (`CAP_DELTA_STATE = 1 << 1`): opts a client into generic `last_changed_tick` delta `WorldState` snapshots (`is_delta`, `baseline_tick`) and `<= 1,200 B` `WorldStateFragment` atomic reassembly.
- Clients connecting with `client_capabilities = 0` (legacy `v0.6` behavior) continue receiving unfragmented full `WorldState` snapshots with all obstacles and properties on every tick.

### 2. Shared-Port Room Routing, Epoch Isolation & Controlled Access
- `GamePacket` gains:
  - `uint64 room_id = 4;` (`0` reserved as default/lobby alias for backwards compatibility).
  - `uint32 session_epoch = 5;` (`0` on pre-join or legacy clients; echoed from `ServerResponse` once joined).
  - `uint64 ack_snapshot_tick = 6;` (highest applied snapshot tick in the current `session_epoch`; `0` indicates no valid confirmation and alone preserves an already-established server baseline — while the server baseline is `0`, it emits full keyframes).
  - `bool request_keyframe = 7;` (`true` explicitly resets an established `last_acked_snapshot_tick` to `0` and advances `ClientSession::keyframe_floor_tick` to the current tick so delayed pre-reset `ack_snapshot_tick` values cannot re-establish a stale delta baseline).
- `ServerResponse` gains `uint64 room_id = 4;` and `uint32 session_epoch = 5;`.
- `ServerPacket` gains `uint64 room_id = 8;` and `uint32 session_epoch = 9;` on every outbound envelope (`WorldState`, `WorldStateFragment`, `ServerResponse`, `ObstacleSyncChunk`, `Pong`).
- **Epoch & Room Validation:** A process-wide non-zero `u32` epoch allocator guarantees distinct epochs across fresh joins, grace-period resumes, active `SocketAddr` rebinds, and recycled `room_id` instances (same-address active rejoins preserve `session_epoch` and `last_movement_sequence_id` while resetting `last_acked_snapshot_tick` to `0`). Non-handshake packets must pass `(room_id, session_epoch)` validation **before** touching session activity (`last_seen`), ACKs, Lua simulation, or replay logs: `room_id` must be `0` or match the active instance ID, and established `v0.7` sessions (`client_capabilities != 0 || seen_nonzero_epoch`) reject `session_epoch == 0` as well as any mismatched non-zero epoch (preserving legacy `client_capabilities == 0` clients). Both server and `v0.7` clients discard mismatched envelopes.
- **Controlled Access ([ADR-0009 Amendment](0009-simplified-authentication-and-auto-join-strategy.md)):** When an `Instance` is configured with a server-side `access_token` (non-empty after trimming; `--access-token` and `--generate-access-token` reject empty/whitespace tokens and conflicting combinations), `JoinIntent.access_token` is checked in constant time (unless resuming an existing `session_token`) **before** allocating any entity or session.

<a id="b2-01"></a>

#### Amendment of 2026-12-25 — B2-01 · Authoritative local player identity

The server already binds each admitted session to one entity under [ADR-0008](0008-session-lifecycle-and-client-identity.md). Two clients named `player_A` received distinct entities on `v0.7.0`, yet both copies of SDK `v0.6.9` selected the first entity with that name. Names may repeat, change or be omitted in deltas. Requiring unique names would impose game policy. Including a recipient ID in each snapshot would complicate shared snapshot encoding. We choose **option C**, returning the existing binding at handshake time.

**Wire decision.** Append `uint64 entity_id = 6;` to `ServerResponse` only. Every successful `joined` or `resumed` response carries the nonzero `JoinResult::entity_id()`, including for clients advertising zero capabilities. Every other response uses zero, including session-bound errors. Proto3 may omit zero on the wire. Preserve fields 1–5, `SCHEMA_VERSION = 1`, capabilities, the envelope and the [ADR-0009 handshake](0009-simplified-authentication-and-auto-join-strategy.md). The ID grants no authority to send commands for an entity. The server continues to resolve the sender through the session. Simulation, canonical hashes and replay v1/v2 stay unchanged.

**Scope and lifetime.** Interpret the ID within the current connection, resolved room and session epoch. Active same-address rejoin preserves the entity and epoch. Grace resume and active rebind preserve the entity and allocate a fresh epoch. Fresh admission after expiry allocates a new entity and epoch. A recycled room can reuse a numeric entity ID. Never infer ownership from a token, packet order, movement ACK or numeric ordering of IDs. Treat the session token as opaque.

**R-01 · Option B — Validate by response category.** Preserve the [RoomManager rejection scopes](../../../src/game_loop/tick.rs#L607-L632) of `v0.7.0`. The client checks the peer, response structure and agreement between the envelope and response on sequence, room and epoch. Classify by status and scope before changing credentials, identity, pending attempts, watchdog, RTT or callbacks. Use protocol markers such as `rejected:` and treat the reason as display text. These rules need no additional wire field.

| Modern response | Validation and permitted effect |
|---|---|
| `joined` / `resumed` | Require a live join attempt and its request sequence, a nonempty token, a nonzero epoch and the requested room. Alias `0` resolves to a nonzero room. Apply the identity policy below before committing the binding. |
| `Unbound` rejection | Require `rejected:`, the live join sequence, room and epoch `0/0`, zero entity ID and an empty token. Even for an explicit room, report and conclude only that attempt. Preserve any active session and its watchdog. |
| `SessionBound` rejection or asynchronous session error | Require the active room and epoch, zero entity ID and an empty token. Dispatch to the session handler. An error sequence may be a tick. A numeric match cannot confirm or cancel a join. |

Discard invalid, unrelated or superseded replies without effects. Keep retries distinguishable even on the same socket. A missing room, unresolved default alias or stale gameplay epoch still causes a silent drop. Timeout alone cannot establish the cause. Select legacy handling explicitly, never from `0/0` alone.

**R-02 · Option B — Reconnection by attempt purpose.** The SDK preserves the purpose across retries. Initial admission never emits `on_reconnected(entity_id)`, even when losing `joined` leads to a [same-address rejoin](../../../src/world/instance.rs#L1358-L1387) returning `resumed`. Explicit resume through `resume` or token-bearing `connect` emits the callback only after confirming continuity of the requested session. During automatic recovery after losing a usable connection, the callback signals restored usability, including fresh admission after expiry. In that case discard the previous session's state.

Apply R-01 before evaluating continuity. Under `v0.7.0` semantics compare the returned opaque token with the original in the context of the server and room and check the previous ID when known. The status `resumed` alone cannot establish continuity. Preserve SDK ADR-0003 by consuming the event exactly once before invoking game code and only when `get_my_entity()` already returns the refreshed `PLAYER`. See the [R-02 rules and acceptance cases](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md#r-02).

**R-03 · Option B — Confirmed session and player availability.** The SDK models the connection lifecycle with four internal states, independent of the purpose defined in R-02. Starting an attempt moves from `DISCONNECTED` to `JOIN_PENDING`. A success validated under R-01 stops `JoinIntent` retries and enters `AWAITING_STATE`. The session already runs its heartbeat and watchdog. Until the SDK atomically applies a valid state containing the confirmed `PLAYER`, `get_my_entity()` returns `nil` and prediction and gameplay commands remain suspended. Only then does the SDK enter `READY` and become eligible to deliver the R-02 callback.

The synchronization deadline is independent of the transport watchdog. Receiving a `Pong` cannot extend that deadline. With `CAP_DELTA_STATE`, follow the cadence and limits in §4, acknowledge only applied states and issue bounded `request_keyframe` requests when a delta lacks a valid baseline. Prevent tick regression within a binding, including tick zero. If the player disappears from a valid state, return to `AWAITING_STATE` and preserve identity while the session remains valid. Restoring the player within that session alone never triggers another `on_reconnected`. The [R-03 plan](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md#r-03) details transitions and the exit on persistent failure. No additional message is required.

**Compatibility.** Strict WAN mode requires server `v0.7.1` or later implementing this contract. Missing or zero identity on a correlated success is an explicit incompatibility. Only an explicitly enabled legacy mode may fall back to an exact name match on a complete state with a single matching `PLAYER`. Ambiguity must fail without selecting a player. An authoritative ID always takes precedence. Legacy readers can ignore field 6 and retain their previous behavior.

See the [B2-01 correction plan](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md) for validation, rollout and the boundary between server and SDK work.

### 3. Movement-Specific Snapshot ACK (`ServerPacket.ack_movement_sequence_id`)
- `ServerPacket` exposes `uint64 ack_movement_sequence_id = 4;` alongside the `oneof payload` (`world_state = 2`, `response = 3`, `obstacle_sync = 5`, `world_state_fragment = 6`, `pong = 7`).
- Contract guarantees:
  1. On `WorldState` and `WorldStateFragment` envelopes, `ack_movement_sequence_id` exposes `ClientSession::last_movement_sequence_id.unwrap_or(0)` covering **both** `MoveIntent` and `MoveToPositionIntent` ([ADR-0013](0013-server-authoritative-destination-steering-and-navigation.md)).
  2. It advances even when a movement intent is deliberately rejected by authoritative Lua logic, ensuring older delayed packets cannot replay after a stun/root expires.
  3. It remains unchanged after `PingIntent`, `ActionIntent`, `ObstacleSyncRequest`, or administrative traffic, preventing independent heartbeat counters (e.g., `src/bin/client.rs`'s `50000+` heartbeat sequence) from pruning pending client movement inputs.
  4. It follows the exact same connection-epoch reset rules as `last_movement_sequence_id`: reset to `0` on grace-period resume or active `SocketAddr` rebind, and preserved on same-address rejoin.
- On non-snapshot envelopes (`ServerResponse`, `ObstacleSyncChunk`, `Pong`), `ack_movement_sequence_id` is set to `0`.

### 4. Generic Delta Snapshots & Atomic `<= 1,200 B` Fragmentation (`CAP_DELTA_STATE`)
- **Agnostic Change Tracking ([ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md)):** `Entity` tracks `name_changed_tick` and `property_changed_tick: BTreeMap<String, u64>`, and `Instance` tracks `global_changed_tick: BTreeMap<String, u64>`. Mutation helpers only stamp `active_tick` when a stored value actually changes.
- **Self-Healing Delta Generation:** `WorldState` gains `bool is_delta = 10;` and `uint64 baseline_tick = 11;`. When `target.delta_state` is enabled and `0 < baseline_tick < tick`, `Instance::create_delta_snapshot` emits all active entities (`id`, `position`, `velocity`, `entity_type`, `radius_bits`) plus only names, entity properties, and globals with `changed_tick > baseline_tick`. If a delta packet is dropped, `ack_snapshot_tick` does not advance and the next tick automatically re-includes all changes since `baseline_tick` with zero server-side history ring buffers.
- **Per-Variant Caching & Framing:** `GameLoop` encodes `WorldState` once per distinct `(include_obstacles, baseline_tick)` needed in that tick and frames per-session envelopes (`encode_world_state_server_packet`).
- **Atomic Fragmentation & Bounded Size:** When an encoded `ServerPacket { WorldState }` for a `CAP_DELTA_STATE` client exceeds `MAX_UDP_DATAGRAM_BYTES = 1200` (e.g., initial keyframe or rare combat spike), `encode_or_fragment_world_state_packets` splits the serialized `WorldState` bytes into `WorldStateFragment { tick, fragment_index, fragment_count, payload }` datagrams each strictly `<= 1,200 B`. Both server and client enforce `MAX_WORLD_STATE_FRAGMENTS = 64` (`MAX_LOGICAL_WORLD_STATE_BYTES = 72,192 B`); oversized snapshots are rejected explicitly rather than truncated. Clients cap in-flight fragment memory (max 2 pending ticks), never mix ticks, apply decoded snapshots atomically, and set `GamePacket.request_keyframe = true` if a delta arrives without a valid local baseline.
- **WAN ACK Cadence:** To keep `baseline_tick` fresh and preserve single-datagram fit on real WAN links, `CAP_DELTA_STATE` clients/SDKs should emit periodic snapshot ACKs (`ack_snapshot_tick` via `PingIntent` or idle heartbeat) at least every `<= 150–200 ms`, even when no player movement or action is occurring.

### 5. Versioned and Chunked Static Obstacle Sync (`obstacles_version`, `ObstacleSyncRequest`, `ObstacleSyncChunk`)
- `WorldState` gains `uint32 obstacles_version = 9;` (present on both full and delta snapshots).
- `Instance::obstacles_version` starts at `0` and increments via `wrapping_add(1).max(1)` whenever static geometry actually changes (`try_add_static_obstacle`, `remove_static_obstacle` when an entry existed, or `try_set_obstacle_property` when the stored value changes).
- `ClientIntent` gains `ObstacleSyncRequest obstacle_sync = 7;` and `ServerPacket.payload` gains `ObstacleSyncChunk obstacle_sync = 5;`.
- **Strict Datagram Budget (R7):** `validate_single_obstacle_budget` and `chunk_static_obstacles` enforce that every individual `StaticObstacleState` and every encoded `ServerPacket { ObstacleSyncChunk }` stays strictly within `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES = 1200` bytes. Oversized individual obstacles or property updates are explicitly rejected without mutating state or bumping `obstacles_version` (no oversized solo-item fallback and no silent truncation).
- **Empty Geometry Clear Signal:** When an obstacle list is empty, the server emits one explicit chunk `{ obstacles_version, chunk_index: 0, chunk_count: 1, obstacles: [] }` so clients clear stale geometry reliably.
- **Loss Recovery, Anti-Amplification & Monotonicity:**
  - `ObstacleSyncRequest` is only processed for active sessions with `CAP_VERSIONED_OBSTACLES`.
  - When `missing_chunks` is empty or `expected_version != current`, the server resends all chunks for the current version and updates `last_pushed_obstacles_version`.
  - Partial/invalid `missing_chunks` requests deduplicate indices via `BTreeSet`, ignore out-of-range indices, and **do not** mark `last_pushed_obstacles_version` as pushed (preserving pending full automatic updates).
  - Clients apply modular serial-number comparison (`is_u32_version_newer`, supporting `u32::MAX -> 1` wrap-around) so delayed older chunks never overwrite newer geometry or disrupt newer in-progress assemblies.

### 6. Explicit `PingIntent` → `Pong` RTT Correlation
- `PingIntent` gains `uint32 client_rtt_us = 1;` so clients can report their latest measured transport RTT in microseconds to the server (`ClientSession::last_reported_rtt_us`).
- `ServerPacket.payload` gains `Pong pong = 7;` (`client_sequence_id = 1`, `client_timestamp = 2`, `server_tick = 3`, `server_hold_us = 4`).
- Active sessions sending `PingIntent` receive a correlated `Pong` echoing `GamePacket.sequence_id`, `GamePacket.timestamp`, the server's latest simulated tick, and `server_hold_us` (microseconds elapsed from UDP packet receipt to `Pong` emission).
- Clients must compute RTT exclusively from `Pong.client_sequence_id` (or `ServerResponse.sequence_id` for join/rejection), subtracting `server_hold_us` to isolate network transport RTT from server tick-wait jitter, and never matching `WorldState.tick` (`ServerPacket.sequence_id`) against outbound intent sequences.

### 7. Canonical Replay and Determinism Isolation
- `ObstacleSyncRequest`, `PingIntent`, `Pong`, `session_epoch`, `ack_snapshot_tick`, `request_keyframe`, `name_changed_tick`, `property_changed_tick`, `global_changed_tick`, `obstacles_version`, `client_capabilities`, `last_pushed_obstacles_version`, and `ack_movement_sequence_id` are excluded from `compute_canonical_state_hash` and `.loci` replay recordings, keeping existing `.loci` recordings verified by the determinism suite ([ADR-0010](0010-event-sourced-replay-format.md)) bit-exact.
- Before recording `JoinIntent` into `.loci` `ReplayIntentEntry` logs, `access_token`, `session_token`, and `client_capabilities` are stripped (preserving `player_name` for deterministic replay), and server `--access-token` / `--generate-access-token` secrets are never written to `--log-file`.

## Consequences

**Positive:**
- **Real `loci-arena` WAN Fit:** Across `1,557` measured 6-player 3v3 combat ticks (`681` + `876` ticks on `mata_mata` / `mata_mata_grande`, max steady-state delta `1,198 B <= 1,200 B`), generic `last_changed_tick` deltas achieve `99.55%` single-datagram fit at 1-tick ACK lag, `98.97%` at 3-tick lag, `98.39%` at 6-tick lag, and `83.69%` at 60-tick periodic ACK — while keyframes and rare spikes stay strictly `<= 1,200 B` via atomic `WorldStateFragment` delivery, with zero game-specific logic in Rust.
- **Session & Room Safety:** `(room_id, session_epoch)` envelope isolation eliminates cross-room and cross-epoch ACK/state corruption, and `JoinIntent.access_token` enables controlled Internet playtests without premature Phase 8 auth complexity.
- **Hard MTU & RTT Integrity:** Strict `<= 1,200 B` single-obstacle validation removes MTU overflow contradictions, and explicit `Pong` correlation eliminates false RTT samples.

**Negative:**
- **Per-Variant Snapshot Encoding:** When clients have different `(include_obstacles, baseline_tick)` states, the server encodes one `WorldState` buffer per distinct active variant in that tick.
- **Client Reassembly & Cache State:** Clients opting into `CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE` must maintain cached entity/global maps, bounded `WorldStateFragment` buffers, and monotonic `ObstacleSyncChunk` reassembly with throttled retries.
- **Deferred Multi-Room Execution:** Concurrent `RoomManager` execution, automatic per-room `.loci` recording, and VPS UDP edge rate-limiting remain in Phase 7 Step 2.

## Amendment — Level 1 Full Snapshot as a First-Class Mode (`#103`)
`JoinIntent.client_capabilities = 0` is officially supported as **Level 1 (Full Snapshot)** in the 3-level progressive synchronization ladder (`0`: Full Snapshot, `1`: Versioned Obstacles, `3`: Full WAN Delta + Fragmentation) — not merely legacy `v0.6` compatibility. Level 1 clients retain full `v0.7` session guarantees (`room_id`, `session_epoch`, authoritative `entity_id`, `ack_movement_sequence_id`, and `Pong` RTT) and can coexist in the same room with Level 3 WAN clients. See [`docs/guides/custom-client-protocol.md`](../../guides/custom-client-protocol.md).
