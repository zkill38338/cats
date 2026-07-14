#!/bin/sh
# cats installer — https://github.com/zkill38338/cats
# usage: curl -fsSL https://raw.githubusercontent.com/zkill38338/cats/main/install.sh | sh
set -e

REPO="zkill38338/cats"

OS=$(uname -s)
ARCH=$(uname -m)
TARGET=""
case "$OS" in
    Darwin)
        case "$ARCH" in
            arm64)  TARGET="aarch64-apple-darwin" ;;
            x86_64) TARGET="x86_64-apple-darwin" ;;
        esac ;;
    Linux)
        case "$ARCH" in
            x86_64|amd64)  TARGET="x86_64-unknown-linux-gnu" ;;
            aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
        esac ;;
esac

if [ -z "$TARGET" ]; then
    echo "cats: unsupported platform: $OS $ARCH" >&2
    echo "build from source instead: https://github.com/$REPO#build" >&2
    exit 1
fi

URL="https://github.com/$REPO/releases/latest/download/cats-$TARGET.tar.gz"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

echo "downloading cats ($TARGET)..."
curl -fsSL "$URL" | tar -xz -C "$TMP"

# prefer /usr/local/bin when writable, else ~/.local/bin
DEST=""
if [ -d /usr/local/bin ] && [ -w /usr/local/bin ]; then
    DEST=/usr/local/bin
else
    DEST="$HOME/.local/bin"
    mkdir -p "$DEST"
fi

install -m 755 "$TMP/cats" "$DEST/cats"
echo "installed: $DEST/cats"

case ":$PATH:" in
    *":$DEST:"*) "$DEST/cats" --version | tail -1 ;;
    *) echo "note: $DEST is not on your PATH — add this to your shell profile:"
       echo "  export PATH=\"$DEST:\$PATH\"" ;;
esac
