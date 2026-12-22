# ADR 0024: Deterministic Engine Events in Replays (`ReplayHeader.version = 2` and `StopMovement`)

## Status

Accepted (Phase 7 — `2026-12-21`)

Extends [ADR-0010](0010-event-sourced-replay-format.md) (which remains Accepted). Grounded in [ADR-0005](0005-cross-language-binary-serialization.md), [ADR-0007](0007-deterministic-simulation-and-fixed-point.md), [ADR-0008](0008-session-lifecycle-and-client-identity.md), [ADR-0011](0011-authoritative-spectator-replay-broadcasting.md), [ADR-0013](0013-server-authoritative-destination-steering-and-navigation.md), [ADR-0014](0014-embedded-lua-scripting-and-command-buffer.md), [ADR-0017](0017-match-lifecycle-and-deterministic-timers.md), and [ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md). Works in single-room mode and is designed to integrate cleanly before `RoomManager` (ADR-0023 context).

## Context

Under [ADR-0010](0010-event-sourced-replay-format.md), `.loci` replays record discrete client intents (`Join`, `Move`, `MoveToPos`, `Action`, `Disconnect`) stamped by `entity_id` per tick. While `sweep_timeouts_for_loop()` in `src/world/instance.rs` already emits a synthetic `DisconnectIntent` replay entry when a session expires (`grace_period_secs == 0` or grace period elapsed), entering a non-zero grace period (`grace_period_secs > 0`, default `30 s`) in `Instance::check_timeouts()` mutates canonical entity state **without** recording any replay entry:

1. `entity.velocity` is set to `DeterministicVector2::ZERO`.
2. `entity.navigation` (if `Some`) is cleared via `nav.clear()` (`src/world/physics/navigation.rs`).

The canonical hash includes both velocity and navigation (`src/replay/hash.rs`). If playback omits the stop, the entity can keep moving while its live counterpart has stopped. A later disconnect can remove the entity from both simulations before the next periodic checkpoint. In that case the hashes can agree again despite the earlier divergence.

### Relation to ADR-0010

- [ADR-0010](0010-event-sourced-replay-format.md) retains its original decision and historical `v1` Protobuf schema. Both language versions now link to this extension.
- Event sourcing, `random_seed` + initial script preservation, `entity_id` stamping, socket independence, sequential simulation, and canonical SHA-256 checkpoints remain unchanged.
- This ADR does **not** promise arbitrary cross-version compatibility across different physics rules, Lua scripts, or runtime versions.

## Decision

We adopt **Option C: Deterministic Internal Engine Events in Replay Order**, introducing `ReplayHeader.version = 2` with `EngineEvent` on `ReplayIntentEntry` and `StopMovement` as the first engine event.

### 1. Shared `StopMovement` Operation and Emission Rules

- **Single Shared Rust Helper (`apply_stop_movement`):** Both live `Instance::check_timeouts()` and replay `Instance::apply_replay_entry()` execute the exact same Rust operation on `entity_id`:
  - Sets `entity.velocity = DeterministicVector2::ZERO`.
  - If `entity.navigation` is `Some(ref mut nav)`, calls `nav.clear()`.
- **Exact Emission Condition:** During live `check_timeouts()`, when an active session transitions into `SessionState::GracePeriod` (`grace_period_secs > 0`), `StopMovement` is emitted **only if** the entity exists and actually has non-zero canonical movement state (`entity.velocity != DeterministicVector2::ZERO` or `entity.navigation.as_ref().is_some_and(|n| n.target.is_some() || !n.waypoints.is_empty() || n.current_waypoint_index != 0)`).
  - Emitted **at most once** per applicable transition, on the exact tick the transition occurred — **even on ticks with zero client inputs**.
  - Stationary entities, active `SocketAddr` rebinds, same-address rejoins without epoch change, and timeouts with `grace_period_secs == 0` (which already emit `Disconnect`) must **not** emit `StopMovement`.
- **Preserved State & Side-Effect Boundaries:**
  - Preserves entity existence, `position`, `properties`, colliders, `active_timers`, and `globals`.
  - Preserves `next_entity_id` and `next_obstacle_id`. In `Instance::apply_replay_entry`, return immediately after the shared `apply_stop_movement` helper succeeds, before any client-intent ID bookkeeping (F-04).
  - Does **not** invoke Lua callbacks (`on_move_intent`, `on_nav_intent`, `on_player_leave`).
  - Does **not** freeze future ticks ([ADR-0017](0017-match-lifecycle-and-deterministic-timers.md)) and does **not** restore prior velocity on `session_token` resume.
  - Eventual grace expiration continues firing `Disconnect` and `on_player_leave` once, identically to today.

### 2. Authoritative Tick Order & Replay Playback

On every live tick in `GameLoop::start` (`src/game_loop/tick.rs`):
1. Apply inbound client intents in the exact order processed (preserving Lua-rejected intents that may have mutated VM state, per PR #63).
2. Run `sweep_timeouts_for_loop()`, emitting `StopMovement` and/or `Disconnect` replay entries in the exact deterministic order they were applied (including when multiple entities enter grace and others expire on the same tick).
3. Run `instance.tick_without_timeouts(tick_count)` (`src/world/simulation.rs`).
4. **Commit-after-success (aligned with PR #75):** Record `tick_entries` into `ReplayRecorder` and advance `completed_tick` **only after** `tick_without_timeouts` succeeds; fatal script errors abort without certifying a half-mutated tick.

During replay playback (`ReplayPlayer` for `--verify`, `--export-csv`, and `--broadcast`):
- Consume each tick's entries in exact recorded order (preserving repeated legacy `ReplayTickFrame`s on the same `tick`).
- Advance world state via `instance.tick_without_timeouts(tick)`, **never** re-evaluating wall clock, `ClientSession` inactivity, or match timeouts.
- Live spectator inactivity sweeps in `ReplayPlayer::broadcast_live` remain completely independent of simulation playback.

#### One monotonic instant per live timeout sweep (F-03, option B)

After processing the tick's inputs, each room samples the monotonic clock once at the start of its timeout sweep. Use that same instant for all inactivity checks, for every new `entered_at` and for all grace expiration checks. A deadline is reached when elapsed time equals or exceeds its configured duration.

A session entering positive grace cannot expire **by elapsed time** in the same sweep. Other sessions may expire during that sweep. Preserve immediate disconnect for zero grace and independent cleanup when the entity no longer exists.

Session deadlines still use elapsed time. Only the resulting operations and their application order enter the replay. The sampled instant stays outside the file and the canonical hash.

#### Script validation before playback (F-01, option C)

Apply the script version rule in ADR-0010 §2 to verification, CSV export and spectator broadcast, including their Rust APIs, for v1 and v2. Before tick 0, check both the recording and the execution source.

1. Whenever `header.script_payload` is nonempty, compute SHA-256 over its exact stored bytes and require a match with `header.script_hash`, even when a local script or a prepared instance will be used. A matching local copy cannot excuse an inconsistent recording.
2. Independently check the selected script against the same hash using the recorder's byte representation. If a local source is selected, an error or mismatch must stop playback even if the embedded copy is valid. A legacy v1 recording with only a script hash can run with a matching local script or prepared instance. If a script is required and unavailable, fail. An empty hash is valid only when both the embedded payload and the execution script are absent.
3. Validate the bytes before loading Lua in a player-managed instance. Execute only the selected source and run `on_init` once per instance. For a caller-prepared instance, require `instance.script_hash == header.script_hash` even when either value is empty. Preserve its configuration and never initialize it a second time.

Report missing scripts, mismatches and Lua initialization failures explicitly. The CLI exits with code 1 before emitting replay output. These checks establish consistency with the recorded header. They do not authenticate the author of the file.

**Local auto-discovery containment and `--embedded-only` (R-01).** During automatic local lookup (`LocalDirOrEmbedded`), `header.map_name` is treated strictly as a relative logical identifier contained under the configured scripts root (`dir`). Simple and nested relative names are accepted; empty strings, `.`, drive/root prefixes, absolute paths, `..` traversal components, and symlinks resolving outside the root (verified by canonical path components) are ineligible for auto-discovery without rejecting the replay metadata in `from_bytes`. Absence of an eligible local candidate falls back to the embedded payload (when present), while access errors (such as `PermissionDenied`) on the root or an eligible local entry fail explicitly without fallback. The CLI exposes `--embedded-only` to select `ReplayScriptSelection::Embedded` directly for `--verify`, `--export-csv`, and `--broadcast` (in v1 and v2): it ignores `SCRIPT_PATH` and `SCRIPTS_DIR` (including values from `.env`), requires `--replay`, rejects CLI conflicts with `--script-path` or `--scripts-dir` in any order before playback or creating outputs, and rejects legacy v1 replays that contain only `script_hash` with an empty payload.

#### Replay execution failures

All three consumers must stop at the first fatal error while applying an entry or advancing the simulation. Return an execution error with the tick and, for entry failures, the entry index and entity ID. The CLI must exit with code 1 even if the canonical hash would match. Never report success. Omit the failed tick from CSV output and spectator snapshots.

A gameplay rejection (`Rejected`) remains part of the recorded execution. Run its callback once, preserve the resulting VM effects and continue. Keep execution failures distinct from invalid files, missing checkpoints and canonical hash mismatches (`DesyncReport`).

#### Separate recording and playback errors (F-02, option C)

Expose two public error types through `loci2d::replay`. `ReplayRecordError` distinguishes invalid entries, encoding failures and capture I/O errors so the authoritative loop can report a failed recording. `ReplayError` distinguishes input and output failures, decoding and format errors, unavailable verification, script failures, simulation failures and canonical state divergence. Preserve the underlying cause and relevant tick and entry context.

Reserve `DesyncReport` and the CLI marker `Desync Tick:` exclusively for a mismatch between a recorded checkpoint and the computed canonical state. A replay without checkpoints remains playable and exportable if otherwise valid. Verification must fail with `no checkpoints`. Each failed playback command exits with code 1.

This decision changes the pre-1.0 Rust API. It requires no new dependencies or changes to the wire protocol or replay format.

### 3. Discarded Alternatives

| Alternative | Why Rejected |
|---|---|
| **Synthetic neutral `MoveIntent(0, 0)` via Lua** | Invokes `on_move_intent` (which Lua may reject or use for custom side effects/abilities), does not clear `NavigationComponent` without Lua cooperation, and conflates player input with internal engine lifecycle. |
| **Inactivity inference from replay ticks** | Wall-clock `CLIENT_TIMEOUT_SECS` cannot be reconstructed deterministically from ticks alone, especially because non-canonical keepalives (`PingIntent`, `ObstacleSyncRequest`) refresh `last_seen` without generating replay entries ([ADR-0022](0022-v07-unified-protocol-multi-room-and-wan-sync.md)). |
| **Raw canonical state patches** | Violates [ADR-0010](0010-event-sourced-replay-format.md) event sourcing, inflates `.loci` size, and masks simulation bugs instead of executing the authoritative operation. |
| **Changing the live grace-period stop rule** | Letting timed-out WAN players keep coasting during a 30 s grace period hurts live gameplay fairness. |

### 4. Non-Canonical Exclusion & Wire Independence

- `StopMovement` carries **zero** `session_token`, `access_token`, `SocketAddr`, `session_epoch`, `client_rtt_us`, heartbeat timestamps, or wall-clock instants.
- `compute_canonical_state_hash` (`src/replay/hash.rs`) is **unchanged**.
- `proto/game_packets.proto`, `v0.7` wire `SCHEMA_VERSION = 1`, and client SDKs (`sdk-love2d`, etc.) are **untouched**.

### 5. Storage Contract (`proto/replay.proto`, `ReplayHeader.version = 2`)

New recordings emit `ReplayHeader.version = 2`. Existing `magic = "LOCI_REPLAY"` and all existing field numbers remain unchanged. `ReplayTickFrame.entries = 2` remains a single ordered list, keeping `ClientIntent intent = 3` and adding `EngineEvent engine_event = 4` on `ReplayIntentEntry` (no gratuitous struct/field renames in Prost-generated Rust types):

```protobuf
message StopMovementEvent {}

message EngineEvent {
  oneof event {
    StopMovementEvent stop_movement = 1;
  }
}

message ReplayIntentEntry {
  uint64 entity_id = 1;
  string player_name = 2;
  ClientIntent intent = 3;
  EngineEvent engine_event = 4; // Added in ReplayHeader.version = 2
}
```

**Player name on `StopMovement` (F-07).** The writer sets `player_name` to `String::new()` so Proto3 omits the field. The reader identifies the target by `entity_id` alone and ignores any supplied name on this event. Existing `Disconnect` behavior stays unchanged.

**Prost API Impact:** Adding `engine_event = 4` generates `pub engine_event: Option<EngineEvent>` on `ReplayIntentEntry`. Existing Rust tests and helpers constructing `ReplayIntentEntry` literals simply add `engine_event: None` (or use a shared constructor helper).

### 6. Reader Validation, Unknown-Field Limits, and Version Policy

#### Validation order and entry diagnostics (F-04)

`ReplayPlayer::from_bytes` (also used by `load_from_file`) decodes with Prost (`ReplayError::Decode`), checks the header, magic and version, then validates the structure of every entry in the file. Header and entry violations are `ReplayError::Format`. Only after this pass may verification reject an empty checkpoint list (`Unverifiable`, PR #75). Both the CLI and Rust APIs perform that check before script preparation or validation (F-01). Playback and CSV skip the checkpoint requirement.

For each logical tick, concatenate its frames in file order, even if separated by other ticks. Preserve the order within each frame. `entry_index` starts at zero for each distinct tick and continues across its frames. Use this index for recording, loading and application errors. Apply the combined entries once in that order, then advance the simulation once for the tick.

- **Supported Versions:** Readers accept `ReplayHeader.version == 1 || ReplayHeader.version == 2` and explicitly reject `0` or `>= 3` as an unsupported replay format version.
- **Per-Entry Validation (No Silent Skipping):** Every `ReplayIntentEntry` is validated with `(tick, entry_index, entity_id)` diagnostics:
  - In `version == 1`: `engine_event.is_some()` is rejected (invalid `v1` payload).
  - In `version == 1` and `version == 2`: an entry must have **exact exclusivity** between `intent` and `engine_event` (having both `Some` or both `None` is rejected).
  - `ClientIntent { intent: None }` and `EngineEvent { event: None }` are rejected.
- **At application time only**, check that the `StopMovement` target exists after all preceding entries for that tick. An earlier entry may have created or removed it. A missing target is `ReplayError::Format` with the same `(tick, entry_index, entity_id)` context.
- **Prost Unknown-Field Caveat & Version Bump Rule:** Because `prost` discards unknown Protobuf wire tags during `decode()`, a `v2` reader cannot promise to detect arbitrary future field tags encoded under `version = 2`. Therefore, **any future mandatory engine event or replay semantics that older readers must not skip MUST increment `ReplayHeader.version` (`>= 3`)**.
- **No Silent Downgrade / Speculative Repair:** `ReplayRecorder` never silently downgrades to `v1`, never auto-converts `v1` files to `v2`, and never speculatively injects `StopMovement` into `v1` recordings.

### 7. Checkpoints, Verification, and PR #75 Semantics

Consistent with PR #75 (`fix/replay-checkpoints-v07-determinism`):
- Normal shutdown (`stop` / `SIGINT` / `MatchState::Ended`) records a terminal checkpoint on the last completed tick (`completed_tick`) without duplicating an existing periodic checkpoint and without certifying partially mutated state after a fatal Lua error.
- **Reading vs. Verification:** `ReplayPlayer::from_bytes` / `load_from_file` may load a 0-checkpoint `.loci` file for playback or CSV export, whereas `--verify` (`verify_determinism_with_instance`) **must fail explicitly** (exit code `1`) when `checkpoints.is_empty()`.
- **Audit scope.** For both v1 and v2, verification compares canonical state only at recorded checkpoints. The final hash printed by the CLI alone does not establish terminal coverage.

#### Grace-entry checkpoints (P1.2)

**Production (option B).** When recording v2, request a checkpoint whenever entering grace actually changes velocity or navigation under §1. Derive the request from the live mutation independently of whether the recorder receives a `StopMovement` entry. A stationary entity with clear navigation, an active rebind or a zero-grace timeout adds no checkpoint.

After simulation succeeds, record the canonical end-of-tick state once for the entire room, even with multiple transitions or no client inputs. A periodic or terminal checkpoint on that tick also satisfies the request. Discard pending requests on failure. Keep the periodic schedule and disk autosave cadence unchanged. Use the existing `ReplayCheckpoint` and hash algorithm.

This detects a missing stop if the canonical states differ at the end of the transition tick. Changes that cancel out within that tick or between later checkpoints can escape detection.

**Controlled tests (option A).** Compare live and replay hashes after every completed tick in memory, independently of the recording schedule. Remove only the stop from a test replay, retain its transition checkpoint and require a desync at that tick. Include a control where expiration makes the terminal hashes agree again.

## Consequences

**Positive:**
- **Grace-Period Replay Determinism:** Moving/navigating entities entering grace period produce bit-identical state hashes in live play and `.loci` playback.
- **Clean Event Sourcing:** Preserves ADR-0010, ADR-0014, and ADR-0022 without polluting Lua callbacks, network packets, or canonical hashes.
- **Safe Format Evolution:** `v1` remains readable for historical audits while `v2` introduces typed, strictly validated engine events.

**Negative:**
- **Two-Step Rollout with External Consumers:** Consumers like `loci-arena` using one `loci2d` binary for `--record` and `--verify` must update to a `v2`-capable binary (while keeping an archived `v0.6.5-rev.8`/`d07279e` binary if strict `v1`-only auditing is needed).
- **Prost Literal Updates:** Existing Rust tests constructing `ReplayIntentEntry` directly must populate `engine_event: None`.

## Implementation

The [implementation plan](../../roadmap-specs/phase7-replay-engine-events-plan.md) was approved with this ADR on `2026-12-21`. Start the five implementation commits from `develop` after the documentation merges. [PR #75](https://github.com/Loci2D/loci2d/pull/75) merged into `develop` at `c7085c9`. Preserve its terminal checkpoints and record inputs only after successful simulation.

[Issue #76](https://github.com/Loci2D/loci2d/issues/76) tracks the independent debug overflow observed in 11 of 32 historical Round 2 replays at `src/world/physics/collision.rs:292/316`. Physics remains outside this change.
