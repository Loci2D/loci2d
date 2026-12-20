# Phase 7 Step 2 — `RoomManager` & Server Ops Implementation Plan

> **Status:** Draft for Architectural Review (no Step 2 code changes yet)
>
> **Architecture:** [ADR-0023](../adr/en/0023-shared-port-demux-bounded-queues-and-room-manager.md) · **Parent Spec:** [phase7-multi-room-and-wan-spec.md](phase7-multi-room-and-wan-spec.md) · **Base Protocol:** [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) (`d07279e`, PR #74 merged)
>
> **Non-Goals:** Zero changes to `proto/game_packets.proto` and zero new dependencies in `Cargo.toml`.

---

## 1. Module & File Map

| Path | Action | Responsibility |
|---|---|---|
| `src/room/mod.rs` | New | Re-exports `RoomManager`, `RoomConfig`, `RoomSummary`, `RoomMetrics`, `RoomMetricsSnapshot`, `RoomLifecycleState`. |
| `src/room/metrics.rs` | New | Lock-free `RoomMetrics` (atomics only) and `RoomMetricsSnapshot`. |
| `src/room/manager.rs` | New | `RoomManager`: allocation/lifecycle (`create_room`, `create_room_with_id`, `destroy_room`, `shutdown_all`, `list_rooms`, `room_metrics`, `edge_metrics`, `set_default_room`), script bundling, per-room replay path generation, and hard `max_rooms` cap. |
| `src/network/edge.rs` | New | `IpRateLimiter` (bounded token-bucket map), `EdgeMetrics`, `RoutingTable`, and `run_demux_server` (`50 ms` read timeout, non-blocking `try_send`). Leaves `run_server` in `src/network/server.rs` intact for spectator/legacy tests. |
| `src/lib.rs` | Edit | Export `pub mod room;`. |
| `src/network/mod.rs` | Edit | Export `pub mod edge;` and key edge types. |
| `src/world/instance.rs` | Edit | Add `max_players: Option<usize>` + `try_with_max_players`, enforced on `JoinIntent` after `schema_version` / `access_token` validation and before entity/session allocation (counting `sessions.len() + disconnected_sessions.len()`, exempting valid `session_token` resumes and same-address rejoins). Expose `last_reported_rtt_summary()` helper for per-tick metrics update. |
| `src/game_loop/tick.rs` | Edit | Accept optional `Arc<RoomMetrics>` and `exit_process_flag` / per-room lifecycle behavior; update tick timing (`last/avg/max`, `overrun_count`), player/entity counts, and RTT summaries once per tick; expose `ingress_queue_dropped` via `RoomMetrics`. |
| `src/config.rs` | Edit | Add env-backed defaults for `max_rooms`, `max_players`, `room_queue_capacity`, `replays_dir`, `rate_limit_pps`, `rate_limit_burst`, `max_tracked_ips`. |
| `src/main.rs` | Edit | Wire `RoomManager` + `run_demux_server`, parse additive CLI flags, preserve default single-room backwards compatibility, and add operator `stdin` console commands with strict secret hygiene. |

---

## 2. Configuration Defaults & Startup Validation

| CLI Flag | Env Var | Default | Validation Rule |
|---|---|---|---|
| `--multi-room` | `MULTI_ROOM` | `false` | Enables multi-room server mode (`MatchState::Ended` closes only that room). |
| `--no-default-room` | — | `false` | Starts with zero rooms (implies `--multi-room`, `default_room_id = None`). |
| `--max-rooms <N>` | `MAX_ROOMS` | `16` | Must be `>= 1`. |
| `--max-players <N>` | `MAX_PLAYERS_PER_ROOM` | `16` | Must be `>= 1`. |
| `--room-queue-capacity <N>` | `ROOM_QUEUE_CAPACITY` | `1024` | Must be `>= 1`. |
| `--replays-dir <DIR>` | `REPLAYS_DIR` | `None` | Creates directory if missing (error cleanly if path is not writable). |
| `--rate-limit-pps <N>` | `RATE_LIMIT_PPS` | `300` | Must be `>= 1`. |
| `--rate-limit-burst <N>` | `RATE_LIMIT_BURST` | `120` | Must be `>= 1`. |
| — | `MAX_TRACKED_IPS` | `4096` | Must be `>= 1`. |

Existing flags (`--record`, `--record-csv`, `--access-token`, `--generate-access-token`, `--script-path`, `--scripts-dir`, `--map`, `--seed`, `--checkpoint-interval`, `--log-file`) keep their exact current semantics and startup validation rules (empty/whitespace `--access-token` and `--access-token` + `--generate-access-token` conflict remain rejected).

---

## 3. Operator Console Commands (`stdin` only)

- `create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] [--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] [--record <FILE> | --no-record] [--default]`
  - Prints allocated `room_id`, map, tick rate, `max_players`, replay path (if enabled), and generated `access_token` via `println!` **only** (never written to `--log-file`).
  - Rejects unknown flags, empty/whitespace `--access-token`, conflicting token flags, `--max-rooms` overflow, or invalid script path without affecting running rooms.
- `rooms` (alias: `list`) — prints table of active rooms (`id`, `default`, `map`, `tick_rate`, `players/max`, `state`, `tick`, `auth`). Never displays `access_token`.
- `metrics [room_id]` (alias: `stats [room_id]`) — prints global `EdgeMetrics` (`packets_received`, `rate_limited_dropped`, `malformed_dropped`, `unknown_room_dropped`, `queue_full_dropped`) plus per-room `RoomMetrics` (`tick_duration` last/avg/max us, `overrun_count`, `ingress_queue_dropped`, `pongs_sent`, `reported_rtt` avg/max us, and `NetworkDiagnostics` stale/duplicate movement drops).
- `destroy-room <id>` — removes route, signals stop, joins thread (flushing `.loci`/CSV), clears `default_room_id` if it matched `<id>`.
- `default-room <id|none>` — updates `room_id = 0` routing target to an existing room or clears it.
- `help` — lists available operator commands.
- `stop` / `quit` / `exit` / `q` — calls `shutdown_all()` (route-first removal + join all room threads + flush all replays/CSVs), stops demux thread, exits `0`.

---

## 4. Metrics Schema

- **`RoomMetricsSnapshot` (per room, lock-free atomics):**
  - `room_id`, `state`, `current_tick`
  - `last_tick_duration_us`, `avg_tick_duration_us`, `max_tick_duration_us`, `overrun_count`
  - `active_players`, `grace_players`, `entity_count`
  - `ingress_queue_dropped`, `pongs_sent`
  - `reported_rtt_samples`, `avg_reported_rtt_us`, `max_reported_rtt_us`
  - `network_diagnostics: NetworkDiagnosticsSnapshot`
- **`EdgeMetricsSnapshot` (global demux thread, lock-free atomics):**
  - `packets_received`, `rate_limited_dropped`, `malformed_dropped`, `unknown_room_dropped`, `queue_full_dropped`

---

## 5. Verification & Acceptance Test Matrix (`Block 1` Exit Gate)

New integration suite `tests/room_manager_integration_test.rs` + targeted unit tests:

1. **Multi-room concurrency on one UDP port:** Two+ rooms with distinct Lua scripts/maps running simultaneously; entities, globals, and snapshots remain strictly isolated.
2. **Cross-room & recycled-ID epoch isolation (`A -> B`):** Same `SocketAddr` disconnects from Room A and joins Room B (plus Room A destroyed and recreated with the same `room_id`); delayed Room A packets do not corrupt Room B ACKs/state.
3. **Bounded queues without cross-room starvation:** Flooding a small-queue room (`room_queue_capacity = 4`) triggers `ingress_queue_dropped` / `queue_full_dropped` on that room while a healthy sibling room continues ticking and delivering snapshots on time.
4. **Caps, access tokens, and edge guardrails:**
   - `max_rooms` rejects room `N + 1`.
   - `max_players` enforces cap including grace-period slots while permitting `session_token` resumes and same-address rejoins.
   - Per-room `access_token` blocks unauthorized joins without leaking tokens into logs or `.loci`.
   - `IpRateLimiter` drops bursts over threshold, evicts idle/oldest entries at `MAX_TRACKED_IPS`, and keeps memory bounded.
   - Malformed datagrams and non-`JoinIntent` packets to unknown rooms drop silently with counter increments.
5. **Per-room `.loci` isolation & determinism:** Two concurrent rooms record separate `.loci` files simultaneously; both pass `ReplayPlayer` verification bit-exactly and contain zero `access_token`/`session_token` bytes.
6. **Operator CLI E2E:** Spawn real `loci2d --multi-room --replays-dir <tmp>` binary, execute `create-room`, `rooms`, `metrics`, `default-room`, `destroy-room`, and `stop` over `stdin`; verify clean shutdown, replay verification, and secret absence in `--log-file`.
7. **Regression gate:** Full `cargo test --locked --offline --quiet --no-fail-fast`, `cargo clippy --locked --offline --all-targets` (0 new warnings in touched files), and `loci2d --replay --verify` on both Arena Round 2 replays (`mata_mata` 11/11 and `mata_mata_grande` 14/14).

---

## 6. Open Design Questions for External Review

1. **Shared-NAT IP rate limit:** Are `RATE_LIMIT_PPS = 300`, `RATE_LIMIT_BURST = 120`, and `MAX_TRACKED_IPS = 4096` appropriate for invite-only 3v3 playtests (including multiple players behind one NAT/CGNAT IP)?
2. **Unknown-room `JoinIntent` response:** Should an unknown/closed `room_id` receive a small rate-limited `ServerResponse { status: "rejected: Room not found" }` for UX, or drop silently for strict zero-amplification?
3. **`Ended` room retention in `--multi-room`:** After `MatchState::Ended` flushes `.loci`/CSV, should `RoomManager` automatically reap the room slot (and clear `default_room_id` if matched), or keep it visible as `Ended` until `destroy-room <id>`?
4. **Switching rooms without `Disconnect`:** Confirm that if a client jumps from Room A to Room B without sending `Disconnect`, leaving Room A's session to expire naturally via timeout + grace period (while Room B opens an isolated session) is the desired behavior.
