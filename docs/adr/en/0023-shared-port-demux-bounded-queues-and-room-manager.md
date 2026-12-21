# ADR 0023: Shared-Port UDP Demultiplexer, Bounded Room Queues, and `RoomManager` Lifecycle

## Status

Proposed (Phase 7 Step 2 — Rev. 3, Pending Final Architectural Review)

Evolves [ADR-0006](0006-two-thread-network-gameloop-separation.md) while preserving [ADR-0002](0002-instance-based-architecture.md), [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md), [ADR-0010](0010-event-sourced-replay-format.md), [ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md), [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md), [ADR-0017](0017-match-lifecycle-and-deterministic-timers.md), and [ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md).

## Context

[ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md) froze the `v0.7` wire contract (`room_id`, `session_epoch`, `access_token`, delta snapshots, chunked obstacles, and `Pong` RTT) in Phase 7 Block 1 Step 1 (merged on `develop` at `d07279e`, PR #74). However, the server process still runs a **single** `Instance` fed by an **unbounded** `std::sync::mpsc::channel`, with silent autosave error discarding (`let _ = recorder.save_to_file(path)` in `src/game_loop/tick.rs`), no per-IP UDP rate limiter, no room admission cap, no per-session telemetry summary persistence, and no multi-room operator lifecycle.

In Phase 6.5 ([phase6.5-validation-report.md](../../phase6.5-validation-report.md)), automated replays passed while the physical 3v3 LAN playtest left no `.loci` replays or network telemetry files behind. Phase 7 Step 2 ([phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md); execution blueprint in [phase7-step2-room-manager-plan.md](../../roadmap-specs/phase7-step2-room-manager-plan.md)) must close that empirical evidence gap for invite-only online 3v3 playtests on a single UDP port.

Throughout this ADR:
- **Spec requirement** marks obligations already established by [phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md) or prior accepted ADRs.
- **Draft proposal** marks Step 2 design choices recommended here for human approval.
- **Requires host measurement** marks numeric thresholds that remain provisional until measured empirically on the target host.

### Divergence from Roadmap Wording

`docs/roadmap.md:118` mentions executing rooms across a *"threadpool / async worker tasks"*. This ADR intentionally retains **one dedicated OS thread per active room** (matching [ADR-0006](0006-two-thread-network-gameloop-separation.md)'s transitional `std` model) rather than a threadpool or `tokio` async runtime. With `mlua::Lua` VMs isolated per room and an administrative MVP ceiling of `<= 16` concurrent rooms, dedicated OS threads avoid adding dependencies or risking head-of-line scheduling interference across rooms. **Future roadmap alignment:** once ADR-0023 is approved, `docs/roadmap.md` and `docs/roadmap.pt-BR.md` will be updated in a separate commit to emphasize architectural goals (concurrent execution, state isolation, bounded queues) while delegating the specific concurrency strategy to this ADR. **Revisit trigger:** evaluate a threadpool or async runtime (`tokio`) if a single host must sustain `> 32–64` concurrent rooms, hundreds of mostly idle rooms, or if OS thread memory/scheduling overhead exceeds the target host budget.

### Alternatives Considered

| Approach | Why Chosen / Rejected |
|---|---|
| **`std::thread` per room + 1 shared UDP demux thread + bounded `mpsc::sync_channel` (`try_send`) + dedicated reaper thread** | **Chosen (draft proposal).** Zero new dependencies (`Cargo.toml` unchanged, offline locked builds preserved), complete `mlua::Lua` VM isolation per room thread, deterministic per-room FIFO processing with per-tick drain budget, non-blocking drops under overflow, and automatic reaping independent of `stdin`. |
| `tokio` async runtime + task pool | Rejected for Phase 7 Step 2. Adds a large dependency tree, risks complicating offline/reproducible builds, and mixes CPU-bound synchronous Lua ticks with async executors without resolving any bottleneck at `<= 16` rooms. Remains the long-term migration path noted in [ADR-0006](0006-two-thread-network-gameloop-separation.md). |
| Bounded `mpsc::sync_channel` with blocking `send()` | Rejected. A stalled or overloaded room would apply back-pressure to the shared UDP receiver thread, starving healthy sibling rooms on the same port. |
| Single shared game-loop thread ticking all rooms sequentially | Rejected. A heavy Lua tick, autosave, or overrun in one room would directly delay ticks and inflate `Pong.server_hold_us` in every other room. |

## Decision

### 1. Concurrency, Per-Tick Drain Budget, and Lock Scope

- **Shared Network Thread (`run_demux_server`):** One OS thread reads datagrams from the shared `Arc<UdpSocket>` with a short read timeout (`50 ms`) so shutdown joins cleanly without detached reader threads.
- **One Dedicated Thread per Active Room:** Each room owns its own `Instance`, `mlua::Lua` VM ([ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md)), `GameLoop`, optional `ReplayRecorder` ([ADR-0010](0010-event-sourced-replay-format.md)), optional `CsvTelemetryWriter`, `SessionTelemetryTracker`, and `mpsc::Receiver<InboundClientPacket>`.
- **Bounded Ingress Queues (`mpsc::sync_channel`):** *(Spec requirement + approved initial default)* Each room queue has fixed capacity (`ROOM_QUEUE_CAPACITY = 1024`, validated `>= 1`). The demux thread **always** calls non-blocking `try_send`.
  - On `TrySendError::Full`: drop immediately, increment the room's `ingress_queue_dropped` counter and global `EdgeMetrics.queue_full_dropped`.
  - On `TrySendError::Disconnected`: drop silently and increment `EdgeMetrics.unknown_room_dropped`.
- **Per-Tick Ingress Drain Budget:** *(Approved initial default, configurable & subject to empirical validation)* A bounded queue limits backlog size, not work per iteration when the producer refills while the consumer drains (as in today's `while let Ok(pkt) = intent_rx.try_recv()` loop in `src/game_loop/tick.rs`). Each tick drains FIFO **at most `MAX_PACKETS_PER_TICK`** packets (`256`, validated `>= 1`). Excess valid packets remain queued for subsequent ticks until queue capacity is hit. When a room closes, any remaining unread queued packets are discarded and never applied after the terminal tick.
- **Strict `RoutingTable` Lock Scope:** *(Draft proposal)* The `Arc<RwLock<RoutingTable>>` write lock is held **only** for O(1) route insertion, removal, or `default_room_id` updates — **never** during Lua loading/bundling, capture file reservation, `.loci`/CSV serialization/flush, or `thread::JoinHandle::join()`.
- **Overrun and Tick-Lag Measurement:** *(Draft proposal)* Tick duration and `overrun_count` are measured against `1 / tick_rate` (`33.33 ms` at `30 Hz`), covering **input drain, simulation, checkpoint autosave/I/O, session telemetry flush, and UDP broadcast** (not physics alone). `RoomMetrics` also tracks tick start lag / inter-tick interval (`last/max_tick_interval_us`) so scheduler contention is observable.
- **Realistic Isolation Scope:** Dedicated threads and bounded queues remove **logical** lock/queue head-of-line blocking between rooms. However, **CPU cores, OS scheduler, disk I/O, and the shared UDP socket remain shared host resources**. In particular, `ReplayRecorder::save_to_file` (`src/replay/recorder.rs`) keeps full match history in memory and re-serializes the whole `ReplayFile` on every checkpoint autosave. For the MVP, physical contention is bounded operationally by `MAX_ROOMS`, `MAX_PLAYERS_PER_ROOM`, `MAX_PACKETS_PER_TICK`, and bounded playtest match duration, and must be verified empirically on the target host (*requires host measurement*).

### 2. Shared-Port `RoutingTable`, `room_id = 0`, Recycled IDs, and `A -> B` Isolation

- **Routing Structure:** `RoutingTable` maps active non-zero `room_id: u64` entries to `RoomRoute { tx: mpsc::SyncSender<InboundClientPacket>, metrics: Arc<RoomMetrics> }`, plus `default_room_id: Option<u64>`.
- **Alias `0` Resolution:** Packets with `room_id == 0` route strictly to `default_room_id`. If `default_room_id` is `None`, alias `0` is treated as an unknown room. When the default room closes or is destroyed, `default_room_id` is cleared to `None` — never silently redirected to another room.
- **Room ID Allocation and Recycling:** By default, `RoomManager` allocates monotonically increasing non-zero `u64` room IDs, optionally accepting an explicit unused non-zero ID for tests or operator tooling. IDs are released for reuse **only after** the previous worker has been joined and reaped. For established `v0.7` sessions, `GLOBAL_SESSION_EPOCH` ([ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md)) guarantees distinct non-zero `u32` epochs across recreations. **Caveat preserved from ADR-0022:** packets without an epoch (legacy `client_capabilities == 0` clients and handshake `JoinIntent` packets) do not have epoch isolation; online room recreations **must** rotate `access_token` so stale invites cannot join the new room.
- **Independent Sessions on `A -> B` Without `Disconnect`:** No global `SocketAddr`-to-room migration table exists. Clients should send `Disconnect` when leaving Room A. If `Disconnect` is lost or omitted while joining Room B, Room A keeps its session until `client_timeout_secs + grace_period_secs` expires (`10 s + 30 s = ~40 s` with current `src/config.rs` defaults). During that window, valid Room A traffic can still affect Room A, but **never** Room B.

### 3. Edge Guardrails, Anti-Amplification, Playtest Profile, and `max_players`

Consistent with the [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md):

- **Per-IP Token-Bucket Rate Limiter (`IpRateLimiter`):** *(Spec requirement; numeric defaults provisional — requires host measurement)* Applied in `run_demux_server` by source `IpAddr` **before** Protobuf decoding to minimize CPU work under flood.
  - Provisional defaults: `RATE_LIMIT_PPS = 300` pkt/s, `RATE_LIMIT_BURST = 120` packets, `MAX_TRACKED_IPS = 4096`.
  - **Shared-NAT Sizing Note:** Six clients sending 30 moves/s plus 150 ms WAN `PingIntent` ACKs already generate ~220 pps before actions and obstacle sync; at 60 moves/s (e.g., Arena's `MovementSync` reacting to rapid direction changes), six clients reach ~360 pps on movement alone. These values are **not** final until measured with 6 real clients behind one IP (requiring zero legitimate rate-limiter drops under the target profile).
  - **Bounded Memory Against Spoofed IPs:** On new-IP insertion at capacity, entries idle for `>= 60 s` are evicted lazily; if still full, the least-recently-seen entry is evicted so map size never exceeds `MAX_TRACKED_IPS`.
- **Malformed Packets:** Datagrams failing `GamePacket::decode` or missing `intent` are dropped silently (zero outbound bytes), incrementing `EdgeMetrics.malformed_dropped`, with rate-limited warning logs.
- **Unknown-Room Anti-Amplification Policy:** *(Resolved decision)* Packets targeting an unknown or closed `room_id` — **including `JoinIntent`** — are **dropped silently**, incrementing `EdgeMetrics.unknown_room_dropped`. This ensures strict zero amplification and prevents room-ID enumeration during online playtests. Explicit `ServerResponse` rejections remain preserved for **existing** rooms when `access_token` is invalid/missing or `max_players` is reached. Bounded join retries and friendly connection-failure messaging belong to the client/SDK in Block 2.
- **Hardened Online Playtest Profile (`--playtest` / `PLAYTEST_MODE=1`):** *(Draft proposal)* Eliminates accidental open rooms during public invite-only sessions while leaving localhost/LAN single-room UX unchanged:
  - Implies `--multi-room` and `--no-default-room` (starts with **zero** rooms; Room 1 is never created open).
  - Rejects ambiguous startup flag combinations (`--no-default-room` or `--playtest` combined with initial-room-only `--record`, `--record-csv`, `--access-token`, or `--generate-access-token`; `--playtest` combined with `--no-record`).
  - Requires per-room capture (`--replays-dir`, defaulting to `./replays`) and forbids `--no-record`.
  - Requires a non-empty `access_token` on every `create-room` in `--playtest` mode (auto-generating a random 16-hex invite code if `--access-token` is omitted; never creating an open room).
  - Allows `default-room <id>` (`room_id = 0` alias) **only** when room `<id>` has an `access_token` configured.
- **Per-Room `max_players` (`Instance`):** *(Spec requirement; engine-agnostic per [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md))*
  - `Instance` adds `max_players: Option<usize>` (`try_with_max_players`, rejecting `0`). `RoomManager` defaults `MAX_PLAYERS_PER_ROOM` to `16`. Game-specific limits (such as **6 players** for `loci-arena` 3v3) are passed by configuration (`--max-players 6`), never hardcoded for Arena in Rust.
  - Checked on `JoinIntent` **after** `schema_version` and `access_token` validation and **before** allocating any entity or session. Occupancy counts `sessions.len() + disconnected_sessions.len()` (preserving grace-period slots); valid `session_token` resumes and same-`SocketAddr` active rejoins are exempt.
- **Operator Secret Delivery & Playtest Hosting Environments:** *(Resolved decision)* Target playtest environments are:
  1. An **Oracle Cloud Always Free VPS**, operated via SSH + `tmux`.
  2. A **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`), operated locally or via SSH + `tmux` with temporary router UDP port-forwarding.
  Docker (`docker-compose.yml`, where only `client` enables `stdin_open`/`tty`) remains for documentation and local development only, outside operational playtest scope. Because `src/logging.rs` emits `Info` logs to `stdout`, invite delivery in Step 2 happens **exclusively via the operator's private interactive terminal (TTY)** under these strict rules:
  - Auto-generate a new random `access_token` on every `create-room` in `--playtest` mode (unless an explicit token is supplied).
  - **Refuse emitting invites when `stdout` is redirected / non-TTY in `--playtest` mode** (fail room creation cleanly rather than leaking invite codes into pipes or redirected log files).
  - Never record invite codes in structured logs (`--log-file` / log macros), capture files (`.loci`), or session telemetry (`.sessions.jsonl`), and never echo raw console lines containing `--access-token`.
  - Never display invite codes in `rooms`, `metrics`, or `rooms --history`.
  - File-based invite output (`--invite-out`) is **deferred** out of Step 2 as a future option if automated/supervised operation is ever needed; no remote admin API is added.

### 4. Room Lifecycle, Dedicated Reaper Thread, Mandatory Capture, and PR #75

- **Two-Phase Creation & Failure Rollback:** *(Draft proposal)*
  1. Validate configuration upfront (`tick_rate >= 1`, `max_players >= 1`, `room_queue_capacity >= 1`, valid non-empty `access_token` rules, `active_rooms < max_rooms`, unused non-zero `room_id`).
  2. Reserve slot and `room_id` under `Starting` state (outside `RoutingTable` lock).
  3. Spawn the room worker to load/bundle Lua scripts and **atomically reserve** unique capture files via `OpenOptions::create_new(true)` (never truncating an existing file, including explicit `--record` paths).
  4. On `InitAck::Ok`, publish `RoomRoute` into `RoutingTable` (short write lock) and transition to `Running`.
  5. On `InitAck::Err` (script failure, invalid path, unwritable dir, path collision), join the worker outside all locks, remove any empty file reserved by this failed attempt, release the slot and `room_id`, and return an explicit error without publishing a route or announcing success.
- **Dedicated Reaper Thread (Independent of `stdin`):** *(Draft proposal)* Workers **never** call `process::exit`. Right before exiting (on `MatchState::Ended`, `FatalError`, or explicit stop), a worker sends a `RoomCompletion` event over an internal `mpsc` channel. A dedicated reaper thread:
  1. Immediately removes the room's route from `RoutingTable` (clearing `default_room_id` if it matched).
  2. Joins the worker thread outside all locks so `.loci`, CSV, and `.sessions.jsonl` flush completely.
  3. Releases the active slot and `room_id` **only after** `join()` finishes.
  4. Appends a bounded `RoomOutcome` metadata summary (`MAX_FINISHED_HISTORY = 64`, approved initial value) containing `{ server_run_id, match_seq, room_id, map_name, reason, final_tick, ticks_executed, replay_path, telemetry_path, capture_error, finished_at_utc_ms }` without retaining any Lua VM, route, or active slot. **Sticky failure invariant:** evicting an old `RoomOutcome` from the circular history must **never** clear `RoomManager`'s global sticky `has_capture_or_fatal_error` indicator that forces non-zero process exit (`1`).
  - In **default single-room mode**, the reaper signals the main coordinator on Room `1` completion so `main()` shuts down cleanly (exit `0`, or exit `1` on `FatalError` / `capture_error`), preserving existing E2E tests and `loci-arena` suites.
  - In **`--multi-room` / `--playtest` mode**, `MatchState::Ended` reaps **only that room** automatically without requiring operator commands or stopping sibling rooms.
- **Global Shutdown Ordering (`stop` / `quit` / `exit` / `q` / `SIGINT`):** Remove **all** routes from `RoutingTable` first, set `running = false` and drop all `SyncSender` handles simultaneously, then join all active workers, the reaper thread, and the demux thread. Process exits `0` only if shutdown completes with zero unrecovered fatal/capture errors across rooms; otherwise logs the summary and exits `1`.
- **Mandatory Multi-Room Capture & Error Visibility:** *(Spec requirement + draft proposal)*
  - **Single-room default mode:** `--record` remains optional for backwards compatibility.
  - **`--multi-room` mode:** `--replays-dir` defaults to `./replays` (overridable; explicit `--no-record` allowed outside `--playtest`).
  - **`--playtest` mode:** capture is **mandatory**; `--no-record` is rejected at startup and on `create-room`.
  - **Collision-Free Naming:** Automatic filenames include `server_run_id` (unique process startup stamp/id) + monotonic `match_seq` + `room_id` + sanitized map (`[a-zA-Z0-9_-]`) + `seed`: `run_<run_id>_match_<match_seq>_room_<id>_<map>_seed<seed>.loci` (with sibling `.sessions.jsonl`).
  - **Atomic Reservation & Write-Error Surfacing:** Reserve paths with `create_new(true)` before publishing routes; write checkpoint autosaves and final flush atomically via temp file + rename onto the reserved path (fixing today's silent `let _ = recorder.save_to_file(path)` in `src/game_loop/tick.rs`). Any autosave or final flush error sets `RoomMetrics.capture_failed` + records `capture_error` in `rooms` / `metrics` / `RoomOutcome`, emits an `ERROR` log, and forces non-zero exit code (`1`) on shutdown.
  - **Inherits Step 1 Sanitization:** `access_token`, `session_token`, and `client_capabilities` remain stripped from `.loci` `ReplayIntentEntry` records.
- **Dependency on PR #75 (`fix/replay-checkpoints-v07-determinism`):** As of `2026-12-20`, PR #75 is **`OPEN`** against `develop` (`d07279e`), meaning `develop` still allows `--verify` to pass with zero checkpoints and drops post-checkpoint events on graceful shutdown. Step 2 implementation **must** build on top of PR #75 (or enforce equivalent terminal-checkpoint recording, commit-after-tick semantics, and rejection of zero-checkpoint files in `--verify`). Matches ending with `ticks_executed == 0` must be explicitly reported as `no_verifiable_ticks` rather than claiming verified determinism.

### 5. Per-Session Telemetry Summaries and Honest RTT Attribution

- **Event-Driven RTT Tracking (Never Per-Tick Sampling):** *(Draft proposal)* Each `Instance` records a client-reported RTT observation **only** when processing a valid `PingIntent` with `client_rtt_us > 0` (never reading `last_reported_rtt_us` on every tick, and never recording `0` when no RTT measurement is available).
- **Honest Attribution:** Server-side RTT metrics are explicitly named `client_reported_rtt_*` (count, min/avg/max µs, mean absolute delta between consecutive reports). Because `PingIntent` carries no client measurement ID, consecutive pings may repeat the same client sample; therefore, **authoritative per-`Pong` RTT (minus `server_hold_us`), jitter, and packet-loss series belong to the client/SDK (Block 2)**.
- **Per-Session-Epoch Persistence (`.sessions.jsonl`):** *(Spec requirement + draft proposal)* Each room writes one JSON line per finalized `(session_id, session_epoch)` to `<capture_stem>.sessions.jsonl` on: explicit disconnect, active `SocketAddr` rebind (closing the old epoch and opening a new one), grace-period resume, inactivity/grace expiration, `MatchState::Ended`, `destroy-room`, and server shutdown.
  - **Fields:** correlation key `(server_run_id, match_seq, room_id, session_id, session_epoch)`, `entity_id`, `end_reason`, `joined_at_utc_ms`, `ended_at_utc_ms`, `client_reported_rtt_count`, `client_reported_rtt_min_us`, `client_reported_rtt_avg_us`, `client_reported_rtt_max_us`, `client_reported_rtt_mean_abs_delta_us` (all `null` when count is `0`), `pongs_sent`, `movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`.
  - **Strict Separation:** Zero `access_token` or `session_token` fields; excluded from `compute_canonical_state_hash` and `.loci`; server-observable local drops are never mixed with client-estimated transport loss.
- **Lock-Free Console Metrics:** `RoomMetrics` (atomics only, updated once per tick) and `EdgeMetrics` (global demux atomics) continue to power live `rooms` / `metrics` console queries with zero mutex contention on simulation or network hot paths.

## Consequences

**Positive:**
- **Mandatory Evidence Capture:** Multi-room defaults to capturing per-room `.loci` + `.sessions.jsonl`, and `--playtest` forbids unrecorded or open rooms, directly preventing a repeat of Phase 6.5's missing LAN capture.
- **Honest Per-Session Diagnostics:** Event-driven `.sessions.jsonl` records individual player experience per epoch without inflating single samples or leaking tokens, while correlating cleanly with Block 2 SDK telemetry.
- **Bounded Work and Automatic Reaping:** Per-tick drain budget, short route lock scope, dedicated reaper thread, and atomic file reservation eliminate unbounded drain loops, lock stalls across rooms, zombie `Ended` rooms, and silent overwrite/write-error bugs.
- **Zero New Dependencies & Frozen Protocol:** `Cargo.toml` and `proto/game_packets.proto` remain untouched.

**Negative:**
- **Shared Host Contention Remains:** Dedicated threads do not isolate CPU cores, OS scheduling, disk I/O (including full-history `ReplayRecorder` autosaves), or the shared UDP socket; physical isolation requires host sizing and empirical verification.
- **OS Thread Overhead:** Each active room consumes one OS thread (~8 MB virtual stack default). Appropriate up to `<= 16` rooms; revisit above `32–64` concurrent rooms.
- **Shared-NAT Rate-Limit Coupling:** Abusive traffic from one client behind a shared NAT/CGNAT IP shares the bucket with legitimate players on that IP.
- **Host-Local Console Only:** No remote admin API exists in Phase 7; `--playtest` requires a private interactive TTY (`tmux`/local console) and refuses non-TTY `stdout` invite emission (`--invite-out` deferred).

## Resolved Decisions vs. Pending Empirical Measurements

### Resolved Architectural Decisions (Awaiting Final Review Sign-Off)
1. **Concurrency & Bounds:** Dedicated OS thread per room + shared UDP demux + no `tokio`; `ROOM_QUEUE_CAPACITY = 1024`, `MAX_PACKETS_PER_TICK = 256` (configurable), and `MAX_FINISHED_HISTORY = 64` (metadata-only; eviction never clears the global sticky failure flag).
2. **Unknown-Room `JoinIntent`:** Silent drop (`unknown_room_dropped++`), preserving explicit rejections for existing rooms (invalid invite / `max_players` full) and Block 2 SDK connection guidance.
3. **Private TTY Invite Delivery:** `--invite-out` deferred; invites delivered exclusively via private interactive TTY (`--playtest` refuses redirected/non-TTY `stdout`), auto-generated per `create-room`, never logged or shown in `rooms`/`metrics`/history.
4. **Future Roadmap Alignment:** `docs/roadmap.md` and `docs/roadmap.pt-BR.md` will be updated in a separate commit after ADR-0023 approval to state architectural goals while delegating concurrency strategy to ADR-0023.

### Pending Empirical Measurements (Mandatory Before Playtest — Non-Blocking for Implementation)
Candidate hosts: **Oracle Cloud Always Free VPS** (SSH + `tmux`) and **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary UDP port-forwarding).
- **Capacity Distinction:** Explicitly separate (a) the engine's configurable administrative cap (`MAX_ROOMS = 16`), (b) the effective validated operational capacity of each host, and (c) the actual load required for the 3v3 online playtest. Sustaining `16` concurrent rooms on each host is **not** a Step 2 acceptance condition.
1. **Shared-NAT Rate Limit (`300 pps / burst 120 / 4096 IPs`, provisional):** Measure 6 real `loci-arena` clients on one IP (joystick movement, simultaneous joins, reconnects, optional 2 rooms on same IP) and require zero legitimate drops before freezing playtest values.
2. **30 Hz Multi-Room Contention, Memory, Disk & Autosaves:** Measure Room B tick interval, overrun count, RSS, disk growth, and `ReplayRecorder` autosave impact with and without heavy Room A load on the candidate playtest host(s) before inviting students.
