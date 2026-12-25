#!/usr/bin/env bash
set -euo pipefail

REPO="${GUILD_REPO:-numairfm/guild}"
INSTALL_DIR="${GUILD_INSTALL_DIR:-$HOME/.local/bin}"

mkdir -p "$INSTALL_DIR"

if command -v cargo >/dev/null 2>&1 && [ -f "Cargo.toml" ] && grep -q 'name = "guild-mcp"' crates/guild-mcp/Cargo.toml 2>/dev/null; then
  cargo build --release -p guild-mcp
  install -m 0755 target/release/guild-mcp "$INSTALL_DIR/guild-mcp"
else
  URL="https://github.com/${REPO}/releases/latest/download/guild-mcp-linux-x86_64"
  echo "Downloading ${URL}..."
  curl -fsSL "$URL" -o "$INSTALL_DIR/guild-mcp"
  chmod +x "$INSTALL_DIR/guild-mcp"
fi

"$INSTALL_DIR/guild-mcp" --setup
