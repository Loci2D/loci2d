# Phase 7 Draft Specification: Multi-Instance Room Manager & WAN Playtest Readiness

> **Status:** Draft — Proposed 7–10 Day Multi-Room MVP + WAN Readiness Plan  
> **Target Versions:** `loci2d v0.7.0-alpha` · `sdk-love2d v0.7.0-alpha` · `loci-arena`  
> **Prerequisite:** [Phase 6.5 Validation Report](../phase6.5-validation-report.md) (ADR-0015 pause lifted)  
> **Related Roadmap:** [roadmap.md](../roadmap.md#phase-7-multi-instance--room-management)

---

## 1. Objective & Strategic Context

During Phase 6.5, physical LAN playtesting with students (`loci-arena` 3v3) surfaced actionable UX/DX and engine improvements, while the automated `cpu_suite` (`5,000` 3v3 chaos runs, `400` SDK headless torture runs, `12 × 600s` soak segments) validated determinism (`5,412 / 5,412` bit-exact replays) and memory stability. However, raw `.loci` and CSV network logs were not captured during that LAN session, and students are now on school vacation.

Rather than pausing development for months waiting for in-person LAN availability, this specification coordinates **two complementary tracks** in a focused **7–10 day sprint**:

1. **Phase 7 Multi-Room MVP (`loci2d`):** Dynamic concurrent room instances on a single shared UDP port, with automatic per-match `.loci` replay and network telemetry recording enabled by default.
2. **WAN Playtest Readiness (`sdk-love2d` + `loci-arena`):** Latency/jitter compensation (`ack_sequence_id` input-replay reconciliation, adaptive interpolation buffer, and optional MTU-safe obstacle sync) so students can playtest `loci-arena` from home against a public VPS while automatically generating empirical `.loci` and WAN telemetry datasets.

Locking a **single unified `v0.7` wire contract** upfront prevents breaking `proto/game_packets.proto` twice across both tracks.

---

## 2. Unified `v0.7` Wire Contract (`proto/game_packets.proto`)

> **Governance Note:** When implementation begins, formalize these wire changes in **`ADR-0022`**.

1. **Shared-Port Room Demultiplexing (`GamePacket`):**
   - Add `uint64 room_id = 4;` (or `string room_code` / numeric ID mapped by `RoomManager`) on `GamePacket` so all active rooms share a single UDP port (VPS firewall-friendly).
   - Default `room_id = 0` routes to the default/lobby room for backwards compatibility with single-room clients and CLI tools.
2. **Per-Session Input ACK (`ServerPacket`):**
   - Add `uint64 ack_sequence_id = 4;` (last processed client `GamePacket.sequence_id` for the recipient session) on `ServerPacket` (outbound envelope, keeping `WorldState` shared-encoded per tick).
   - Enables `sdk-love2d` to replay only unacknowledged local `MoveIntent`s after reconciling against an authoritative `WorldState` snapshot, eliminating rubber-banding under 40–120 ms WAN RTT.
3. **MTU-Safe Static Obstacle Sync (`WorldState`):**
   - Keep live 3v3 `WorldState` datagrams comfortably under safe Internet UDP MTU (`~1,200 bytes`) by adding `uint32 obstacles_version = 9;` and sending `StaticObstacleState` entries only on join/reconnect or when obstacles change, instead of repeating static map geometry at 30 Hz.

---

## 3. Execution Blocks (7–10 Day Sprint)

### Block 1 — Days 1–3: `loci2d` Phase 7 Multi-Room MVP
- **`RoomManager` & Concurrent Instances:**
  - Allocate, configure (map, script, tick rate, max players), run, and tear down/recycle isolated `Instance` rooms concurrently across worker threads.
  - Route incoming UDP `GamePacket`s by `room_id` (and session/address mapping).
- **Mandatory Empirical Telemetry Capture:**
  - Enable automatic per-room `.loci` replay recording (saved on match end or room teardown) and structured per-session RTT/packet-loss/tick-jitter summaries so future playtests never lose telemetry.
- **Minimal VPS Edge Guardrails (early subset of Phase 8):**
  - Basic per-IP UDP packet rate-limiting, malformed-packet drop counters, and hard caps on max concurrent rooms and max sessions per room.

### Block 2 — Days 4–7: `sdk-love2d` WAN Netcode over `v0.7`
- **ACK-Driven Input Reconciliation:**
  - Buffer timestamped/sequenced local movement inputs (`pending_inputs`), prune inputs `<= ack_sequence_id` on snapshot arrival, and re-simulate remaining inputs in `netcode/reconciler.lua`.
- **Jitter-Adaptive Interpolation & WAN Timeouts:**
  - Scale `interpolation_delay` dynamically from measured jitter (e.g., `66–120 ms` range) and tune `prediction_timeout` / `connection_timeout` defaults for residential Wi-Fi / 4G connections.
- **Action Reliability & Client Telemetry:**
  - Evaluate lightweight deduplicated retry for `ActionIntent` (fast-follow if needed) and ensure `network_stats` CSV export is enabled cleanly during playtest sessions.

### Block 3 — Days 8–10: `loci-arena` Integration, WAN QA & VPS Playtest
- **Client Room Selection & VPS Endpoint:**
  - Add a simple room selector (room ID / preset rooms) and configurable VPS host/port in `loci-arena`.
- **Automated WAN QA & External Review:**
  - Run `loci-arena`'s `cpu_suite` under a realistic WAN profile (`80–120 ms` RTT, jitter, packet loss/reorder) and submit changes for external review (GPT Astra 6.3).
- **Docker VPS Deployment:**
  - Deploy `loci2d` via Docker on a public VPS, run remote 3v3 playtests with students during vacation, and collect `.loci` replays + real WAN latency/jitter/loss logs.

---

## 4. Explicit Non-Goals for This Sprint

To protect the 7–10 day timeline, the following items remain deferred to later milestones:
- Server-side hitbox rollback / lag compensation (top-down 3v3 at 50–100 ms RTT is served well by client prediction + ACK reconciliation + adaptive interpolation).
- Complex binary delta compression for dynamic `EntityState` fields (solving `StaticObstacleState` repetition keeps 3v3 packets well below MTU).
- Full Phase 8 production hardening (external OAuth/JWT webhooks, Lua memory OOM sandboxing, Prometheus/Grafana stack).
