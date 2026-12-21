# Phase 7 Step 2 — `RoomManager` & Server Ops Implementation Plan

> **Status:** Draft (Rev. 3 — Pending Final Architectural Review; no Step 2 code changes yet)
>
> **Architecture:** [ADR-0023](../adr/en/0023-shared-port-demux-bounded-queues-and-room-manager.md) · **Parent Spec:** [phase7-multi-room-and-wan-spec.md](phase7-multi-room-and-wan-spec.md) · **Base Protocol:** [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md)
>
> **Branch / Base:** `feat/phase7-room-manager-and-ops` (based on `develop` at `d07279e`, PR #74 merged)
>
> **PR #75 Dependency:** [`fix/replay-checkpoints-v07-determinism` (PR #75)](https://github.com/Loci2D/loci2d/pull/75) is **`OPEN`** against `develop` (`d07279e`) and not yet merged (no merge/rebase performed in this documentation round). Step 2 implementation must integrate PR #75 or enforce equivalent terminal-checkpoint verification.
>
> **Non-Goals:** Zero changes to `proto/game_packets.proto`, zero new dependencies in `Cargo.toml`, no remote admin API, no runtime migration to `tokio`, and no full QA suite refactoring (deferred to end of Phase 7).

---

## 1. PR #75 Integration Dependency & Affected Surface

On `d07279e`, `ReplayPlayer::verify_determinism` still allows zero-checkpoint files to pass, and `GameLoop::start` does not record a final checkpoint on graceful shutdown (`stop` / `SIGINT`) and silently ignores autosave write errors (`src/game_loop/tick.rs:315`).

**Files touched by PR #75 (integration points to reconcile before Step 2 coding):**
- `src/game_loop/tick.rs` — commit inputs only after successful tick simulation + record terminal checkpoint on graceful shutdown.
- `src/replay/recorder.rs` — deduplicate terminal checkpoint if the last tick already fell on the periodic interval.
- `src/replay/player.rs` — reject zero-checkpoint recordings in `--verify` (exit code `1`).
- `tests/cli_e2e_replay_test.rs` & `tests/v07_protocol_sync_test.rs` — terminal hash & `v0.7` transport parity tests.

Additionally, if a room shuts down with `ticks_executed == 0`, Step 2 reports `no_verifiable_ticks` explicitly in `RoomOutcome` and console output rather than claiming verified determinism.

---

## 2. Module Map & Ordered Implementation Sequence

Implement sequentially in this order to keep each change cohesive and testable:

| Order | Path | Action | Responsibility |
|---:|---|---|---|
| 1 | `src/world/instance.rs` | Edit | Add `max_players: Option<usize>` + `try_with_max_players` (rejecting `0`), enforced on `JoinIntent` **after** `schema_version`/`access_token` and **before** allocation (counting `sessions.len() + disconnected_sessions.len()`, exempting valid `session_token` resumes and same-address rejoins). Add event-driven `SessionTelemetryTracker` recording `client_rtt_us > 0` on valid `PingIntent` only (never per-tick sampling; never recording `0` as a sample) and emitting finalized `SessionEpochSummary` entries on disconnect, rebind, resume, timeout/grace expiry, `Ended`, and shutdown. |
| 2 | `src/room/mod.rs`, `src/room/metrics.rs` | New | Export lock-free `RoomMetrics` (atomics only: tick duration last/total/max including I/O & send, `overrun_count`, tick interval/lag, counts, `ingress_queue_dropped`, `pongs_sent`, `client_reported_rtt_*`, `capture_failed`, `RoomLifecycleState`) and `RoomMetricsSnapshot`. |
| 3 | `src/game_loop/tick.rs`, `src/replay/recorder.rs` | Edit | Integrate PR #75 terminal checkpoint + commit-after-tick semantics. Enforce `max_packets_per_tick` FIFO drain budget (discarding unread queue tail on close). Replace silent `let _ = recorder.save_to_file(path)` with atomic temp-file+rename writes on the pre-reserved path, surfacing I/O errors to `RoomMetrics` and final `RoomCompletion`. Persist `.sessions.jsonl` lines incrementally/on finalization. Never call `process::exit`. |
| 4 | `src/network/edge.rs`, `src/network/mod.rs` | New / Edit | Implement `IpRateLimiter` (bounded `MAX_TRACKED_IPS = 4096` token-bucket with `60 s` idle + LRU eviction, applied **before** Protobuf decode), `EdgeMetrics`, `RoutingTable` (strictly short O(1) lock scope, `room_id = 0 -> default_room_id` without fallback), and `run_demux_server` (`50 ms` read timeout, silent drop for malformed & unknown-room packets including `JoinIntent`, non-blocking `try_send`). Keep `run_server` in `src/network/server.rs` intact for spectator/legacy tests. |
| 5 | `src/room/manager.rs`, `src/lib.rs` | New / Edit | Implement `RoomManager`: `server_run_id` + monotonic `match_seq`, upfront validation (`tick_rate >= 1`, `max_players >= 1`, `room_queue_capacity >= 1`, `max_rooms`), two-phase room creation (`Starting` -> worker Lua load + atomic `create_new(true)` capture reservation -> `InitAck` -> publish route or rollback), dedicated reaper thread (independent of `stdin`, route-first removal, join outside locks, bounded `RoomOutcome` metadata history `MAX_FINISHED_HISTORY = 64`, sticky global failure indicator preserved across eviction), `destroy_room`, `set_default_room` (enforcing `access_token` in `--playtest`), and global `shutdown_all`. Export `pub mod room;` in `src/lib.rs`. |
| 6 | `src/config.rs`, `src/main.rs` | Edit | Add env/CLI options including `--playtest` (refusing non-TTY/redirected `stdout` for invite emission), startup conflict checks, backwards-compatible single-room mode (`MatchState::Ended` signals coordinator via reaper), operator `stdin` commands with strict secret hygiene, and exit code `1` on fatal room error or capture failure (via sticky global indicator). |
| 7 | `tests/room_manager_integration_test.rs` + unit tests | New | Focused unit & integration suite covering Section 6 offline matrix (no full QA refactor). |

---

## 3. Modes, Configuration Defaults & Validation Rules

| CLI Flag | Env Var | Default (Single-Room) | Default (`--multi-room`) | Default (`--playtest`) | Status / Validation |
|---|---|---|---|---|---|
| `--multi-room` | `MULTI_ROOM` | `false` | `true` | `true` (implied) | Draft proposal. `MatchState::Ended` reaps only that room. |
| `--no-default-room` | — | `false` | `false` | `true` (implied) | Draft proposal. Starts with `0` rooms (`default_room_id = None`). |
| `--playtest` | `PLAYTEST_MODE` | `false` | `false` | `true` | Draft proposal. Hardened online profile: implies `--multi-room` + `--no-default-room`, requires capture & per-room `access_token`. |
| `--max-rooms <N>` | `MAX_ROOMS` | `16` | `16` | `16` | Configurable administrative cap (`>= 1`). Not a per-host acceptance requirement. |
| `--max-players <N>` | `MAX_PLAYERS_PER_ROOM` | `16` | `16` | `16` *(pass `6` for Arena 3v3)* | Engine-agnostic per ADR-0016 (`>= 1`). |
| `--room-queue-capacity <N>` | `ROOM_QUEUE_CAPACITY` | `1024` | `1024` | `1024` | Spec-required bound, approved initial value (`>= 1`). |
| `--max-packets-per-tick <N>` | `MAX_PACKETS_PER_TICK` | `256` | `256` | `256` | Approved initial value, configurable & subject to empirical validation (`>= 1`). |
| `--replays-dir <DIR>` | `REPLAYS_DIR` | `None` (`--record` optional) | `./replays` | `./replays` (mandatory) | Must be writable directory (created if missing). |
| `--no-record` | — | n/a | Allowed | **Rejected** | Forbidden in `--playtest`. |
| `--rate-limit-pps <N>` | `RATE_LIMIT_PPS` | `300` | `300` | `300` | **Provisional** — requires host NAT measurement (`>= 1`). |
| `--rate-limit-burst <N>` | `RATE_LIMIT_BURST` | `120` | `120` | `120` | **Provisional** — requires host NAT measurement (`>= 1`). |
| — | `MAX_TRACKED_IPS` | `4096` | `4096` | `4096` | **Provisional** — bounded map (`>= 1`). |
| `--tick-rate <HZ>` *(per room / `TICK_RATE`)* | `TICK_RATE` | `30` | `30` | `30` | Must be `>= 1` (reject `0` before creating `GameLoop`). |

**Ambiguous Startup Combinations (Rejected with Exit Code `1`):**
- `--no-default-room` or `--playtest` combined with initial-room-only flags: `--record`, `--record-csv`, `--access-token`, or `--generate-access-token`.
- `--playtest` combined with `--no-record`.
- Empty/whitespace `--access-token` or `--access-token` + `--generate-access-token` together (existing Step 1 rule).
- Explicit `--record <PATH>` pointing to an already-existing file (rejected; never truncates prior matches).
- `TICK_RATE=0`, `max_rooms=0`, `max_players=0`, `room_queue_capacity=0`, `max_packets_per_tick=0`, `rate_limit_pps=0`, `rate_limit_burst=0`, or `MAX_TRACKED_IPS=0`.

---

## 4. Operator Console Commands (`stdin` only) & Error Handling

- `create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] [--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] [--record <FILE> | --no-record] [--default]`
  - In `--playtest`: rejects `--no-record`; auto-generates a 16-hex `access_token` if neither token flag is provided; **refuses room creation/invite emission if `stdout` is redirected / non-TTY** (`IsTerminal` check); rejects `--default` only if no token exists (never true in `--playtest`).
  - Returns explicit error without affecting running rooms on invalid args, `tick_rate == 0`, `max_rooms` cap, script failure, unwritable dir, or file path collision (rollback per ADR-0023 §4).
  - Delivers generated invite token **exclusively** via the operator's private interactive TTY `println!`; **never** writes tokens or raw `create-room ... --access-token ...` command lines to `--log-file`, structured logs, `.loci`, or `.sessions.jsonl`.
- `rooms [--history]` (alias: `list [--history]`) — active rooms (`id`, `match_seq`, `default`, `map`, `tick_rate`, `players/max`, `state`, `tick`, `auth`, `capture_status`, `replay_path`). With `--history`, appends the bounded `RoomOutcome` metadata ring (`MAX_FINISHED_HISTORY = 64`), including `reason`, `final_tick`, `ticks_executed`, `capture_error`, and `no_verifiable_ticks` flag. Never displays tokens.
- `metrics [room_id]` (alias: `stats [room_id]`) — global `EdgeMetricsSnapshot` + per-room `RoomMetricsSnapshot` (tick duration last/avg/max µs, `overrun_count`, tick interval/lag, `ingress_queue_dropped`, `pongs_sent`, `client_reported_rtt_*`, `capture_failed`, and `NetworkDiagnosticsSnapshot`). Never displays tokens.
- `destroy-room <id>` — removes route, signals stop, waits for reaper join/flush, prints `RoomOutcome` (including any `capture_error` or `no_verifiable_ticks`).
- `default-room <id|none>` — updates `room_id = 0` route target. In `--playtest`, rejects `<id>` if it lacks an `access_token`.
- `help` — lists available operator commands.
- `stop` / `quit` / `exit` / `q` (and `SIGINT`) — executes global route-first `shutdown_all()`, prints final outcome summary for active/reaped rooms, exits `0` only if the sticky global `has_capture_or_fatal_error` flag is `false` (else exits `1`).

**Playtest Hosting & Secret-Delivery Policy:** Target playtest hosts are (1) an **Oracle Cloud Always Free VPS** (SSH + `tmux`) and (2) a **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary router UDP port-forwarding). Docker (`docker-compose.yml`, where only `client` enables `stdin_open`/`tty`) stays out of playtest scope (docs/dev only). Because `src/logging.rs` writes `Info` logs to `stdout`, `--playtest` delivers invites **only** to a private interactive TTY and refuses redirected/non-TTY `stdout`. File-based invite output (`--invite-out`) is deferred out of Step 2 as a future option if automated/supervised operation is later needed.

---

## 5. Capture File & Telemetry Contracts

- **Automatic Naming (Collision-Free Across Runs & Recycled IDs):**
  - Replay: `<replays_dir>/run_<server_run_id>_match_<match_seq>_room_<id>_<sanitized_map>_seed<seed>.loci`
  - Session telemetry: `<replays_dir>/run_<server_run_id>_match_<match_seq>_room_<id>_<sanitized_map>_seed<seed>.sessions.jsonl`
  - Map names sanitized strictly to `[a-zA-Z0-9_-]`.
  - Paths reserved atomically via `OpenOptions::create_new(true)` **before** publishing the room route; autosaves and final flush write atomically (`.tmp` + rename) onto the reserved path.
- **`SessionEpochSummary` (one JSON object per line in `.sessions.jsonl`, non-canonical):**
  - Correlation keys (shared with Block 2 SDK logs): `server_run_id`, `match_seq`, `room_id`, `session_id`, `session_epoch`, `entity_id`.
  - Lifecycle: `end_reason` (`disconnect`, `rebind`, `resume_replace`, `timeout`, `grace_expired`, `match_ended`, `room_destroyed`, `server_shutdown`), `joined_at_utc_ms`, `ended_at_utc_ms`.
  - Client-reported RTT (event-driven on valid `PingIntent` with `client_rtt_us > 0` only; `null` when `count == 0`): `client_reported_rtt_count`, `client_reported_rtt_min_us`, `client_reported_rtt_avg_us`, `client_reported_rtt_max_us`, `client_reported_rtt_mean_abs_delta_us`.
  - Server-observable counters (kept distinct from client-estimated transport loss): `pongs_sent`, `movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`.
  - Strictly excludes `access_token` and `session_token`.
- **Two-Room Arena Map Note:** `src/config.rs` resolves script paths; `loci-arena` selects map geometry inside Lua (`core/map_config.lua` loaded by `core/arena_map.lua`, with fallback). To run two distinct Arena maps concurrently without editing shared files, prepare two independent bundle copies with distinct `core/map_config.lua` and pass `--script-path` per room, then verify each room's replicated `map_name`, geometry, and `.loci` header.

---

## 6. End-to-End Online Playtest Runbook (Proposed Commands — Placeholder Secrets Only)

> Arena `4e69a9c` / `a0e2981` does **not** currently invoke `end_match` in its server scripts. Until it does, the operator closes each Arena match explicitly via `destroy-room <id>` before launching the next round.

### A. Normal 3v3 Invite-Only Playtest Flow

```bash
# 1. Start server in a private host TTY (e.g., tmux over SSH or local console) with hardened --playtest profile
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
# -> Room 1: tick=4120 dur_us(last/avg/max)=1180/1410/4920 interval_max_us=34810 overruns=0 q_drop=0 pongs=162 rtt_rep_avg_us=68400 capture=ok

destroy-room 1
# -> [Room] Destroyed room_id=1 reason=operator_destroy final_tick=5400 ticks_executed=5401 capture=ok
# ->   replay:    ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.loci
# ->   telemetry: ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.sessions.jsonl

stop
# -> [Server] All rooms stopped cleanly (0 errors). Exit code: 0
```

Post-session offline verification (forcing embedded script payload, ignoring local `scripts/`):
```bash
LOCI_LOG=info ./target/release/loci2d \
  --replay ./playtest_captures/run_20261220T190000Z_match_1_room_1_mata_mata_seed20261220.loci \
  --scripts-dir /nonexistent \
  --verify
# -> [Verify] Replay Verification Passed: ... (terminal checkpoint verified, exit code 0)

# Confirm zero invite secret leakage in collected logs, replay, and telemetry
! grep -aFq -- "<REDACTED_INVITE_TOKEN>" ./playtest_captures/server.log \
  ./playtest_captures/run_*.loci ./playtest_captures/run_*.sessions.jsonl
```

### B. Capture-Failure Scenarios (Expected Behavior)

1. **Duplicate/unwritable path on `create-room`:** `create-room --record ./playtest_captures/existing.loci` fails during worker Phase 1 (`create_new(true)` error), rolls back slot and ID, prints `[Error] Room creation failed: replay path already exists (existing match preserved)`, leaves active rooms running, and never truncates `existing.loci`.
2. **Mid-match disk full / write failure:** On checkpoint autosave or final flush failure, the server emits `[ERROR][Replay] Capture write failed for room 1 ...`, flips `capture=FAILED` in `rooms` and `metrics 1`, stores `capture_error` in `RoomOutcome` (visible in `rooms --history`), and exits with **code `1`** on shutdown so the operator never mistakes a broken recording for a clean session.

---

## 7. Verification & Acceptance Test Matrix

### A. Offline Reproducible CI Suite (Clean Clone, Self-Contained, Deterministic)

All items below live in `tests/room_manager_integration_test.rs` + unit tests, using embedded minimal Lua scripts (no Arena checkout required, no flaky real-time overrun gates):

| Area / Finding | Test Cases |
|---|---|
| **P1.1 · Mandatory Capture & Integrity** | Start `--multi-room` without `--replays-dir` in temp dir, create 2 rooms, close via different paths (`Ended` vs `destroy-room`) -> 2 distinct `.loci` files verified via `--verify` (terminal checkpoint from PR #75). Test recycled `room_id` (unique `match_seq` filenames), duplicate explicit `--record` rejected without truncation, unwritable dir rejected before publishing route, mid-match write failure surfaced in `RoomOutcome` + exit code `1`, and `ticks_executed == 0` reported as `no_verifiable_ticks`. |
| **P1.2 · Per-Session Telemetry** | Two players with distinct `client_rtt_us`, one leaves early. Send 1 `PingIntent` with `client_rtt_us` followed by 30 ticks with no Ping -> assert `client_reported_rtt_count == 1`. Verify 2 finalized `.sessions.jsonl` records, epoch split on socket rebind/resume, `null` RTT fields when unavailable (never `0`), and zero `access_token`/`session_token` bytes. |
| **P1.3 · Hardened `--playtest`, TTY-Only Invites & Access Control** | Verify `--playtest` starts with `0` rooms (no open Room 1). Create room -> auto-generates invite, drops join to unknown room silently (`unknown_room_dropped++`), and rejects join to existing room with no/wrong token or alias `0` before allocation. Confirm valid `session_token` resume succeeds at full `max_players`. Reject ambiguous startup flags (`--playtest` + `--no-record`, `--no-default-room` + `--record`, etc.). **Refuse invite emission when `stdout` is redirected / non-TTY in `--playtest` mode.** Confirm zero secret leakage in `--log-file`, `.loci`, `.sessions.jsonl`, `rooms`, `metrics`, and `rooms --history`. |
| **P1.4 · Bounded Queues, Drain Budget & Rate Limiter Split** | **Separate** queue test (high rate limit, controlled/paused Room A consumer, small queue capacity `4`) from `IpRateLimiter` test (2 loopback clients sharing one bucket, burst rejection, `MAX_TRACKED_IPS` eviction of idle/LRU entries). Verify `max_packets_per_tick` enforces FIFO drain per tick, excess packets survive to next tick until full, unread tail discarded on close, and Room B continues progressing while Room A's queue overflows. |
| **P1.5 · Lifecycle, Reaper, Sticky Failure & Single-Room Parity** | Without sending stdin commands, let Room A reach `MatchState::Ended` -> reaper automatically clears route/alias `0`, joins, reclaims slot/ID, preserves Room B, and records `RoomOutcome`. **Verify sticky failure invariant:** finish `> 64` rooms so an earlier failed room outcome is evicted from `MAX_FINISHED_HISTORY`, and confirm shutdown still exits with code `1`. Test Lua `FatalError`, invalid `tick_rate=0`/script rollback, simultaneous `shutdown_all()` + `SIGINT`, and default single-room mode both with and without `--record`. |
| **Matrix #1 · Real Recycling & Legacy Caveat** | Same `SocketAddr` leaves Room A, joins Room B, then Room A is destroyed and recreated with **the same `room_id`**, new `session_epoch`, and rotated `access_token`. Inject stale old-A packets -> assert zero impact on new A's ACKs, `last_seen`, Lua, or `.loci`, and zero impact on B. Test delayed join with old invite rejected; test explicit `default-room` switch. *(Does not claim epoch isolation for legacy `epoch = 0` packets.)* |
| **Matrix #2 · Independent Map Bundles** | Two minimal standalone Lua bundles with distinct geometry/replicated `map_name` loaded via `--script-path` on concurrent rooms -> confirm distinct `map_name`, obstacle sync, and `.loci` headers without editing shared files or referencing Arena in Rust. |
| **Matrix #3 · Real `Ended` vs Operator `destroy-room`** | Synthetic minimal Lua script triggers `end_match` for automatic reaping; separate test exercises explicit `destroy-room` for Arena-style matches without `end_match`. |
| **Matrix #5 · Canonical Simulation Parity** | Execute the exact same scripted intent sequence at identical ticks in Room A **alone** vs Room A **with concurrent Room B under load** -> compare `compute_canonical_state_hash` at defined ticks (`0` divergence). |
| **Standard Repo Checks** | `cargo test --locked --offline --quiet --no-fail-fast`, `cargo clippy --locked --offline --all-targets` (0 new warnings in touched files), `git diff --check`. |

### B. Target-Host Empirical Measurements (Mandatory Before Opening Playtest — Non-Blocking for Implementation)

Candidate hosts: **Oracle Cloud Always Free VPS** (SSH + `tmux`) and **dedicated home server** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` with temporary router UDP port-forwarding).

- **Three-Way Capacity Distinction:** Explicitly separate (1) the engine's configurable administrative cap (`MAX_ROOMS = 16`), (2) each host's effective validated operational capacity, and (3) the actual load required for the 3v3 online playtest. Sustaining `16` concurrent rooms on each candidate host is **not** a Step 2 acceptance condition.
- **Schedule Gate:** These measurements are **mandatory before inviting students to the online playtest**, but **do not block starting Step 2 implementation** once the architectural documents are approved.

1. **Shared-NAT Rate-Limit Calibration (Q1):** Run 6 real `loci-arena` clients behind one IP (joystick movement, simultaneous join, reconnect, and optionally 2 rooms on one IP) -> confirm **0 legitimate `rate_limited_dropped`** before freezing `RATE_LIMIT_PPS` / `RATE_LIMIT_BURST`.
2. **30 Hz Multi-Room Contention, Memory, Disk & Autosaves (P1.4):** Measure Room B tick interval (`p50/p95/p99/max` vs `33.33 ms` budget), `overrun_count`, process `VmRSS`, disk growth, and `ReplayRecorder` autosave impact for a defined duration (e.g., 10 min) with and without heavy Room A load on the candidate playtest host(s). Record host specs and explicit tolerances before testing.
3. **External-Network Dress Rehearsal:** Run the §6 runbook from an external network against the real host, recover `.loci` + `.sessions.jsonl`, pass `--verify --scripts-dir /nonexistent`, confirm zero secrets in logs, and close the UDP exposure before inviting students.

### C. Manual Historical Replay Verification (Not in Clean Clone)

The two local Arena Round 2 replays below are **not versioned** in `Loci2D/loci2d` or in `Loci2D/loci-arena` (`4e69a9c`). Treat them as an optional local operator check (no player PII published):

| File (Local Sibling Checkout) | SHA-256 | Expected Checkpoints |
|---|---|---:|
| `../loci-arena/replays/round2_heavy/repros/out_of_bounds/seed_464440538_mata_mata_brawl_3v3_clean/match.loci` | `833a9997c3405f0220930311a74719e9a68f51d8c782738f9d588f80c1c1453c` | `11/11` |
| `../loci-arena/replays/round2_heavy/repros/out_of_bounds/seed_530718332_mata_mata_grande_brawl_3v3_clean/match.loci` | `e44577165bca6912a1da37205ee23c38ac02deb4d273e29de60a9be244fb607f` | `14/14` |

Verify with embedded script payload only:
`LOCI_LOG=warn ./target/debug/loci2d --replay <path> --scripts-dir /nonexistent --verify`

---

## 8. Summary of Responses to Review Findings & Open Questions

| ID | Decision Adopted in Rev. 2 | Location | Acceptance Test |
|---|---|---|---|
| **P1.1** | Single-room keeps `--record` optional; `--multi-room` defaults `--replays-dir=./replays`; `--playtest` forbids `--no-record`. Unique `run_id + match_seq + room_id` names reserved via `create_new(true)`. Atomic save + surfaced `capture_error` + exit `1`. PR #75 dependency documented + `no_verifiable_ticks` for 0-tick rooms. | ADR §4, Plan §§1, 3, 5, 6B, 7A | P1.1 suite (default dir, recycled ID, duplicate path, unwritable dir, mid-match failure, 0-tick) |
| **P1.2** | Event-driven `client_rtt_us > 0` tracking (never per-tick sampling, never `0` for absent RTT). Explicitly labeled `client_reported_rtt_*`. Per-`(session_id, session_epoch)` `.sessions.jsonl` finalized on every exit/rebind/resume/end, correlated with SDK Block 2 via `(run_id, match_seq, room_id, session_epoch)`. | ADR §5, Plan §§2, 5, 7A | P1.2 suite (2 players, early leave, 1 report + 30 idle ticks = 1 count, rebind split, `null` RTT, no tokens) |
| **P1.3** | Hardened `--playtest` profile (`--multi-room` + `--no-default-room`, requires capture & auto-generated `access_token`, refuses non-TTY `stdout` invite emission, `default-room` allowed only for tokenized room, rejects ambiguous flag combos). `max_players` default `16`, Arena `6` via config. Host TTY (`tmux`) on Oracle Cloud Always Free / `i3-2120` 8 GB (`--invite-out` deferred; Docker dev/docs only). | ADR §3, Plan §§3, 4, 6A, 7A | P1.3 suite (0 open rooms, unauthorized/wrong-room/alias-0, non-TTY `stdout` refusal, resume at cap, flag conflicts, secret check) |
| **P1.4** | Approved `MAX_PACKETS_PER_TICK = 256` (configurable) FIFO drain cap, strict O(1) `RoutingTable` lock scope, overrun covering I/O + send, tick interval/lag metrics, and honest wording about shared CPU/disk/socket and full-history `ReplayRecorder`. | ADR §1 & Consequences, Plan §§2, 3, 7A–B | P1.4 split tests (queue vs rate limiter) + host 30 Hz contention check |
| **P1.5** | Two-phase creation with rollback (`tick_rate == 0` rejected upfront). Dedicated reaper thread (independent of `stdin`) cleans route/alias, joins outside locks, releases ID after join, keeps metadata-only `RoomOutcome` history (`MAX_FINISHED_HISTORY = 64`) with sticky global failure flag preserved across eviction. Global shutdown removes all routes first. Workers never call `process::exit`. | ADR §4, Plan §§2, 4, 7A | P1.5 suite (spontaneous `Ended`, sticky failure after `> 64` rooms, Lua error, invalid config, simultaneous shutdown/`SIGINT`, single-room parity) |
| **Q1** | Keep `300 pps / burst 120 / 4096 IPs` explicitly **provisional** pending 6-client shared-NAT measurement on target host(s) (`0` legitimate drops required). | ADR §3, Plan §§3, 7B | Host NAT calibration measurement |
| **Q2** | **Resolved:** Adopt **silent drop** + `unknown_room_dropped++` for unknown/closed rooms (including `JoinIntent`), preserving explicit rejections for existing rooms and Block 2 SDK guidance. | ADR §3, Plan §2, 7A | Edge guardrail test |
| **Q3** | **Resolved:** **Auto-reap** `Ended` rooms via reaper thread and keep bounded metadata-only `RoomOutcome` history (`64`) with sticky global failure indicator. | ADR §4, Plan §§4, 7A | Spontaneous `Ended` reaping + sticky failure test |
| **Q4** | Keep room sessions strictly independent on `A -> B` without `Disconnect`; A expires after timeout + grace (`~40 s` default); no global `SocketAddr` migration. | ADR §2, Plan §7A | Cross-room `A -> B` & recycled ID tests |

---

## 9. Resolved Decisions vs. Pending Empirical Measurements

### Resolved Architectural Decisions (Awaiting Final Architectural Review Sign-Off)
1. **Unknown-Room `JoinIntent` Silent Drop:** Approved — drop silently (`unknown_room_dropped++`), preserving explicit rejections for existing rooms and Block 2 SDK retry/connection guidance.
2. **Private Interactive TTY Invites (`--invite-out` Deferred):** Approved — private TTY only (`--playtest` refuses non-TTY/redirected `stdout`), auto-generated per `create-room`, never logged or shown in `rooms`/`metrics`/history; `--invite-out` deferred out of Step 2.
3. **Approved Initial Bounds & Sticky Failure Flag:** `ROOM_QUEUE_CAPACITY = 1024`, `MAX_PACKETS_PER_TICK = 256` (configurable), `MAX_FINISHED_HISTORY = 64` (metadata-only; eviction never clears the global sticky failure indicator).
4. **Concurrency & Future Roadmap Alignment:** Dedicated OS thread per active room + shared UDP demux + no `tokio`. `docs/roadmap.md` / `docs/roadmap.pt-BR.md` will be updated in a separate commit after ADR-0023 approval to focus on architectural goals while delegating concurrency strategy to ADR-0023.

### Pending Empirical Measurements (Mandatory Before Online Playtest — Non-Blocking for Coding)
- Run §7B measurements (shared-NAT 6-client rate-limit calibration and 30 Hz multi-room contention/RSS/disk/autosave profiling) on the **Oracle Cloud Always Free VPS** and/or **dedicated `i3-2120` 8 GB home server** before inviting students (not requiring `16` concurrent rooms on each host).
