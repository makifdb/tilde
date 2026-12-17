#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

ROOT="$(pwd)"
DATA_DIR="${TCODE_HOME:-$HOME/.local/share/tcode}"
BIN_DIR="${TCODE_BIN_DIR:-$HOME/.local/bin}"

echo "==> building release binary"
cargo build --release -p tcode

mkdir -p "$DATA_DIR" "$BIN_DIR"
install -m 755 "$ROOT/target/release/tcode" "$DATA_DIR/tcode"

cat > "$BIN_DIR/tcode" <<EOF
#!/usr/bin/env bash
set -euo pipefail
PROVIDER="\${TCODE_PROVIDER:-}"
MODEL="\${TCODE_MODEL:-}"
VARIANT="\${TCODE_VARIANT:-}"
THINKING="\${TCODE_THINKING:-}"
MODE="\${TCODE_MODE:-}"
CONFIG_FILE="\${XDG_CONFIG_HOME:-\$HOME/.config}/tcode/config.toml"
PROJECT_CONFIG="./.tcode/config.toml"
LEGACY_CONFIG_FILE="\${XDG_CONFIG_HOME:-\$HOME/.config}/t-agent/config.toml"
LEGACY_PROJECT_CONFIG="./.t-agent/config.toml"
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
  *) echo "tcode: unknown TCODE_MODE: \$MODE (use manual|auto|plan|yolo)" >&2; exit 1 ;;
esac
if [[ "\${TCODE_AUTO_REVIEW:-1}" == "0" ]]; then
  ARGS+=(--no-auto-review)
fi
if [[ -z "\$PROVIDER" ]]; then
  if grep -Eq '^[[:space:]]*provider[[:space:]]*=' "\$CONFIG_FILE" "\$PROJECT_CONFIG" "\$LEGACY_CONFIG_FILE" "\$LEGACY_PROJECT_CONFIG" 2>/dev/null; then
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
exec "$DATA_DIR/tcode" "\${ARGS[@]}"
EOF
chmod 755 "$BIN_DIR/tcode"

echo "==> installed $BIN_DIR/tcode"
echo "    binary: $DATA_DIR/tcode"
echo "    authenticate: $DATA_DIR/tcode auth login deepseek  (or /auth inside tcode)"
echo "    config:       \${XDG_CONFIG_HOME:-\$HOME/.config}/tcode/config.toml"
echo "    run:    tcode"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "WARNING: $BIN_DIR is not in PATH" >&2 ;;
esac
