# Demand Spec: [Protocol / DX] Officialize and Document Level 1 Full Snapshot Mode for Custom Clients

**Issue:** [`Loci2D/loci2d#103`](https://github.com/Loci2D/loci2d/issues/103)  
**Trello Card:** [`#183`](https://trello.com/c/qBvBEI7c)  
**Companion SDK Issue:** [`Loci2D/sdk-love2d#51`](https://github.com/Loci2D/sdk-love2d/issues/51)  
**Status:** Proposed  
**Reference ADRs:** [ADR-0005](../adr/en/0005-cross-language-binary-serialization.md) · [ADR-0008](../adr/en/0008-session-lifecycle-and-client-identity.md) · [ADR-0016](../adr/en/0016-data-driven-entity-properties-and-engine-agnosticism.md) · [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) · [ADR-0023](../adr/en/0023-shared-port-demux-bounded-queues-and-room-manager.md)

---

## 1. Overview & Motivation

In `loci2d` `v0.7.x`, the server **already supports** full authoritative snapshot broadcasting (`JoinIntent.client_capabilities = 0`) side by side with delta/WAN synchronization (`CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE`), negotiated **per session**.

However, `client_capabilities = 0` is currently described as "legacy `v0.6` compatibility" in [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md) and source comments, and there is no standalone guide for indie developers or custom-engine integrations connecting directly over UDP/Protobuf without an official SDK.

For rapid prototyping, LAN playtests, headless bots, and third-party engines (Godot, Unity, Raylib, Python, Go, etc.), implementing a single-datagram full `WorldState` reader is dramatically simpler than implementing delta property merging, fragment reassembly, and chunked obstacle sync up front.

This demand officializes the **3-level progressive synchronization ladder** on top of the existing `v0.7` wire contract — with **zero breaking protocol changes** and **zero changes to `.loci` replay files**.

---

## 2. The 3-Level Progressive Sync Ladder

| Level | `JoinIntent.client_capabilities` | Client Responsibilities | Best For |
| :--- | :---: | :--- | :--- |
| **Level 1 · Full Snapshot** | `0` *(Proto3 default)* | `Join` + `Move`/`Action`/`Ping` + read full `WorldState` (single unfragmented datagram) | Prototyping, LAN, bots, custom engines |
| **Level 2 · Versioned Obstacles** | `1` (`CAP_VERSIONED_OBSTACLES`) | Level 1 + `ObstacleSyncChunk` assembly & `ObstacleSyncRequest` repair | Maps with large or dynamic static geometry |
| **Level 3 · Full WAN** | `3` (`CAP_VERSIONED_OBSTACLES \| CAP_DELTA_STATE`) | Level 2 + delta merge + `WorldStateFragment` reassembly + `ack_snapshot_tick` / `request_keyframe` | Production WAN play (default in `sdk-love2d`) |

### Guarantees preserved in Level 1 (`client_capabilities = 0`)
A modern `v0.7` client connecting with `client_capabilities = 0` does **not** lose session safety or authoritative identity:
- `ServerResponse.entity_id` identifies the local player unambiguously.
- `room_id` and `session_epoch` isolate rooms and epochs when echoed back on outbound packets.
- `ServerPacket.ack_movement_sequence_id` confirms processed `MoveIntent` / `MoveToPositionIntent` sequences.
- `PingIntent` → `Pong` provides explicit transport RTT measurement.
- `GameLoop` caches encoded `WorldState` variants by `(include_obstacles, baseline_tick)`, so when all clients in a room use Level 1, the server encodes **a single full snapshot per tick**.

### Trade-off (MTU / WAN caveat)
Because Level 1 sends all entities, properties, globals, and static obstacles in a single unfragmented datagram, large worlds or property-heavy games can exceed typical UDP MTU (`~1,200 B`) and suffer IP fragmentation or packet drops over WAN/mobile networks. The documentation must state this clearly and position Level 3 as the upgrade path for WAN production.

---

## 3. File-by-File Manifest & Rationale

| File | Action | Rationale |
| :--- | :--- | :--- |
| `proto/game_packets.proto` | **Edit (comments only)** | Clarify that `client_capabilities = 0` is a first-class Level 1 Full Snapshot mode (default Proto3 value) alongside bits `0` and `1`. |
| `src/world/instance.rs` | **Edit (doc comments + test)** | Update `create_snapshot` doc comment from "legacy `v0.6` format" to Level 1 Full Snapshot mode; add a coexistence test verifying a `v0.7` Level 1 client (`mask = 0`, `seen_nonzero_epoch = true`, `entity_id`, `ack_movement_sequence_id`) and a Level 3 WAN client (`mask = 3`) in the same room receive the right variants simultaneously. |
| `docs/guides/custom-client-protocol.md` & `docs/guides/custom-client-protocol.pt-BR.md` | **Create** | Bilingual step-by-step guide for custom UDP/Protobuf clients starting at Level 1 and progressively upgrading to Levels 2 and 3. |
| `README.md` & `README.pt-BR.md` | **Edit** | Link to the new custom-client protocol guide under onboarding / protocol documentation. |
| `docs/guides/quickstart.md` & `docs/guides/quickstart.pt-BR.md` | **Edit** | Add a short cross-link to the custom-client protocol guide for developers integrating their own client/engine. |
| `docs/adr/en/0022-*.md` & `docs/adr/pt/0022-*.md` | **Edit** | Add a short bilingual amendment officializing `client_capabilities = 0` as the supported Level 1 Full Snapshot mode (not merely legacy `v0.6` compatibility). |

---

## 4. Custom Client Guide Scope (`docs/guides/custom-client-protocol*.md`)

Both English (`custom-client-protocol.md`) and Portuguese (`custom-client-protocol.pt-BR.md`) guides must cover:
1. **The 3-level progressive sync table** (Section 2 above).
2. **Minimal Level 1 client flow (step by step):**
   - Generate Protobuf bindings from `proto/game_packets.proto` and send `GamePacket { sequence_id, timestamp, intent: JoinIntent { player_name, schema_version: 1, client_capabilities: 0 } }`.
   - Store `room_id`, `session_epoch`, `entity_id`, and opaque `session_token` from `ServerResponse`.
   - Echo `room_id` and `session_epoch` on subsequent `GamePacket` sends (`MoveIntent`, `MoveToPositionIntent`, `ActionIntent`, `PingIntent`, `DisconnectIntent`).
   - Use strictly increasing non-zero `sequence_id` for movement intents; convert `I16F16` coordinates (`bits / 65536.0`).
   - Render directly from incoming `ServerPacket.world_state` (with all entities, properties, globals, and obstacles included).
3. **Reconnect & Resume basics:** passing `session_token` on `JoinIntent` (and noting epoch reset vs same-address rejoin).
4. **MTU / WAN caveat** explaining when to move beyond Level 1.
5. **Progressive upgrade path:** what to add for Level 2 (`CAP_VERSIONED_OBSTACLES`) and Level 3 (`CAP_DELTA_STATE`).
6. **Pointer to official SDKs** (`Loci2D/sdk-love2d`) for teams that want zero-netcode integration with `sync_mode = "full" | "wan"`.

---

## 5. Acceptance & Verification Plan

1. `cargo test` passes, including the new test proving Level 1 (`client_capabilities = 0`) and Level 3 (`client_capabilities = 3`) clients coexist cleanly in the same `Instance` (full snapshot with obstacles vs compact delta without obstacles, both preserving `room_id`, `session_epoch`, `entity_id`, and `ack_movement_sequence_id`).
2. `proto/game_packets.proto` has comment-only changes (zero wire-format changes).
3. Zero changes to canonical hashes or `.loci` replay recording/verification.
4. Bilingual guides (`custom-client-protocol*.md`), ADR 0022 amendments, READMEs, and Quickstarts are consistent and all relative links resolve.

---

## 6. Non-Goals

- Adding a server CLI flag such as `--sync-mode full` to override client capabilities globally. Per-session negotiation keeps mixed rooms possible (e.g., a simple Level 1 bot alongside Level 3 WAN players on the same EC2 instance).
- Removing, deprecating, or altering Level 3 (`CAP_DELTA_STATE`) behavior.
