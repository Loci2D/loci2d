# Phase 6.5 Validation & Sign-Off Report (`v0.6.x`)

> 🌐 *Leia este documento em [Português (Brasil)](phase6.5-validation-report.pt-BR.md)*
>
> **Status:** Signed Off (`2026-12-18`) — Strategic pause ([ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md)) lifted  
> **Roadmaps:** [phase6.5-roadmap.md](phase6.5-roadmap.md) · [roadmap.md](roadmap.md)  
> **Next Phase Draft Spec:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

---

## Executive Summary

Phase 6.5 (`v0.6.x`) paused new structural engine features to consolidate determinism, Lua scripting ergonomics, client SDKs, modular templates, onboarding documentation, and real-world multiplayer validation around the external 3v3 game [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena).

With the completion of **Phase 6.5.6** (per-session monotonic `MoveIntent` sequence filtering, isolated 30 Hz UDP stability verification, and consolidation of empirical + automated QA findings), all Phase 6.5 milestones (`6.5.0` through `6.5.6`) are complete and the [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md) feature freeze is lifted.

---

## 1. Physical 3v3 LAN Playtest (Qualitative Empirical Evidence & Transparency Note)

An extended physical 3v3 LAN playtest session was executed with students running `loci-arena` (`sdk-love2d` + `loci2d`, tracked in Trello Card `#115`, `2026-12-03`).

> [!NOTE]
> **Empirical Telemetry Transparency:** Raw `.loci` replay files and `network_stats_*.csv` telemetry captures were **not** recorded during that physical LAN session (an operational omission by the team). Because the participating students are currently on school vacation, repeating the physical in-person LAN session immediately is not feasible. Rather than stalling Phase 7 for months, the team mitigated this gap through: (a) logging and resolving every gameplay/UX/engine issue observed during the playtest, (b) running a massive automated 3v3 chaos/soak/SDK QA suite (`cpu_suite` in `loci-arena`) plus isolated 30 Hz UDP benchmarks in `loci2d`, and (c) scheduling mandatory automatic `.loci` + WAN telemetry capture for the upcoming Phase 7 remote Internet playtest ([phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)).

### Concrete Outcomes Derived from Playtest & Follow-Up Verification
- **Runtime Collider Radius (`#127` / `#128`):** Added `set_collider_radius` and `EntityState.radius_bits` propagation so different character archetypes (e.g., Tank vs DPS) match visual scale and physical collision bounds.
- **Unnormalized Skill Aim Magnitude (`#126`):** Preserved aim distance/magnitude in action intents for skill range resolution.
- **Snapshot Player Name Propagation (`#131`):** Exposed `EntityState.name` cleanly in `sdk-love2d` for KDA scoreboards and nameplates.
- **Physics, Dash & Determinism Fixes (`#149`, `#152`, `#153`, `#169`):** Resolved player-on-player obstacle penetration, dash distance consistency, `.loci` replay divergence edge cases, and 3v3 Lua instruction budget limits.

---

## 2. Quantitative Validation & Network Stability Metrics

### 2.1 Isolated `loci2d` Engine & 30 Hz UDP Benchmarks

Executed locally on `Linux 7.0.0-48-generic x86_64` (`13th Gen Intel(R) Core(TM) i5-1334U`) in `--release` mode after adding the `last_move_sequence_id` filter:

1. **Core CPU & 20-Player Replay Determinism (`cargo run --release --locked --offline --bin benchmark`):**
   - **100 active entities × 10,000 ticks (with Lua VM):** `35,660.84 ms` total, **`3,566.08 µs/tick`** (`10.698%` of the `33.33 ms` 30 Hz frame budget).
   - **3,000-tick 20-player replay verification:** `219` frames, `50` checkpoints verified (`0` desyncs). Final SHA-256: `e07f3b42eff61904effc28893273a4afe52d9e96acc0b255cb12086c205a3de7`.

2. **Isolated 30 Hz 6-Client (3v3) Live UDP Soak & Stale-Move Injection:**
   - **Command:** `LOCI_LOG=warn cargo test --release --locked --offline --test move_sequence_ordering_test measure_30hz_6p_udp_tick_stability_and_replay -- --ignored --nocapture`
   - **Script:** [`examples/lua-template/main.lua`](../examples/lua-template/main.lua)
   - **Duration / Snapshots:** `15.00 s`, `456` `WorldState` snapshots received (`last_world_tick = 455`)
   - **Inter-snapshot `tick_dt`:** `p50 = 33.314 ms`, `p95 = 34.862 ms`, **`p99 = 35.586 ms`**, `max = 36.399 ms` (target `< 45.0 ms` at 30 Hz)
   - **Join ACK UDP RTT (loopback, 6 clients):** `min = 33.043 ms`, `avg = 33.874 ms`, `max = 35.913 ms` (includes server tick boundary wait at 30 Hz)
   - **Encoded `WorldState` packet size:** `min = 261 B`, `avg = 944.2 B`, `max = 1,430 B`
   - **Out-of-order `MoveIntent` injection:** `174` deliberate stale `MoveIntent` packets injected and discarded cleanly
   - **Process RSS (`VmRSS`):** `6.11 MB`
   - **Live-to-Replay Parity:** `155` frames, `7/7` checkpoints verified (`0` desyncs). Final SHA-256: `eae852da064ef382947ebb6f1ec5532e52a37af2f1b9346706da447a8e1eedb5`

### 2.2 External 3v3 Automated QA Suite (`loci-arena` Round 1 vs Round 2)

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
> **Measurement Artifact Note:** In Round 2, all 12 soak segments recorded `tick_dt_p50_ms = 0.0 ms` and `p99 = 678–822 ms` because the Python soak thread shared one process/GIL with 12 chaos workers and 2 SDK workers while batch-stamping `LociProtoClient.poll(now)`. `loci-arena` already fixed this instrumentation by isolating `soak_runner.py` in its own subprocess; Round 1 without that artifact measured `36.31 ms` p99, corroborated by `loci2d`'s isolated 30 Hz benchmark (`p99 = 35.586 ms`).

### 2.3 Engine Hardening Delivered in 6.5.6

- **Per-session monotonic `last_move_sequence_id` filter** ([`src/world/session.rs`](../src/world/session.rs), [`src/world/instance.rs`](../src/world/instance.rs), [`tests/move_sequence_ordering_test.rs`](../tests/move_sequence_ordering_test.rs)):
  - Drops delayed/duplicate `MoveIntent` packets with `0 < sequence_id <= last_move_sequence_id` **before** Lua invocation and replay recording, preventing stale UDP movement packets from overwriting a newer `move(0, 0)` stop while preserving bit-exact `.loci` replay parity.
  - Preserves `sequence_id == 0` backwards compatibility, isolates non-`MoveIntent` packet sequences (`Ping`, `Action`, `MoveToPos`), and resets `last_move_sequence_id` only on grace-period resume or active `SocketAddr` rebind.

### 2.4 Transparent Tracking of Remaining Sibling-Repo Items (Round 3 Gate)

Round 2's automated gate in `loci-arena` currently stands at **`GATE FAIL`** due to two triaged items outside `loci2d` (`loci-arena/docs/qa-round2-fixes-spec.md`), tracked for Round 3 in sibling repositories:

1. **`loci-arena` — `out_of_bounds` (`25 / 5,000` = `0.5%`, `0` living players):** All 25 occurrences were dead players pushed out of bounds because `mark_dead` kept solid physics collision active.
2. **`sdk-love2d` — `sdk_server_kept_moving` (`7 / 400` = `1.75%`, exclusively in `rough` profile):** Layer 1 snapshot-driven stop reconciliation + staggered stop redundancy window in `sdk-love2d` complements `loci2d`'s new Layer 2 `last_move_sequence_id` filter.

---

## 3. Rationale for Closing Phase 6.5 & Next Steps

1. **All Phase 6.5 core goals are achieved:** Deterministic Lua scripting (`5,412/5,412` verified replays), `sdk-love2d`, modular Lua template (`examples/lua-template/`), refactored CLI (`src/bin/client.rs`), bilingual Quickstart + Docker container, and isolated engine stability benchmarks are complete.
2. **Real-world network telemetry moves to Phase 7 Internet Playtest:** Holding [ADR-0015](adr/en/0015-dedicated-roadmap-structure-phase6.5-validation-dx.md) frozen until school resumes would stall progress unnecessarily. Instead, [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md) unifies the Phase 7 Multi-Room MVP with WAN netcode improvements and automatic `.loci` + network telemetry recording so students can playtest remotely from home on a VPS.
