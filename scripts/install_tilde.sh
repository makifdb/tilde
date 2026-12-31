#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

ROOT="$(pwd)"
DATA_DIR="${TILDE_HOME:-$HOME/.local/share/tilde}"
BIN_DIR="${TILDE_BIN_DIR:-$HOME/.local/bin}"

echo "==> building release binary"
cargo build --release -p tilde

mkdir -p "$DATA_DIR" "$BIN_DIR"
install -m 755 "$ROOT/target/release/tilde" "$DATA_DIR/tilde"

cat > "$BIN_DIR/tilde" <<EOF
#!/usr/bin/env bash
set -euo pipefail
PROVIDER="\${TILDE_PROVIDER:-}"
MODEL="\${TILDE_MODEL:-}"
VARIANT="\${TILDE_VARIANT:-}"
THINKING="\${TILDE_THINKING:-}"
MODE="\${TILDE_MODE:-}"
CONFIG_FILE="\${XDG_CONFIG_HOME:-\$HOME/.config}/tilde/config.toml"
PROJECT_CONFIG="./.tilde/config.toml"
for arg in "\$@"; do
  case "\$arg" in
    --yes|--auto|--plan|--manual) MODE="" ;;
  esac
done
ARGS=(--tui)
case "\$MODE" in
  auto) ARGS+=(--auto) ;;
  plan) ARGS+=(--plan) ;;
  yolo|yes) ARGS+=(--yes) ;;
  manual|ask) ARGS+=(--manual) ;;
  "") ;;
  *) echo "tilde: unknown TILDE_MODE: \$MODE (use manual|auto|plan|yolo)" >&2; exit 1 ;;
esac
if [[ "\${TILDE_AUTO_REVIEW:-1}" == "0" ]]; then
  ARGS+=(--no-auto-review)
fi
if [[ -z "\$PROVIDER" ]]; then
  if grep -Eq '^[[:space:]]*provider[[:space:]]*=' "\$CONFIG_FILE" "\$PROJECT_CONFIG" 2>/dev/null; then
    :
  else
    PROVIDER="deepseek"
  fi
fi
if [[ -n "\$PROVIDER" ]]; then
  ARGS+=(--provider "\$PROVIDER")
fi
if [[ -n "\$MODEL" ]]; then
  ARGS+=(--model "\$MODEL")
fi
if [[ -n "\$VARIANT" ]]; then
  ARGS+=(--variant "\$VARIANT")
fi
if [[ -n "\$THINKING" ]]; then
  ARGS+=(--thinking "\$THINKING")
fi
ARGS+=("\$@")
exec "$DATA_DIR/tilde" "\${ARGS[@]}"
EOF
chmod 755 "$BIN_DIR/tilde"

echo "==> installed $BIN_DIR/tilde"
echo "    binary: $DATA_DIR/tilde"
echo "    authenticate: $DATA_DIR/tilde auth login deepseek  (or /auth inside tilde)"
echo "    config:       \${XDG_CONFIG_HOME:-\$HOME/.config}/tilde/config.toml"
echo "    run:    tilde"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "WARNING: $BIN_DIR is not in PATH" >&2 ;;
esac
