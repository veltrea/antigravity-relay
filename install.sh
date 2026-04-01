#!/bin/bash
set -e

REPO="https://github.com/veltrea/antigravity-relay-private.git"
INSTALL_DIR="$HOME/.antigravity-relay"
BIN_NAME="antigravity-relay"

echo "=== antigravity-relay installer ==="
echo ""

# Rust チェック
if ! command -v cargo &> /dev/null; then
    echo "Error: Rust (cargo) is not installed."
    echo "Install it from https://rustup.rs/"
    exit 1
fi

# Gemini CLI チェック
if ! command -v gemini &> /dev/null; then
    echo "Warning: Gemini CLI is not installed or not in PATH."
    echo "The MCP server will be built, but you may need to configure settings.json manually."
fi

# 既存インストールの確認
if [ -d "$INSTALL_DIR/repo" ]; then
    echo "Updating existing installation..."
    cd "$INSTALL_DIR/repo"
    git pull
else
    echo "Cloning repository..."
    mkdir -p "$INSTALL_DIR"
    git clone "$REPO" "$INSTALL_DIR/repo"
    cd "$INSTALL_DIR/repo"
fi

# ビルド
echo "Building (release)..."
cargo build --release

# バイナリをコピー
cp target/release/$BIN_NAME "$INSTALL_DIR/$BIN_NAME"
echo "Binary installed to $INSTALL_DIR/$BIN_NAME"

# MCP サーバー登録
echo "Registering MCP server..."
if command -v gemini &> /dev/null && gemini mcp add --transport stdio $BIN_NAME -- "$INSTALL_DIR/$BIN_NAME" serve 2>/dev/null; then
    echo "Successfully registered via Gemini CLI."
else
    echo "CLI automatic registration failed or unavailable. Falling back to JSON configuration..."
    CONFIG_DIR="$HOME/.gemini"
    CONFIG_FILE="$CONFIG_DIR/settings.json"
    mkdir -p "$CONFIG_DIR"
    
    if ! command -v jq &> /dev/null; then
        echo "Warning: 'jq' is not installed. Native JSON injection skipped."
        echo "Please refer to docs/GEMINI_MCP_SETUP.md for manual configuration."
    else
        if [ ! -f "$CONFIG_FILE" ]; then
            echo '{}' > "$CONFIG_FILE"
        fi
        
        # Ensure mcpServers object exists
        if ! jq -e '.mcpServers' "$CONFIG_FILE" > /dev/null 2>&1; then
            jq '. * {"mcpServers": {}}' "$CONFIG_FILE" > "$CONFIG_FILE.tmp" && mv "$CONFIG_FILE.tmp" "$CONFIG_FILE"
        fi
        
        # Inject antigravity-relay into mcpServers
        jq ".mcpServers[\"$BIN_NAME\"] = {
            \"command\": \"$INSTALL_DIR/$BIN_NAME\",
            \"args\": [\"serve\"],
            \"env\": {
                \"RUST_LOG\": \"info\"
            }
        }" "$CONFIG_FILE" > "$CONFIG_FILE.tmp" && mv "$CONFIG_FILE.tmp" "$CONFIG_FILE"
        
        echo "Successfully injected MCP configuration into $CONFIG_FILE"
    fi
fi
echo ""
echo "=== Installation complete ==="
echo ""
echo "Binary:     $INSTALL_DIR/$BIN_NAME"
echo "Database:   $INSTALL_DIR/memory.db"
echo ""
echo "CLI usage:"
echo "  $INSTALL_DIR/$BIN_NAME --help"
echo ""
echo "To uninstall:"
echo "  gemini mcp remove antigravity-relay"
echo "  rm -rf $INSTALL_DIR"
