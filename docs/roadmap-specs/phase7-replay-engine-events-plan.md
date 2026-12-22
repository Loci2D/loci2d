# Phase 7 — Deterministic Engine Events in Replays (`ReplayHeader.version = 2`) Implementation Plan

> **Status:** Approved for implementation on `2026-12-21`. The documentation and implementation are delivered in separate pull requests.
>
> **Architecture:** [ADR-0024](../adr/en/0024-deterministic-engine-events-in-replays.md) ([PT-BR](../adr/pt/0024-eventos-deterministicos-do-engine-em-replays.md)) · **Extends:** [ADR-0010](../adr/en/0010-event-sourced-replay-format.md) · **Phase Spec:** [phase7-multi-room-and-wan-spec.md](phase7-multi-room-and-wan-spec.md)
>
> **Documentation branch:** `codex/adr0024-replay-engine-events` started from `d07279e`. RoomManager Rev. 3 is tracked separately on `feat/phase7-room-manager-and-ops` (`10b3f65`).
>
> **Implementation base:** [PR #75](https://github.com/Loci2D/loci2d/pull/75) merged into `develop` on `2026-12-21` as `c7085c9`. Its tree matches the reviewed revision `2018988`.
>
> **Non-Goals:** Zero changes to `proto/game_packets.proto`, `v0.7` wire `SCHEMA_VERSION = 1`, `sdk-love2d`, physics (`src/world/physics/collision.rs`), or `RoomManager` (ADR-0023 context — integrates independently in single-room mode first).

---

## 1. Behavior inherited from PR #75

The implementation must preserve the following changes from PR #75 (`2018988` against `d07279e`).

- `src/game_loop/tick.rs` — commits `tick_entries` and updates `completed_tick` **only after** `instance.tick_without_timeouts(tick_count)` succeeds (`break 'game` on intent fatal error), then records a terminal checkpoint at `completed_tick` on shutdown.
- `src/replay/recorder.rs` — adds `record_state_checkpoint(tick, &instance)` deduplicating against the periodic interval.
- `src/replay/player.rs` — rejects `checkpoints.is_empty()` in `verify_determinism_with_instance` while still allowing playback/CSV export.
- `tests/cli_e2e_replay_test.rs`, `tests/v07_protocol_sync_test.rs`, `README.md`, `README.pt-BR.md`.

**Implementation order**

- ADR-0024 implementation touches the exact same `GameLoop::start`, `ReplayRecorder`, and `ReplayPlayer` paths.
- After this documentation merges, create a separate implementation branch from the updated `develop`. PR #75 is already included.
- In `GameLoop::start`, `sweep_timeouts_for_loop()` already runs right before `tick_without_timeouts(tick_count)` and pushes entries into `tick_entries`, which PR #75 commits only after simulation succeeds. ADR-0024 appends `StopMovement` entries into that same `tick_entries` vector in application order.

---

## 2. Affected Surface Map

| Area | Files | Impact |
|---|---|---|
| **Protobuf & Build** | `proto/replay.proto`, `build.rs` | Add `StopMovementEvent`, `EngineEvent`, and `ReplayIntentEntry.engine_event = 4`. `build.rs` already compiles `proto/replay.proto` via vendored `protoc`. Zero edits to `proto/game_packets.proto`. |
| **Public Re-exports** | `src/network/packets.rs`, `src/network/mod.rs` | Automatically re-exports generated `EngineEvent` and `StopMovementEvent` via `pub use packets::*;`. |
| **Instance & Timeouts** | `src/world/instance.rs`, `src/world/physics/navigation.rs` | Add shared `apply_stop_movement(&mut self, entity_id: u64)` helper (`velocity = ZERO` + `nav.clear()`). Update `check_timeouts()` / `sweep_timeouts_for_loop()` to emit `StopMovement` entries when grace entry mutates active velocity/navigation. Update `apply_replay_entry()` to dispatch `engine_event` cleanly and validate exclusive `intent` vs `engine_event` (`3` existing `ReplayIntentEntry` literals in `instance.rs`). |
| **Session timing (F-03)** | `src/world/session.rs`, `src/world/instance.rs`, `src/world/simulation.rs` | Use a single monotonic instant per live timeout sweep. Keep existing public entry points and their call order. Use the same sweep implementation in controlled tests. |
| **Game Loop & Recorder** | `src/game_loop/tick.rs`, `src/replay/recorder.rs` | Bump `ReplayHeader.version` to `2` in `ReplayRecorder::new`. Preserve PR #75 commit-after-tick and terminal checkpoint semantics. Add one checkpoint per tick with a grace-entry mutation, independent of autosave (§3). |
| **Public Rust errors (F-02)** | `src/replay/mod.rs`, `src/replay/player.rs`, `src/replay/recorder.rs`, `src/main.rs`, `src/game_loop/tick.rs` | Re-export separate playback and recording errors. Migrate callers in the same commit as each signature change. Preserve the CLI diagnostics consumed by PR #75 and the Arena runners. |
| **Script preparation (F-01)** | `src/main.rs`, `src/replay/player.rs`, `src/world/instance.rs` | Share script selection and validation across the CLI and Rust APIs. Reuse the recorder's script preparation and hashing rules. Preserve the bytes and hashes of existing recordings. |
| **Replay Player (Unified Path)** | `src/replay/player.rs` | Validate `version` (`1` or `2`), reject invalid/unknown/empty/dual entries with `(tick, entry_index, entity_id)` context, unify `verify_determinism_with_instance`, `export_csv_with_instance`, and `broadcast_live` around a shared frame-application helper that preserves legacy repeated frames per tick and calls `instance.tick_without_timeouts(tick)`. |
| **CLI Error Classification** | `src/main.rs` | Distinguish format/version errors, execution/script errors, and state-desync / 0-checkpoint unverifiable errors cleanly on `--replay --verify` / `--export-csv` / `--broadcast`. |
| **Benchmark (F-06)** | `src/bin/benchmark.rs` | Limit changes to adapting the playback and recording error handling in commits 1 and 2. Track output isolation and the tick 60 divergence separately in [issue #78](https://github.com/Loci2D/loci2d/issues/78). |
| **Existing Tests** | `tests/recording_integration_test.rs` (`L129` expects `version == 1`), `tests/replay_determinism_test.rs`, `tests/spectator_integration_test.rs`, `tests/lua_template_test.rs`, `tests/logging_and_csv_test.rs`, `tests/v07_protocol_sync_test.rs` | Update `ReplayIntentEntry` literals (`engine_event: None` or helper), update `recording_integration_test.rs` assertion to `version == 2`, and preserve PR #63 (`rejected intents` + timeout ordering) regressions. |
| **CI & External Consumers** | `.github/workflows/ci.yml`, `loci-arena` (`chaos_3v3.py`, `sdk_headless_torture.py`, `soak_runner.py`) | Preserve the existing cross-architecture E2E replay and add a separate grace-entry replay per architecture (§6A, P2.3). `loci-arena` runners use a single `loci2d` binary for both `--record` and `--verify` (all set `CLIENT_TIMEOUT_SECS=100`). |

---

### Public error contract (F-02, option C)

Accept the pre-1.0 Rust API change. Re-export both enums and the existing `DesyncReport` from `loci2d::replay`. Implement `Display`, `std::error::Error` and appropriate `From` conversions with the standard library. Preserve underlying errors through `source()` where available.

| Public API | Result contract |
|---|---|
| `ReplayPlayer::from_bytes`, `load_from_file` | `Result<Self, ReplayError>` |
| `verify_determinism`, `verify_determinism_with_instance` | `Result<VerificationReport, ReplayError>` |
| `export_csv`, `export_csv_with_instance` | `Result<CsvExportReport, ReplayError>` |
| `broadcast_live` | `Result<(), ReplayError>` |
| `ReplayRecorder::to_bytes` | `Result<Vec<u8>, ReplayRecordError>` |
| `ReplayRecorder::save_to_file` | `Result<(), ReplayRecordError>` |

- `ReplayError` covers `Io`, `Decode`, `Format`, `Unverifiable`, `ScriptMismatch`, `ScriptInitialization`, `Execution` and `Desync(DesyncReport)`. Preserve the script source, expected and actual hashes for mismatches, including a missing source. Classify Lua load and `on_init` failures as initialization errors without inventing a tick. Include the tick for simulation errors and `(tick, entry_index, entity_id)` for errors attributable to an entry.
- `ReplayRecordError` covers `Io(std::io::Error)`, `Encode(prost::EncodeError)` and `InvalidEntry` with tick, entry index, entity ID and reason. Use `Encode` only for errors returned by Prost. Its private constructor cannot represent a replay contract violation.
- Successful playback commands exit 0 and failures exit 1. Only `Desync` delegates to the existing `DesyncReport` display with `Desync Tick:`. Use `Unverifiable` with `no checkpoints` for PR #75's verification failure. Remove placeholder reports with empty hashes and keep the Arena runner's diagnostic parsing intact.

## 3. Ordered Implementation Sequence

Use five independently buildable commits (P2.1). Include the tests for each change in its own commit. Run `cargo check --locked --all-targets` and `cargo test --locked` at each step. Keep the writer on v1 through commit 3.

**Preserve the tracked v1 benchmark (F-06, all five commits).** Check the binary with `cargo check --locked --bin benchmark`. Running it writes `benchmark.loci` in the current directory, using v2 from commit 4 onward. If execution is necessary, build first and run the binary by absolute path from an empty temporary directory. Never regenerate or commit changes to the repository’s `benchmark.loci`. Before each commit, confirm `git diff --exit-code HEAD -- benchmark.loci` is clean.

### Commit 1 — Validate scripts and propagate fatal playback errors (F-01, P1.1)

Keep the v1 schema and writer unchanged. Include the F-01, F-02 playback and P1.1 regressions from §6A. Keep these checks when adding v2 reading in commit 3.

- Introduce `ReplayError` per §2. Migrate the CLI, benchmark, spectator callers and tests. In `src/replay/player.rs` and `tests/replay_determinism_test.rs`, match `ReplayError::Desync(report)` before asserting report fields. Check broadcast failure before printing completion.
- **Verification precondition (F-04).** After loading the replay, reject zero checkpoints in the CLI and Rust verification APIs before preparing or validating scripts. Keep this gate out of CSV and broadcast.
- **Validate the recording first.** For every nonempty embedded payload, compare SHA-256 over `header.script_payload.as_bytes()` with `header.script_hash` before loading Lua, including when a local override or a prepared instance is supplied. Do not parse and reserialize the embedded VFS for this check.
- **Resolve and validate the execution source.** Preserve the CLI's explicit script override and local map lookup, then use the embedded payload when no local source was selected. Apply the same policy to broadcast. Never fall back after a selected source fails to load or match. For local scripts, prepare the same normalized bytes or deterministic VFS bundle as `Instance::load_script_from_file`. Check those bytes before execution and load that same buffer exactly once.
- **Cover every API.** Standalone `verify_determinism()`, `export_csv()` and `broadcast_live()` must use the embedded payload when no caller supplies a source. A nonempty hash requires a matching script. Allow a script-free match only when the header hash, embedded payload and actual script are all absent. For `*_with_instance`, validate the embedded copy and compare the prepared instance's hash unconditionally. Never reload its script or repeat `on_init`.
- **Fail before playback.** Propagate script lookup, hash, Lua load and `on_init` failures through the CLI with exit 1. Identify the source and failure without dumping script contents. Do not report a state desync, create or truncate CSV output, send snapshots or announce success on these failures. Remove the broadcast loader's `expect`.

- Return a fallible result from `Instance::apply_replay_entry` and propagate `IntentResult::FatalError` with its cause. Keep the existing `Rejected` behavior, including cleanup after a rejected fresh join and any effects on the Lua VM. Update callers to handle the result.
- Propagate entry and simulation errors through verification, CSV export and spectator broadcast to `src/main.rs`. Replace log-and-continue and playback panics with explicit errors. Report the tick and, when applicable, entry index and entity ID. Keep execution errors distinct from format errors, unavailable verification and state desync. Preserve PR #75's zero-checkpoint failure.
- On failure, exit with code 1 before checking the failed tick's hash, exporting its rows or broadcasting its snapshot. Never announce success or send the normal terminal snapshot for a failed broadcast. Preserve this behavior in commit 3.

### Commit 2 — Extend the schema and migrate all constructors

- Add `StopMovementEvent`, `EngineEvent` and `ReplayIntentEntry.engine_event = 4` to `proto/replay.proto`. Let the existing build regenerate Prost types. Preserve the field numbers, magic and network schema.
- In the same commit, update all `ReplayIntentEntry` literals with `engine_event: None` or a shared constructor. At `c7085c9` there are 25 across `src/world/instance.rs`, `src/replay/{player,recorder}.rs`, `tests/replay_determinism_test.rs` and `tests/spectator_integration_test.rs`. Recheck the count on the implementation branch.
- Introduce `ReplayRecordError` per §2 and update recording callers. Validate entries against the writer version before encoding in `to_bytes`. Count `entry_index` from zero across all frames of each logical tick (F-04). Return `InvalidEntry` for an engine event in v1 or an invalid payload combination. Preserve the error through `save_to_file` before opening the destination. Handle autosave and final flush errors explicitly without dropping entries or reporting a failed write as successful.
- Add a static synthetic v1 fixture from the old writer plus independently encoded v2 fixtures with and without an event. Test wire decoding now. Keep the player restricted to v1 and ensure the v1 writer cannot serialize an engine event. Preserve the `version == 1` recording assertion.

### Commit 3 — Read v1 and v2 before changing the writer

- **F-04 loading order.** In `ReplayPlayer::from_bytes` (including `load_from_file`), decode with Prost (`ReplayError::Decode`), check the header, magic and version, then validate every entry before the checkpoint gate, script checks or simulation. Require exactly one payload with a recognized variant and forbid engine events in v1. Return `ReplayError::Format` for header or structure violations, including `(tick, entry_index, entity_id)` for entries.
- **F-04 ordering.** Group even nonconsecutive frames by tick in file order, preserving entry order within each frame. Use the same zero-based index per logical tick as the writer for structural and runtime diagnostics. Share this ordering across verification, CSV and broadcast. Call `tick_without_timeouts` once per tick after its entries. Preserve Lua rejection semantics and independent spectator timeouts.
- **F-04 dispatch.** In `Instance::apply_replay_entry`, check the `StopMovement` target only when its turn arrives. If absent, return `ReplayError::Format` with entry context. Otherwise call the shared Rust `apply_stop_movement` helper and return immediately, bypassing client-intent bookkeeping. Preserve both `next_entity_id` and `next_obstacle_id`.
- Exercise both fixture versions and invalid inputs through the readers. Confirm new recordings still use v1. Deploy reader support before enabling v2 output wherever readers and writers are upgraded separately.

### Commit 4 — Record v2 events and grace-entry checkpoints

- **F-03 (option B).** After input processing, `sweep_timeouts_for_loop()` samples `Instant::now()` once per room and delegates to `sweep_timeouts_for_loop_at(now)`. Pass that instant through `check_timeouts_at(now)` to `is_timed_out_at(now, timeout_secs)` and `is_grace_expired_at(now, grace_period_secs)`. Set every new `entered_at = now`. Never resample via `elapsed()` or a clock-reading wrapper inside the sweep.
- Compare `now.saturating_duration_since(last_seen)` and `now.saturating_duration_since(entered_at)` against the respective `Duration::from_secs(...)` using `>=`. Keep the existing public methods as wrappers for direct callers, including the separate `Instance::tick` path. Use the narrowest visibility needed for the new helpers and tests. Keep replay on `tick_without_timeouts` and leave spectator timing independent.
- In the same commit, switch `ReplayRecorder::new` and the assertion in `tests/recording_integration_test.rs` to version 2. Route the live timeout sweep through the shared helper and emit `StopMovement` in application order. Include the controlled P1.2 regressions from §6A.
- **F-07 (ADR-0024 §5).** Set `player_name: String::new()` on every `StopMovement` entry. Keep the synthetic `Disconnect` name unchanged. Include the round-trip test in §6A.
- Carry `ReplayRecordError` through the live capture path for v2. Keep the original failure available to the loop for reporting and future RoomManager integration. Never classify capture failures as playback desyncs.
- **P1.2 production policy (option B).** Have the live stop helper report whether it changed velocity or navigation. Accumulate that fact across the room for this tick, separately from the ordered entries. A missing or filtered entry must not suppress the checkpoint request. Continue applying every transition in order, even after the first change.
- After a successful tick, commit its entries and use PR #75's `record_state_checkpoint` for a grace-entry change or a periodic deadline. Deduplicate by tick, including tick zero and shutdown. Drop the tick-local request on any fatal error. Recording stays optional.
- Calculate whether periodic autosave is due independently of checkpoint insertion. A grace-only checkpoint stays in memory until the next scheduled save or final flush. A coincident periodic deadline must still save exactly once on schedule. Keep the final flush even when the terminal checkpoint already exists.

### Commit 5 — Validate integration and cross-architecture playback

- **F-07 (CI).** In `.github/workflows/ci.yml`, run `cargo build --locked --verbose` and `cargo test --locked --verbose` in both `test_x86_64` and `test_arm64`. The cross-verification jobs continue to run the downloaded native binaries without rebuilding.
- Complete §6A, including the separate live UDP scenario and all four cross-architecture checks from P2.3. Keep the #75 shutdown E2E and the #63 regressions.
- Retain an original v1 binary for historical audits before rolling out the v2 binary to `loci-arena`. Run the external checks in §6B separately from clean-clone CI.

---

## 4. Compatibility Matrix

| Reader | Input File | Expected Behavior |
|---|---|---|
| **v1 readers at `d07279e` and PR #75 (`2018988`)** | Valid v1 with checkpoints | Both read v1 and compare the recorded checkpoints. |
| **v1 readers at `d07279e` and PR #75 (`2018988`)** | v2 with or without engine events | Both reject the header in `ReplayPlayer::from_bytes` before playback. The CLI exits 1 with `Unsupported replay version: 2, expected 1`. |
| **v1 reader at `d07279e`** | Valid v1 without checkpoints | `--verify` can exit 0 without comparing any hashes. This historical behavior provides no evidence of determinism. |
| **v1 reader in PR #75 (`2018988`)** | Valid v1 without checkpoints | Playback and CSV export remain available. `--verify` exits 1. |
| **New (`v2`)** | `v1` `.loci` (valid, `>= 1` checkpoint) | Reads and verifies up to its recorded checkpoints (no speculative `StopMovement` injection). |
| **New (`v2`)** | `v1` `.loci` containing `engine_event` | **Rejected** explicitly with `(tick, entry_index, entity_id)` format error. |
| **New (`v2`)** | `v2` `.loci` (valid, `>= 1` checkpoint) | Applies intents and engine events in order and compares the recorded checkpoints. |
| **New (`v2`)** | `0` or `>= 3` `.loci` | **Rejected** explicitly as unsupported format version. |
| **New (`v2`)** | Empty/dual `ReplayIntentEntry` or empty `oneof` | `Format` at load with `(tick, entry_index, entity_id)`, even without checkpoints. |
| **New (`v2`)** | Structurally valid `StopMovement` targeting an absent entity | `Format` with the same context when applied. |
| **New (`v2`)** | Otherwise valid `0`-checkpoint `.loci` | Loadable for `--replay` playback / `--export-csv`; **rejected (exit `1`)** by `--verify`. |

---

## 5. Evidence & Context (Separating Prior Review vs. Direct Checks)

- **Legacy reader behavior (P2.2, directly checked).** Both release binaries in §4 accepted the same synthetic v1 control and rejected a copy with only the header version changed to 2. The no-checkpoint control returned 0 on `d07279e` and 1 on `2018988`. Header validation is independent of how Prost handles unknown fields. Reading an older format does not guarantee identical simulation across physics or runtime changes.

- **Prior Review Grace-Period Repro (Reported):** In `v0.7` loopback with `examples/lua-template/main.lua`, `seed = 42`, `30 Hz`, `checkpoint_interval = 5`, constant X movement (`0.125`), `grace_period_secs = 30`, and resume on another socket at `~1.25 s`: `10 s` timeout control passed `9/9`, whereas `1 s` timeout first diverged at checkpoint `35` (both resumed `epoch 1 -> 2`). Because `35` depends on wall-clock timing rather than being a fixed constant, the test suite must pair deterministic controlled-transition tests with a separate UDP test that does not rely on exact sleep timing.
- **Historical Regressions (Directly Checked):** PR #63 and Trello `#153` addressed Lua-rejected intents and timeout ordering (`tests/replay_determinism_test.rs`). Do not conflate those prior fixes with grace-period `StopMovement`; preserve all existing regressions.
- **Historical Round 2 Sample & Independent Physics Overflow:**
  - The full Round 2 report recorded `5,412` verified runs; locally, `32` `.loci` files remain under `../loci-arena/replays/round2_heavy` (not versioned, private sample). Prior review reported `32/32` passing (`389` checkpoints, matching final hashes) on release `v0.6.5-rev.8` and `d07279e`.
  - **Directly verified in code:** `src/world/physics/collision.rs:292` and `316` perform fixed-point division `(aabb.min.x - origin.x) / dir.x` and `(aabb.min.y - origin.y) / dir.y`, explaining why `11/32` files hit debug-mode arithmetic overflow. Tracked as a **separate** physics issue; physics is untouched in ADR-0024.
  - **Historical Audit Command:** On the v2-capable binary, force the embedded script payload with `LOCI_LOG=info "$binario" --replay "$arquivo" --embedded-only --verify`, confirm the embedded script source in logs, and record build profile, git revision, map, file SHA-256, checkpoint count, and final hash (without publishing player PII). Older v1 readers prior to `--embedded-only` keep `SCRIPT_PATH='' LOCI_LOG=info "$binario" --replay "$arquivo" --scripts-dir /nonexistent --verify` only for historical comparison.
- **Arena Runner Timeout Configuration (Directly Checked):** `chaos_3v3.py`, `sdk_headless_torture.py`, and `soak_runner.py` in `../loci-arena` all set `CLIENT_TIMEOUT_SECS=100`, so short reconnects there only exercise active socket rebind. Round 3 must include explicit grace-period entry evidence alongside an active-rebind control without grace, without requiring full historical Round 2 re-runs solely for format evolution.

---

## 6. Future Acceptance Test Matrix

### A. Clean-Clone Reproducible CI Suite (Unit + Integration, Deterministic)

**F-02 error contract (option C).** Test Rust variants as well as CLI behavior. In commit 1, verify that a mismatched checkpoint alone prints `Desync Tick:` with the correct tick. Cover decoding, format, script, execution, I/O and zero-checkpoint failures separately. Assert exit 1, no success and no desync marker in those cases. Preserve PR #75's `no checkpoints` assertion and verify that valid playback and CSV still work without checkpoints.

In commit 2, reject a v1 engine event and a dual payload through both recording methods. Check the entry context and verify that a pre-existing destination stays unchanged. Exercise an I/O failure separately. In commits 3–5, retain negative cases with independent fixtures, confirm that valid v2 events serialize, and check that the CLI and the four cross-architecture runs retain the expected success and failure behavior.

**F-04 reader and allocator regressions (commit 3).** Exercise verification, CSV and broadcast with independently encoded frames. `ReplayRecorder::record_tick` can merge adjacent frames and mask a reader bug.

- In v1 and v2, split tick 5 across two physical frames, including a case with an intervening tick. Put `Join(1)` and `Move(1)` in the first frame. An empty payload for entity 1 in the second must fail both loaders with `Format(5, 2, 1)` even without checkpoints and with a bad script. Verify the other tick starts at index 0. With valid structure and no checkpoints, verification reports `no checkpoints` before the script error.
- With checkpoints, use `StopMovement(1)` as the third v2 entry. Confirm the earlier join makes the target valid and tick 5 advances once. Replace the move with a disconnect and expect the same coordinates at application time only. Use a valid client intent as the third entry for v1.
- Insert entity 10 via `Instance::add_entity` with the next entity ID still 1. Compare the live helper, replay dispatch and an untouched control. The next allocation must yield 1 in all three, and the obstacle cursor must also remain unchanged.

**F-01 script checks (option C).** Start in commit 1 with synthetic v1 fixtures and repeat for v2 in commit 3. Exercise the Rust APIs and all three CLI modes. Keep a matching checkpoint even when omitting Lua would leave canonical state unchanged.

| Embedded payload | Selected execution source | Expected result |
|---|---|---|
| Matches the header | Embedded or matching local bundle | Pass. Confirm the selected source and one initialization per instance. |
| Differs from the header | Correct local override or matching prepared instance | Reject the recording before playback. |
| Matches the header | Missing explicit override, different local bundle or uninitialized caller instance | Reject the selected source without fallback. |
| Absent, hash present | Matching local script or prepared instance | Pass, including legacy v1. |
| Absent, hash present | No script available | Fail even if all state checkpoints would match. |
| Absent, hash empty | No script | Pass. Reject an unexpected script or nonempty payload with an empty hash. |
| Matches the header | Syntax error or failing `on_init` in the selected script | Return a startup error without panic. |

Assert CLI exit 1 on failures, no success or `Desync Tick:` message and no CSV or spectator output. Use a matching hash for the malformed Lua case so it reaches the loader. Include a prepared instance with custom geometry and a counter to catch duplicate initialization.

**R-01 root containment & `--embedded-only` checks.** Exercise `LocalDirOrEmbedded` and all three CLI modes on v1 and v2 with simple, nested relative, absolute, traversal (`..`), empty, `.`, and root-escaping symlink `map_name` values (without rejecting replay metadata in `from_bytes`). Confirm that with a valid embedded payload and an eligible divergent local script, the default mode fails while `--embedded-only` passes (including when `SCRIPT_PATH`, `SCRIPTS_DIR`, and `.env` point elsewhere). Verify `--embedded-only` rejects CLI conflicts with `--script-path` / `--scripts-dir` in any order and missing `--replay`, rejects v1 hash-only replays with empty payload, and distinguishes missing candidates from access errors (`PermissionDenied`) without falling back or modifying pre-existing CSV outputs.

**P1.1 regression tests (v1, first commit).** Use a synthetic replay with a valid checkpoint and a movement callback that raises a Lua error without changing canonical state. Confirm that verification, CSV export and broadcast each exit with code 1 and identify the failing entry even when the expected hash matches. Repeat with a fatal simulation error and assert the failing tick. Check that no failed tick is emitted and no success is reported. As a control, a callback that returns `false` and updates a Lua counter must run exactly once and allow subsequent ticks to verify (PR #63).

**F-03 controlled time (commit 4).** Exercise the production sweep through `sweep_timeouts_for_loop_at(now)` without sockets or sleeps. Align `last_seen` to a test baseline `t0` after the last input refresh. Advance to `t1 = t0 + timeout` and `t2 = t1 + grace` using positive durations. Supply these instants for ticks 0, 1 and 2 in P1.2 and P2.3. Let the sweep assign `entered_at`. Keep the live UDP integration test separate.

- Use fresh sessions immediately before, exactly at and immediately after each deadline. Assert no early transition and inclusive expiration. Cover a reference instant earlier than the stored timestamp with a positive timeout.
- Give multiple sessions identical last activity. Assert that they enter grace together at `t1`, share `entered_at == t1` and survive another sweep at `t1` without duplicate events. Allow an older session to expire in the first sweep. At `t2`, require one disconnect and one leave callback per expiring entity.
- Confirm zero grace still disconnects immediately without a stop. Clean up a missing entity independently of the grace deadline without a duplicate leave callback.

**F-07 player name (commit 4).** Use a named player in the controlled grace scenario. Serialize and reopen the v2 recording. Assert that `StopMovement` retains the target ID and has an empty `player_name`, while the subsequent timeout `Disconnect` retains the player's name. In a separate copy, set a different nonempty name on the stop and confirm that playback still targets the recorded ID and verifies the same checkpoints.

**P1.2 controlled tests (option A).** Compare canonical hashes in memory after every successful live and replay tick, including ticks without inputs. Exercise directional movement, navigation, resume and expiration. Assert the actual transition and event order independently of hash equality. Keep the production checkpoint schedule enabled in the recording under test.

- With a periodic interval of 60, trigger two qualifying stops at tick 70 without client inputs. Expect two ordered entries, a single checkpoint at 70 and periodic checkpoints at 60 and 120. Assert autosaves at 60 and 120 only before shutdown. Repeat with a transition on a periodic deadline and normal shutdown on that same tick. Expect a single checkpoint, the scheduled save and the final flush.
- Cover tick zero, stationary entities with clear navigation, active rebind, zero grace and failure after a stop but before tick completion. Check that only successful mutations request extra coverage. Simulate loss of the entry before the recorder sees it and confirm that the live checkpoint survives.
- For the negative fixture, move at tick 0, enter grace at tick 1 and expire at tick 2, with no intervening gameplay effects. Verify the original. In a copy, remove only `StopMovement` and keep the original hashes. Require `--verify` to exit 1 with a desync at tick 1. In a separate control, keep only the terminal checkpoint on the altered copy. Show that tick 1 differs in memory while tick 2 matches after removal of the entity and terminal-only verification passes.

1. **Controlled `StopMovement` Semantics (Directional & Navigation):** Moving (`MoveIntent`) and navigating (`MoveToPositionIntent`) entities entering `GracePeriod` emit `StopMovement`, zero velocity, clear navigation (`nav.clear()`), preserve position/properties/timers/globals, and verify bit-exact against live canonical hashes.
2. **Non-Emission Guards:** Stationary entities, active socket rebind, same-address rejoin without epoch change, and `grace_period_secs == 0` timeouts do **not** emit `StopMovement`.
3. **Lifecycle & Order Combinations:**
   - Resume after grace (does not restore prior velocity).
   - Expiration after grace (fires `Disconnect` + `on_player_leave` once).
   - Graceful shutdown during grace.
   - Multiple entities entering grace and others expiring on the **same tick**, including ticks with **zero client inputs**.
   - Mid-tick Lua `FatalError` aborts without committing partial frame or terminal checkpoint (PR #75).
4. **Lua Isolation & Callback Guards:** Script that rejects `MoveIntent` (`on_move_intent` returns `false`) + counters in `on_move_intent`, `on_nav_intent`, `on_player_leave`: prove `StopMovement` still stops movement and triggers **zero** extra Lua callbacks.
5. **Checkpoints, CSV, Spectator & UDP:** Periodic, grace-entry and terminal checkpoints verified; `export_csv` parity; `broadcast_live` spectator stream; separate live UDP grace-entry + resume test without fragile exact-sleep assumptions.
6. **Format & Validation Fixtures:**
   - Use the independent synthetic v1 fixture from commit 2 for a passing `--verify` test. The historical `benchmark.loci` already diverges at tick 60 on PR #75 and cannot serve as the positive control (F-06).
   - `v2` fixtures with and without `StopMovement`.
   - Reject `version = 0`, `version = 3`, `v1` with `engine_event`, dual `intent + engine_event`, empty entry, empty `oneof`, a missing `StopMovement` target at application time, and `0`-checkpoint `--verify`.
   - Update `tests/recording_integration_test.rs` to assert `header.version == 2`.

#### P2.3 — Dedicated cross-architecture replay for grace entry (option B)

Keep PR #75's shutdown E2E scenario and `LOCI_E2E_ARTIFACT_OUT` intact. Each architecture must also produce its own `grace_<arch>.loci` through a separate test. Give that test a distinct output path, for example `LOCI_GRACE_ARTIFACT_OUT`. The live UDP test remains independent.

1. Use the P1.2 controlled scenario with a fixed seed and embedded script. Move at tick 0, enter grace without client inputs at tick 1 and expire at tick 2. Supply the F-03 instants to the production sweep without sleeps or sockets. Use the production timeout sweep, successful tick commit and v2 recorder. Keep the periodic interval above 2 so the tick 1 checkpoint can only come from the transition.
2. Reopen the generated file before upload. Require version 2, exactly one `StopMovement` for the expected entity at tick 1, one checkpoint at tick 1, and the disconnect and terminal checkpoint at tick 2. Verify the original locally. Use a separate copy for the P1.2 negative test and upload only the original.
3. Stage both nonempty replays with the producer's binary. In each existing cross-verification job, run the native binary against **both** files from the opposite architecture. For the grace replay, force the embedded bundle with `LOCI_LOG=info ./loci2d --replay "$grace_file" --embedded-only --verify` and confirm its source in the log.
4. Require all four checks to pass (two files in each direction). Fail on a missing file, missing event or checkpoint, unexpected script source, or verification error. Identify the scenario and producer/consumer architectures in the job output. No historical Arena files are required.

### B. Local Historical Regression & Future Arena Round 3

- **Legacy reader check (P2.2).** With the archived `d07279e` and `2018988` binaries, verify the v1 control and assert exit 1 with the unsupported-version diagnostic for both v2 fixtures. Keep archived executables outside the repository.
- **Local Historical Audit:** Re-verify archived `v1` sample (`32` local Round 2 `.loci` files) with the new release binary using `LOCI_LOG=info "$binario" --replay "$arquivo" --embedded-only --verify` to confirm `v1` backward-compatibility parity (keeping `--scripts-dir /nonexistent` only for archived v1 readers prior to `--embedded-only`).
- **Future Arena Round 3:** Run with `v2`-capable `loci2d` binary (`chaos_3v3.py`, `sdk_headless_torture.py`, `soak_runner.py`), plus explicit grace-period entry + resume scenario and active-rebind-only control.

---

## 7. Review outcome and approval

The architectural review is complete. F-01 through F-04, F-06 and F-07 are covered by the five planned commits above. The join ID collision (F-05, [issue #77](https://github.com/Loci2D/loci2d/issues/77)) and the benchmark fixes ([issue #78](https://github.com/Loci2D/loci2d/issues/78)) remain separate work.

ADR-0024 and this plan were approved on `2026-12-21`. The approved storage contract uses `ReplayHeader.version = 2` with `StopMovement` as the first `EngineEvent`. Both the [English](../adr/en/0010-event-sourced-replay-format.md) and [Portuguese](../adr/pt/0010-formato-replay-event-sourcing.md) versions of ADR-0010 retain the v1 decision and include the dated reference to ADR-0024.
