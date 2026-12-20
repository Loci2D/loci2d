# Phase 6.5 Validation & Sign-Off Report (`v0.6.x`)

> 🌐 *Leia este documento em [Português (Brasil)](phase6.5-validation-report.pt-BR.md)*
>
> **Status:** Closed with documented caveats (`2026-12-18`) — Strategic pause ([ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md)) lifted
> **Roadmaps:** [phase6.5-roadmap.md](phase6.5-roadmap.md) · [roadmap.md](roadmap.md)
> **Next Phase Draft Spec:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

---

## Executive Summary

Phase 6.5 (`v0.6.x`) paused new structural engine features to consolidate determinism, Lua scripting ergonomics, client SDKs, modular templates, onboarding documentation, and real-world multiplayer validation around the external 3v3 game [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena).

With **Phase 6.5.6** (shared per-session monotonic `last_movement_sequence_id` filtering across `MoveIntent` and `MoveToPositionIntent`, `NetworkDiagnostics` server counters, isolated 30 Hz loopback UDP stability verification, and transparent consolidation of empirical + automated QA findings), Phase 6.5 is **closed with documented caveats**, authorizing structural `v0.7` work under [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md).

### Evidence Scope Separation

| Evidence Track | Version / Scope | What Was Verified | Remaining Caveat / Pending |
| :--- | :--- | :--- | :--- |
| **Physical 3v3 LAN Playtest** | `loci-arena` + `sdk-love2d` + `loci2d` (Trello `#115`, `2026-12-03`) | Multi-device student session; UX/DX/engine bugs logged & resolved | Raw `.loci` replays and LAN latency/desync CSVs were **not** saved (**pending**; transferred to Phase 7 WAN playtest) |
| **External Automated QA (`cpu_suite` Round 2)** | `loci2d v0.6.5-rev.8` + `sdk-love2d v0.6.9` (`2026-12-18`) | `5,412/5,412` bit-exact replays, `0` obstacle penetrations/runtime errors, `12×600s` soak RSS `18.4–19.43 MB` | Integrated gate still **`GATE FAIL`** due to 2 sibling-repo items (`loci-arena` dead collision; `sdk-love2d` rough-network stop reconciliation) |
| **Current `loci2d` Commit (Phase 6.5.6 PR)** | `feat/phase6.5.6-move-seq-and-validation` | `10` movement-ordering & live UDP tests, `NetworkDiagnostics` counters, `30 Hz` 6-client loopback UDP benchmark (`450/450` ticks, `p99 = 35.605 ms`, `174/174` stale moves dropped, `7/7` replay checkpoints) & CPU benchmark | Loopback only; cross-repo Round 3 gate runs after sibling fixes land |

---

## 1. Physical 3v3 LAN Playtest (Qualitative Empirical Evidence & Transparency Note)

An extended physical 3v3 LAN playtest session was executed with students running `loci-arena` (`sdk-love2d` + `loci2d`, tracked in Trello Card `#115`, `2026-12-03`).

> [!NOTE]
> **Accepted Exception to Original Quantitative LAN Criterion:** Raw `.loci` replay files and `network_stats_*.csv` latency/desync captures were **not** recorded during that physical LAN session (an operational omission by the team). Because the participating students are currently on school vacation, repeating the physical in-person LAN session immediately is not feasible. Rather than stalling `v0.7` for months, the team explicitly accepts this exception based on: (a) logging and resolving the gameplay/UX/engine issues observed during the LAN session, (b) automated 3v3 chaos/soak verification (`loci-arena` Round 2) plus isolated 30 Hz loopback UDP benchmarks in `loci2d`, and (c) transferring live empirical network/replay telemetry collection to the Phase 7 Internet playtest with mandatory automatic capture ([phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)).

### Concrete Outcomes Derived from Playtest & Follow-Up Verification
- **Runtime Collider Radius (`#127` / `#128`):** Added `set_collider_radius` and `EntityState.radius_bits` propagation so different character archetypes (e.g., Tank vs DPS) match visual scale and physical collision bounds.
- **Unnormalized Skill Aim Magnitude (`#126`):** Preserved aim distance/magnitude in action intents for skill range resolution.
- **Snapshot Player Name Propagation (`#131`):** Exposed `EntityState.name` cleanly in `sdk-love2d` for KDA scoreboards and nameplates.
- **Physics, Dash & Determinism Fixes (`#149`, `#152`, `#153`, `#169`):** Resolved player-on-player obstacle penetration, dash distance consistency, `.loci` replay divergence edge cases, and 3v3 Lua instruction budget limits.

---

## 2. Quantitative Validation & Network Stability Metrics

### 2.1 Isolated `loci2d` Engine & 30 Hz Loopback UDP Benchmarks

Executed locally on `Linux 7.0.0-48-generic x86_64` (`13th Gen Intel(R) Core(TM) i5-1334U`) in `--release` mode after adding the `last_movement_sequence_id` filter and `NetworkDiagnostics` counters:

1. **Core CPU & 20-Player Replay Determinism (`cargo run --release --locked --offline --bin benchmark`):**
   - **100 active entities × 10,000 ticks (with Lua VM):** `35,660.84 ms` total, **`3,566.08 µs/tick`** (`10.698%` of the `33.33 ms` 30 Hz frame budget).
   - **3,000-tick 20-player replay verification:** `219` frames, `50` checkpoints verified (`0` desyncs). Final SHA-256: `e07f3b42eff61904effc28893273a4afe52d9e96acc0b255cb12086c205a3de7`.

2. **Isolated 30 Hz 6-Client (3v3) Loopback UDP Soak & Stale-Movement Injection:**
   - **Command:** `LOCI_LOG=warn cargo test --release --locked --offline --test move_sequence_ordering_test measure_30hz_6p_udp_tick_stability_and_replay -- --ignored --nocapture`
   - **Script:** [`examples/lua-template/main.lua`](../examples/lua-template/main.lua)
   - **Measurement Window:** `15.00 s` after `150 ms` warm-up and socket drain (`warmup_last_tick = 9`, `measured_ticks = 10..459`)
   - **Snapshots / Continuity:** `450` `WorldState` snapshots received, **`missed_ticks = 0`**, **`tick_gap_events = 0`**
   - **Inter-snapshot `tick_dt`:** `p50 = 33.358 ms`, `p95 = 34.584 ms`, **`p99 = 35.605 ms`**, `max = 36.455 ms` (target `< 45.0 ms` at 30 Hz)
   - **Join ACK UDP RTT (loopback, 6 clients):** `min = 32.206 ms`, `avg = 33.503 ms`, `max = 34.813 ms` (includes server tick boundary wait at 30 Hz)
   - **Encoded `WorldState` packet size:** `min = 758 B`, `avg = 954.5 B`, `max = 1,430 B`
   - **Movement Sequence Filtering (client vs server-confirmed):** `1,068` movement intents received by server, `174` stale movement packets sent by clients and **`174` confirmed dropped** by `NetworkDiagnostics` (`0` duplicate drops)
   - **Process RSS (`VmRSS`):** `6.27 MB`
   - **Live-to-Replay Parity:** `155` frames, `7/7` checkpoints verified (`0` desyncs). Final SHA-256: `81e99d4076d86e3fb6507f96888b779a80bc068724fababefc3e4c361325020f`

### 2.2 External 3v3 Automated QA Suite (`loci-arena` Round 1 vs Round 2 — `loci2d v0.6.5-rev.8`)

Source: `loci-arena/docs/qa/baseline-2026-12-18/` (Intel Core i7-12700, `11,191.9 s` / `3h06m`, `loci2d v0.6.5-rev.8`, `sdk-love2d v0.6.9`, `5,000` 3v3 chaos runs, `400` SDK headless torture runs, `12 × 600 s` soak segments, `43,949` dash samples):

| Metric / Signature | Round 1 (`2026-12-07`) | Round 2 (`2026-12-18`) | Outcome |
| :--- | :---: | :---: | :--- |
| `replay_diverged` + `soak_replay_diverged` | `4,224` + soaks | **`0`** (`5,412 / 5,412` OK) | **PASS** (100% bit-exact) |
| `obstacle_penetration` | `535` | **`0`** | **PASS** |
| `lua_or_rust_runtime_error` | `624` | **`0`** *(incl. 100k Lua budget)* | **PASS** |
| `dead_with_positive_hp` | `2` | **`0`** | **PASS** |
| `whirlwind_dash < 10u` (open field) | `31.0%` (`4,905/15,804`) | **`0.0%`** (`0/190`) | **PASS** |
| `12 × 600s` soak RSS | — | **`18.4 – 19.43 MB`** (`0` leaks) | **PASS** |
| `soak_max_p99_ms` | `36.31 ms` | `822.35 ms` *(GIL artifact)* | Diagnosed & fixed in `cpu_suite` |

> [!NOTE]
> **Measurement Artifact Note:** In Round 2, all 12 soak segments recorded `tick_dt_p50_ms = 0.0 ms` and `p99 = 678–822 ms` because the Python soak thread shared one process/GIL with 12 chaos workers and 2 SDK workers while batch-stamping `LociProtoClient.poll(now)`. `loci-arena` already fixed this instrumentation by isolating `soak_runner.py` in its own subprocess; Round 1 without that artifact measured `36.31 ms` p99, corroborated by `loci2d`'s isolated 30 Hz benchmark (`p99 = 35.605 ms`).

### 2.3 Engine Hardening Delivered in 6.5.6

- **Shared per-session monotonic `last_movement_sequence_id` filter & `NetworkDiagnostics`** ([`src/world/session.rs`](../src/world/session.rs), [`src/world/instance.rs`](../src/world/instance.rs), [`tests/move_sequence_ordering_test.rs`](../tests/move_sequence_ordering_test.rs)):
  - Shares one monotonic sequence counter across both locomotion modalities (`MoveIntent` and `MoveToPositionIntent`), dropping delayed/duplicate movement packets with `0 < sequence_id <= last_movement_sequence_id` **before** Lua invocation and replay recording — preventing stale packets from overwriting a newer `move(0, 0)` stop or cancelling a newer destination target while preserving bit-exact `.loci` replay parity.
  - Preserves `sequence_id == 0` backwards compatibility, isolates non-movement packet sequences (`Ping`, `Action`), advances on Lua-rejected movement intents, and resets `last_movement_sequence_id` only on grace-period resume or active `SocketAddr` rebind.
  - Exposes non-canonical `NetworkDiagnostics` counters (`movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`) outside deterministic state hashing.

### 2.4 Transparent Tracking of Remaining Sibling-Repo Items (Round 3 Gate)

Round 2's automated gate in `loci-arena` currently stands at **`GATE FAIL`** due to two triaged items outside `loci2d` (`loci-arena/docs/qa-round2-fixes-spec.md`), tracked for Round 3 in sibling repositories:

1. **`loci-arena` — `out_of_bounds` (`25 / 5,000` = `0.5%`, `0` living players):** All 25 occurrences were dead players pushed out of bounds because `mark_dead` kept solid physics collision active.
2. **`sdk-love2d` — `sdk_server_kept_moving` (`7 / 400` = `1.75%`, exclusively in `rough` profile):** Layer 1 snapshot-driven stop reconciliation + staggered stop redundancy window in `sdk-love2d` complements `loci2d`'s new Layer 2 `last_movement_sequence_id` filter.

---

## 3. Rationale for Closing Phase 6.5 & Next Steps

1. **Core engine & DX goals achieved:** Deterministic Lua scripting, `sdk-love2d`, modular Lua template (`examples/lua-template/`), refactored CLI (`src/bin/client.rs`), bilingual Quickstart + Docker container, and isolated engine stability benchmarks are complete.
2. **Real-world network telemetry moves to Phase 7 Internet Playtest:** Holding [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md) frozen until school resumes would stall progress unnecessarily. Instead, [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md) unifies the Phase 7 Multi-Room MVP with WAN netcode improvements and automatic `.loci` + network telemetry recording so students can playtest remotely from home on a VPS.
