#!/usr/bin/env bash
# Build and install the two local doors:
#
#   door       native, fetches the page itself (door-core's socket renderer)
#   door-wasm  the same renderer as wasm32, with a node host for the IO
#
# Both read the /door query string as arguments, so a door you found in curl is
# a door you can repeat on the command line. Nothing here talks to the pastebin
# except when you ask a door to draw one of its pages.
#
#   scripts/door-install.sh                      # -> ~/.local
#   PREFIX=/usr/local scripts/door-install.sh    # somewhere else
#
# Needs: cargo (the Nix rustc here ships wasm32-unknown-unknown std), node for
# door-wasm, curl not at all.
set -euo pipefail

cd "$(dirname "$0")/.."
PREFIX="${PREFIX:-$HOME/.local}"
TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/../cargo-target-door}"
WASM_TARGET_DIR="${DOOR_WASM_TARGET_DIR:-$PWD/../cargo-target-door-wasm}"

echo "== door (native) =="
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --offline \
  --manifest-path tiles/door-core/Cargo.toml --bin door

echo "== door.wasm (wasm32-unknown-unknown) =="
# rustc wants `rust-lld` (or a linker named by the target's env var) to link a
# wasm cdylib. NixOS ships lld in the store without putting it on PATH, so find
# it there when `wasm-ld` is not already reachable.
WASM_LD="${WASM_LD:-$(command -v wasm-ld || true)}"
if [ -z "$WASM_LD" ]; then
  WASM_LD="$(ls -d /nix/store/*-lld-*/bin/wasm-ld 2>/dev/null | head -1 || true)"
fi
if [ -z "$WASM_LD" ]; then
  echo "no wasm-ld: set WASM_LD=/path/to/wasm-ld (nix shell nixpkgs#lld)" >&2
  exit 1
fi
CARGO_TARGET_DIR="$WASM_TARGET_DIR" \
  CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER="$WASM_LD" \
  cargo build --release --offline --target wasm32-unknown-unknown \
  --manifest-path tiles/door-wasm/Cargo.toml

BIN="$TARGET_DIR/release/door"
WASM="$WASM_TARGET_DIR/wasm32-unknown-unknown/release/door_wasm.wasm"
test -x "$BIN" || { echo "missing $BIN" >&2; exit 1; }
test -f "$WASM" || { echo "missing $WASM" >&2; exit 1; }

mkdir -p "$PREFIX/bin" "$PREFIX/lib/door"
install -m 0755 "$BIN" "$PREFIX/bin/door"
install -m 0644 "$WASM" "$PREFIX/lib/door/door.wasm"
install -m 0755 scripts/door-wasm.mjs "$PREFIX/lib/door/door-wasm.mjs"

cat > "$PREFIX/bin/door-wasm" <<WRAPPER
#!/bin/sh
# The wasm door: this wrapper only finds the module and node.
exec node "$PREFIX/lib/door/door-wasm.mjs" "\$@"
WRAPPER
chmod 0755 "$PREFIX/bin/door-wasm"

echo
echo "installed:"
echo "  $PREFIX/bin/door       $(du -h "$PREFIX/bin/door" | cut -f1) native"
echo "  $PREFIX/bin/door-wasm  $(du -h "$PREFIX/lib/door/door.wasm" | cut -f1) wasm + node host"
echo
echo "  door url=/tiles from=20"
echo "  door-wasm url=/tiles from=20"
