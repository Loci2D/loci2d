# Love2D (Lua) Client Example for loci2d

This example demonstrates how a **LÖVE2D / Lua** game client communicates with the `loci2d` authoritative server using the official [Love2D Client SDK (`loci_client.lua`)](https://github.com/Loci2D/sdk-love2d).

## Prerequisites & Installation

If you ran the root verification script (`./tools/setup_environment.sh`), all dependencies are likely already configured. Otherwise:

### 1. Install Love2D (LÖVE)
- **Ubuntu / Debian / Pop!_OS**:
  ```bash
  sudo apt update && sudo apt install -y love
  ```
- **Arch Linux**:
  ```bash
  sudo pacman -S love
  ```
- **Fedora**:
  ```bash
  sudo dnf install -y love
  ```
- **macOS**:
  ```bash
  brew install --cask love
  ```
- **Windows**:
  Download from [love2d.org](https://love2d.org/) or install with:
  ```powershell
  winget install LOVE.LOVE
  ```

### 2. Love2D Client SDK (`Loci2D/sdk-love2d`)
Per [ADR-0020](../../docs/adr/en/0020-client-sdks-decoupling-and-extraction.md), the official Love2D client SDK (`loci_client.lua`, `loci/`, and `lua-protobuf`) is hosted in [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d). Choose one of:

1. **Release bundle (recommended for zero-compile setup):** Download `loci2d-sdk-love2d.zip` from [Loci2D/sdk-love2d Releases](https://github.com/Loci2D/sdk-love2d/releases) and extract it into `examples/love2d/` (the archive already contains a top-level `loci2d/` folder with pre-compiled `pb.so` / `pb.dylib` / `pb.dll`).
2. **Sibling clone (for local SDK development):**
   ```bash
   git clone https://github.com/Loci2D/sdk-love2d.git ../sdk-love2d
   ```
   *(Or set `LOCI_SDK_DIR=/path/to/sdk-love2d`.)*  
   A clean git checkout includes the C source (`lib/src/pb.c`) without pre-compiled binaries. Either download the standalone `pb-*` binary from Releases into `../sdk-love2d/lib/` or compile it locally:
   - **Linux:** `gcc -O2 -shared -fPIC -I../sdk-love2d/lib/src/include ../sdk-love2d/lib/src/pb.c -o ../sdk-love2d/lib/pb.so`
   - **macOS:** `clang -O2 -bundle -undefined dynamic_lookup -I../sdk-love2d/lib/src/include ../sdk-love2d/lib/src/pb.c -o ../sdk-love2d/lib/pb.dylib`

---

## Project Structure

- `main.lua`: The Love2D main entry file demonstrating game rendering, input handling, and particle effects using `loci_client.lua`.

## How It Works

The example relies entirely on `loci_client.lua` from the [sdk-love2d](https://github.com/Loci2D/sdk-love2d) repository, which encapsulates UDP networking, protobuf serialization, and fixed-point math:

```lua
local loci = require("loci_client")

function love.load()
    -- Connect to server and load protobuf schema automatically
    loci.connect("127.0.0.1", 8080, "Player1")
end
```

## Running the Example

### Quick Launch (Recommended)
You can start both the server and the client with a single command from the repository root:
```bash
./tools/run_dev.sh
```

### Manual Launch (2 Terminals)

#### 1. Start the Server:
```bash
cargo run
```

#### 2. Run Love2D:
```bash
love examples/love2d
```

### Spectator / Replay Mode
1. Start the replay broadcast server:
```bash
cargo run --bin loci2d -- --replay benchmark.loci
```

2. Run Love2D (it will automatically detect spectator mode, or pass `--spectate`):
```bash
love examples/love2d --spectate
```

#### Spectator Controls
- **WASD / Arrow Keys**: Pan the free camera around the arena
- **Mouse Drag (Left or Right Click)**: Pan the camera
- **Click on Entity**: Lock camera and follow the entity
- **Space / R**: Reset camera back to arena origin `(0, 0)`

