# ADR 0023: Shared-Port UDP Demultiplexer, Bounded Room Queues, and `RoomManager` Lifecycle

## Status

Accepted (Phase 7, Block 1, Step 2 — `2026-12-22`)

Rev. 4 resolves R4-01 through R4-06. The [approved implementation plan](../../roadmap-specs/phase7-step2-room-manager-plan.md) defines the work and acceptance tests for a separate implementation PR.

Evolves [ADR-0006](0006-two-thread-network-gameloop-separation.md) while preserving [ADR-0002](0002-instance-based-architecture.md), [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md), [ADR-0010](0010-event-sourced-replay-format.md), [ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md), [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md), [ADR-0017](0017-match-lifecycle-and-deterministic-timers.md), and [ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md).

## Context

[ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md) defined the UDP `v0.7` contract in PR #74. This revision targets `develop` at `7fd5e43`. PR #75 added terminal checkpoints and rejected verification without checkpoints. PRs #79 and #81 approved and implemented [ADR-0024](0024-deterministic-engine-events-in-replays.md), extending ADR-0010. Each room must preserve v2 recording, v1/v2 playback and grace event ordering.

The server still runs one `Instance` with an unbounded input channel. Routing, admission limits, per-session telemetry and room management remain outstanding. `GameLoop` logs and counts autosave failures, but a successful final save clears `last_record_error`. Fatal Lua errors can stop the loop without a recording error. Section 4.4 defines how each room reports these failures.

In Phase 6.5 ([phase6.5-validation-report.md](../../phase6.5-validation-report.md)), automated replays passed while the physical 3v3 LAN playtest left no `.loci` replays or network telemetry files behind. Phase 7 Step 2 ([phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md); execution blueprint in [phase7-step2-room-manager-plan.md](../../roadmap-specs/phase7-step2-room-manager-plan.md)) must close that empirical evidence gap for invite-only online 3v3 playtests on a single UDP port.

Throughout this ADR:
- **Spec requirement** marks obligations already established by [phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md) or prior accepted ADRs.
- **Requires host measurement** marks numeric thresholds that remain provisional until measured empirically on the target host.

### Concurrency model and roadmap

The [roadmap](../../roadmap.md) sets the goals of concurrent execution, isolated room state and bounded queues. This decision extends the `std` model of [ADR-0006](0006-two-thread-network-gameloop-separation.md) with **one dedicated OS thread per active room**. Each worker owns its `mlua::Lua` VM. With an initial administrative limit of 16 rooms, this keeps scheduling independent of a shared worker pool and requires no new dependencies. Reassess a thread pool or an async runtime such as `tokio` if a host must sustain more than 32–64 concurrent rooms, hundreds of mostly idle rooms, or if thread memory or scheduling overhead exceeds the host budget.

### Alternatives Considered

| Approach | Why Chosen / Rejected |
|---|---|
| **`std::thread` per room + 1 shared UDP demux thread + bounded `mpsc::sync_channel` (`try_send`) + dedicated reaper thread** | **Chosen (R4-03 · Option B approved).** Zero new dependencies (`Cargo.toml` unchanged, offline locked builds preserved), complete `mlua::Lua` VM isolation per room thread, deterministic per-room FIFO processing with per-tick drain budget, non-blocking drops under overflow, and automatic reaping independent of `stdin`. |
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
- **Strict `RoutingTable` Lock Scope:** The `Arc<RwLock<RoutingTable>>` write lock is held **only** for O(1) route insertion, removal, or `default_room_id` updates — **never** during Lua loading/bundling, capture file reservation, `.loci`/CSV serialization/flush, or `thread::JoinHandle::join()`.
- **Overrun and Tick-Lag Measurement:** Tick duration and `overrun_count` are measured against `1 / tick_rate` (`33.33 ms` at `30 Hz`), covering **input drain, simulation, checkpoint autosave/I/O, session telemetry flush, and UDP broadcast** (not physics alone). `RoomMetrics` also tracks tick start lag / inter-tick interval (`last/max_tick_interval_us`) so scheduler contention is observable.
- **Realistic Isolation Scope:** Dedicated threads and bounded queues remove **logical** lock/queue head-of-line blocking between rooms. However, **CPU cores, OS scheduler, disk I/O, and the shared UDP socket remain shared host resources**. In particular, `ReplayRecorder::save_to_file` (`src/replay/recorder.rs`) keeps full match history in memory and re-serializes the whole `ReplayFile` on every checkpoint autosave. For the MVP, physical contention is bounded operationally by `MAX_ROOMS`, `MAX_PLAYERS_PER_ROOM`, `MAX_PACKETS_PER_TICK`, and bounded playtest match duration, and must be verified empirically on the target host (*requires host measurement*).

### 2. Shared-Port `RoutingTable`, `room_id = 0`, Recycled IDs, and `A -> B` Isolation

- **Packet destination.** Each active nonzero `room_id` maps to a `RoomRoute` holding `match_seq`, a `SyncSender<InboundClientPacket>` and metrics for that match. Stamp `received_at` immediately after `recv_from` so `Pong.server_hold_us` includes queueing. Resolve the alias and copy the route under one short read lock. Release it before `try_send`. Preserve the envelope fields and validate room and epoch at the destination `Instance` before touching activity, ACKs, Lua or replay. A stale route copy can only address the old queue. Never retry delivery into a new generation.
- **Alias `0` Resolution:** Packets with `room_id == 0` route strictly to `default_room_id`. If `default_room_id` is `None`, alias `0` is treated as an unknown room. When the default room closes or is destroyed, `default_room_id` is cleared to `None` — never silently redirected to another room.
- **Room ID Allocation and Recycling:** By default, `RoomManager` allocates monotonically increasing non-zero `u64` room IDs, optionally accepting an explicit unused non-zero ID for tests or operator tooling. IDs are released for reuse **only after** the previous worker has been joined and reaped. For established `v0.7` sessions, `GLOBAL_SESSION_EPOCH` ([ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md)) guarantees distinct non-zero `u32` epochs across recreations. **Caveat preserved from ADR-0022:** packets without an epoch (legacy clients with `client_capabilities == 0` and `seen_nonzero_epoch == false`, and handshake `JoinIntent` packets) do not have epoch isolation; online room recreations **must** rotate `access_token` so stale invites cannot join the new room.
- **Independent Sessions on `A -> B` Without `Disconnect`:** No global `SocketAddr`-to-room migration table exists. Clients should send `Disconnect` when leaving Room A. If `Disconnect` is lost or omitted while joining Room B, Room A keeps its session until `client_timeout_secs + grace_period_secs` expires (`10 s + 30 s = ~40 s` with current `src/config.rs` defaults). During that window, valid Room A traffic can still affect Room A, but **never** Room B.

### 3. Edge Guardrails, Anti-Amplification, Playtest Profile, and `max_players`

Consistent with the [ADR-0009 (2026-12-20 Amendment)](0009-simplified-authentication-and-auto-join-strategy.md):

- **Per-IP Token-Bucket Rate Limiter (`IpRateLimiter`):** *(Spec requirement; numeric defaults provisional — requires host measurement)* Applied in `run_demux_server` by source `IpAddr` **before** Protobuf decoding to minimize CPU work under flood.
  - Provisional defaults: `RATE_LIMIT_PPS = 300` pkt/s, `RATE_LIMIT_BURST = 120` packets, `MAX_TRACKED_IPS = 4096`.
  - **Shared-NAT Sizing Note:** Six clients sending 30 moves/s plus 150 ms WAN `PingIntent` ACKs already generate ~220 pps before actions and obstacle sync; at 60 moves/s (e.g., Arena's `MovementSync` reacting to rapid direction changes), six clients reach ~360 pps on movement alone. These values are **not** final until measured with 6 real clients behind one IP (requiring zero legitimate rate-limiter drops under the target profile).
  - **Bounded Memory Against Spoofed IPs:** On new-IP insertion at capacity, entries idle for `>= 60 s` are evicted lazily; if still full, the least-recently-seen entry is evicted so map size never exceeds `MAX_TRACKED_IPS`.
- **Malformed Packets:** Datagrams failing `GamePacket::decode` or missing `intent` are dropped silently (zero outbound bytes), incrementing `EdgeMetrics.malformed_dropped`, with rate-limited warning logs.
- **Unknown-Room Anti-Amplification Policy:** *(Resolved decision)* Packets targeting an unknown or closed `room_id` — **including `JoinIntent`** — are **dropped silently**, incrementing `EdgeMetrics.unknown_room_dropped`. The drop generates no reply. An explicit rejection for an existing room can still reveal that the room exists. Explicit `ServerResponse` rejections remain preserved for **existing** rooms when `access_token` is invalid/missing or `max_players` is reached. Bounded join retries and friendly connection-failure messaging belong to the client/SDK in Block 2.
- **Hardened Online Playtest Profile (`--playtest` / `PLAYTEST_MODE=1`):** Eliminates accidental open rooms during public invite-only sessions while leaving localhost/LAN single-room UX unchanged:
  - CLI flags and environment variables are equivalent (`--multi-room` ≡ `MULTI_ROOM=1`; `--playtest` ≡ `PLAYTEST_MODE=1`). Implies `--multi-room` and `--no-default-room` (starts with **zero** rooms; Room 1 is never created open).
  - Dynamic room creation (`create-room`) is restricted to effective multi-room mode (including `--playtest`). Single-room mode executes a single initial generation and exits with it; `--no-default-room` requires effective multi-room mode. By contrast, `--multi-room --max-rooms 1` limits concurrency to 1 room (counting `Starting` and `Stopping`) and allows successive matches after reaping without auto-exiting (R-04).
  - Rejects ambiguous startup flag combinations (isolated `--no-default-room` without multi-room; `--no-default-room` or `--playtest` combined with initial-room-only `--record`, `--record-csv`, `--access-token`, or `--generate-access-token`; `--playtest` combined with `--no-record`).
  - Requires per-room capture (`--replays-dir`, defaulting to `./replays`) and forbids `--no-record`.
  - Requires a non-empty `access_token` on every `create-room` in `--playtest` mode (auto-generating a random 16-hex invite code if `--access-token` is omitted; never creating an open room).
  - Allows `default-room <id>` (`room_id = 0` alias) **only** when room `<id>` has an `access_token` configured.
- **Per-Room `max_players` (`Instance`):** *(Spec requirement; engine-agnostic per [ADR-0016](0016-data-driven-entity-properties-and-engine-agnosticism.md))*
  - `Instance` adds `max_players: Option<usize>` (`try_with_max_players`, rejecting `0`). `RoomManager` defaults `MAX_PLAYERS_PER_ROOM` to `16`. Game-specific limits (such as **6 players** for `loci-arena` 3v3) are passed by configuration (`--max-players 6`), never hardcoded for Arena in Rust.
  - Check version and ADR-0022 authorization first. A valid `session_token` can authorize a resume without a new invite. Before allocation count `sessions.len() + disconnected_sessions.len()`. Grace reserves the slot. A valid resume, active rebind or same-address active rejoin consumes no extra slot. Reject a fresh admission over capacity before changing IDs, Lua or replay.
- **R4-04 · Option A approved · Occupied address.** Each `SocketAddr` (IP and port) admits a single active session per `Instance`. If a valid token identifies one session and the destination belongs to another active session in that room, reject active rebind or grace resume regardless of capacity. Grace reserves the slot but releases the address. The same address can have independent bindings in different rooms.
  1. **Central validation.** Check session identity and destination occupancy in the `Instance::handle_join_with_token` path, including direct calls, before removing or inserting any binding. An authorized same-address rejoin of the same active session preserves epoch and movement sequence and resets the snapshot baseline per ADR-0022.
  2. **Preserve both sessions.** On conflict keep bindings, entities, tokens, epochs, `last_seen`, ACKs, sequences, slots and both sessions' counters intact. Do not run Lua or consume IDs.
  3. **Explicit rejection.** Return the conflict to the caller. On the network path use `ApplyIntentResult::Rejected` with `replay_entry: None`. Reply without tokens or occupant data, including the occupant's epoch. Preserve replay entries for Lua rejections with effects under ADR-0024.
  4. **Regression coverage.** Test both paths at capacity and with spare slots. Compare state before and after, verify that the occupant remains active and the source remains active or in grace. Retry at a free destination and confirm the new epoch.
- **Operator Secret Delivery & Playtest Hosting Environments:** *(Resolved decision)* Target playtest environments are:
  1. An **Oracle Cloud Always Free VPS**, operated via SSH + `tmux`.
  2. A **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`), operated locally or via SSH + `tmux` with temporary router UDP port-forwarding.
  Docker (`docker-compose.yml`, where only `client` enables `stdin_open`/`tty`) remains for documentation and local development only, outside operational playtest scope. Because `src/logging.rs` emits `Info` logs to `stdout`, invite delivery in Step 2 happens **exclusively via the operator's private interactive terminal (TTY)** under these strict rules:
  - Auto-generate a new random `access_token` on every `create-room` in `--playtest` mode (unless an explicit token is supplied).
  - **Refuse emitting invites when `stdout` is redirected / non-TTY in `--playtest` mode** (fail room creation cleanly rather than leaking invite codes into pipes or redirected log files).
  - Never record invite codes in structured logs (`--log-file` / log macros), capture files (`.loci`), or session telemetry (`.sessions.jsonl`), and never echo raw console lines containing `--access-token`.
  - Never display invite codes in `rooms`, `metrics`, or `rooms --history`.
  - File-based invite output (`--invite-out`) is **deferred** out of Step 2 as a future option if automated/supervised operation is ever needed; no remote admin API is added.

### 4. Room lifecycle, shutdown and per-room capture

#### 4.1. R4-03 · Option B approved · Ownership of a match

The `RoomManager` coordinates `Starting → Running → Stopping → Finished`. One dedicated reaper thread owns all room worker `JoinHandle` values. Each published match produces one `RoomOutcome` under §4.4.

1. **First-tick gate.** Validate configuration, positive limits and invite. Reserve a slot, nonzero ID and monotonic `match_seq` in `Starting`. Register the worker with the reaper before allowing initialization. The worker creates its VM, initializes the bundle it will record, reserves outputs exclusively, sends `InitAck::Ok` and waits for authorization. Serialize publication with global shutdown. If the generation is still `Starting` and admission remains open, publish the route and requested alias, transition to `Running` and only then release the first tick. If creation fails or cancellation wins, unblock the worker to exit without a tick, route, invite or match outcome. After reaping any spawned thread, undo only that attempt's reservations. An interactive creation error leaves siblings running. Failure to start the initial room exits with code 1.
2. **Generation checks.** Bind internal commands, acknowledgements, notices, results and waiters to `(room_id, match_seq)`. Resolve a command's ID once. Ignore duplicate or stale messages. Change a route or alias only if it still belongs to the expected generation. This key remains internal to the server.
3. **Exclusive join ownership.** Only the reaper calls `join()`, once per spawned worker, including cancelled starts. Check `JoinHandle::is_finished()` even without notification. A worker still writing cannot delay reaping others. On an unwinding panic after publication, withdraw the route and record a fatal failure even without `RoomCompletion`. After `join()`, finalize the outcome in `Finished`, wake waiters and only then release the ID and slot. `Starting` and `Stopping` count toward `MAX_ROOMS`.
4. **Stop and completion.** The first stop transitions the generation to `Stopping`, withdraws its route and clears the matching alias. `destroy-room` signals stop and waits for that generation's outcome. On `Ended` or fatal failure, the worker signals before final I/O. Discard residual input, finish an in-progress tick if successful and start no further tick. Deliver `RoomCompletion` after finalizing outputs. Concurrent requests share the same completion.
5. **Global shutdown.** On `stop`, `quit`, `exit`, `q` or `SIGINT`, close admission and clear routes and alias before signalling all rooms, including starting workers. Control is independent of `stdin` and UDP queue capacity. Never hold routing locks across Lua, I/O, waits or `join()`. Single-room completion wakes the coordinator. In multi-room mode a local stop leaves siblings running. Only the coordinator exits the process after waiting for the demux and reaper with all workers joined. A latched `has_capture_or_fatal_error` yields exit 1 even after eviction from the 64-entry history.

#### 4.2. Capture and failures

- **Mandatory Multi-Room Capture & Error Visibility:** *(Spec requirement)*
  - **Single-room default mode:** `--record` remains optional for backwards compatibility.
  - **`--multi-room` mode:** `--replays-dir` defaults to `./replays` (overridable; explicit `--no-record` allowed outside `--playtest`).
  - **`--playtest` mode:** capture is **mandatory**; `--no-record` is rejected at startup and on `create-room`.
  - **Collision-Free Naming:** Automatic filenames include `server_run_id` (unique process startup stamp/id) + monotonic `match_seq` + `room_id` + sanitized map (`[a-zA-Z0-9_-]`) + `seed`: `run_<run_id>_match_<match_seq>_room_<id>_<map>_seed<seed>.loci` (with sibling `.sessions.jsonl`).
  - **Persistence.** Reserve all destinations, including explicit paths, with `create_new(true)`. On periodic autosave and final save, validate and encode through `ReplayRecorder::to_bytes`, write an exclusive temporary file in the same directory and replace the reserved `.loci` only on success. Keep the last valid version on failure. JSONL and CSV are incremental streams with checked writes and flushes. Atomic replacement applies to the individual replay.
  - **Initialization.** If a required or explicitly requested output cannot be prepared, roll back before publishing the room. A rejected interactive creation attempt leaves the global failure indicator for published matches unchanged.
  - **Inherits Step 1 Sanitization:** `access_token`, `session_token`, and `client_capabilities` remain stripped from `.loci` `ReplayIntentEntry` records.

#### 4.3. Tick order and evidence of determinism

- **R4-02 · Option A approved.** The `Instance` refreshes `last_seen` at processing time under the existing room, session and epoch checks. Receipt, enqueueing and drops at the edge never refresh activity. Every FIFO dequeue consumes one packet slot, including ignored and rejected packets. Neither `PingIntent` nor `JoinIntent` gets priority.
- **ADR-0024 order.** Preserve entries returned by `Rejected`. When input processing finishes without a fatal error, run exactly one `sweep_timeouts_for_loop_outcome` with one monotonic instant per room, even with an empty queue or an exhausted budget. Append `StopMovement` events before synthetic disconnects. Run `tick_without_timeouts` once. Only on success advance the count and, when recording, call `commit_completed_tick` with the entries and `grace_state_changed` from the live mutation. Internal events, synthetic disconnects and checkpoints are outside the packet budget.
- **Coverage.** A real change to velocity or navigation on grace entry requests a checkpoint even without incoming packets. When periodic or terminal requests coincide, record one state for that tick. Only the periodic schedule triggers autosave. On normal termination, including `destroy-room`, call `record_state_checkpoint` only if the recording has a completed tick. Finalize all enabled outputs even if the room ended before its first tick.
- **Timeout boundary.** With a budget of 256, an active session due to time out and no other refresh, a valid `PingIntent` at position 256 prevents grace entry. At position 257 it waits for the next tick and the session enters grace. If the player was moving, record `StopMovement` and the checkpoint on the transition tick. The late ping cannot resume the session. Resume requires a valid `JoinIntent` with a `session_token`. Test both cases with a controlled clock, an invalid epoch, resume, saturation and coincident checkpoints. Compare live and replay hashes after each completed tick.
- **Per-room wait.** In `RoomMetrics`, measure elapsed time from `received_at` to dequeue for processing (`ingress_wait_us`) for each packet. This includes edge processing and queue wait. Use it for load diagnostics and keep the existing `Pong.server_hold_us` measurement. Wait time does not affect activity, the canonical hash or the `.loci` file.
- **Fatal failure.** On fatal input, sweep or simulation failure, discard the tick and checkpoint request without certifying partially mutated state. Attempt to save the committed prefix. Report `FatalError` even when the write succeeds. The last completed tick and last persisted checkpoint may differ.
- **Audit.** Check terminal coverage against the tick reported by the room under §4.5. Otherwise valid files without checkpoints support playback and CSV but fail verification with `no checkpoints`.

#### 4.4. R4-01 · Structured per-room outcome · Option B approved

1. **Termination.** The `GameLoop` reports the termination reason, completed tick count and capture results in a `GameLoopOutcome`. Preserve the stage, tick and cause of a fatal Lua error even if recording fails too. Gameplay rejection (`Rejected`) follows normal execution. After final write attempts the worker delivers the result through `RoomCompletion`. The reaper retains a bounded `RoomOutcome` summary per match, identified by `server_run_id`, `match_seq` and `room_id`, with map, timestamps and paths. If a worker panics without a result, the reaper records a fatal failure and identifies unknown data.
2. **Sticky failure per output.** For each enabled replay, CSV and `.sessions.jsonl` output, retain the first failure with stage and sanitized cause, total failures and final write or flush result separately. Distinguish disabled, unavailable, succeeded and failed. The first capture failure sets `RoomMetrics.capture_failed` and `has_capture_or_fatal_error`. Report it immediately in logs, `rooms` and `metrics`. Recovery or history eviction cannot clear the error. A successful flush cannot restore missing CSV or JSONL rows.
3. **Continuity.** After publication a capture failure leaves the match running, including in `--playtest`. Keep replay history available for the next periodic or final save. The operator can end the room. A fatal simulation error ends only the affected room and sets the global indicator even with recording disabled. The coordinator exits 1 at process shutdown after any fatal or capture failure. Siblings continue until their own shutdown.
4. **Coverage.** Separate `final_tick` (last completed tick), `last_persisted_checkpoint_tick` (last checkpoint in the successfully published file) and `final_write` (per-output final result). Advance coverage only after successful replay replacement. A failed write preserves prior coverage. Record absence if no checkpoint was persisted. Zero ticks means `final_tick = None` and `no_verifiable_ticks = true`. An orderly stop before the first tick is not a failure. One completed tick means `Some(0)`. A successful write alone does not establish offline verification.

Type names are illustrative. The operational result leaves the `.loci` format, UDP protocol and canonical hash unchanged.

#### 4.5. R4-06 · Option B approved · Terminal coverage audit

1. **Compatibility.** Accept `--expect-final-tick N` only with `--replay <file> --verify`. Use the match's zero-based `RoomOutcome.final_tick` as the external reference. Without the option, preserve current v1 and v2 verification. Keep the `.loci` format, hash and script selection unchanged. Use `--embedded-only` for the Arena audit.
2. **Validation and diagnostics.** In the optional mode inspect the original checkpoints before grouping them by tick. Reject any repeated checkpoint tick (`Duplicate checkpoint`). Require exactly one checkpoint at `N`, the highest checkpoint tick, and no later frame or checkpoint (`Coverage mismatch`). Success also requires matching hashes. Preserve `no checkpoints` for an empty checkpoint list, `ScriptMismatch` for script incompatibility and `Desync Tick:` for canonical divergence.
3. **Operational log.** Log the final `RoomOutcome` once per published match, including unattended termination. Include run, match and room identity, paths, reason, completed tick count, `final_tick`, `last_persisted_checkpoint_tick` and per-output failures and results without credentials. When `--log-file` is configured, persist the audit record to the file at every log level (including `off`), while keeping console verbosity filtering for automatic output. Check both write and flush: on failure, emit a sanitized diagnostic directly to `stderr`, preserve the in-memory outcome and sibling rooms, keep capture status separate, and force global exit code `1` at shutdown (R-08). Retain the log for use after eviction from the 64-match history or process restart.
4. **Interpretation.** Assess checkpoint hashes, terminal coverage, termination reason and integrity of each capture independently. A verifiable prefix of an interrupted match remains partial. Never derive `N` from the file, tick count or last persisted checkpoint. With zero completed ticks report no verifiable coverage. With only tick zero completed use `N = 0`. Retain earlier failures under §4.4.
5. **Regression coverage.** Compare the two modes using disposable copies of v1 and v2 references. Cover a present, missing or duplicate terminal checkpoint, overlapping periodic and grace requests, first checkpoint only, no checkpoints, later data, zero ticks, tick zero and a conflicting local script. Verify the retained log recovers the external reference without exposing secrets.

### 5. R4-05 · Option B approved · Per-epoch connection telemetry

When capture is enabled, write one summary per epoch to `<capture_stem>.sessions.jsonl`. Key it by `(server_run_id, match_seq, room_id, session_id, session_epoch)` and include `entity_id`, `joined_at_utc_ms`, `ended_at_utc_ms`, `end_reason`, `movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped` and the metrics below. Exclude `access_token` and `session_token`. Keep telemetry outside `compute_canonical_state_hash` and the `.loci` file.

1. **Two-stage closure.** Open an epoch after successful admission. An active same-address rejoin preserves the start time and counters. A §3 conflict preserves both epochs. Entering grace leaves the epoch pending. Resume or active rebind closes the old epoch and opens another with fresh accumulators. Disconnect, expiry, match end, destruction, handled fatal failure and shutdown close all remaining epochs, including those in grace. Freeze the reason and time at logical close. Accept only outstanding send results thereafter. Finalize the summary once after resolving them. Apply §4.4 to capture failures and panics.
2. **Pong accounting.** Bind each Pong to the epoch that received the ping even if the address changes hands before sending. Count enqueue in `pongs_queued`, full acceptance by the local socket in `pongs_sent`, failed send attempts in `pongs_failed` and discards before an attempt in `pongs_abandoned`. Each finalized summary must satisfy `pongs_queued = pongs_sent + pongs_failed + pongs_abandoned`. Local success does not prove client delivery.
3. **Event-driven RTT.** Update `client_reported_rtt_*` once for each valid `PingIntent` with `client_rtt_us > 0`. Never resample `last_reported_rtt_us` per tick. Repeated reports may reflect the same measurement. With no reports, use count zero and `null` for minimum, average and maximum in µs. Mean absolute difference between consecutive reports requires at least two reports in the same epoch.
4. **Delivery sequence and correlation.** This step delivers server telemetry with the v0.7 protocol unchanged. After publishing server `0.7.0`, prepare the `sdk-love2d` update plan (Block 2). Update `loci-arena` after the SDK update (Block 3). The future SDK can correlate resolved `room_id` and `session_epoch` within the run identified by the operator. Other IDs remain server-side. The client will measure per-Pong RTT net of `server_hold_us`, jitter and estimated loss separately from local drops.
5. **Integrity.** Test the server independently of the SDK and Arena. Cover same-tick ping followed by rebind or disconnect, failed sends, abandonment on fatal error, rejoin, resume and shutdown during grace. Verify one line per finalized epoch on successful capture, the counter equality and independence of hashes and replay.

- **Lock-Free Console Metrics:** `RoomMetrics` (atomics only, updated once per tick) and `EdgeMetrics` (global demux atomics) continue to power live `rooms` / `metrics` console queries with zero mutex contention on simulation or network hot paths.

## Consequences

**Positive:**
- **Mandatory Evidence Capture:** Multi-room defaults to capturing per-room `.loci` + `.sessions.jsonl`, and `--playtest` forbids unrecorded or open rooms, directly preventing a repeat of Phase 6.5's missing LAN capture.
- **Per-epoch diagnostics.** The server separates RTT reports and send outcomes by connection. Correlation with client data will be validated during the SDK stage.
- **Bounded Work and Automatic Reaping:** Per-tick drain budget, short route lock scope, dedicated reaper thread, and atomic file reservation eliminate unbounded drain loops, lock stalls across rooms, zombie `Ended` rooms, and silent overwrite/write-error bugs.
- **Zero New Dependencies & Frozen Protocol:** `Cargo.toml` and `proto/game_packets.proto` remain untouched.

**Negative:**
- **Shared Host Contention Remains:** Dedicated threads do not isolate CPU cores, OS scheduling, disk I/O (including full-history `ReplayRecorder` autosaves), or the shared UDP socket; physical isolation requires host sizing and empirical verification.
- **Thread overhead.** Measure memory and scheduling on the host. The initial administrative cap of 16 rooms carries no capacity guarantee.
- **Shared-NAT Rate-Limit Coupling:** Abusive traffic from one client behind a shared NAT/CGNAT IP shares the bucket with legitimate players on that IP.
- **Host-Local Console Only:** No remote admin API exists in Phase 7; `--playtest` requires a private interactive TTY (`tmux`/local console) and refuses non-TTY `stdout` invite emission (`--invite-out` deferred).

## Resolved Decisions vs. Pending Empirical Measurements

### Accepted architectural decisions
1. **Concurrency & Bounds:** Dedicated OS thread per room + shared UDP demux + no `tokio`; `ROOM_QUEUE_CAPACITY = 1024`, `MAX_PACKETS_PER_TICK = 256` (configurable), and `MAX_FINISHED_HISTORY = 64` (metadata-only; eviction never clears the global sticky failure flag).
2. **Unknown-Room `JoinIntent`:** Silent drop (`unknown_room_dropped++`), preserving explicit rejections for existing rooms (invalid invite / `max_players` full) and Block 2 SDK connection guidance.
3. **Private TTY Invite Delivery:** `--invite-out` deferred; invites delivered exclusively via private interactive TTY (`--playtest` refuses redirected/non-TTY `stdout`), auto-generated per `create-room`, never logged or shown in `rooms`/`metrics`/history.
4. **Roadmap scope.** The roadmap defines concurrency and isolation goals. Section 1 specifies the threading and queue model.
5. **R4-01 · Option B approved.** Apply the structured outcome and all four rules in §4.4 in single-room and multi-room modes.
6. **R4-02 · Option A approved.** Refresh activity at processing time and apply the four rules in §4.3 for the budget, sweep, boundary tests and per-room wait measurement.
7. **R4-03 · Option B approved.** Apply all five guarantees in §4.1 with one dedicated reaper and generation checks.
8. **R4-04 · Option A approved.** Reject a binding to an address occupied by another session in the same room and apply the four guarantees in §3.
9. **R4-05 · Option B approved.** Apply the five guarantees in §5 to per-epoch server telemetry. SDK and Arena updates follow in later stages.
10. **R4-06 · Option B approved.** Apply all five rules in §4.5 to the optional terminal coverage audit with `--expect-final-tick`.

### Pending Empirical Measurements (Mandatory Before Playtest — Non-Blocking for Implementation)
Candidate hosts: **Oracle Cloud Always Free VPS** (SSH + `tmux`) and **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary UDP port-forwarding).
- **Capacity Distinction:** Explicitly separate (a) the engine's configurable administrative cap (`MAX_ROOMS = 16`), (b) the effective validated operational capacity of each host, and (c) the actual load required for the 3v3 online playtest. Sustaining `16` concurrent rooms on each host is **not** a Step 2 acceptance condition.
1. **Shared-NAT Rate Limit (`300 pps / burst 120 / 4096 IPs`, provisional):** Measure 6 real `loci-arena` clients on one IP (joystick movement, simultaneous joins, reconnects, optional 2 rooms on same IP) and require zero legitimate drops before freezing playtest values.
2. **30 Hz Multi-Room Contention, Memory, Disk & Autosaves:** Measure per-room `ingress_wait_us`, Room B tick interval, overrun count, RSS, disk growth, and `ReplayRecorder` autosave impact with and without heavy Room A load on the candidate playtest host(s) before inviting students.
