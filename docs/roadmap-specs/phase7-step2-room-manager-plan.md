# Phase 7 Step 2 — `RoomManager` & Server Ops Implementation Plan

> **Status** — Rev. 4 approved for implementation on `2026-12-22`. ADR-0023 and this plan are delivered in a documentation PR. Implementation follows in a separate PR based on `develop` after merge.
>
> [ADR-0023 (EN)](../adr/en/0023-shared-port-demux-bounded-queues-and-room-manager.md) · [ADR-0023 (PT)](../adr/pt/0023-demultiplexacao-porta-compartilhada-filas-limitadas-e-room-manager.md) · [Phase 7 specification](phase7-multi-room-and-wan-spec.md) · [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) · [ADR-0024](../adr/en/0024-deterministic-engine-events-in-replays.md)
>
> **Baseline** — `feat/phase7-room-manager-and-ops` integrates `develop` at `7fd5e43`. PR #74 established UDP v0.7, #75 fixed terminal checkpoints, #79 approved the replay design and #81 delivered v2 recording and v1/v2 playback.
>
> **Review decisions** — R4-01 B (§5.1), R4-02 A (§1.2), R4-03 B (§4.1), R4-04 A (§3.1), R4-05 B (§5.2) and R4-06 B (§5.3) include all approved recommendations. See §9 for the remaining pre-playtest measurements.
>
> **Non-goals** — Keep both Protobuf schemas, the canonical hash and existing dependencies unchanged. No remote admin API, async runtime migration, SDK or Arena changes, or full QA refactor.
>
> **Release sequence** — Deliver and publish server `0.7.0` first. Then prepare and execute a separate `sdk-love2d` update plan (Block 2). Update `loci-arena` against that SDK afterward (Block 3). Server acceptance is self-contained. Client correlation, Arena integration and the student playtest follow in their respective stages.

---

## 1. Rev. 4 review of the integrated baseline

### 1.1. Findings and agreed resolutions

| Finding · Priority | Evidence at `7fd5e43` | Step 2 decision | Acceptance |
|---|---|---|---|
| R4-01 · P1 · Failure propagation · B approved | In `src/game_loop/tick.rs`, a successful final save clears `last_record_error`. Fatal Lua paths break out of the loop. `src/main.rs` currently consumes `take_record_error()` after the thread returns. | Return the stop reason separately from capture status. Latch the first capture failure and retain its count even when a later save succeeds. | §5.1 and §7A, recovered write, fatal tick and eviction |
| R4-02 · P1 · Determinism during grace · A approved | `sweep_timeouts_for_loop_outcome` supplies ordered entries and an independent mutation flag. A packet budget alone cannot schedule internal events. | Refresh activity at processing time and preserve the sweep regardless of backlog. Measure receive-to-dequeue time by room. | §1.2, §7A matrices #4a–4c and #5, §7B host measurements |
| R4-03 · P1 · Room ownership · B approved | A worker can finish before publication, during shutdown or without sending a final message. An ID can be reused. | Gate the first tick, match cleanup to the generation and give the reaper sole ownership of joins. | §4.1 and §7A P1.5a–e, cancellation, panic, stale completion and concurrent stop |
| R4-04 · P1 · Admission · A approved | In `Instance::handle_join_with_token`, both grace resume and rebind insert a session under the target address. An occupied destination can displace an unrelated active session and invalidate slot counts. | Check the target binding before removing either session. Keep a valid same-session rejoin exempt from the cap. | §3.1 and §7A P1.3a–c, direct and network conflicts, safe retry |
| R4-05 · P2 · Telemetry · B approved | Rejoin can preserve an epoch. A pending Pong can outlive its binding, fail or be discarded. | Close and persist each epoch in two stages. Account for every queued Pong and sample only valid RTT reports. Preserve v0.7 for later SDK correlation. | §5.2 and §7A P1.2a–e, per-epoch JSONL and replay independence |
| R4-06 · P2 · Operator evidence · B approved | Plain `--verify` accepts a verifiable prefix. Indexing checkpoints by tick can hide duplicates. | Log the final `RoomOutcome`. Add optional `--expect-final-tick N` using the independent room result. For Arena select `--embedded-only`. | §§5.3, 6 and 7A, matrices #8a–e |

### 1.2. R4-02 · Option A approved · Per-room tick contract

The room worker owns session activity. Preserve the existing `Instance` validation and refresh `last_seen` at processing time. A packet still in the queue, dropped at the edge or carrying an invalid epoch cannot refresh activity. Use the same FIFO for `PingIntent`, `JoinIntent` and other packets. Under load, a timely datagram may miss the sweep. Replay reproduces the resulting simulation events without replaying network arrival times.

1. Observe stop requests at a tick boundary. For an admitted tick, set the active tick and drain at most `MAX_PACKETS_PER_TICK` dequeued packets in FIFO order, including rejected or ignored packets in the budget. Preserve returned replay entries, including Lua `Rejected` entries. A capacity rejection before allocation produces no replay entry.
2. Preserve the existing response, Pong and obstacle handling. Run exactly one `Instance::sweep_timeouts_for_loop_outcome()` after each nonfatal input phase, even with zero inputs, an exhausted budget or a nonempty backlog. Use one monotonic instant for the sweep. Append the ordered `StopMovement` entries, then synthetic disconnects. Only dequeued network packets consume the budget. Internal events, synthetic disconnects and checkpoints use no slots.
3. Advance `tick_without_timeouts` once. After success, update the completed-tick count and, when recording, call `ReplayRecorder::commit_completed_tick` with the entries and the live `grace_state_changed` flag. Do not infer this flag by scanning recorded events. Only the periodic return value schedules a disk autosave. Grace, periodic and terminal requests on the same tick produce one canonical checkpoint.
4. On orderly `Ended`, `destroy-room`, console stop or SIGINT, finish an already-started successful tick, discard unread input and call `record_state_checkpoint` for the last completed tick when recording. Flush all enabled outputs. Preserve the v2 writer, dual reader, script validation and existing CLI mode separation.
5. On fatal input, sweep or simulation failure, discard the pending entries and checkpoint request. Do not hash the partially mutated instance, emit a successful snapshot or CSV row for the failed tick, or fabricate an earlier checkpoint from that state. Attempt to flush the already committed prefix. Preserve the fatal reason even if every write succeeds.

**Boundary tests.** Use controlled time and a fixed FIFO order for the last packet in the budget and the first deferred packet (§7A, matrix #4a). Check live/replay parity after every completed tick (§7A, matrix #5).

**Per-room observation.** Sample `ingress_wait_us` once at dequeue, before validation, as monotonic elapsed microseconds since `received_at`. Include edge processing and queue wait. Count ignored and rejected dequeues and exclude packets never dequeued. Aggregate locally and publish count, total and maximum per match through `RoomMetrics`. Display count, average and maximum in `metrics`, with unavailable values for an empty sample set. Keep `Pong.server_hold_us` unchanged. These diagnostics never affect `last_seen`, tick assignment, the canonical hash or replay data.

### 1.3. Scope of existing issues

| Issue | Impact on this plan |
|---|---|
| [#76](https://github.com/Loci2D/loci2d/issues/76) · Fixed-point collisions | Separate physics work. Use release for private historical comparisons. A successful replay does not establish collision correctness. Reassess against the Round 3 bounds gate. |
| [#77](https://github.com/Loci2D/loci2d/issues/77) · Lua spawn during join | Separate ID-allocation fix. Admission must precede allocation. A map spawning entities in `on_player_join` needs the #77 regression check before claiming replay parity for that map. |
| [#78](https://github.com/Loci2D/loci2d/issues/78) · Benchmark | Independent. Keep benchmark output away from match captures and reference fixtures. |
| [#82](https://github.com/Loci2D/loci2d/issues/82) · Duplicate checkpoints | The reader hardening is independent. Inspect the raw repeated checkpoints in Step 2 tests so verifier deduplication cannot hide a writer regression. |
| [#83](https://github.com/Loci2D/loci2d/issues/83) · Zero frequency and non-finite playback speed | Share the positive-rate rule at server startup and room creation. Reuse any validation landed first and coordinate the overlapping server test. Reader, writer and spectator hardening stay with #83. |

Recheck these separate issues at implementation time. This plan leaves their scope and status unchanged.

---

## 2. Module Map & Ordered Implementation Sequence

Implement sequentially in this order to keep each change cohesive and testable:

| Order | Path | Action | Responsibility |
|---:|---|---|---|
| 1 | `src/world/instance.rs`, `src/world/session.rs` | Edit | Add `max_players: Option<usize>` with `try_with_max_players`. Validate authorization and classify fresh admission, active rejoin, rebind and grace resume before mutation. Enforce §3.1 for direct and network callers and migrate direct callers and tests to explicit conflict handling. Preserve ADR-0022 epochs, ACK rules and ADR-0024 sweep ordering. Collect validated events by epoch and preserve the source epoch on pending Pongs per §5.2. |
| 2 | `src/lib.rs`, `src/room/mod.rs`, `src/room/metrics.rs` | New / Edit | Register `pub mod room` so the metrics compile and can be tested before the manager. Export atomic `RoomMetrics` (atomics only: tick duration last/total/max including I/O & send, `overrun_count`, tick interval/lag, counts, `ingress_queue_dropped`, `ingress_wait_us` count/total/max, `pongs_queued`, `pongs_sent`, `pongs_failed`, `pongs_abandoned`, `client_reported_rtt_*`, `capture_failed`, `RoomLifecycleState`) and `RoomMetricsSnapshot`. |
| 3 | `src/game_loop/tick.rs`, `src/replay/recorder.rs` and room capture helpers | Edit | Apply §1.2, enforce the FIFO budget, handle the unbound conflict reply in §3.1 and expose the structured outcome in §5.1. Report Pong outcomes and finalize epoch summaries per §5.2. Wrap `to_bytes` with atomic persistence for managed replay paths. Propagate write and flush failures for every enabled sink. Keep legacy test and spectator call paths working. |
| 4 | `src/network/edge.rs`, `src/network/mod.rs` | New / Edit | Implement `IpRateLimiter` (bounded `MAX_TRACKED_IPS = 4096` token-bucket with `60 s` idle + LRU eviction, applied **before** Protobuf decode), `EdgeMetrics`, `RoutingTable` (snapshot the route under a short lock, preserve `received_at`, `room_id = 0 -> default_room_id` without fallback), and `run_demux_server` (`50 ms` read timeout, silent drop for malformed & unknown-room packets including `JoinIntent`, non-blocking `try_send` outside the lock). Keep `run_server` in `src/network/server.rs` intact for spectator/legacy tests. |
| 5 | `src/room/manager.rs`, `src/room/mod.rs` | New / Edit | Export `RoomManager`. Own admission, generation IDs, worker initialization and release, routing, default alias, reaper and shutdown per §4. Publish and log final outcomes once after join under §5.3. Keep process failure independent of history eviction. |
| 6 | `src/config.rs`, `src/main.rs` | Edit | Add env/CLI options including `--playtest` (refusing non-TTY/redirected `stdout` for invite emission), startup conflict checks, backwards-compatible single-room mode (`MatchState::Ended` signals coordinator via reaper), operator `stdin` commands with strict secret hygiene, and exit code `1` on fatal room error or capture failure (via sticky global indicator). |
| 7 | `src/main.rs`, `src/replay/player.rs`, `src/replay/error.rs` | Edit | Add the opt-in coverage check in §5.3, CLI help and distinct diagnostics. Keep ordinary verification and shared v1/v2 decoding unchanged. |
| 8 | `tests/room_manager_integration_test.rs`, replay CLI tests and unit tests | New / Edit | Consolidate the §7A scenarios. Add focused tests alongside each earlier change. Reuse the existing replay and v0.7 suites. |

---

## 3. Modes, Configuration Defaults & Validation Rules

| CLI Flag | Env Var | Default (Single-Room) | Default (`--multi-room`) | Default (`--playtest`) | Status / Validation |
|---|---|---|---|---|---|
| `--multi-room` | `MULTI_ROOM` | `false` | `true` | `true` (implied) | `MatchState::Ended` reaps only that room. |
| `--no-default-room` | — | `false` | `false` | `true` (implied) | Starts with `0` rooms (`default_room_id = None`). |
| `--playtest` | `PLAYTEST_MODE` | `false` | `false` | `true` | Implies `--multi-room` and `--no-default-room`. Requires capture and a per-room `access_token`. |
| `--max-rooms <N>` | `MAX_ROOMS` | `16` | `16` | `16` | Configurable administrative cap (`>= 1`). Not a per-host acceptance requirement. |
| `--max-players <N>` | `MAX_PLAYERS_PER_ROOM` | `16` | `16` | `16` *(pass `6` for Arena 3v3)* | Engine-agnostic per ADR-0016 (`>= 1`). |
| `--room-queue-capacity <N>` | `ROOM_QUEUE_CAPACITY` | `1024` | `1024` | `1024` | Per-room capacity in `1..=65536`. The dequeue budget is independent. |
| `--max-packets-per-tick <N>` | `MAX_PACKETS_PER_TICK` | `256` | `256` | `256` | Approved initial value, configurable & subject to empirical validation (`>= 1`). |
| `--replays-dir <DIR>` | `REPLAYS_DIR` | `None` (`--record` optional) | `./replays` | `./replays` (mandatory) | Must be writable directory (created if missing). |
| `--no-record` | — | n/a | Allowed | **Rejected** | Forbidden in `--playtest`. |
| `--rate-limit-pps <N>` | `RATE_LIMIT_PPS` | `300` | `300` | `300` | **Provisional** — requires host NAT measurement (`>= 1`). |
| `--rate-limit-burst <N>` | `RATE_LIMIT_BURST` | `120` | `120` | `120` | **Provisional** — requires host NAT measurement (`>= 1`). |
| — | `MAX_TRACKED_IPS` | `4096` | `4096` | `4096` | **Provisional** — bounded map (`>= 1`). |
| `--tick-rate <HZ>` *(per room / `TICK_RATE`)* | `TICK_RATE` | `30` | `30` | `30` | Require a positive rate before live server bind or spawn and before room reservation. Reject zero. Playback reads the file rate. |

**Replay-only option (R4-06).** `--expect-final-tick N` requires both `--replay <FILE>` and `--verify`. Parse one nonnegative decimal `u64` including zero. Reject a missing, invalid, overflowing or repeated value and any use without both flags with exit 1. Preserve existing script-source conflicts and mode checks. See §5.3.

**Ambiguous Startup Combinations (Rejected with Exit Code `1`):**
- `--no-default-room` without effective multi-room mode (`--multi-room`, `MULTI_ROOM=1`, `--playtest`, or `PLAYTEST_MODE=1`). Use `--multi-room --no-default-room` to start empty with dynamic creation, or `--multi-room --max-rooms 1` for sequential single-concurrency matches (R-04).
- `--no-default-room` or `--playtest` combined with initial-room-only flags: `--record`, `--record-csv`, `--access-token`, or `--generate-access-token`.
- `--playtest` combined with `--no-record`, or simultaneous `--record` and `--no-record`. Keep replay-only `--embedded-only` and its existing CLI conflicts unchanged.
- Empty/whitespace `--access-token` or `--access-token` + `--generate-access-token` together (existing Step 1 rule).
- Explicit `--record <PATH>` pointing to an already-existing file (rejected; never truncates prior matches).
- `TICK_RATE=0`, `max_rooms=0`, `max_players=0`, `room_queue_capacity outside 1–65536`, `max_packets_per_tick=0`, `rate_limit_pps=0`, `rate_limit_burst=0`, or `MAX_TRACKED_IPS=0`.

### 3.1. R4-04 · Option A approved · Admission and occupied destinations

Keep schema and credential validation in `Instance::apply_inbound_packet` ahead of any conflict disclosure. In a protected room a valid `session_token` can authorize resume without a new invite. A stale token grants no exemption. Count `sessions.len() + disconnected_sessions.len()`. Grace reserves a slot and releases the address. Each `SocketAddr` (IP and port) can have only one active session per `Instance`.

| Authorized operation | Admission rule |
|---|---|
| Fresh allocation, including an expired token treated as a fresh join | Require a free slot before allocating any ID, session, entity or epoch, running Lua or recording a replay entry. |
| Same active session, same address | Allow at capacity. Keep epoch and movement sequence, reset the snapshot baseline per ADR-0022. |
| Active rebind or grace resume to a free destination | Allow at capacity, keep the reserved slot and allocate a new epoch per ADR-0022. |
| Active rebind or grace resume to another active session's address | Reject at any occupancy. Do not fall back to a fresh join or rejoin of the occupant. |
| Address used in a different room | Apply each room's admission rules independently. |

1. **Shared validation.** In the `Instance::handle_join_with_token` path, resolve the token's session and inspect the destination before either removal or insertion. Direct calls must also be fallible. The current `JoinResult` only models success. Propagate an explicit conflict to callers without panicking or fabricating an entity. Keep successful join and resume behavior.
2. **No partial mutation.** On conflict preserve `sessions`, `disconnected_sessions`, `entity_to_addr`, `tokens`, entities, ID and epoch allocation, capacity, activity, grace timers, ACKs, movement sequences and both sessions' telemetry. Do not call Lua. The packet still consumes a FIFO slot and contributes to room-level wait metrics under §1.2.
3. **Unbound rejection.** Map the conflict to `ApplyIntentResult::Rejected` with `replay_entry: None`. Preserve the request sequence and use a generic rejection without credentials or occupant metadata. In `src/game_loop/tick.rs` avoid the `get_session(&pkt_addr)` fallback for this reply. Neither `ServerPacket` nor `ServerResponse` may inherit the occupant's epoch. Use the existing pre-join rejection convention. Distinguish this case structurally from session-bound and Lua rejections. Preserve Lua replay entries with effects under ADR-0024.
4. **Regression coverage.** Run §7A P1.3a–c on both entry paths, at capacity and with spare slots. Prove session integrity and successful retry at a free address.

---

## 4. Operator Console Commands (`stdin` only) & Error Handling

- `create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] [--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] [--record <FILE> | --no-record] [--default]`
  - In `--playtest`: rejects `--no-record`; auto-generates a 16-hex `access_token` if neither token flag is provided; **refuses room creation/invite emission if `stdout` is redirected / non-TTY** (`IsTerminal` check); rejects `--default` only if no token exists (never true in `--playtest`).
  - Outside `--playtest`: generated invite emission (`--generate-access-token`, on initial startup or `create-room`) also requires a private interactive TTY on `stdout` (R-03 Option B). Open rooms and explicit pre-provisioned `--access-token <CODE>` remain allowed when `stdout` is redirected outside `--playtest`. `--log-file` may coexist with the private TTY. Scripts that previously parsed generated invites from pipes must be adapted. Avoid passing real credentials in CLI arguments, shell history, or session recordings.
  - Returns explicit error without affecting running rooms on invalid args, `tick_rate == 0`, `max_rooms` cap, script failure, unwritable dir, or file path collision (rollback per ADR-0023 §4).
  - Delivers generated invite token **exclusively** via the operator's private interactive TTY `println!`; **never** writes tokens or raw `create-room ... --access-token ...` command lines to `--log-file`, structured logs, `.loci`, or `.sessions.jsonl`.
- `rooms [--history]` (alias: `list [--history]`) — active rooms (`id`, `match_seq`, `default`, `map`, `tick_rate`, `players/max`, `state`, `tick`, `auth`, `capture_status`, `replay_path`). Uses the centralized aggregate `CaptureStatus` (R-09) with exact precedence: `capture=FAILED` (any known failure in replay, JSONL, or CSV, even after recovery), `capture=unavailable` (configuration unknown in `Starting` or missing required final status on panic), `capture=disabled` (config known and no sink enabled), `capture=ok` (at least one sink enabled, zero known failures, required info available). Standalone CSV counts as an enabled sink even when `--no-record` disables the automatic replay+JSONL pair. With `--history`, appends the bounded `RoomOutcome` metadata ring (`MAX_FINISHED_HISTORY = 64`), including `reason`, `final_tick`, `ticks_executed`, `last_persisted_checkpoint_tick`, per-output failures and `final_write` results, and the `no_verifiable_ticks` flag. Never displays tokens.
- `metrics [room_id]` (alias: `stats [room_id]`) — global `EdgeMetricsSnapshot` + per-room `RoomMetricsSnapshot` (tick duration last/avg/max µs, `overrun_count`, tick interval/lag, `ingress_queue_dropped`, `ingress_wait_us` count/avg/max, `pongs_queued`, `pongs_sent`, `pongs_failed`, `pongs_abandoned`, `client_reported_rtt_*`, the same centralized `capture=<status>` label, and `NetworkDiagnosticsSnapshot`). Never displays tokens.
- `destroy-room <id>` — binds once to the current generation, withdraws its route, signals stop and waits for the reaper to publish that generation’s `RoomOutcome` after final I/O and join. Prints the result (including per-output status, last persisted checkpoint and `no_verifiable_ticks`).
- `default-room <id|none>` — updates `room_id = 0` route target. In `--playtest`, rejects `<id>` if it lacks an `access_token`.
- `help` — lists available operator commands.
- `stop` / `quit` / `exit` / `q` (and `SIGINT`) — executes global route-first `shutdown_all()`, prints final outcome summary for active/reaped rooms, exits `1` for a startup, capture, fatal simulation, audit or reaper failure and `0` after a clean stop.

### 4.1. R4-03 · Option B approved · Dedicated reaper and room lifecycle

The `RoomManager` coordinates `Starting → Running → Stopping → Finished`. Bind all internal operations to `(room_id, match_seq)`, including initialization acknowledgements, gate release or cancellation, route and alias changes, stop notices, completions and waiters. Resolve the CLI room ID once. Ignore duplicates and stale messages without retargeting a new generation. No wire changes.

- **Starting.** Reserve a slot, nonzero ID and monotonic `match_seq` under the coordinator. Count reserved and stopping slots toward `MAX_ROOMS` until cleanup. The manager protects the reservation from allocation through submission and rolls back failures before a successful send. After a successful send the reaper owns collection. The manager settles the in-flight count once at authorization or cancellation, including on recoverable unwind. Submit a spawn request to the reaper outside the state and routing locks. The reaper registers the generation, spawns a worker blocked on initialization authorization, stores its handle and confirms ownership. Only then may the manager authorize initialization. A rejected request, spawn failure, lost confirmation or cancellation must settle the reservation and the in-flight spawn count. The worker creates its own VM, prepares one bundle for both execution and recording, initializes Lua once and reserves all enabled paths. Preserve script-free mode when no script is selected. A requested script that fails to load aborts creation. Capture the actual room ID in `header.instance_id` and the effective map, seed, rate, script payload and matching hash in the header. Keep the original logical map name separate from its filename-safe form.
- **Publication.** After `InitAck::Ok` the worker waits at a cancellable first-tick gate. Serialize publication with shutdown. Install the route and optional alias and transition to `Running` only for a current `Starting` generation while admission is open. Only then release the gate. If spawn or initialization fails or cancellation wins, publish no route, invite or outcome. Unblock any waiting worker to exit without ticking. The unpublished worker rolls back only its own capture reservations before exit. The reaper collects it and resolves the creator before releasing the generation. If publication wins, even a stop before tick 0 produces the §5.1 zero-tick outcome on orderly shutdown. Interactive creation failure returns a command error. Initial startup failure exits 1.
- **Running.** Stamp `received_at` at UDP receive time. Preserve the full `InboundClientPacket`. Resolve the alias and snapshot the route in one read, then release the lock before `try_send`. Never retry a stale sender against a recycled ID. Keep real room IDs and current epochs on session-bound replies. For non-handshake traffic, reject a mismatched nonzero epoch and reject zero once `client_capabilities != 0` or `seen_nonzero_epoch` is set. Maintain silent unknown-room drops and explicit authorization errors for existing rooms. These responses remain distinguishable.
- **Stopping.** Transition to `Stopping` once per `(room_id, match_seq)`. Concurrent `destroy-room`, `Ended` and shutdown requests share one finalization. A stop request cannot erase a fatal or capture failure. Withdraw only that generation's route and matching alias. Signal via a control path independent of the full data queue. A worker reporting `Ended` or fatal failure stops taking input immediately and signals before final I/O. No lock spans Lua, capture I/O, waiting for an acknowledgement or joining.
- **Reaping.** The dedicated reaper creates and retains each `JoinHandle`. Only the reaper calls `join()`, exactly once per spawned worker, outside locks. Act on stop notices without waiting for final I/O. Delivering a completion must never require the reaper to join the sender first. Check `JoinHandle::is_finished()` periodically even without messages and only join finished workers. Continue collecting other rooms during a slow flush. If a worker dies silently, remove that generation's route and matching alias and collect it without waiting for a missing `RoomCompletion`. After join, roll back unpublished starts. For a published match, consolidate the post-flush `RoomCompletion` and join result under §5.1. An unwinding panic is fatal even without a completion. Transition to `Finished`, record exactly one `RoomOutcome`, notify all waiters for that generation, then release the ID and slot.
- **Global stop.** On a console stop or `SIGINT`, close admission, mark pending starts cancelled, detach all routes and clear the alias before signalling all workers. Wake workers at the start gate. Keep stop delivery independent of UDP capacity and the coordinator independent of a blocked console reader or a pending `destroy-room` result. Join outside locks. The demux checks shutdown under sustained traffic as well as on read timeout. The coordinator waits for the demux and reaper, including all worker joins, and the administrative executor. Single-room completion wakes it independently of blocked stdin. In multi-room mode a sibling continues after a room-local fatal error until its own stop or global shutdown.
- **Emergency collection.** Preserve pending registrations, join state, rollback, outcome consolidation, history insertion, audit and notification progress per generation across unwinding of the normal loop. Record the consumed join and its result before dropping any panic payload. Retain valid outcomes and skip confirmed effects during recovery. A cancelled unpublished attempt settles only its rollback and creator. Require confirmed ownership before initialization. Serialize failure with admission and publication. The dedicated reaper completes emergency collection without restarting normal operation. Settle in-flight spawns and waiters without circular waits. Preserve the existing route-first, generation-aware shutdown and keep joins and I/O outside manager and routing locks.

**Playtest Hosting & Secret-Delivery Policy:** Target playtest hosts are (1) an **Oracle Cloud Always Free VPS** (SSH + `tmux`) and (2) a **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary router UDP port-forwarding). Docker (`docker-compose.yml`, where only `client` enables `stdin_open`/`tty`) stays out of playtest scope (docs/dev only). Because `src/logging.rs` writes `Info` logs to `stdout`, `--playtest` delivers invites **only** to a private interactive TTY and refuses redirected/non-TTY `stdout`. File-based invite output (`--invite-out`) is deferred out of Step 2 as a future option if automated/supervised operation is later needed.

---

## 5. Capture File & Telemetry Contracts

- **Automatic Naming (Collision-Free Across Runs & Recycled IDs):**
  - Replay: `<replays_dir>/run_<server_run_id>_match_<match_seq>_room_<id>_<sanitized_map>_seed<seed>.loci`
  - Session telemetry: `<replays_dir>/run_<server_run_id>_match_<match_seq>_room_<id>_<sanitized_map>_seed<seed>.sessions.jsonl`
  - Map names sanitized strictly to `[a-zA-Z0-9_-]`.
  - Reserve each replay and companion path exclusively before publication, including an explicit `--record` file and its sibling telemetry file. On a partial reservation failure, preserve pre-existing files. Multi-room capture includes both `.loci` and `.sessions.jsonl`. Preserve opt-in recording and independent `--record-csv` in single-room mode. A permitted `--no-record` disables the automatic pair and reports capture disabled.
  - Validate and serialize via `ReplayRecorder::to_bytes`. Write an exclusively created temporary in the same directory and check write and flush before replacing the owned replay path. On failure, clean up only the owned temporary and preserve the last successful file. Do not use `save_to_file` directly on the reserved live path. Atomic replacement covers one replay file. No cross-file transaction or power-loss durability guarantee is implied.
  - Append finalized session summaries incrementally and check write and flush errors, including the final flush of all enabled CSV/JSONL streams. Latch errors from any enabled output even when the replay itself remains valid.
- **Session telemetry.** Apply §5.2 to the companion JSONL and §5.1 to write or flush failures.
- **Two-Room Arena Map Note:** `src/config.rs` resolves script paths; `loci-arena` selects map geometry inside Lua (`core/map_config.lua` loaded by `core/arena_map.lua`, with fallback). To run two distinct Arena maps concurrently without editing shared files, prepare two independent bundle copies with distinct `core/map_config.lua` and pass `--script-path` per room, then verify each room's replicated `map_name`, geometry, and `.loci` header.

### 5.1. R4-01 · Option B approved · Structured termination and capture results

Apply the same contract in single-room and multi-room modes. The names below describe responsibilities. The implementation may choose equivalent Rust types.

1. **Structured termination.** Return a `GameLoopOutcome` with the reason, completed tick count and capture summary. Distinguish normal match end, operator destruction, server shutdown and fatal execution. For a fatal error preserve stage, failed tick and sanitized cause independently of all capture errors. Keep `ReplayRecordError` for replay recording failures and `ReplayError` for playback. Deliver the post-flush result through `RoomCompletion`. The reaper keeps a bounded `RoomOutcome` identified by `server_run_id`, `match_seq`, `room_id` and `map_name`, including paths and `finished_at_utc_ms`. When no result survives a worker panic, mark the outcome fatal and missing data unknown.
2. **Persistent capture failures.** For each enabled output (replay, CSV, session JSONL), retain the first `capture_error` with stage, cause and tick when known, a failure count and an independent `final_write` status. Distinguish disabled, unknown or incomplete, succeeded and failed. Surface failures immediately in logs, `rooms` and `metrics` via the centralized aggregate label (`capture=FAILED`, `capture=unavailable`, `capture=disabled`, `capture=ok`; standalone CSV counts as enabled even when `--no-record` disables replay+JSONL). A successful retry can restore replay coverage. A later successful CSV or JSONL flush cannot establish that missing rows were restored. `capture=ok` only describes capture-operation health; check match termination, replay terminal coverage, and audit persistence separately.
3. **Continue after a capture failure.** Reject a failed reservation before publication and apply §4.1 rollback. After publication, keep the affected match running even in `--playtest`. Keep committed replay history for the next scheduled save or final write. The operator can still stop the match. A fatal simulation error ends the affected room even if recording is disabled. Preserve every independent failure and attempt to finalize the other enabled outputs.
4. **Independent coverage.** Track `final_tick` from successful simulation, `last_persisted_checkpoint_tick` from the last successfully replaced replay and `final_write` separately. Advance persisted coverage only after successful publication of the file. An in-memory grace checkpoint does not advance it. On failed replacement retain the previous value. Use absence if no checkpoint has been persisted. Never infer verification or terminal coverage from a successful write.

**Example.** With the last checkpoint at 120, completed ticks 0 through 122 and a fatal Lua error at 123, report `ticks_executed = 123`, `final_tick = Some(122)` and the failure at 123. If the committed prefix is saved with that checkpoint, report `last_persisted_checkpoint_tick = Some(120)` and a successful replay `final_write`. Never manufacture a checkpoint for 122 from the mutated state of tick 123.

| Case | Evidence and reporting | Shutdown |
|---|---|---|
| Orderly end before tick 0, recording enabled | `ticks_executed = 0`, `final_tick = None`, `no_verifiable_ticks = true`. Flush the header without a synthetic checkpoint. Verification reports `no checkpoints`. | No fatal or capture flag solely for zero ticks |
| One or more completed ticks, normal close | `final_tick = Some(ticks_executed - 1)`. Require `last_persisted_checkpoint_tick == final_tick` and exactly one checkpoint at that tick in a successfully finalized recording, including tick 0. | Clean if no failures |
| Fatal input, sweep or tick | Preserve the last completed tick as metadata, separately record the failed stage and tick. The saved prefix may lack terminal coverage or any checkpoint. Never claim a complete match. | Fatal flag, exit 1 |
| Autosave fails, final replay write succeeds | Continue simulation. Retain the first failure and count. Show the successful final write and the coverage actually restored. | Capture flag, exit 1 |
| Final replay, JSONL or CSV write or flush fails | Identify the affected sink. Keep any earlier valid replay and its actual coverage distinct from the last simulated tick. Preserve a concurrent fatal reason too. | Capture flag, exit 1 |

On the first capture failure of a published room, set `RoomMetrics.capture_failed`. Any fatal or capture failure sets the process-wide `has_capture_or_fatal_error` permanently for that run. Neither `take_record_error()` nor a later successful flush nor history eviction can reset it. Only the coordinator exits the process, with code 1 on shutdown if the flag was set. Healthy siblings continue. Track reaper failure independently (`reaper_failed`). Exit 1 on startup failure, capture or fatal match failure, audit failure or reaper failure. Preserve earlier errors and known results. Do not retry an audit write with uncertain completion or infer successful capture from an incomplete finalization.

### 5.2. R4-05 · Option B approved · One summary per connection epoch

When session capture is enabled, append one `SessionEpochSummary` per finalized epoch to `.sessions.jsonl`. Key each row by `(server_run_id, match_seq, room_id, session_id, session_epoch)` and include `entity_id`, `joined_at_utc_ms`, `ended_at_utc_ms`, `end_reason`, `movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped` and the counters below. Exclude `access_token` and `session_token`. Keep all telemetry out of the canonical hash and `.loci`.

1. **Two-stage closure.** Open on accepted admission. A Lua-rejected fresh join can produce a replay entry without starting an epoch. A same-address active rejoin preserves its start time and counters. An R4-04 rejection leaves both epochs intact. Grace keeps the epoch pending. On rebind or resume, freeze the old epoch's end time and reason (`rebind` or `resume_replace`) and open a fresh accumulator. Close remaining epochs on `disconnect`, `timeout` without grace, `grace_expired`, `match_ended`, `room_destroyed`, `fatal_error` or `server_shutdown`, including sessions in grace. After logical close accept only outstanding Pong results. Finalize once they settle, including on handled fatal exits before `RoomCompletion`. Apply §5.1 on JSONL failure or panic. Never fabricate a missing summary.
2. **Pong outcomes.** At enqueue retain the originating session and epoch in the room worker and increment `pongs_queued`. Resolve each item exactly once against its original accumulator, even if the address is rebound, disconnected or reused. In `send_pongs` keep the existing `server_hold_us` calculation. Count a full local UDP send as `pongs_sent`, an unsuccessful send attempt as `pongs_failed` and a discard before an attempt as `pongs_abandoned` (including encoding failure or a fatal input abort before drain). Settle pending items before writing a closed epoch. Enforce `pongs_queued = pongs_sent + pongs_failed + pongs_abandoned` on finalized summaries. Live snapshots may still have outstanding items. Local send results establish neither client receipt nor transport loss.
3. **RTT reports.** On each accepted `PingIntent` with `client_rtt_us > 0`, update `client_reported_rtt_count`, `client_reported_rtt_min_us`, `client_reported_rtt_avg_us`, `client_reported_rtt_max_us` and `client_reported_rtt_mean_abs_delta_us`. A zero report can still queue a Pong. Never poll `last_reported_rtt_us` on a tick or carry a sample into a new epoch. Count repeated positive reports as reports, even if they repeat one measurement. With no reports use count zero and `null` statistics. Mean absolute delta uses consecutive positive reports within one epoch and is `null` until the second report.
4. **Future correlation.** Server `0.7.0` exposes the existing resolved `room_id` and `session_epoch` on the wire. Keep `server_run_id`, `match_seq` and `session_id` server-side. In the subsequent SDK plan, scope correlation to the operator-identified run, then use the two wire fields. Per-Pong RTT net of `server_hold_us`, jitter and estimated loss belong to the later SDK stage. The later Arena update consumes the updated SDK. Neither downstream checkout nor client-side metrics are required to accept this server change.
5. **Integrity.** Exercise §7A P1.2a–e using controlled server inputs, injected send outcomes and decoded JSONL. Compare simulation hashes and replay data independently of telemetry.

### 5.3. R4-06 · Option B approved · Optional terminal coverage audit

1. **Compatibility.** Use `--replay <FILE> --verify --expect-final-tick N` for an independent zero-based terminal tick from the matching `RoomOutcome.final_tick`. Keep the existing v1/v2 reader, ordinary `--verify` behavior and report, script selection, canonical hash, replay writer, playback and CSV semantics unchanged. Apply the extra check only when requested. Document it in CLI help. Never infer `N` from `ticks_executed`, `VerificationReport.total_ticks`, the last frame, a final hash or `last_persisted_checkpoint_tick`.
2. **Coverage and diagnostics.** After normal file validation retain `ensure_verifiable` and its `no checkpoints` failure before script preparation. In the opt-in path inspect the original `ReplayPlayer::checkpoints()` slice before conversion to `BTreeMap`. Reject any duplicate tick, including identical hashes, as `Duplicate checkpoint` with the tick. Require exactly one checkpoint at `N`, maximum checkpoint tick equal to `N` and no frame beyond `N`. A frame at `N` is optional. On `Coverage mismatch` report expected tick, maximum checkpoint tick and any later frame tick. Preserve `ReplayError::ScriptMismatch` and the existing script diagnostics. Run the normal deterministic verification for a structurally eligible file. Reserve `Desync Tick:` for a canonical hash mismatch. Exit 1 on failure. Emit success only after both checks pass, identifying the verified terminal tick. Do not synthesize missing checkpoints or change ordinary verification to reject legacy files.
3. **Independent record.** After join and finalization, persist one sanitized `RoomOutcome` per published match, including automatic completion, handled failures and panic with unknown fields. Include `server_run_id`, `match_seq`, `room_id`, map, capture paths, end reason, `ticks_executed`, `final_tick`, `last_persisted_checkpoint_tick`, `no_verifiable_ticks`, per-output failure counts, sanitized first errors and `final_write`. When `--log-file` is configured, write and flush the audit record regardless of console log level (including `--quiet` and `--log-level off`), keeping console filtering unchanged for automatic emission (R-08). On write or flush failure, emit a sanitized `[AuditError]` directly to `stderr`, retain the in-memory outcome and sibling rooms, keep capture health distinct, and exit `1` at shutdown. Run audit I/O outside routing locks and never log credentials or raw input. Keep the run log alongside captures so the outcome remains available beyond history eviction and process exit. Without independent outcome evidence, leave terminal coverage unconfirmed. No separate manifest is required. Automatic console diagnostics are best effort. A console write error must not panic the reaper, prevent outcome delivery, change match termination, capture health or replay coverage, or alter the exit status by itself. With `--log-file` configured, writing and flushing each published match’s audit record remains mandatory at every log level. Record an audit failure before attempting a direct, sanitized `stderr` diagnostic. A failed diagnostic must not mask that failure. Release the file lock before console I/O. If audit is interrupted before persistence is confirmed, mark it uncertain, latch the audit error separately from the reaper failure and avoid retrying an operation that may already have taken effect. Preserve confirmed writes and deliver the same valid outcome to generation waiters. The MVP uses synchronous I/O, so a blocked destination may delay completion. Requesting shutdown must remain independent of output I/O.
4. **Audit result.** Record hash verification, terminal coverage, match termination and per-output capture health separately. An orderly completed match with recording needs a matching outcome and verified terminal tick. Check persisted coverage against that same outcome. If `final_tick` is missing or unknown, mark coverage unavailable. Zero completed ticks have no verifiable tick. One completed tick uses `N = 0`. A fatal match remains interrupted even if the saved prefix verifies. A recovered replay does not erase previous errors or prove JSONL or CSV completeness. Preserve the §5.1 exit policy.
5. **Regression coverage.** Use §7A matrices #8a–e and immutable source fixtures. Run the optional private v1 baseline in §7C without supplying a guessed final tick.

---

## 6. End-to-End Online Playtest Runbook (Post-Implementation Examples)

> Use this playtest runbook after the SDK and Arena updates. Recheck match termination against the selected Arena revision before rehearsal.
>
> Arena `4e69a9c` / `a0e2981` does **not** currently invoke `end_match` in its server scripts. Until it does, the operator closes each Arena match explicitly via `destroy-room <id>` before launching the next round.

### A. Normal 3v3 Invite-Only Playtest Flow

```bash
# 1. Prepare the parent directory before opening the server log in a private TTY.
mkdir -p ./playtest_captures
# Note: --playtest refuses invite emission if stdout is redirected / non-TTY
BIND_ADDR="0.0.0.0:8080" LOCI_LOG=info ./target/release/loci2d \
  --playtest \
  --max-players 6 \
  --replays-dir ./playtest_captures \
  --log-file ./playtest_captures/server.log
```

Operator console session (`stdin` in private TTY):
```text
create-room --script-path /path/to/arena_mata_mata/main.lua --map mata_mata --seed 20261220 --generate-access-token
# -> [Room] Created room_id=1 match_seq=1 map=mata_mata tick_rate=30 max_players=6 auth=token
# -> [Room] Replay reserved: ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.loci
# -> [Auth] Room 1 invite (private TTY only, never logged): <REDACTED_INVITE_TOKEN>

rooms
# -> id=1 seq=1 default=no map=mata_mata rate=30 players=6/6 state=Running tick=4120 auth=token capture=ok

metrics 1
# -> Edge: rx=38410 rate_drop=0 malformed=0 unknown_room=2 queue_full=0
# -> Room 1: tick=4120 dur_us(last/avg/max)=1180/1410/4920 interval_max_us=34810 overruns=0 q_drop=0 ingress_wait_us(count/avg/max)=3200/16100/36100 pongs(queued/sent/failed/abandoned)=162/162/0/0 rtt_rep_avg_us=68400 capture=ok

destroy-room 1
# -> [RoomOutcome] server_run_id=20261220T190000Z match_seq=1 room_id=1 reason=operator_destroy final_tick=5400 ticks_executed=5401 last_persisted_checkpoint_tick=5400 replay_final_write=succeeded capture=ok
# ->   replay:    ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.loci
# ->   telemetry: ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.sessions.jsonl

stop
# -> [Server] All rooms stopped cleanly (0 errors). Exit code: 0
```

Retain `server.log` and match the paths to the final `RoomOutcome` by run, match and room. Use the logged zero-based `final_tick` or the same outcome from `destroy-room` or `rooms --history`. In this example it is 5400 for 5401 completed ticks. If the outcome is missing or has no final tick, follow §5.3 and leave terminal coverage unconfirmed.

```bash
LOCI_LOG=info ./target/release/loci2d \
  --replay ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.loci \
  --embedded-only --verify --expect-final-tick 5400
```

For a clean scripted Arena match require exit 0, the embedded source log, verified coverage at the expected tick and a matching session JSONL. Check the reason, persisted tick and each output status in the retained outcome. Record earlier errors even after recovery. Inspect outputs locally for secrets without printing them or placing real credentials in shell arguments. Use synthetic credentials for CI redaction tests.

### B. Capture-Failure Scenarios (Expected Behavior)

1. **Duplicate/unwritable path on `create-room`:** `create-room --record ./playtest_captures/existing.loci` fails during preparation (`create_new(true)` error), rolls back slot and ID, prints `[Error] Room creation failed: replay path already exists (existing match preserved)`, leaves active rooms running, and never truncates `existing.loci`.
2. **Mid-match disk full or failed flush.** Report the affected room, generation and sink without secrets. Mark `capture=FAILED` in the console, retain `capture_error` in the outcome and exit 1 at shutdown, even after recovery. Keep the affected match and its siblings running after an autosave error. If a later save succeeds, show both the recovery and the original fault. A failed final replacement leaves the previous snapshot available for partial analysis.
3. **Partial verification.** In the §5.1 fatal example, use 122 as the expectation even if the last persisted checkpoint is 120. Ordinary verification may pass while the coverage check fails. Record the fatal stop and incomplete coverage separately. Never lower the expectation to make the check pass.

---

## 7. Verification & Acceptance Test Matrix

### A. Offline Reproducible CI Suite (Clean Clone, Self-Contained, Deterministic)

Use `tests/room_manager_integration_test.rs` and unit tests with embedded minimal Lua scripts. The server suite requires neither an SDK nor an Arena checkout. Keep host timing thresholds in §7B.

| Area / Finding | Test Cases |
|---|---|
| **P1.1 · Mandatory capture and integrity** | Create two rooms under the default capture directory in a temporary working directory. Close by `Ended` and `destroy-room`. Decode each file independently, inspect header identity and raw checkpoint ticks, verify recordings with completed ticks using `--embedded-only --verify --expect-final-tick N` from their respective outcomes and compare with the live hashes. Exercise zero ticks, only tick 0 and a nonperiodic last tick. Reject duplicate explicit paths, partial companion reservation and unwritable directories without publication or truncation. |
| **P1.2a · R4-05 · Epoch lifecycle** | Use two players with different reports and one early departure. Test Lua-rejected fresh join, same-address rejoin, R4-04 rejection, active rebind, grace resume, expiry, zero grace and room shutdown during grace. Decode JSONL and require one row per closed epoch on successful capture. Check keys, start and logical end times, reason, movement counters, reset on a new epoch and no credentials. |
| **P1.2b · R4-05 · Pending sends** | Queue a ping then rebind in the same tick. Repeat with disconnect and address reuse. Hold the send result, check that the old summary waits, then resolve it and verify only the source epoch gains the outcome. Verify a closed epoch cannot consume new reports. |
| **P1.2c · R4-05 · Send failures** | Inject a successful local send, a UDP error, a discard before send and a handled fatal input failure before draining Pongs. Assert each item contributes to exactly one outcome and every finalized row balances. Verify independent capture errors under §5.1. |
| **P1.2d · R4-05 · RTT reports** | No reports or only zero gives count 0 and null statistics. One positive report and 30 idle ticks give count 1 and null delta. Test repeated and distinct positive reports, interspersed zero values, an invalid epoch and a fresh accumulator after resume. Verify zero RTT does not suppress a valid Pong. |
| **P1.2e · R4-05 · Isolation** | Replay the same controlled inputs with replay recording enabled while varying session telemetry and injected local send outcomes. Compare canonical hashes tick by tick and decoded replay entries and checkpoints. Use server fixtures with repeated room IDs across runs to test key separation. No SDK or Arena required. |
| **P1.3 · Playtest and admission** | Start with no rooms. Use a controlled terminal capability in tests and a real private TTY in rehearsal. Verify refusal on redirected stdout, auto-generated invite, silent unknown-room drops, unassigned alias 0 and explicit rejection of bad credentials through direct and assigned alias routes. Test ambiguous flags and synthetic secret redaction. At capacity, reject a fresh allocation and an expired token used for a fresh join. Allow an authorized same-session rejoin with its epoch and movement sequence intact and snapshot baseline reset. |
| **P1.3a · R4-04 · Conflict matrix** | For both the direct helper and inbound packet path, present A's valid token at B's active address in the same room. Cross active A and A in grace with full and below-capacity rooms. Assert explicit rejection and compare all §3.1 state before and after. No fallback, Lua, replay entry or session summary. Check schema and authorization failures still take precedence. |
| **P1.3b · R4-04 · Rejection on the wire** | Exercise direct and default-alias routes. Decode the outer packet and inner response. Check sequence correlation, explicit rejection, empty token and absence of B's epoch or identifying data. Verify logs contain no secrets. Contrast with a Lua rejection that retains its replay entry. |
| **P1.3c · R4-04 · Recovery** | After each conflict verify that B still accepts valid traffic. Active A still works at its original address. A in grace keeps its timer and slot. Retry A at a free address without a new invite and verify the same entity, a new epoch, unchanged occupancy and no effect on B. Check that another room may independently bind the same address. |
| **P1.4 · Bounded Queues, Drain Budget & Rate Limiter Split** | **Separate** queue test (high rate limit, controlled/paused Room A consumer, small queue capacity `4`) from `IpRateLimiter` test (2 loopback clients sharing one bucket, burst rejection, `MAX_TRACKED_IPS` eviction of idle/LRU entries). Verify `max_packets_per_tick` enforces FIFO drain per tick, excess packets survive to next tick until full, unread tail discarded on close, and Room B continues progressing while Room A's queue overflows. Validate 0, 1, 1024, 65536, 65537 and usize::MAX through CLI, environment and API. Invalid values fail before live bind or capture setup. Capacity 1 works with a larger dequeue budget. |
| **P1.5a · R4-03 · First-tick gate** | Use barriers to pause after `InitAck::Ok`. Assert no tick, route, alias or invite before publication. Force each ordering of publication and shutdown. Cancellation yields rollback, no outcome and no tick. A published room stopped before tick 0 yields one §5.1 outcome. Reject zero rate. Exercise failure before spawn, thread creation failure, failure after spawn before init authorization, lost registration confirmation, panic before InitAck and cancellation after InitAck before publication. Check exact spawn and join counts, no unauthorized initialization, no invite, and selective rollback preserving unrelated files and rooms. Inject failure at reservation, invite preparation, channel preparation, send refusal, and immediately before and after a successful send. Require an exact in-flight balance and no initialization before confirmed ownership. |
| **P1.5b · R4-03 · Generation checks** | Reuse an ID after collection. Deliver delayed acknowledgements, stop notices and completions from the old generation. Verify the new route, alias, slot, worker and history remain intact. Old waiters receive only the old result, including after a reaper failure during notification. Check waiter delivery before ID and slot release. Reuse the ID after local rollback with a new match sequence. Preserve unrelated aliases, rooms and captures and ignore stale notices. |
| **P1.5c · R4-03 · Exclusive join** | Instrument one join per spawned worker, including cancelled starts. Inject an unwinding panic before publication and after publication without a completion. Repeat both variants with a panic payload that unwinds during disposal. Inject faults immediately after join and during consolidation. Require rollback for an unpublished attempt and one fatal outcome with unknown fields where appropriate for a published panic. Require no orphan worker, stale route, occupied slot or blocked waiter. Abandon a submitted request and prove that the reaper removes the generation and joins each actually spawned worker once. Require zero joins before any spawn. |
| **P1.5d · R4-03 · Stop vs completion** | Race `Ended` with duplicate `destroy-room` requests. Hold A at final flush. Assert route and matching alias already removed, ID and slot still reserved and no premature result. Finish and reap B while A waits. Release A and require one join, one outcome and the same result for all attached waiters. Include a failed final write. Inject faults after history insertion at capacity, before audit, during write or flush, after confirmed audit and during notifications. Count one history insertion and eviction, one audit attempt, durable uncertainty where applicable and the same outcome for all attached destroyers. |
| **P1.5e · R4-03 · Global shutdown** | With stdin blocked, full queues, sustained UDP and a pending start, exercise the `SIGINT` shutdown path. Also race console stop with destruction. Check admission closes and routes clear before stop delivery, all workers, demux and reaper finish and §5.1 determines exit status. Without stdin activity, reap a spontaneous `Ended` in A while B continues. Verify single-room exit with and without `--record`. Use controlled barriers for registration, publication, cancellation and finalization. Keep the FIFO open until a test observer confirms closed admission, the same generation in Stopping, a cancelled gate and no route or alias. Exercise SIGINT and stop with a full administrative queue. Check zero residual state, capture rollback, a single terminal overflow notice and per-generation join counts. Assert that every spawned worker is joined once, all pending callers resolve, no unconfirmed outcome is fabricated and only the coordinator exits the process. Interrupt local preparation and submitted requests. Confirm that shutdown progresses after each in-flight reservation is settled and leaves no unpublished outcome or capture. |
| **Matrix #1 · Real Recycling & Legacy Caveat** | Same `SocketAddr` leaves Room A, joins Room B, then Room A is destroyed and recreated with **the same `room_id`**, new `session_epoch`, and rotated `access_token`. Inject stale old-A packets -> assert zero impact on new A's ACKs, `last_seen`, Lua, or `.loci`, and zero impact on B. Test delayed join with old invite rejected; test explicit `default-room` switch. *(Does not claim epoch isolation for legacy `epoch = 0` packets.)* |
| **Matrix #2 · Independent Map Bundles** | Two minimal standalone Lua bundles with distinct geometry/replicated `map_name` loaded via `--script-path` on concurrent rooms -> confirm distinct `map_name`, obstacle sync, and `.loci` headers without editing shared files or referencing Arena in Rust. |
| **Matrix #3 · Real `Ended` vs Operator `destroy-room`** | Synthetic minimal Lua script triggers `end_match` for automatic reaping; separate test exercises explicit `destroy-room` for Arena-style matches without `end_match`. |
| **Matrix #4a · R4-02 · FIFO boundary** | With a controlled clock, start with a moving active session due to time out at the sweep, positive grace and no other refresh. Queue a valid ping before the deadline. At position 256 it refreshes activity and prevents grace. At 257 it stays queued while the sweep records `StopMovement` and a checkpoint on the current tick. The late ping alone cannot resume the session on the next tick. Resume with a valid `JoinIntent` and `session_token` and verify the new epoch. Repeat with a stale epoch at 256 and a valid ping at 257. The stale packet consumes its slot without refreshing activity. Exercise a configurable budget N at N and N+1. Apply matrix #5 to each case. |
| **Matrix #4b · R4-02 · Per-room wait** | Inject known receive and dequeue instants. Verify count, average and maximum by room, an empty sample set, rejected dequeues and drops before enqueue. Change only `received_at` with the same dequeue schedule and sweep instants. Wait metrics must reflect the difference while activity, events and canonical hashes stay identical. |
| **Matrix #4c · R4-02 · Grace and replay v2** | Drive the production sweep with controlled monotonic instants. Assert one sweep with an empty queue and one with a saturated queue even after consuming the full budget. Cover movement and navigation-only stops, an already stopped entity, zero grace, resume, expiry and overlapping periodic, grace and terminal requests. Inspect event order and uniqueness per tick. Grace alone must not trigger a disk write. Remove only `StopMovement` from a copy and require `Desync Tick:` at the transition even when final states converge. |
| **Matrix #5 · Canonical simulation parity** | Run A alone and beside a loaded B with identical initial inputs, seed, tick rate, assigned ticks and sweep instants. Compare live hashes after each completed tick and against replay. Vary B's map, lifecycle and capture failures. Separate this controlled comparison from wall-clock UDP load measurements. |
| **Matrix #6 · R4-01 · Fatal execution** | Inject failures in input, sweep and simulation with and without recording. Check the §5.1 tick-123 example, the committed prefix and absence of a fabricated terminal checkpoint. Include a nonfatal Lua rejection with recorded effects. Verify fatal and final-write failure together, a worker panic and continued progress of B. |
| **Matrix #7 · R4-01 · Capture recovery** | Force one autosave failure in A followed by a successful final write. Assert A and B advance after the failure, immediate visibility, retained error and count, restored coverage and shutdown code 1. Separately fail final replacement with a prior good file and a newer in-memory checkpoint. Preserve the old persisted tick. Inject CSV and JSONL write and flush failures independently and together. Confirm a later flush does not erase data loss. Evict the first failure after more than 64 outcomes and require exit 1. Repeat single-room exit checks, including clean cancellation before tick 0. Verify centralized `CaptureStatus` (`capture=FAILED`, `capture=unavailable`, `capture=disabled`, `capture=ok`, including standalone CSV with `--no-record`) across `rooms`, `metrics`, `rooms --history`, `destroy-room`, and `RoomOutcome` (R-09). |
| **Matrix #8a · R4-06 · CLI and compatibility** | Reject invalid arguments per §3. Exercise ordinary v1 and v2 verification without the new flag and preserve fixture hashes and reports. Test valid expectations on both formats. Confirm `--embedded-only` selects the embedded v2 payload even with a conflicting local script and preserves script mismatch errors for an invalid payload. |
| **Matrix #8b · R4-06 · Five fixture controls** | In disposable copies of `synthetic_v2_stop_movement.loci` use expected tick 2. Original checkpoints 0, 1, 2 pass both modes. Removing tick 2 or retaining only tick 0 passes ordinary verification but fails coverage. Removing all checkpoints gives `no checkpoints` in both modes. Duplicating tick 2 passes ordinary verification but fails the optional check with `Duplicate checkpoint`. Leave the source untouched. |
| **Matrix #8c · R4-06 · Boundaries and diagnostics** | Exercise no completed tick, tick 0 only, a terminal checkpoint without a matching frame and overlapping periodic, grace and terminal requests. Reject duplicate nonterminal checkpoints, an earlier or later expectation, a frame beyond N despite a checkpoint at N and a later checkpoint. Mutate a hash with valid coverage and require `Desync Tick:`. Assert exit codes and distinct diagnostics. |
| **Matrix #8d · R4-06 · Retained evidence** | Test normal, unattended, fatal and zero-tick outcomes, recovered autosave, failed replacement and a failed telemetry flush across all log levels (`trace`, `debug`, `info`, `warn`, `--quiet`, `error`, `off`). After more than 64 matches and process exit, retrieve each outcome once from `--log-file` by generation, including recycled IDs. Verify append across restarts, no duplication from history queries, redaction, unknown fields on panic, and that audit write/flush failures emit sanitized stderr diagnostics and exit 1 while keeping capture status separate (R-08). |
| **Matrix #8e · R4-06 · Independent results** | With completed tick 122, failed tick 123 and last saved checkpoint 120, verify the saved prefix normally and require `Coverage mismatch` at expected tick 122. Also test a fatal stop immediately after a covered tick and a complete replay with a failed companion. Neither may be classified as a clean match. |
| **Regression suite** | Retain the #75 shutdown E2E, #81 live UDP grace test, controlled negative test, v1/v2 fixtures, script-selection tests, v0.7 tests and both cross-architecture jobs. Keep private Arena inputs out of CI. |
| **Standard Repo Checks** | With dependencies cached and no inherited log overrides, run `cargo test --locked --offline --quiet --no-fail-fast`, `cargo clippy --locked --offline --all-targets` (0 new warnings in touched files), `git diff --check`. |

### B. Target-Host Empirical Measurements (Mandatory Before Opening Playtest — Non-Blocking for Implementation)

Candidate hosts: **Oracle Cloud Always Free VPS** (SSH + `tmux`) and **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary router UDP port-forwarding).

- **Three-Way Capacity Distinction:** Explicitly separate (1) the engine's configurable administrative cap (`MAX_ROOMS = 16`), (2) each host's effective validated operational capacity, and (3) the actual load required for the 3v3 online playtest. Sustaining `16` concurrent rooms on each candidate host is **not** a Step 2 acceptance condition.
- **Schedule Gate:** These measurements are **mandatory before inviting students to the online playtest**, but **do not block starting Step 2 implementation**.

1. **Shared-NAT Rate-Limit Calibration (Q1):** Run 6 real `loci-arena` clients behind one IP (joystick movement, simultaneous join, reconnect, and optionally 2 rooms on one IP) -> confirm **0 legitimate `rate_limited_dropped`** before freezing `RATE_LIMIT_PPS` / `RATE_LIMIT_BURST`.
2. **30 Hz Multi-Room Contention, Memory, Disk & Autosaves (P1.4):** Measure `ingress_wait_us` count/avg/max in both rooms alongside queue drops and investigate grace entries under load. Measure Room B tick interval (`p50/p95/p99/max` vs `33.33 ms` budget), `overrun_count`, process `VmRSS`, disk growth, and `ReplayRecorder` autosave impact for a defined duration (e.g., 10 min) with and without heavy Room A load on the candidate playtest host(s). Record host specs and explicit tolerances before testing.
3. **External-network dress rehearsal.** Run §6 from an external network against the real host. Retain the run log, replay and telemetry. Use §6A with the logged expected tick, check secret handling and close the UDP exposure. The Block 2 SDK checks and Block 3 Arena Round 3 gates in the parent spec still apply before the student playtest.

### C. Manual Historical Replay Verification (Not in Clean Clone)

The two local Arena Round 2 replays below are **not versioned** in `Loci2D/loci2d` or in `Loci2D/loci-arena` (`4e69a9c`). Treat them as an optional local operator check (no player PII published):

| File (Local Sibling Checkout) | SHA-256 | Expected Checkpoints |
|---|---|---:|
| `../loci-arena/replays/round2_heavy/repros/out_of_bounds/seed_464440538_mata_mata_brawl_3v3_clean/match.loci` | `833a9997c3405f0220930311a74719e9a68f51d8c782738f9d588f80c1c1453c` | `11/11` |
| `../loci-arena/replays/round2_heavy/repros/out_of_bounds/seed_530718332_mata_mata_grande_brawl_3v3_clean/match.loci` | `e44577165bca6912a1da37205ee23c38ac02deb4d273e29de60a9be244fb607f` | `14/14` |

From the engine root, set `arquivo` to one path from the table and repeat for the second sample. Use a release binary and record the revision, map, file SHA-256, exit status, embedded-source log, checkpoint count and final hash locally.

```sh
cargo build --locked --release --bin loci2d
LOCI_LOG=info ./target/release/loci2d --replay "$arquivo" --embedded-only --verify
```

Baseline from the #81 review at `8df5783` (same tree as `7fd5e43`): 32/32 private v1 replays, 389 verified checkpoints and 32 matching final hashes against the #75 reference. This is historical evidence. Rerun when available after the room changes. Keep the two seed and file-hash references above for comparison. Use the versioned synthetic fixtures for clean-clone tests.

---

## 8. Traceability of earlier review decisions

| ID | Decision carried forward | Location | Acceptance Test |
|---|---|---|---|
| **P1.1** | Single-room keeps `--record` optional; `--multi-room` defaults `--replays-dir=./replays`; `--playtest` forbids `--no-record`. Unique `run_id + match_seq + room_id` names reserved via `create_new(true)`. Atomic save + surfaced `capture_error` + exit `1`. Preserve #75 and #81 recording behavior + `no_verifiable_ticks` for 0-tick rooms. | ADR §4, Plan §§1, 3, 5, 6B, 7A | P1.1 suite (default dir, recycled ID, duplicate path, unwritable dir, mid-match failure, 0-tick) |
| **P1.2** | One summary per connection epoch. Close before settling pending sends, then persist once. Track positive RTT reports and all four Pong counters. Leave client correlation to the later SDK stage. | ADR §5, Plan §§2, 5.2, 7A | P1.2a–e lifecycle, send outcomes, report statistics and replay isolation |
| **P1.3** | Hardened `--playtest` profile (`--multi-room` + `--no-default-room`, requires capture and a valid `access_token` (auto-generated if omitted), refuses non-TTY `stdout` invite emission, `default-room` allowed only for tokenized room, rejects ambiguous flag combos). `max_players` default `16`, Arena `6` via config. Host TTY (`tmux`) on Oracle Cloud Always Free / `i3-2120` 8 GB (`--invite-out` deferred; Docker dev/docs only). | ADR §3, Plan §§3, 4, 6A, 7A | P1.3 suite (0 open rooms, unauthorized/wrong-room/alias-0, non-TTY `stdout` refusal, resume at cap, P1.3a–c address conflicts and recovery, flag conflicts, secret check) |
| **P1.4** | Approved `MAX_PACKETS_PER_TICK = 256` (configurable) FIFO drain cap, strict O(1) `RoutingTable` lock scope, overrun covering I/O + send, tick interval/lag metrics, and honest wording about shared CPU/disk/socket and full-history `ReplayRecorder`. | ADR §1 & Consequences, Plan §§2, 3, 7A–B | P1.4 split tests (queue vs rate limiter) + host 30 Hz contention check |
| **P1.5** | Two-phase creation with a first-tick gate and rollback (`tick_rate == 0` rejected upfront). Dedicated reaper thread (independent of `stdin`) cleans route/alias, joins outside locks, releases ID after join, keeps metadata-only `RoomOutcome` history (`MAX_FINISHED_HISTORY = 64`) with sticky global failure flag preserved across eviction. Global shutdown removes all routes first. Workers never call `process::exit`. | ADR §4, Plan §§2, 4, 7A | P1.5 suite (spontaneous `Ended`, sticky failure after `> 64` rooms, Lua error, invalid config, simultaneous shutdown/`SIGINT`, single-room parity) |
| **Q1** | Keep `300 pps / burst 120 / 4096 IPs` explicitly **provisional** pending 6-client shared-NAT measurement on target host(s) (`0` legitimate drops required). | ADR §3, Plan §§3, 7B | Host NAT calibration measurement |
| **Q2** | **Resolved:** Adopt **silent drop** + `unknown_room_dropped++` for unknown/closed rooms (including `JoinIntent`), preserving explicit rejections for existing rooms and Block 2 SDK guidance. | ADR §3, Plan §2, 7A | Edge guardrail test |
| **Q3** | **Resolved:** **Auto-reap** `Ended` rooms via reaper thread and keep bounded metadata-only `RoomOutcome` history (`64`) with sticky global failure indicator. | ADR §4, Plan §§4, 7A | Spontaneous `Ended` reaping + sticky failure test |
| **Q4** | Keep room sessions strictly independent on `A -> B` without `Disconnect`; A expires after timeout + grace (`~40 s` default); no global `SocketAddr` migration. | ADR §2, Plan §7A | Cross-room `A -> B` & recycled ID tests |

---

## 9. Prior decisions, Rev. 4 closure and pending measurements

### Approved architectural decisions
1. **Unknown-Room `JoinIntent` Silent Drop:** Approved — drop silently (`unknown_room_dropped++`), preserving explicit rejections for existing rooms and Block 2 SDK retry/connection guidance.
2. **Private Interactive TTY Invites (`--invite-out` Deferred):** Approved — private TTY only (`--playtest` refuses non-TTY/redirected `stdout`), auto-generated per `create-room`, never logged or shown in `rooms`/`metrics`/history; `--invite-out` deferred out of Step 2.
3. **Approved Initial Bounds & Sticky Failure Flag:** `ROOM_QUEUE_CAPACITY = 1024`, `MAX_PACKETS_PER_TICK = 256` (configurable), `MAX_FINISHED_HISTORY = 64` (metadata-only; eviction never clears the global sticky failure indicator).
4. **Concurrency and roadmap.** The [English](../roadmap.md) and [Brazilian Portuguese](../roadmap.pt-BR.md) roadmaps define the goals. ADR-0023 §1 specifies a dedicated OS thread per active room, a shared UDP demultiplexer and bounded queues, using `std` without `tokio`.
5. **R4-01 · Option B approved.** Adopt the four policies in §5.1 and ADR-0023 §4.4. Retain the process failure indicator independently of the final file state.
6. **R4-02 · Option A approved.** Apply §1.2 and ADR-0023 §4.3. Refresh activity at processing time, budget only external dequeues, always sweep after nonfatal input, test the FIFO boundary and measure per-room wait.
7. **R4-03 · Option B approved.** Apply the six guarantees of ADR-0023 §4.1 as specified in this plan’s §4.1. Validate first-tick gating, generation checks, exclusive reaper ownership of joins, separate stop and completion, and global shutdown in §7A P1.5a–e.
8. **R4-04 · Option A approved.** Apply §3.1 and ADR-0023 §3. Reject an occupied destination before mutation on all call paths, preserve both sessions, send a safe rejection without a replay entry and test recovery.
9. **R4-05 · Option B approved.** Apply the five guarantees in §5.2 and ADR-0023 §5 to server telemetry. Plan the SDK update after server `0.7.0` publication, then update Arena.
10. **R4-06 · Option B approved.** Apply the five guarantees in §5.3 and ADR-0023 §4.5. Use `--expect-final-tick` for optional coverage verification against the retained room outcome.

**Rev. 4 closed on 2026-12-22.** All six findings have decisions and acceptance cases. The approved scope covers server changes for `0.7.0`. Host measurements remain due before the student playtest.

### Pending Empirical Measurements (Mandatory Before Online Playtest — Non-Blocking for Coding)
- Run §7B measurements (shared-NAT 6-client rate-limit calibration and 30 Hz multi-room contention/RSS/disk/autosave profiling) on the **Oracle Cloud Always Free VPS** and/or **dedicated `i3-2120` 8 GB home server** before inviting students (not requiring `16` concurrent rooms on each host).
