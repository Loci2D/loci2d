#!/usr/bin/env bash

# loci2d - Convenience script to run Server + Love2D Client

set -e

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [ -f "$HOME/.cargo/env" ]; then
    . "$HOME/.cargo/env"
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "❌ Cargo/Rust is not installed. Please install Rust first or run ./tools/setup_environment.sh"
    exit 1
fi

if ! command -v love >/dev/null 2>&1; then
    echo "❌ Love2D ('love') command is not found in PATH."
    echo "Please install Love2D (e.g. 'sudo apt install love' or 'brew install --cask love')."
    exit 1
fi

SDK_DIR=""
if [ -n "${LOCI_SDK_DIR:-}" ] && [ -f "$LOCI_SDK_DIR/loci_client.lua" ]; then
    SDK_DIR="$LOCI_SDK_DIR"
elif [ -f "$ROOT_DIR/examples/love2d/loci2d/loci_client.lua" ]; then
    SDK_DIR="$ROOT_DIR/examples/love2d/loci2d"
elif [ -f "$ROOT_DIR/../sdk-love2d/loci_client.lua" ]; then
    SDK_DIR="$ROOT_DIR/../sdk-love2d"
fi

if [ -z "$SDK_DIR" ]; then
    echo "❌ Love2D Client SDK (sdk-love2d) not found."
    echo "Option 1 (Release bundle): extract loci2d-sdk-love2d.zip into examples/love2d/ (creates examples/love2d/loci2d/)."
    echo "Option 2 (Sibling clone): git clone https://github.com/Loci2D/sdk-love2d.git \"$ROOT_DIR/../sdk-love2d\""
    echo "Or set LOCI_SDK_DIR=/path/to/sdk-love2d."
    exit 1
fi

case "$(uname -s)" in
    Darwin) PB_LIB="pb.dylib" ;;
    MINGW*|MSYS*|CYGWIN*) PB_LIB="pb.dll" ;;
    *) PB_LIB="pb.so" ;;
esac

if [ ! -f "$SDK_DIR/lib/$PB_LIB" ] && [ ! -f "$SDK_DIR/$PB_LIB" ] && \
   ! (command -v luajit >/dev/null 2>&1 && luajit -e 'require("pb")' >/dev/null 2>&1) && \
   ! (command -v lua5.1 >/dev/null 2>&1 && lua5.1 -e 'require("pb")' >/dev/null 2>&1); then
    echo "❌ Native lua-protobuf library ($PB_LIB) not found in $SDK_DIR/lib/."
    echo "A clean git clone of sdk-love2d only includes C source (lib/src/pb.c)."
    echo "Option 1: Extract loci2d-sdk-love2d.zip from https://github.com/Loci2D/sdk-love2d/releases into examples/love2d/."
    echo "Option 2 (Linux): gcc -O2 -shared -fPIC -I\"$SDK_DIR/lib/src/include\" \"$SDK_DIR/lib/src/pb.c\" -o \"$SDK_DIR/lib/pb.so\""
    echo "Option 2 (macOS): clang -O2 -bundle -undefined dynamic_lookup -I\"$SDK_DIR/lib/src/include\" \"$SDK_DIR/lib/src/pb.c\" -o \"$SDK_DIR/lib/pb.dylib\""
    exit 1
fi

echo "🔨 Building loci2d server..."
cargo build

echo "🚀 Starting loci2d server in background..."
cargo run --quiet &
SERVER_PID=$!

cleanup() {
    echo ""
    echo "🛑 Shutting down server (PID: $SERVER_PID)..."
    kill $SERVER_PID 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# Wait briefly for server to bind port
sleep 1

echo "🎮 Launching Love2D client..."
love examples/love2d

echo "Love2D closed."
