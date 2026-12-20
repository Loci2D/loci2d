# ADR 0022: Unified `v0.7` Wire Protocol for Multi-Room Routing and WAN Synchronization

## Status

Accepted

## Context

Phase 6.5 closed with documented caveats (`v0.6.5-rev.9`), establishing deterministic Lua scripting, modular templates, onboarding docs, and per-session monotonic movement sequence filtering (`ClientSession::last_movement_sequence_id`). Moving into Phase 7 (`v0.7`) requires solving two concurrent architectural needs that share the Protobuf wire contract (`proto/game_packets.proto`):

1. **Multi-Instance Room Routing ([ADR-0002](0002-instance-based-architecture.md)):**
   - Multiple concurrent `Instance` rooms must share a single UDP port to keep VPS deployment and firewall rules simple.
   - Inbound `GamePacket` envelopes currently carry no room identifier, and outbound `ServerResponse` packets do not report the resolved room/instance ID.

2. **WAN Playtest Readiness (40–120 ms RTT, Jitter, and Packet Loss):**
   - Client-side prediction reconciliation needs an authoritative **movement-specific** ACK (`ack_movement_sequence_id`) on every `WorldState` snapshot so clients only prune movement inputs (`MoveIntent` and `MoveToPositionIntent`) actually consumed by the simulation — never heartbeats (`PingIntent`), actions, or admin traffic.
   - Repeating all `StaticObstacleState` entries inside every 30 Hz `WorldState` snapshot reached `1,430 B` in the isolated 6-player benchmark, exceeding a safe `~1,200 B` Internet UDP MTU budget and risking IP fragmentation and amplified packet loss over residential Wi-Fi and mobile links.
   - Simply omitting static obstacles requires explicit capability negotiation (so `v0.6` clients keep working), version change detection, bounded UDP chunking, and client-driven loss recovery.

Evolving the wire contract in two separate breaking passes would force duplicate updates across `loci2d`, `sdk-love2d`, and `loci-arena`. Consistent with [ADR-0004](0004-packet-serialization-format.md), [ADR-0005](0005-cross-language-binary-serialization.md), [ADR-0010](0010-event-sourced-replay-format.md), and [ADR-0013](0013-server-authoritative-destination-steering-and-navigation.md), we freeze a single additive `v0.7` Protobuf contract before building `RoomManager` and WAN SDK features.

## Decision

We extend `proto/game_packets.proto` with an additive, backwards-compatible `v0.7` wire contract built on five pillars:

### 1. Additive Wire Compatibility (`SCHEMA_VERSION = 1` + `JoinIntent.client_capabilities`)
- `SCHEMA_VERSION` remains `1` so existing `v0.6` clients and SDKs continue to connect without immediate upgrades.
- `JoinIntent` gains `uint32 client_capabilities = 4;`.
- Bit `0` (`CAP_VERSIONED_OBSTACLES = 1 << 0`) opts a client into compact `WorldState` snapshots that omit repeated `obstacles` arrays and instead rely on versioned `ObstacleSyncChunk` delivery.
- Clients connecting with `client_capabilities = 0` (legacy `v0.6` behavior) continue receiving full `WorldState.obstacles` on every tick.

### 2. Shared-Port Room Routing (`GamePacket.room_id` and `ServerResponse.room_id`)
- `GamePacket` gains `uint64 room_id = 4;`.
  - `room_id = 0` is reserved as the default/lobby room alias for backwards compatibility with single-room clients and CLI tools.
  - Non-zero values identify the target room managed by the upcoming `RoomManager`.
- `ServerResponse` gains `uint64 room_id = 4;`, populated with the resolved instance ID (`self.id`) on `"joined"` and `"resumed"` responses (`0` on stateless errors such as version mismatch or room-not-found).

### 3. Movement-Specific Snapshot ACK (`ServerPacket.ack_movement_sequence_id`)
- `ServerPacket` gains `uint64 ack_movement_sequence_id = 4;` alongside the existing `oneof payload` (`world_state = 2`, `response = 3`, `obstacle_sync = 5`).
- Contract guarantees:
  1. On `WorldState` envelopes, `ack_movement_sequence_id` exposes `ClientSession::last_movement_sequence_id.unwrap_or(0)` covering **both** `MoveIntent` and `MoveToPositionIntent` ([ADR-0013](0013-server-authoritative-destination-steering-and-navigation.md)).
  2. It advances even when a movement intent is deliberately rejected by authoritative Lua logic, ensuring older delayed packets cannot replay after a stun/root expires.
  3. It remains unchanged after `PingIntent`, `ActionIntent`, `ObstacleSyncRequest`, or administrative traffic, preventing independent heartbeat counters (e.g., `src/bin/client.rs`'s `50000+` heartbeat sequence) from pruning pending client movement inputs.
  4. It follows the exact same connection-epoch reset rules as `last_movement_sequence_id`: reset to `0` on grace-period resume or active `SocketAddr` rebind, and preserved on same-address rejoin.
- On non-snapshot envelopes (`ServerResponse` and `ObstacleSyncChunk`), `ack_movement_sequence_id` is set to `0`.
- To avoid redundant serialization work per client, `GameLoop` encodes `WorldState` bytes **once** per variant (`full` for legacy clients, `compact` for `CAP_VERSIONED_OBSTACLES` clients) and frames each recipient's `ServerPacket` directly with its session-specific `ack_movement_sequence_id` via `encode_world_state_server_packet`.

### 4. Versioned and Chunked Static Obstacle Sync (`obstacles_version`, `ObstacleSyncRequest`, `ObstacleSyncChunk`)
- `WorldState` gains `uint32 obstacles_version = 9;` (present on both full and compact snapshots).
- `Instance::obstacles_version` starts at `0` and increments via `wrapping_add(1).max(1)` whenever static geometry actually changes (`add_static_obstacle`, `remove_static_obstacle` when an entry existed, or `set_obstacle_property` when the stored value changes).
- `ClientIntent` gains `ObstacleSyncRequest obstacle_sync = 7;`:
  ```protobuf
  message ObstacleSyncRequest {
    uint32 expected_version = 1;
    repeated uint32 missing_chunks = 2;
  }
  ```
- `ServerPacket.payload` gains `ObstacleSyncChunk obstacle_sync = 5;`:
  ```protobuf
  message ObstacleSyncChunk {
    uint32 obstacles_version = 1;
    uint32 chunk_index = 2;
    uint32 chunk_count = 3;
    repeated StaticObstacleState obstacles = 4;
  }
  ```
- **Datagram Budgeting & Chunking:** `chunk_static_obstacles` greedily packs `StaticObstacleState` entries so encoded `ServerPacket` datagrams stay within `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES = 1200` bytes (with a solo-item fallback if a single obstacle itself exceeds the budget, guaranteeing forward progress).
- **Empty Geometry Clear Signal:** When an obstacle list is empty (e.g., all dynamic walls were destroyed at `version > 0`, or on an explicit sync request at `version == 0`), the server emits one explicit chunk `{ obstacles_version, chunk_index: 0, chunk_count: 1, obstacles: [] }` so clients clear stale geometry reliably.
- **Loss Recovery & Anti-Amplification:**
  - On join/reconnect with `CAP_VERSIONED_OBSTACLES` (when `obstacles_version > 0`) and whenever `session.last_pushed_obstacles_version != instance.obstacles_version`, the server pushes the full chunk set once and updates `last_pushed_obstacles_version`.
  - If a client observes a version mismatch or misses chunks, it sends `ObstacleSyncRequest`.
  - When `missing_chunks` is empty or `expected_version != current`, the server resends all chunks for the current version.
  - When `missing_chunks` is non-empty for the matching version, indices are deduplicated with a `BTreeSet` (preventing UDP amplification from repeated indices) and out-of-range indices are ignored.

### 5. Canonical Replay and Determinism Isolation
- `ObstacleSyncRequest` is strictly a transport/synchronization request: it never invokes Lua, never advances `last_movement_sequence_id`, and is never recorded in `.loci` replay files.
- `obstacles_version`, `client_capabilities`, `last_pushed_obstacles_version`, and `ack_movement_sequence_id` are excluded from `compute_canonical_state_hash`, keeping existing `.loci` recordings verified by the replay determinism suite ([ADR-0010](0010-event-sourced-replay-format.md)) bit-exact.

## Consequences

**Positive:**
- **Single Coordinated Protocol Bump:** Multi-room routing, WAN reconciliation, and MTU-safe obstacle replication land together in one additive schema without breaking `v0.6` clients or replays.
- **Accurate Reconciliation:** `ack_movement_sequence_id` prevents false pruning of unacknowledged movement inputs when heartbeats or actions interleave.
- **WAN MTU Safety & Resilience:** Compact `WorldState` snapshots eliminate recurring static geometry overhead, while bounded `<= 1,200 B` chunks with deduplicated retry recover cleanly from UDP loss.
- **Low Per-Tick CPU Overhead:** Shared `WorldState` pre-encoding avoids re-serializing identical entity states per recipient.

**Negative:**
- **Two Snapshot Variants When Mixed Clients Coexist:** While both legacy (`client_capabilities = 0`) and `v0.7` (`CAP_VERSIONED_OBSTACLES`) clients share a match, the server encodes both a compact and a full `WorldState` buffer for that tick.
- **Client Reassembly State:** Clients opting into `CAP_VERSIONED_OBSTACLES` must buffer and reassemble `ObstacleSyncChunk` frames per `obstacles_version` and trigger retry requests upon timeout/mismatch.
- **Deferred Multi-Room Execution:** Shared-port routing (`room_id`) is defined on the wire here, while concurrent `RoomManager` execution, automatic per-room `.loci` recording, and VPS UDP edge rate-limiting remain in the next Phase 7 step.
