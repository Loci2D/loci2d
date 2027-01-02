# Custom Client Protocol Guide (UDP + Protobuf)

> 🌐 *Leia em [Português (Brasil)](custom-client-protocol.pt-BR.md)*
>
> 🔗 *Schema:* [`proto/game_packets.proto`](../../proto/game_packets.proto) · *Official Love2D SDK:* [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d)

If you are building a game or bot in another engine/language (Godot, Unity, Raylib, Python, Go, C++, etc.) without an official SDK, you do **not** need to implement delta merging, fragment reassembly, or chunked obstacle sync on day one.

`loci2d` uses **per-session capability negotiation** (`JoinIntent.client_capabilities`), giving you a **3-level progressive synchronization ladder**. Level 1 clients and Level 3 clients can even coexist in the **same room**.

---

## The 3-Level Progressive Sync Ladder

| Level | `JoinIntent.client_capabilities` | What You Need to Implement | Best For |
| :--- | :---: | :--- | :--- |
| **Level 1 · Full Snapshot** | `0` *(Proto3 default)* | `Join` + `Move`/`Action`/`Ping` + read full `WorldState` (single datagram) | Prototyping, LAN, bots, custom engines |
| **Level 2 · Versioned Obstacles** | `1` (`CAP_VERSIONED_OBSTACLES`) | Level 1 + `ObstacleSyncChunk` assembly & `ObstacleSyncRequest` repair | Maps with many or dynamic static obstacles |
| **Level 3 · Full WAN** | `3` (`CAP_VERSIONED_OBSTACLES \| CAP_DELTA_STATE`) | Level 2 + delta property merging + `WorldStateFragment` reassembly + `ack_snapshot_tick` / `request_keyframe` | Production WAN / mobile play |

---

## Step-by-Step: Minimal Level 1 Client (`client_capabilities = 0`)

### 1. Generate Protobuf bindings
Compile [`proto/game_packets.proto`](../../proto/game_packets.proto) with `protoc` (or your engine's Proto3 generator) into your target language.

### 2. Send `JoinIntent`
Send a `GamePacket` over UDP to the server (default `127.0.0.1:8080`):

```text
GamePacket {
  sequence_id: 1,                  // strictly increasing, non-zero
  timestamp: <unix_ms>,
  room_id: 0,                      // 0 = default/lobby room
  session_epoch: 0,                // 0 before join
  intent: JoinIntent {
    player_name: "Alice",
    schema_version: 1,
    client_capabilities: 0,        // Level 1: Full Snapshot (Proto3 default)
    // access_token: "<invite>",   // only if the room requires an invite token
  }
}
```

### 3. Store the session scope from `ServerResponse`
On success (`status == "joined"` or `"resumed"`), store:
- `room_id` (resolved room ID)
- `session_epoch` (non-zero connection epoch)
- `entity_id` (your authoritative player entity ID — do **not** match by name)
- `session_token` (opaque credential for reconnect/resume; never log it)

### 4. Echo scope on gameplay intents
On every subsequent `GamePacket` (`MoveIntent`, `MoveToPositionIntent`, `ActionIntent`, `PingIntent`, `DisconnectIntent`):
- Set `room_id` and `session_epoch` to the values received from `ServerResponse`.
- Increment `sequence_id` strictly (`1, 2, 3, ...`). The server drops stale or duplicate `MoveIntent` / `MoveToPositionIntent` packets with `sequence_id <= last_movement_sequence_id`.
- Convert coordinates/velocities using `I16F16` fixed-point scaling:
  - `float_value = bits / 65536.0`
  - `bits = round(float_value * 65536.0)`

### 5. Render directly from `ServerPacket.world_state`
At Level 1, every tick sends a single unfragmented `ServerPacket { world_state }`:
- `is_delta` is `false` and `baseline_tick` is `0`.
- `entities`, `globals`, `actions`, and `obstacles` contain the **complete authoritative world state**.
- `ServerPacket.ack_movement_sequence_id` tells you the highest movement `sequence_id` the server has consumed.
- `PingIntent` returns a correlated `Pong` with `client_sequence_id`, `client_timestamp`, `server_tick`, and `server_hold_us` so you can measure transport RTT accurately.

### 6. Reconnect / Resume
To resume after a timeout or socket drop, send a new `JoinIntent` with the stored `session_token`.
- If the server returns `status == "resumed"`, update `room_id`, `session_epoch`, and `entity_id` from the response.
- Rebind/grace-period resumes assign a new `session_epoch` and reset movement sequence tracking on the server.

---

## MTU / WAN Caveat

Because Level 1 sends all entities, properties, globals, and static obstacles inside a **single unfragmented UDP datagram**, large maps or property-heavy games can exceed typical UDP MTU (`~1,200 B`). On LAN/loopback this works great for prototyping and bots; over public WAN or mobile networks, large datagrams risk IP fragmentation or packet loss.

---

## Upgrading to Level 2 & Level 3

When your prototype moves toward internet/WAN playtests:
1. **Level 2 (`client_capabilities = 1`):** Omitted `obstacles` move to bounded `<= 1,200 B` `ObstacleSyncChunk` messages indexed by `obstacles_version`. Request missing chunks or refreshes via `ObstacleSyncRequest`.
2. **Level 3 (`client_capabilities = 3`):** Keep a local entity/property/global cache, merge incoming `is_delta = true` updates against `baseline_tick`, reassemble `WorldStateFragment` atomically (`<= 1,200 B` per datagram, max 64 fragments), send `ack_snapshot_tick` periodically (`<= 150–200 ms`), and send `request_keyframe = true` if you lose your local baseline.

For full wire-level details, see [ADR-0022](../adr/en/0022-v07-unified-protocol-multi-room-and-wan-sync.md).

If you are using **LÖVE (Love2D)**, the official [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) SDK handles both modes out of the box via `sync_mode = "full" | "wan"` in `loci.connect_with(options)`.
