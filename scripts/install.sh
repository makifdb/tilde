#!/usr/bin/env bash
# Installs a released tilde binary from GitHub Releases.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.sh | sh
#
# Environment:
#   TILDE_VERSION  release tag without leading v (default: latest)
#   TILDE_REPO     GitHub owner/repo (default: makifdb/tilde)
#   TILDE_BIN_DIR  install directory (default: ~/.local/bin)
set -euo pipefail

REPO="${TILDE_REPO:-makifdb/tilde}"
VERSION="${TILDE_VERSION:-latest}"
BIN_DIR="${TILDE_BIN_DIR:-$HOME/.local/bin}"
TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux) platform="unknown-linux-gnu" ;;
  Darwin) platform="apple-darwin" ;;
  MINGW*|MSYS*|CYGWIN*) platform="pc-windows-msvc" ;;
  *) echo "install.sh: unsupported OS: $os" >&2; exit 1 ;;
esac
case "$arch" in
  x86_64|amd64) target="x86_64-$platform" ;;
  arm64|aarch64) target="aarch64-$platform" ;;
  *) echo "install.sh: unsupported architecture: $arch" >&2; exit 1 ;;
esac
if [[ "$platform" == "pc-windows-msvc" && "$target" != "x86_64-pc-windows-msvc" ]]; then
  echo "install.sh: Windows releases are only published for x86_64" >&2
  exit 1
fi

if [[ "$VERSION" == "latest" ]]; then
  API="https://api.github.com/repos/$REPO/releases/latest"
  TAG="$(curl -fsSL "$API" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
  [[ -n "$TAG" ]] || { echo "install.sh: could not resolve the latest release for $REPO" >&2; exit 1; }
  VERSION="${TAG#v}"
fi
NAME="tilde-${VERSION}-${target}"
BASE="https://github.com/$REPO/releases/download/v${VERSION}"

if [[ "$platform" == "pc-windows-msvc" ]]; then
  ARCHIVE="${NAME}.zip"
  curl -fsSL "$BASE/$ARCHIVE" -o "$TMP/$ARCHIVE"
  curl -fsSL "$BASE/${ARCHIVE}.sha256" -o "$TMP/${ARCHIVE}.sha256"
  (cd "$TMP" && sha256sum -c "${ARCHIVE}.sha256" >/dev/null)
  if command -v unzip >/dev/null 2>&1; then
    unzip -q "$TMP/$ARCHIVE" -d "$TMP"
  else
    echo "install.sh: unzip is required" >&2; exit 1
  fi
  BIN="$TMP/$NAME/tilde.exe"
else
  ARCHIVE="${NAME}.tar.gz"
  curl -fsSL "$BASE/$ARCHIVE" -o "$TMP/$ARCHIVE"
  curl -fsSL "$BASE/${ARCHIVE}.sha256" -o "$TMP/${ARCHIVE}.sha256"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$TMP" && sha256sum -c "${ARCHIVE}.sha256" >/dev/null)
  else
    EXPECTED="$(awk '{print $1}' "$TMP/${ARCHIVE}.sha256")"
    ACTUAL="$(shasum -a 256 "$TMP/$ARCHIVE" | awk '{print $1}')"
    [[ "$EXPECTED" == "$ACTUAL" ]] || { echo "install.sh: checksum mismatch" >&2; exit 1; }
  fi
  tar -C "$TMP" -xzf "$TMP/$ARCHIVE"
  BIN="$TMP/$NAME/tilde"
fi

mkdir -p "$BIN_DIR"
install -m 0755 "$BIN" "$BIN_DIR/tilde"
echo "installed $BIN_DIR/tilde (v$VERSION, $target)"
echo "next: $BIN_DIR/tilde auth login deepseek"
echo "or create a launcher: $BIN_DIR/tilde"
