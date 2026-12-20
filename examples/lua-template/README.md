# Loci2D Standard Modular Lua Game Template

This directory is the official starting template for writing authoritative multiplayer game rules in **loci2d** using modular Lua 5.4 scripts and the engine's deterministic Virtual Filesystem (VFS).

## Directory Structure

```text
examples/lua-template/
├── main.lua          # Thin callback router (all 14 engine hooks documented)
├── README.md         # This guide
└── src/
    ├── config.lua    # Arena bounds, static obstacles, globals, match start
    ├── player.lua    # Join/leave lifecycle, properties, damage, healing, scoring
    ├── movement.lua  # MoveIntent & MoveToPositionIntent with Loci.Vector2
    └── skills.lua    # Projectiles, AoE spatial queries, timers, collisions & triggers
```

When `--script-path examples/lua-template/main.lua` is passed to `loci2d`, the engine automatically bundles all `.lua` files in `examples/lua-template/` into a VFS so `require("src.config")` works deterministically and `.loci` replays remain 100% self-contained.

## Running the Template

### 1. Start the Server with This Template
From the repository root:
```bash
cargo run -- --script-path examples/lua-template/main.lua --map lua_template
```
Or using Docker (zero Rust/Lua installation):
```bash
docker compose up --build
```
Or using a standalone release binary:
```bash
./loci2d --script-path examples/lua-template/main.lua --map lua_template
```

### 2. Connect Clients
- **Docker CLI client:**
  ```bash
  docker compose run --rm client
  ```
- **Love2D graphical client:**
  ```bash
  love examples/love2d
  ```
- **Rust headless CLI client** (in another terminal):
  ```bash
  cargo run --bin client
  ```
  Try:
  ```text
  join Alice
  move 1 0
  action 1 1 0
  action 2
  status
  ```

### 3. Record & Verify Deterministic Replays
```bash
# Record a match (use a distinct --map name so --verify loads the embedded VFS)
cargo run -- --script-path examples/lua-template/main.lua --map lua_template --record template.loci
# Type 'stop' in the server terminal to finalize the replay cleanly

# Verify determinism headlessly
cargo run -- --replay template.loci --verify
```

## Reference
- [15-Minute Quickstart Tutorial](../../docs/guides/quickstart.md) ([PT-BR](../../docs/guides/quickstart.pt-BR.md))
- [Server Lua Scripting API Reference](../../docs/guides/lua-scripting-api.md) ([PT-BR](../../docs/guides/lua-scripting-api.pt-BR.md))
- [Phase 6.5.4 Lua Template Spec](../../docs/roadmap-specs/phase6.5.4-lua-template-spec.md)
