# loci2d

> **An authoritative, deterministic 2D multiplayer server in Rust — skip writing netcode with an official SDK, or integrate your own client and protocol stack freely.**
>
> *Read this in [Português (Brasil)](README.pt-BR.md)*
>
> **New here?** Follow the **[15-Minute Quickstart Tutorial](docs/guides/quickstart.md)** (supports zero-install **Docker** or local **Cargo**).

Ever shelved a co-op or PvP game idea because "the networking is too hard"? That's the problem loci2d is built to make optional. It's an authoritative, deterministic 2D multiplayer game server written in Rust that sits in front of any client engine — Godot, Love2D, Python, or your own C++/WASM client. Your engine handles rendering and feel; loci2d owns the simulation, synchronization, and fairness.

**Why loci2d?**
- **Bring your own engine.** loci2d speaks Protobuf over UDP, so it doesn't care whether your client is Godot, Love2D, Python, or something else — build the game feel in whatever tool you already know. *(Official SDKs: [Love2D Client SDK](https://github.com/Loci2D/sdk-love2d))*
- **Optional zero-netcode workflow — full freedom to customize.** Clients send *intentions* ("move this way", "use ability 1") while the server stays 100% authoritative. When using an official client SDK (such as [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d)), you don't need to write netcode — UDP sockets, Protobuf parsing, client-side prediction, and snapshot interpolation are handled for you. You are never locked in: because the protocol (`proto/game_packets.proto`) is open and documented, you can integrate, modify, or reuse the server with any engine, language, or custom netcode you prefer.
- **Game rules live in a sandboxed Lua script, not in the server.** The Rust core stays generic — health, teams, abilities, and win conditions are defined by you in Lua, without touching Rust or recompiling the server.
- **Deterministic by design.** Every match runs on fixed-point math, so the exact same match replays bit-for-bit on a different machine — enabling live spectating, verifiable replays, and tournament-grade trust in results.

**Who is this for?**
- Students building their first multiplayer game without learning networking first
- Game jam teams where each person wants to work in the engine they're fastest in
- Indie devs prototyping a multiplayer idea without months of infrastructure work

loci2d is engine-agnostic and flexible for any session-based 2D game — brawlers, arenas, co-op prototypes, party games.

Since `v0.7.0`, the server can host multiple rooms on one UDP port with `--multi-room`. Each room runs its own simulation, has a separate input queue and can record its own replay. Single-room mode remains the default.

Starting with `v0.7.1`, successful `joined` and `resumed` responses include the player's `ServerResponse.entity_id`. Clients can use this ID to identify their player in snapshots even when two players share a name. A missing or zero ID means the response supplies no player identity.

---

## How It Works

```mermaid
sequenceDiagram
    autonumber
    participant Client as Client (Godot / Love2D)
    participant Server as loci2d Server
    participant Others as Other Clients

    Client->>Server: Send Intent: "Move Left"
    Note over Server: Process Physics/Tick
    Server->>Client: Broadcast World State
    Server->>Others: Broadcast World State
```

1. **Client Sends Intent**: The client game engine (Godot, Love2D, etc.) does not modify game state directly. It sends an intent (e.g., *"Move direction X, Y"* or *"Cast ability 1"*).
2. **Server Processes Tick**: `loci2d` runs the authoritative game loop for that instance, validates physics/collisions, and updates entity states.
3. **Server Syncs State**: `loci2d` broadcasts the authoritative world state back to all connected clients for rendering.

---

## Architecture & Serialization

- **Protocol Definition (`proto/game_packets.proto`)**: Authoritative `.proto` schema defining envelopes (`GamePacket`, `ServerPacket`), outbound snapshots (`WorldState`, `EntityState`), responses (`ServerResponse`), and extensible client intents (`MoveIntent`, `MoveToPositionIntent`, `ActionIntent`, `PingIntent`, `JoinIntent`, `DisconnectIntent`).
- **Rust Code Generation**: Handled automatically at build time via `build.rs`, `prost-build`, and `protoc-bin-vendored` (no manual `protoc` installation required).
- **Documentation Index**: See [docs/README.md](docs/README.md) for user guides separated from engineering specs and roadmaps.
- **Architectural Decision Records**: See [ADR 0005: Cross-Language Binary Serialization](docs/adr/en/0005-cross-language-binary-serialization.md) and [ADR 0006: Two-Thread Network/Game-Loop Separation](docs/adr/en/0006-two-thread-network-gameloop-separation.md) for full design rationale.
- **Server Lua Scripting API**: See [docs/guides/lua-scripting-api.md](docs/guides/lua-scripting-api.md) for the authoritative `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*`, and lifecycle callback reference.
- **Custom Client Protocol (No SDK)**: See [docs/guides/custom-client-protocol.md](docs/guides/custom-client-protocol.md) for the 3-level progressive sync ladder starting with Level 1 Full Snapshot (`client_capabilities = 0`).
- **Project Roadmap**: See [docs/roadmap.md](docs/roadmap.md) for planned milestones and development stages.

---

## Prerequisites & Installation

When setting up the project on a **new machine**, ensure the following tools are installed:

### 1. Required Tools
- **C Compiler & Build Tools**: Required to compile C dependencies (e.g., Lua 5.4 via `mlua`).
- **Rust (Cargo)**: Version **1.85+** (loci2d uses the Rust 2024 edition).
- **LÖVE (Love2D)**: Required to run the primary client example (`examples/love2d`).

### 2. OS-Specific Installation Commands

#### Linux (Ubuntu / Debian / Pop!_OS)
```bash
# 1. Install C compiler, pkg-config, and Love2D
sudo apt update
sudo apt install -y build-essential pkg-config love

# 2. Install Rust via rustup (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3. Ensure Rust is up to date
rustup update stable
```

#### Linux (Arch Linux / Manjaro)
```bash
sudo pacman -S base-devel pkgconf love rustup
rustup default stable
```

#### Linux (Fedora / RHEL)
```bash
sudo dnf install -y gcc gcc-c++ make pkg-config love
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

#### macOS
```bash
# 1. Apple build tools
xcode-select --install

# 2. Install Love2D via Homebrew
brew install --cask love

# 3. Install Rust via rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

#### Windows
1. **Rust**: Download and run the installer from [rustup.rs](https://rustup.rs/) (select Visual Studio C++ Build Tools during setup).
2. **Love2D**: Download the installer from [love2d.org](https://love2d.org/) or install via terminal: `winget install LOVE.LOVE`. Ensure the `love` executable is in your PATH.

---

### Quick Environment Check
Run the verification script to check if your machine has all required dependencies:
```bash
./tools/setup_environment.sh
```

---

## How to Run the Project

The primary development workflow runs the **Rust server** alongside the **Love2D client**:

> **Prerequisite (Client SDK):** Before running `examples/love2d` or `./tools/run_dev.sh`, either extract `loci2d-sdk-love2d.zip` from [Loci2D/sdk-love2d Releases](https://github.com/Loci2D/sdk-love2d/releases) into `examples/love2d/` (which creates `examples/love2d/loci2d/` with pre-built `pb` binaries), or clone [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) next to this repository (`git clone https://github.com/Loci2D/sdk-love2d.git ../sdk-love2d` — see [examples/love2d/README.md](examples/love2d/README.md) for building `lib/pb.so` from source).

### Method 1: Step-by-Step (2 Terminals)

#### Terminal 1 — Start the Server
```bash
cargo run
```
*The server binds to UDP port `127.0.0.1:8080`.*

#### Terminal 2 — Start the Love2D Client
```bash
love examples/love2d
```
*The Love2D client will launch and connect to the local server.*

---

### Method 2: Single Command Script (Linux/macOS)
To launch both the server and the Love2D client together:
```bash
./tools/run_dev.sh
```

### Method 3: Zero-Install Docker Quickstart
Try the server (`examples/lua-template/`) and interactive CLI client without installing Rust or Lua:
```bash
# Terminal 1 — Start authoritative server on UDP 8080
docker compose up --build

# Terminal 2 — Connect an interactive CLI client
docker compose run --rm client
```
See the **[15-Minute Quickstart Tutorial](docs/guides/quickstart.md)** for customizing abilities and verifying `.loci` replays inside Docker.

---

## Multi-Language Client Examples

Cross-language client integration examples and templates are available in the [`examples/`](examples/) directory:

- **[Lua Game Template (Server Rules)](examples/lua-template/README.md)**: Official modular server-side Lua 5.4 template (`main.lua` + `src/`) demonstrating VFS `require`, `Loci.Vector2`, skills, triggers, timers, and match lifecycle.
- **[Love2D Example (Primary Client)](examples/love2d/README.md)**: Love2D Lua client powered by the official [Love2D Client SDK (`sdk-love2d`)](https://github.com/Loci2D/sdk-love2d) rendering 2D multi-entity movement and spectator mode in real time.
- **[Python Example](examples/python/README.md)**: Python UDP client using standard `protobuf` decoding real-time `WorldState` snapshots.
- **[Godot Example](examples/godot/README.md)**: Godot 4 GDScript example using `PacketPeerUDP` and GDScript Protobuf for spatial synchronization.

---

## Quickstart with Rust CLI Client

If you want to test via the command line without launching the graphical client:

### 1. Start the Server
```bash
cargo run -- --script-path examples/lua-template/main.lua
```
The server binds to `127.0.0.1:8080` over UDP and deserializes Protobuf `GamePacket` messages.

### 2. Start the Rust CLI Client
In a second terminal (use `--server <IP:PORT>` to connect over LAN):
```bash
cargo run --bin client
```

### 3. Client Commands
- `join <name> [--token <tok>]` — Send join handshake (supports compound names like `join Ana Maria`, or resume with `--token`)
- `resume` — Rejoin using the last player name and saved `session_token`
- `move <dx> <dy>` — Send directional `MoveIntent` (e.g., `move 1.0 0.5`)
- `moveto <x> <y>` — Send click-to-move `MoveToPositionIntent` (alias: `goto`)
- `action <id> [dx dy]` — Send `ActionIntent` with ability ID and optional aim direction (e.g., `action 1 1 0`)
- `status` — Inspect latest `WorldState` (match state, globals, entities, properties, static obstacles)
- `stream <on|off>` — Toggle live background snapshot logging (default: off)
- `keepalive <on|off>` — Toggle automatic 2s heartbeat pings (default: on)
- `spectate` — Switch to spectator mode (streaming + heartbeat)
- `ping` — Send a single ping intent
- `leave [reason]` — Send disconnect intent without exiting
- `help` — Show all commands
- `quit` — Gracefully disconnect and exit client

### Example Session
```
Enter command: join Alice
[2026-08-08 17:30:00] Sent 16 bytes to 127.0.0.1:8080: sequence_id=0

Enter command: status
--- [World State Snapshot | Tick 30 | State: Running | Timestamp: 1723140000000] ---
  Globals: score_team_1=0, score_team_2=0, server_name=Loci2D Standard Template Arena
  Active Entities (1):
    - Entity 1 ("Alice", Player) @ (-12.0, 0.0), vel=(0.0, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=1]
  Static Obstacles (2):
    - Obstacle 1 ("center_wall", AABB 4.0x8.0, solid, type=solid) @ (0.0, 0.0)
    - Obstacle 2 ("healing_zone", Circle r=4.0, trigger, type=trigger) @ (0.0, 10.0)
---------------------------------------------------------

Enter command: quit
[2026-08-08 17:30:10] Sending disconnect and shutting down...
[2026-08-08 17:30:10] Sent 22 bytes to 127.0.0.1:8080: sequence_id=1
```

---

## Deterministic Replay & Spectator System

`loci2d` includes an event-sourced deterministic match recording, verification, and live spectator broadcast engine:

```bash
# 1. Start Server with Live Match Recording
cargo run --bin loci2d -- --record match_01.loci

# 2. Custom Checkpoint Frequency (e.g. every 120 ticks)
cargo run --bin loci2d -- --record match_01.loci --checkpoint-interval 120

# 3. Headless Determinism Verification (CI-Ready, max CPU speed)
cargo run --bin loci2d -- --replay match_01.loci --verify

# 3b. Verify Strictly Using the Embedded Script (ignores SCRIPT_PATH / SCRIPTS_DIR / .env)
cargo run --bin loci2d -- --replay match_01.loci --embedded-only --verify

# 4. Live Spectator Broadcast Server (Broadcasts to Godot, Love2D, Python, CLI)
cargo run --bin loci2d -- --replay match_01.loci --broadcast 127.0.0.1:8080 --speed 1.0

# 5. Fast-Forward Replay Broadcast (2x or 4x speed)
cargo run --bin loci2d -- --replay match_01.loci --broadcast 127.0.0.1:8080 --speed 2.0

# 6. Export Per-Tick / Per-Entity Telemetry CSV from a Replay
cargo run --bin loci2d -- --replay match_01.loci --export-csv match_01.csv
```

Graceful shutdown records the last completed tick, even before the first periodic checkpoint. `--verify` requires at least one checkpoint and exits with code 1 if none are present. Older replays remain verifiable up to their last recorded checkpoint.

During replay playback (`--verify`, `--export-csv`, `--broadcast`), script selection follows this precedence:
- `--embedded-only` uses only `header.script_payload` embedded in the `.loci` file, ignoring `SCRIPT_PATH` and `SCRIPTS_DIR` (including values loaded from `.env`). It requires `--replay` and conflicts with `--script-path` and `--scripts-dir` on the command line. A legacy `v1` replay with `script_hash` only (empty payload) is rejected under `--embedded-only`.
- Without `--embedded-only`, an explicit `--script-path` (or `SCRIPT_PATH`) takes precedence; otherwise auto-discovery looks for `{scripts_dir}/{map_name}/main.lua` strictly contained under the scripts root (absolute paths, `..`, and escaping symlinks are ineligible and fall back to the embedded payload without rejecting the replay metadata). If an eligible local script fails to load or mismatches `header.script_hash`, playback stops with exit code `1` without falling back.

### E2E & Cross-Architecture Replay Verification

To exercise the compiled `loci2d` CLI end-to-end (spawning the server with `--record`, multi-file VFS scripts, real UDP clients, graceful shutdown, and `--replay --verify` from the embedded VFS payload):

```bash
cargo test --test cli_e2e_replay_test
```

You can also export the generated `.loci` file to verify bit-exact determinism on another CPU architecture (`LOCI_E2E_ARTIFACT_OUT=match.loci cargo test --test cli_e2e_replay_test`); GitHub Actions runs bidirectional `x86_64` ↔ `arm64` replay verification automatically in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

---

## Server Configuration & CLI Options

`loci2d` can be configured via environment variables (or a `.env` file) and command-line arguments:

### Environment Variables (`.env`)

| Variable | Default | Description |
|---|---|---|
| `BIND_ADDR` | `127.0.0.1:8080` | UDP host and port to bind the authoritative server |
| `ROOM_QUEUE_CAPACITY` | `1024` | Per-room UDP ingress queue capacity from 1 to 65536 entries |
| `TICK_RATE` | `30` | Simulation tick frequency in Hz |
| `CLIENT_TIMEOUT_SECS` | `10` | Inactivity threshold before dropping disconnected clients |
| `SESSION_GRACE_PERIOD_SECS` | `30` | Grace period holding disconnected avatar for token-based Session Resume |
| `MAX_SPECTATORS` | `128` | Maximum concurrent spectators allowed |
| `SCRIPTS_DIR` | `scripts` | Base directory containing Lua map rule scripts |
| `SCRIPT_PATH` | *(none)* | Explicit path to an authoritative script (overrides `SCRIPTS_DIR` and `--map`) |
| `MAP_NAME` | `default_arena` | Name of the map subdirectory to load |
| `LOCI_LOG` | `info` | Server log verbosity (`off`, `error`, `warn`, `info`, `debug`, `trace`; also reads `RUST_LOG`) |

### Command-Line Arguments

```bash
loci2d [OPTIONS]

OPTIONS:
  --multi-room                 Enable concurrent multi-room mode (e.g. --multi-room --no-default-room to start empty; --multi-room --max-rooms 1 for sequential matches)
  --no-default-room            Start with zero rooms (requires --multi-room, MULTI_ROOM=1, or --playtest)
  --playtest                   Hardened online playtest profile (implies --multi-room --no-default-room, mandatory capture & token, private TTY invites)
  --max-rooms <N>              Administrative maximum concurrent rooms (default: 16; does not enable multi-room by itself)
  --room-queue-capacity <N>    Per-room UDP ingress queue, 1..=65536 (ROOM_QUEUE_CAPACITY, default: 1024)
  --scripts-dir <DIR>          Base directory containing map scripts (default: scripts)
  --script-path <FILE>         Explicit path to authoritative Lua script (overrides --scripts-dir and --map)
  --embedded-only              Use only the script embedded in the --replay file (ignores SCRIPT_PATH/SCRIPTS_DIR)
  --map <NAME>                 Map arena identifier (default: default_arena)
  --record <FILE>              Enable live match recording to a .loci file
  --record-csv <FILE>          Capture per-tick/per-entity CSV telemetry during live match
  --replay <FILE>              Load and execute a .loci replay file
  --verify                     Run headless deterministic replay verification
  --export-csv <FILE>          Export per-tick/per-entity CSV telemetry from a --replay file
  --checkpoint-interval <N>    Checkpoint frequency in ticks (default: 60)
  --seed <N>                   Random PRNG seed for match instance (default: 42)
  --speed <FLOAT>              Replay playback speed multiplier (default: 1.0)
  --broadcast <ADDR>           Spectator UDP broadcast destination (e.g. 127.0.0.1:4000)
  --log-level <LEVEL>          Set log verbosity: off, error, warn, info, debug, trace (or LOCI_LOG env)
  --verbose, -v                Shortcut for --log-level debug
  --quiet, -q                  Shortcut for --log-level warn
  --access-token <CODE>        Require a pre-provisioned room access token (prefer private console over shell history)
  --generate-access-token      Generate a room invite after admission and print it once after publication on a private interactive TTY
  --log-file <PATH>            Write structured logs and RoomOutcome audits (always persisted regardless of log level; write/flush error exits 1; may coexist with a private TTY)
  --help, -h                   Show this help message
```

The CLI ignores surrounding whitespace when checking whether a value matches a reserved option. Accepted paths retain their original spaces. If a filename matches an option, use an explicit path such as `--record ./--no-record`.

---

## AI-Assisted Development

Loci2D is developed with the assistance of AI coding agents, including models from Google Gemini, Anthropic Claude, and OpenAI GPT.

AI agents are used as engineering tools throughout the development process, assisting with tasks such as:

- Code implementation and refactoring
- Architecture exploration and technical discussions
- Documentation and specification writing
- Test development and debugging
- Code review and identification of potential issues

However, AI-generated contributions are not treated as inherently correct. Architecture, design decisions, integration, validation, and project direction remain under human responsibility.

The project maintains explicit architectural documentation, ADRs, specifications, and automated tests to help keep development consistent and verifiable.

AI assistance is part of the development workflow, not a substitute for engineering responsibility.

