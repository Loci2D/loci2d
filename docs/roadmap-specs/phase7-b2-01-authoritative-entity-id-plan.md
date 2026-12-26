# Phase 7 · B2-01 — Authoritative local player identity

> **Status** — The ADR-0022 amendment and this plan were approved for implementation on `2026-12-25` in [PR #91](https://github.com/Loci2D/loci2d/pull/91). The review confirmed option C and its eight safeguards, incorporating [R-01](#r-01), [R-02](#r-02) and [R-03](#r-03). [PR #93](https://github.com/Loci2D/loci2d/pull/93) merged the server change and S1–S8 tests into `develop` for `v0.7.1`. K1–K8 remain SDK work.
>
> **Decision** — [ADR-0022 amendment](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md#b2-01) · [PT-BR](../adr/pt/0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md#b2-01) · [ADR-0009](../adr/en/0009-simplified-authentication-and-auto-join-strategy.md) · [Phase 7 spec](phase7-multi-room-and-wan-spec.md)
>
> **Baseline** — `docs/v0.7.1-b2-01-authoritative-entity-id` starts at `develop` `f8043e2`. Its tree matches [server v0.7.0](https://github.com/Loci2D/loci2d/releases/tag/v0.7.0) (`7d4eca9`). The client baseline is [SDK v0.6.9](https://github.com/Loci2D/sdk-love2d/tree/v0.6.9) (`9eac060`).

## 1. Failure and intended result

The current [SDK snapshot handler](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/loci/init.lua#L478-L485) picks the first entity matching the requested name. In a local UDP run, three clients joined one room in order. The server assigned distinct IDs, while the second client selected the first player's avatar.

| Client | Display name | Server assignment | SDK v0.6.9 selection |
|---|---|---:|---:|
| A | `player_A` | 1 | 1 |
| B | `player_A` | 2 | 1 |
| C | `player_B` | 3 | 3 |

These values describe one run. Tests must obtain the expected ID independently from the server session or controlled movement. Allocation order is never an oracle. The symptom affects local prediction, camera, HUD and callbacks. Movement authority still follows the server's session binding.

**Success condition.** Each client can identify its own player even when names collide, names change, deltas omit names, or delivery order changes. The server can ship the field independently. The strict SDK path becomes usable after both sides implement it.

## 2. Server change for v0.7.1

1. **Schema.** Append `uint64 entity_id = 6;` to [`ServerResponse`](../../proto/game_packets.proto#L172). Preserve fields 1–5, `ServerPacket.response = 3`, all other messages, `SCHEMA_VERSION = 1` and both capability bits. No new capability, duplicate envelope field, per-recipient snapshot or client-supplied entity selector. Regenerate Rust types through [build.rs](../../build.rs).
2. **Successful handshake.** In [`Instance::apply_inbound_packet_at`](../../src/world/instance.rs), populate the successful pending response from `res.entity_id()` after admission and successful intent handling. This is the existing [`JoinResult`](../../src/world/instance.rs#L53) for that request. Capture it when enqueuing. A later address lookup could observe a different session. Apply this rule even when `client_capabilities == 0`.
3. **Other responses.** In [the tick loop](../../src/game_loop/tick.rs), explicitly set zero on rejected intents, fatal simulation disconnects and oversized-state errors. Preserve existing rejection scoping, empty error tokens and silent drops. Never attach the current occupant's ID to a rejected request. Preserve the existing sender address, sequence, room, epoch and zero movement ACK on response envelopes.
4. **Rust consumers.** Audit all `ServerResponse` constructors, including [packet tests](../../src/network/packets.rs) and [CLI test fixtures](../../src/bin/client.rs). Use realistic positive IDs for modern successes and explicit zero for legacy or negative cases. Keep the CLI able to read legacy responses. Verify all targets compile. The added field is wire-compatible but Rust struct literals require an update.
5. **Isolation.** Keep the existing ID allocator, authentication, grace timers, room routing, Lua callbacks, input ordering and simulation unchanged. [Replay records](../../proto/replay.proto) already carry entity IDs for other purposes. The handshake response stays outside the event log and canonical hash. Preserve replay v1/v2 readers, recording format, fixtures and `benchmark.loci`. Do not synchronize the sibling SDK or update Arena in the server PR.

### Lifecycle contract

| Event | Successful status | Entity ID | Session epoch |
|---|---|---|---|
| Fresh join | `joined` | Newly allocated, positive | New |
| Active same-address rejoin, including a rename | `resumed` | Preserved | Preserved |
| Resume during grace | `resumed` | Preserved | New |
| Active rebind to an available address | `resumed` | Preserved | New |
| Expired session followed by successful fresh admission | `joined` | Newly allocated | New |
| Fresh join after room ID recycling | `joined` | May repeat numerically | New |

An expired token alone grants no admission. Existing invite, room capacity and address occupancy rules still apply. A failed admission returns zero identity when a response exists. A nonexistent room remains a silent drop. Room alias `0` is resolved on the server. Use the resolved room on subsequent traffic.

## 3. Client handoff for SDK Block 2

Carry these invariants into the proposed SDK ADR-0004 and its own implementation plan. Preserve the [SDK ADR-0003 callback guarantee](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/docs/adr/en/0003-uplink-intent-reliability-and-wifi-horizon-calibration.md). The following describes required behavior, leaving private data structures to the SDK.

1. **Classify before mutation.** Apply the [R-01 rules](#r-01) to each response. Only handshake success can establish a binding. The requirement to match a requested explicit room applies to success. An unbound rejection always carries zero room and epoch.
2. **Confirm once.** For `joined` or `resumed` require a nonempty opaque session token and validate identity under the selected compatibility policy. Check the lifecycle table against any retained session context. A fresh `joined` after expiry replaces the expired binding. Commit token and binding together.
3. **Materialize separately.** Before confirmation, discard snapshots and fragments for the pending connection. Recover via a full keyframe when necessary. After confirmation, accept only the correct room and epoch. Keep the confirmed ID pending until a complete state contains that ID as a `PLAYER`. Never expose partial fragments or borrow an old cached entity. While waiting, `get_my_entity()` returns `nil`. Bind before local prediction or reconciliation. Apply the [R-02 callback rules](#r-02) once the refreshed entity is queryable. A missing or despawned entity never permits reassignment by name.
4. **Reset deliberately.** Clear stale materialized state, pending fragments, ACK baselines and obsolete input history on a binding change. Same-address rejoin preserves the movement sequence and epoch while the snapshot baseline resets. Resume and rebind preserve the avatar but reset epoch-specific state. No session token parsing or derivation from name, packet order, movement ACK, or ID ordering.

<a id="r-01"></a>

### R-01 · Option B — Response handling by scope

Keep the current [admission checks](../../src/world/instance.rs#L785-L850) and [rejection encoding](../../src/game_loop/tick.rs#L607-L632). The only new wire field is `ServerResponse.entity_id`. Carry these rules into SDK ADR-0004.

1. **Validate before effects.** Check the peer, payload and equality of inner and outer `sequence_id`, `room_id` and `session_epoch`. Then validate the category. Until all checks pass, leave credentials, binding, pending attempts, watchdog, RTT samples and callbacks untouched. A response never supplies a Pong RTT sample.
2. **Separate silence from rejection.** A missing room, alias without a default or stale gameplay epoch receives no response. Let a pending operation reach its own deadline. A timeout cannot identify the reason. A real rejection must reach the caller without waiting for that deadline.
3. **Use protocol markers.** Recognize `joined`, `resumed`, the `rejected:` prefix and the existing session error categories (`error:` and `Disconnect:`). Never select a recovery policy by comparing human-readable reason strings. Discard unknown or contradictory combinations.
4. **Correlate the current request.** Register the initial send and each retry against the current connection, expected peer, requested room and a distinct sequence. Do not reuse sequences while earlier replies can arrive, including on the same socket. Only the current pending sequence can accept a success or an unbound rejection. Retire it exactly once. For modern success require nonzero room and epoch. Match an explicit room exactly, resolve alias `0` to the returned room and use the resolved ID for a reconnect to that room.
5. **Limit effects by scope.** For a modern `Unbound` rejection require `rejected:`, `0/0` in both room/epoch pairs, zero entity ID and an empty token. Report failure and close only the correlated attempt. Preserve any current session, player, token, epoch and activity time. B2-03 owns subsequent retry policy. A `SessionBound` rejection or asynchronous error instead requires the active nonzero room and epoch, zero entity ID and an empty token. Route it to the appropriate session handler. A tick matching a join sequence grants no authority over that attempt.
6. **Isolate legacy mode.** Select the compatibility policy before dispatch. Older session replies can lack room and epoch. Zero metadata alone must never switch modes, turn a success into a rejection or bypass a modern mismatch. In strict mode a correlated legacy success gives an explicit compatibility error without adopting credentials.
7. **Prove the distinction.** Run the [S4 and K4 cases](#s4-k4) separately. The server suite must demonstrate existing behavior without depending on an updated SDK.

<a id="r-02"></a>

### R-02 · Option B — Reconnection by attempt purpose

The [SDK response handler](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/loci/network/protocol.lua#L124-L138) can arm or fire a callback on `resumed` alone. The [server's same-address path](../../src/world/instance.rs#L1358-L1387) can return that status on a retry while the client is still joining for the first time. Keep the public SDK signatures and server protocol unchanged.

1. **Track one logical operation.** Distinguish `INITIAL`, `EXPLICIT_RESUME` and `AUTO_RECONNECT`. Preserve the purpose and original context across UDP retries. Give each send a distinct sequence and apply R-01 to the latest send only.
2. **Capture intent before reset.** Before [resetting SDK state](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/loci/init.lua#L182-L227), retain the target peer, requested or resolved room, original credential and any known binding for that credential. A direct `connect` with a session token follows the same rules as `resume` with a supplied or stored token, even after an application restart. Automatic recovery starts only after loss of a previously usable connection.
3. **Preserve SDK ADR-0003.** Require a validated success and a complete, freshly applied state for that binding. Inside `on_reconnected(entity_id)`, `get_my_entity()` must already expose the matching player with updated properties. A response, cached player, pre-confirmation state or incomplete assembly cannot trigger it.
4. **Consume before calling game code.** Mark the event delivered before invoking the callback. An error, reentrant call, duplicate reply, repeated snapshot or replayed fragment cannot deliver it twice. A superseded operation cannot fire later or mutate its successor.
5. **Separate connectivity from continuity.** Automatic recovery signals restored playability even after a fresh admission. Discard the old avatar, pending inputs, prediction, fragments and ACK baselines on replacement. Never transfer gameplay state on the strength of a callback or a reused numeric ID. Apply the lifecycle rules above for genuine continuity.
6. **Verify the requested session.** A standalone `resume` without a supplied or stored session token follows initial admission rules. For explicit continuity require a correlated `resumed` in the correct server and room context, the same opaque token as originally requested and a consistent entity ID if known. [Resume preserves the credential](../../src/world/instance.rs#L1218-L1355) while [fresh admission issues a new one](../../src/world/instance.rs#L1390-L1418). Compare before committing the response, without parsing or logging tokens. A changed epoch is valid on grace resume or rebind. A lost fresh `joined` followed by `resumed` with a different token cannot restore the original session. Apply fresh-state rules to an accepted replacement. B2-03 owns retry and readmission policy.
7. **Prove callback semantics.** Run the K3 cases below with controlled delivery and repeat the loss and recovery paths over UDP in K8. Assert counts per logical operation, the ID and refreshed properties inside each callback, and the absence of stale state on replacement.

#### K3 and K8 · Expected callbacks after materialization

| Operation | Delivery or result | Calls |
|---|---|---:|
| Initial admission, including tokenless `resume` | `joined`, or one or more lost responses followed by `resumed` | 0 |
| Explicit resume, including token-bearing `connect` | Confirmed continuity, including a stored token after restart | 1 |
| Explicit resume after expiry | Fresh `joined`, or its loss followed by `resumed` for the replacement | 0 |
| Automatic recovery | Same-address rejoin, grace resume or active rebind preserving the player | 1 |
| Automatic recovery after expiry | Accepted fresh admission, including loss of its first reply | 1 |
| Any operation | Rejection, superseded request, or no complete matching state yet | 0 |
| Eligible recovery | Early snapshot discarded, then a fragmented keyframe completed out of order | 1 |
| Already delivered | Duplicates, later snapshots, callback error or reentrancy | 0 additional |

<a id="r-03"></a>

### R-03 · Option B — Explicit SDK connection states

The [current transport](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/loci/network/transport.lua#L125-L165) uses player availability to select join retries, heartbeat and watchdog behavior. Model the following states internally in SDK ADR-0004. Keep the [operation purpose](#r-02) independent of these states. No new public API, readiness packet or server change is needed.

| State | Join retries | Session traffic and deadlines | Local gameplay |
|---|---|---|---|
| `DISCONNECTED` | None | No active session | Suspended |
| `JOIN_PENDING` | Current request only, under B2-03 | Handshake deadline | Suspended |
| `AWAITING_STATE` | None | Heartbeat, transport watchdog and synchronization deadline | Suspended |
| `READY` | None | Heartbeat and transport watchdog | Enabled |

1. **Separate confirmation from availability.** Start a new attempt in `JOIN_PENDING`. Scope the table to that connection. A pending replacement cannot disable an existing session or its watchdog. In `AWAITING_STATE` keep the confirmed ID private and return `nil` from `get_my_entity()`. Enter `READY` only after atomically applying a complete valid state with the right `PLAYER` under the selected identity policy. Enable local prediction, reconciliation and gameplay sends only when ready. Apply R-02 after publishing the refreshed player.
2. **Stop join retries on success.** On [R-01](#r-01) confirmation retire the pending sequence and retry timer, commit the binding and enter `AWAITING_STATE` together. A missing snapshot cannot trigger another join. Rejection or expiry ends the attempt without disturbing a retained session. With no remaining session or attempt, return to `DISCONNECTED`.
3. **Keep the session alive.** Start the watchdog and heartbeat at confirmation. Only validated, current-session traffic can refresh activity. With `CAP_DELTA_STATE`, send the current snapshot ACK even when idle at the ADR-0022 §4 cadence (150–200 ms, at most 200 ms between sends). Use zero until a valid tick can be acknowledged. Continue control traffic while gameplay is suspended.
4. **Bound synchronization separately.** Start a synchronization deadline on entry to `AWAITING_STATE`. Valid `Pong` traffic may sustain transport but cannot extend this deadline. Neither partial assemblies nor successive states missing the player may keep it open indefinitely. On transport loss or exhausted synchronization recovery, report the corresponding failure, retire the failed binding and its timers, and leave the wait. Return to `DISCONNECTED` unless a distinct recovery attempt is authorized. B2-03 defines durations, backoff and finite retry budgets. Preserve R-02 eligibility across recovery without inventing a prior usable connection.
5. **Recover via snapshots.** Acknowledge only the highest atomically applied tick for the current baseline. Keep at most two ticks under assembly, each limited to 64 fragments and 72,192 logical bytes. Never mix bindings or ticks. Discard a delta without a usable local baseline and send `request_keyframe = true`. Space and bound retries, stopping on recovery. [A zero ACK alone preserves an established server baseline](../../src/world/instance.rs#L542-L550). An incomplete first keyframe can be replaced by a later complete one.
6. **Handle disappearance.** If an applied state no longer contains the local player, transition from `READY` to `AWAITING_STATE`. Invalidate the local view, suspend gameplay including movement retransmissions and preserve the valid binding. Never adopt a namesake. A missing name in a delta is not a despawn. Restoring the same player alone cannot rearm an R-02 callback.
7. **Prevent temporal regression.** Track the last applied tick separately from the ACK baseline. Reject duplicate and older ticks, [including a late tick zero](https://github.com/Loci2D/sdk-love2d/blob/v0.6.9/loci/init.lua#L418-L421), before any state or availability change. Distinguish an unset tick from zero. Same-address rejoin in the same epoch retains the tick guard and movement sequence while clearing snapshot baselines and partial assemblies. A new binding or epoch starts its own tick history and rejects prior-session traffic.
8. **Verify transitions.** Run the [nine R-03 cases](#r-03-cases) with controlled time and delivery. Assert outbound joins, heartbeats, ACK values, keyframe requests, gameplay sends, player visibility and callback counts. Repeat the K8 paths over UDP with the packaged SDK.

### Compatibility policy

| Server | Reader | Expected result |
|---|---|---|
| `v0.7.1` | Existing SDK `v0.6.9` or `v0.7.0` decoder | Unknown field 6 ignored. Existing name ambiguity remains in the old SDK. |
| `v0.7.1` | New SDK | Valid authoritative ID wins in both modes, including with duplicate names. |
| `v0.7.0` or `v0.6.x` | New SDK, strict WAN | Fail explicitly on a correlated success lacking authoritative identity. No silent downgrade. |
| `v0.7.0` or `v0.6.x` | New SDK, explicit legacy mode | Only within the older server's supported routing and session semantics, allow an exact name match against a complete state with exactly one matching `PLAYER`. |

Treat omitted and zero IDs identically. Lua treats numeric zero as truthy. A positive ID missing from the state cannot trigger fallback. In legacy mode zero matches leave the player unbound, and multiple matches produce an explicit ambiguity error. Never infer ownership from a partial delta. A unique name is still a heuristic. Legacy servers without room and epoch metadata are limited to their legacy connection path. Never use that exception to accept a mismatched modern envelope.

## 4. Acceptance and traceability

All cases below are planned. **S** belongs to the server PR and **K** to the subsequent SDK PR. Server CI must run independently of sibling checkouts. Include the [R-03 synchronization cases](#r-03-cases) in K2, K3, K5 and K8. Record the exact revisions, test names, commands, results and failures for each applicable row.

| Safeguard | Server evidence | SDK evidence |
|---|---|---|
| 1 · Zero reserved | **S1** Round-trip successful responses with positive IDs, including a multi-byte varint. Decode omitted zero on each error path. Assert no ID or credentials leak on occupied-address, invalid invite, full-room and Lua rejection paths. | **K1** Missing and numeric zero both fail strict mode. A malformed success never replaces an active token. |
| 2 · Confirmation vs availability | **S2** Capture UDP responses for two players sharing a name plus a distinct control. Check assignments against sessions and move one client independently. Include a delta with no name. | **K2** Deliver snapshot before response, response before snapshot and a fragmented first keyframe in reverse order with a duplicate. Require correct local identity only after complete materialization. |
| 3 · Reconnection callback | **S3** Verify resume with a changed requested name retains the entity and token. Drop the first success and verify same-address retry returns `resumed` for the admitted session. Compare fresh credentials after expiry without logging them. | **K3** Check the [R-02 matrix](#r-02) and query the refreshed player inside the callback. |
| 4 · Correlation | **S4** Verify success, unbound rejection, session errors and silent drops against the [scope matrix](#s4-k4). | **K4** Exercise valid and invalid deliveries in the [same matrix](#s4-k4), including retries, timing and callback effects. |
| 5 · Lifecycle | **S5** Cover every lifecycle row, expired-token admission failure, explicit disconnect and same-socket room recycling. Preserve movement ACK reset rules. | **K5** Replay each transition with delayed old traffic and reused numeric IDs. No stale entity, prediction or fragment state crosses a changed binding. |
| 6 · Opaque credentials | **S6** Ensure invite and session token handling, redaction and replay stripping match the baseline. Only successful replies return the session token. | **K6** Vary synthetic token content and entity ordering independently. Verify no inference from either or from movement ACK. Inspect test logs and CSV for synthetic secrets. |
| 7 · Explicit legacy support | **S7** Decode extended `joined` and `resumed` with frozen old message shapes. Decode old bytes with the new schema. Check all old fields and zero default. | **K7** Exercise every compatibility row with both descriptor paths. Test zero, one and two matching players, a namesake non-player and a missing authoritative target. |
| 8 · Integration and determinism | **S8** Live UDP with both capability combinations (zero and both enabled), single-room and managed rooms. Preserve v1/v2 fixture bytes and canonical hashes for matched deterministic inputs. | **K8** Repeat the three-client reproduction with the packaged SDK against the published server. Verify distinct local avatars, independent movement and [R-02 callback counts](#r-02) under loss during initial admission, explicit resume and automatic recovery, including expiry. |

<a id="s4-k4"></a>

### S4 and K4 · R-01 acceptance cases

For every emitted response compare inner and outer metadata. Every negative client case must preserve the binding, credentials, pending attempt, watchdog, RTT and callback counts. For a valid unbound rejection only the matching attempt and its failure notification may change.

| Case | Server evidence (S4) | SDK evidence (K4) |
|---|---|---|
| Success | Explicit room and alias resolve to a real room. Both sequences echo the join. Both epochs match the assigned session. | Accept once. Ignore wrong peer, wrong sequence, wrong explicit room, inconsistent envelope, delayed prior success and duplicates. |
| Invalid invite or full explicit room | Both produce `rejected:` with the join sequence, `0/0`, entity zero and empty token. | Report each rejection once even when the requested room was nonzero. Vary reason text. Do not wait for timeout. |
| Rebind to occupied address | No occupant identity or token in the unbound rejection. Verify the original sessions still work. | Preserve the established session and its activity time. End only the attempted rebind. |
| Retry or no pending join | Capture a valid unbound rejection for request A. | Deliver A after retry B on the same socket, after B succeeds and with no pending join. Ignore it in each case. |
| Malformed rejection | Check all rejection paths keep entity zero and token empty. | Inject nonzero ID, nonempty token, mixed zero/nonzero scope and conflicting envelopes separately. Discard each. |
| Session traffic | A rejected bound intent echoes its session. Asynchronous server errors may use the tick as sequence. | Handle current-session errors independently. Discard old epochs and foreign rooms. A coincident tick must neither confirm nor cancel a pending join. |
| Silence | Observe no reply for an unknown room, unresolved alias or stale gameplay epoch. Include a valid control to establish UDP delivery. | Let an unanswered join time out without reporting a specific server rejection. Stale traffic cannot refresh activity. |
| Legacy | Use the frozen old message shapes from S7. | In strict mode reject correlated legacy success as incompatible and discard uncorrelated traffic. With legacy explicitly enabled, check K7 without weakening modern validation. |

<a id="r-03-cases"></a>

### K2, K3, K5 and K8 · R-03 acceptance cases

| Evidence | Scenario | Required observation |
|---|---|---|
| K2, K8 | Confirm the handshake, withhold snapshots past the old join retry interval with a longer test synchronization deadline | `AWAITING_STATE` maintains heartbeat and watchdog. No extra join, gameplay or player exposure. |
| K2 | Omit one fragment from the initial keyframe | No partial application, advancing ACK or callback. Enforce assembly limits under duplicate and interleaved fragments. |
| K5, K8 | Continue valid Pongs without a usable state | Transport stays alive while the synchronization deadline expires. Repeat with transport silence to distinguish the failures. |
| K2, K8 | Deliver deltas without a usable baseline | Discard them and observe bounded, spaced keyframe requests without advancing the ACK. |
| K2, K3, K8 | Deliver a later complete keyframe with the player | Enter `READY` atomically, resume gameplay and acknowledge the applied tick. Check R-02 eligibility and callback count. |
| K3, K5 | Remove the player, leave a namesake, then restore the original | Hide the player and suspend sends, retain the ID, then recover without another callback. Also verify that an omitted name alone leaves the player available. |
| K5 | Deliver tick 0 after tick 30, including after a same-epoch rejoin | No rollback or despawn. Accept a valid first tick 0 on a new binding with no previous tick. |
| K3, K5, K8 | Start another connection while waiting for state | Apply R-01 to superseded responses and discard obsolete fragments. Check R-02 for initial and recovery paths. An unbound rejection leaves any retained session intact. |
| K5, K8 | Exhaust recovery with persistent loss or a permanently missing player | Report bounded failure, stop expired timers and prevent an endless join loop. No spurious reconnection callback. |

### Evidence and release sequence

- Extend [protocol tests](../../tests/v07_protocol_sync_test.rs), [session resume tests](../../tests/session_resume_test.rs), [room integration tests](../../tests/room_manager_integration_test.rs) and the existing unit tests. Include negative controls that would catch a swapped player ID, a nonzero rejection ID and stale response acceptance in their respective suites. Keep legacy test bytes or test-only message definitions independent of the newly generated decoder.
- On the implementation branch repeat `cargo check --locked --all-targets`, `cargo test --locked --no-fail-fast`, `cargo clippy --locked --all-targets` and `git diff --check`. Compare protected files and deterministic replay outputs against the baseline. Require the [four CI jobs](../../.github/workflows/ci.yml) on the corrected revision, including E2E and grace verification across both architectures.
- Implement the server change separately from updated `develop`. After S1–S8 and CI pass, prepare the `v0.7.1` version bump and promotion to `main` through the existing [release workflow](../../.github/workflows/release.yml). Check the published tag and artifacts before pinning the strict SDK integration tests.
- In the SDK PR, synchronize from the published tag with [the schema sync tool](../../tools/sync_sdk_proto.sh). Require a regenerated `.pb` alongside the `.proto`. A successful copy without `protoc` is insufficient. In separate Lua processes, verify the actual text and binary descriptors expose `ServerResponse.entity_id` as field 6 of type `uint64`. Repeat K1–K8 before enabling strict WAN play. Arena integration, Round 3 and [host measurements](phase7-step2-room-manager-plan.md#b-target-host-empirical-measurements-mandatory-before-opening-playtest--non-blocking-for-implementation) remain later milestones.
