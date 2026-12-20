# ADR 0023: Shared-Port UDP Demultiplexer, Bounded Room Queues, and `RoomManager` Lifecycle

## Status

Proposed (Phase 7 Step 2 — Pending Architectural Review)

Evolves [ADR-0006](0006-two-thread-network-gameloop-separation.md) while preserving [ADR-0002](0002-instance-based-architecture.md), [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md), [ADR-0010](0010-event-sourced-replay-format.md), [ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md), [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md), and [ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md).

## Context

[ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md) froze the `v0.7` wire contract (`room_id`, `session_epoch`, `access_token`, delta snapshots, chunked obstacles, and `Pong` RTT) in Phase 7 Block 1 Step 1. However, the server process still executes a **single** `Instance` wired to an **unbounded** `std::sync::mpsc::channel`, with no per-IP UDP rate limiting, no room admission cap, no per-room operator lifecycle, and no live tick-health metrics.

Phase 7 Block 1 Step 2 ([phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md), execution blueprint in [phase7-step2-room-manager-plan.md](../../roadmap-specs/phase7-step2-room-manager-plan.md)) must run multiple isolated rooms concurrently on one UDP port with bounded memory, predictable tick timing, automatic per-room `.loci` recordings, and operator-only room management suitable for ephemeral invite-only Internet playtests.

### Alternatives Considered

| Approach | Why Chosen / Rejected |
|---|---|
| **`std::thread` per room + 1 shared UDP demux thread + bounded `mpsc::sync_channel` (`try_send`)** | **Chosen.** Zero new dependencies (`Cargo.toml` unchanged, offline locked builds preserved), complete `mlua::Lua` VM isolation per room thread, simple lock-free metrics, and strict non-blocking drop semantics when one room stalls or overflows. Matches Phase 7 MVP scale (`<= 16` concurrent rooms). |
| `tokio` async runtime + task pool | Rejected for Phase 7 Step 2. Introducing `tokio` adds a large dependency tree, risks complicating offline/reproducible builds, and mixes synchronous CPU-bound Lua ticks with async executors without solving any bottleneck at 1–16 rooms. Remains the documented migration path when room counts grow into the hundreds. |
| Bounded `mpsc::sync_channel` with blocking `send()` | Rejected. A single overloaded or stalled room would apply back-pressure directly to the shared UDP receiver thread, starving all healthy rooms on the same port. |
| Single shared game-loop thread ticking all rooms sequentially | Rejected. A heavy Lua frame or overrun in one room would directly delay ticks and inflate `Pong.server_hold_us` in every other room. |

## Decision

### 1. Concurrency Model and Zero-New-Dependency Architecture
- **Shared Network Thread (`run_demux_server`):** One OS thread reads UDP datagrams from the single shared `Arc<UdpSocket>` using a short read timeout (`50 ms`) so shutdown joins cleanly without leaving detached reader threads.
- **One Dedicated Thread per Room:** Each active room owns its own `Instance`, `mlua::Lua` VM ([ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md)), `GameLoop`, optional `ReplayRecorder` ([ADR-0010](0010-event-sourced-replay-format.md)), optional `CsvTelemetryWriter`, and `mpsc::Receiver<InboundClientPacket>`.
- **Bounded Ingress Queues (`mpsc::sync_channel`):** Each room queue has a fixed capacity (default `ROOM_QUEUE_CAPACITY = 1024`, must be `>= 1`). The demux thread **always** uses non-blocking `try_send`. On `TrySendError::Full`, the packet is dropped immediately, incrementing both the room's `ingress_queue_dropped` counter and the global `EdgeMetrics.queue_full_dropped` counter. On `TrySendError::Disconnected`, the packet is dropped silently and counted under `unknown_room_dropped`.
- **Hard Room Cap:** `RoomManager` enforces `MAX_ROOMS` (default `16`, must be `>= 1`) across concurrently running rooms.

### 2. Shared-Port `RoutingTable` and `room_id = 0` Semantics
- The demux thread holds an `Arc<RwLock<RoutingTable>>` containing:
  - `routes: HashMap<u64, RoomRoute>` (`tx: mpsc::SyncSender<InboundClientPacket>`, `metrics: Arc<RoomMetrics>`).
  - `default_room_id: Option<u64>`.
- **Default Alias Resolution:** Inbound packets with `room_id == 0` resolve to `default_room_id`. If `default_room_id` is `None`, packets targeting `0` are treated as targeting an unknown room.
- **No Silent Fallback on Destruction:** When the current default room is destroyed or shuts down, `default_room_id` is cleared to `None` rather than silently redirecting legacy `room_id = 0` traffic into a different unrelated room.
- **Room ID Allocation & Reuse:** `RoomManager` allocates monotonically increasing non-zero `u64` room IDs by default and may optionally accept an explicit unused non-zero ID (for deterministic tests and operator tooling). Reusing a previously destroyed `room_id` remains epoch-safe because `GLOBAL_SESSION_EPOCH` ([ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md)) assigns globally distinct non-zero `u32` epochs across the entire process.
- **Cross-Room `SocketAddr` Isolation (`A -> B`):** Each room maintains an independent `Instance::sessions` table and `room_id`. A client disconnecting from Room A and joining Room B with the same `SocketAddr` receives a distinct `(room_id, session_epoch)` envelope; stale packets tagged for Room A are discarded either at the router (if Room A is gone) or inside Room B's `room_matches` / epoch validator.

### 3. Edge Guardrails, Anti-Amplification, and Per-Room Player Caps
Consistent with the [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md):
- **Per-IP Token-Bucket Rate Limiter (`IpRateLimiter`):** Applied in the demux thread by source `IpAddr` **before** Protobuf decoding to minimize CPU work under flood.
  - Defaults: `RATE_LIMIT_PPS = 300` packets/sec and `RATE_LIMIT_BURST = 120` packets (sized so multiple players sharing a single NAT/CGNAT IP at 30 Hz — including movement, actions, 150 ms WAN ACKs, and obstacle sync bursts — do not trigger false positives).
  - **Bounded Memory Against Spoofed IPs:** The tracker map is capped at `MAX_TRACKED_IPS = 4096`. Entries idle for `>= 60 s` are evicted lazily when inserting a new IP; if the map remains full, the least-recently-seen entry is evicted so memory stays strictly bounded.
- **Malformed Packet Handling:** Datagrams that fail `GamePacket::decode` or lack `intent` are dropped silently (zero outbound response) and increment `EdgeMetrics.malformed_dropped`, with warnings rate-limited per window to prevent log flooding.
- **Unknown-Room Anti-Amplification Policy:**
  - Non-`JoinIntent` packets targeting an unknown/closed `room_id` are **dropped silently** and increment `EdgeMetrics.unknown_room_dropped`.
  - **Proposed for Review:** `JoinIntent` targeting an unknown/closed `room_id` may either emit a small rate-limited `ServerResponse { status: "rejected: Room not found", room_id: 0, session_epoch: 0 }` (better operator/player UX for typos) or drop silently (strictest zero-amplification posture). The draft recommends the small rejected response **only** after passing `IpRateLimiter`, and explicitly flags this choice for review.
- **Per-Room `max_players` Enforcement (`Instance`):**
  - `Instance` adds `max_players: Option<usize>` (`try_with_max_players`, rejecting `0`; default `MAX_PLAYERS_PER_ROOM = 16` via `RoomManager`).
  - Admission check executes on `JoinIntent` **after** `schema_version` and `access_token` validation and **before** allocating any entity or session.
  - Active occupancy counts `sessions.len() + disconnected_sessions.len()` (preserving reserved slots for players inside their grace period). Existing `session_token` resumes and same-`SocketAddr` active rejoins are **exempt** from rejecting as full.

### 4. Room Lifecycle, Automatic `.loci` Recording, and Backwards Compatibility
- **Route-First Teardown Ordering:** Destroying a room (`destroy_room(id)` or `shutdown_all()`) executes in strict order:
  1. Remove `id` from `RoutingTable` (and clear `default_room_id` if it matched `id`).
  2. Set the room's `running` flag to `false` and drop the router's `SyncSender` so no further ingress arrives.
  3. Join the room thread so `GameLoop` completes its current tick and flushes `.loci` replay and CSV telemetry files completely.
  4. Remove the room handle from `RoomManager`.
- **Automatic Per-Room Replay Isolation:** When `--replays-dir <DIR>` is configured (or per-room `--record <FILE>` is passed), each room records exclusively to its own `.loci` file. Automatic naming uses `room_<id>_<sanitized_map>_seed<seed>_<utc_ts_ms>.loci`, sanitizing map characters to `[a-zA-Z0-9_-]`. Replay recording inherits Phase 7 Step 1's P1.2 sanitization (`access_token`, `session_token`, and `client_capabilities` stripped from every `ReplayIntentEntry`).
- **Backwards Compatibility (Single-Room vs Multi-Room):**
  - Default startup (without `--multi-room` / `--no-default-room`) creates Room `1` as the default room (`room_id = 0` routes to `1`), honors all existing flags (`--record`, `--record-csv`, `--access-token`, `--generate-access-token`, `--script-path`, `--map`, `--seed`), and preserves expected startup log markers (`Bound to ...`, `Server running`).
  - In default single-room mode, `MatchState::Ended` on Room `1` triggers graceful process shutdown (preserving existing E2E tests and `loci-arena` automated suites).
  - In `--multi-room` mode (or with `--no-default-room`), `MatchState::Ended` terminates and flushes **only that room's loop** without shutting down the server process or other active rooms.

### 5. Lock-Free Metrics and Operator-Only Console Administration
- **Zero-Lock Hot-Path Metrics:**
  - `RoomMetrics` uses only atomics (`AtomicU64`/`AtomicU32`/`AtomicU8`) updated once per tick by the room's `GameLoop` (no `Mutex` in simulation or network paths): `current_tick`, `last_tick_duration_us`, `total_tick_duration_us`, `max_tick_duration_us`, `overrun_count`, `active_players`, `grace_players`, `entity_count`, `ingress_queue_dropped`, `pongs_sent`, `reported_rtt_samples`, `reported_rtt_sum_us`, `reported_rtt_max_us`, and room lifecycle state (`Starting`, `Running`, `Ended`, `Stopping`).
  - `EdgeMetrics` tracks global demux counters: `packets_received`, `rate_limited_dropped`, `malformed_dropped`, `unknown_room_dropped`, and `queue_full_dropped`.
  - Per-room `Arc<NetworkDiagnostics>` remains accessible for movement sequence drop telemetry (`movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`).
- **Operator Console Commands (`stdin` only — never exposed over UDP):**
  - `create-room`, `rooms` / `list`, `metrics [room_id]` / `stats [room_id]`, `destroy-room <id>`, `default-room <id|none>`, `help`, plus existing `stop` / `quit` / `exit` / `q`.
  - **Secret Hygiene:** Generated or supplied `access_token` values are **never** written to `--log-file` or structured `log_info!`/`log_warn!` lines. Generated invite codes are printed exclusively via operator `println!`, and raw console command strings containing `--access-token` are never echoed into logs.

## Consequences

**Positive:**
- **Fault & Performance Isolation:** One overloaded room or slow Lua tick cannot stall UDP reception or inflate tick jitter/RTT in sibling rooms.
- **Strictly Bounded Resources:** Fixed room cap, bounded per-room ingress queues, bounded IP rate-limit table, and per-room `max_players` caps prevent unbounded memory growth during public invite-only playtests.
- **Zero New Dependencies & Frozen Wire Schema:** `Cargo.toml` and `proto/game_packets.proto` remain untouched; Step 2 builds directly on Step 1's `v0.7` contract.
- **Clean Replay & E2E Compatibility:** Default single-room mode remains drop-in compatible with `loci-arena` and existing CLI E2E tests while enabling dynamic multi-room operation via `--multi-room`.

**Negative:**
- **OS Thread Overhead:** Each active room consumes one OS thread (~8 MB virtual stack default). Appropriate for Phase 7 (`<= 16` rooms); hundreds of concurrent rooms will require revisiting the async migration noted in [ADR-0006](0006-two-thread-network-gameloop-separation.md).
- **Shared-NAT Rate-Limit Coupling:** A single abusive client behind a shared NAT/CGNAT IP shares the per-IP token bucket with legitimate players behind that same IP.
- **Host-Local Administration Only:** Operator commands are limited to local `stdin` in Phase 7; remote admin APIs and persistent room registries remain out of scope until Phase 8.

## Review Focus Points

1. **Per-IP Rate Limit Tuning:** Confirm whether `300 pps / burst 120` per `IpAddr` and `MAX_TRACKED_IPS = 4096` strike the right balance for shared-NAT 3v3 playtests vs flood protection.
2. **Unknown-Room `JoinIntent` Behavior:** Confirm whether sending a rate-limited `"rejected: Room not found"` response (vs silent drop) is acceptable under the anti-amplification threat model.
3. **`Ended` Room Retention:** Decide whether a room reaching `MatchState::Ended` in `--multi-room` mode should be removed automatically once its `.loci` flush finishes (cleanest slot reclamation) or retained in `rooms` output as `Ended` until explicit `destroy-room`.
4. **Silent `SocketAddr` Migration (`A -> B`):** Confirm expected behavior if a client switches directly from Room A to Room B without sending `Disconnect` first (Room A retains the entity until inactivity timeout + grace period expires, while Room B starts an isolated session).
