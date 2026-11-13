#!/usr/bin/env bash
# Build the browser copy of the node: `web/p2p-wasm/` (wasm-bindgen "web"
# target — an ES module plus the .wasm file the page instantiates).
#
#   ./kant-p2p-wasm/build-web.sh            # into <repo>/web/p2p-wasm
#
# The crate pins `wasm-bindgen = "=0.2.108"` because libp2p-swarm pins
# wasm-bindgen-futures 0.4.58, which pins that exact core. The bindgen *CLI*
# must match the core exactly, so a newer CLI fails with "different bindgen
# format"; pass the matching one with WASM_BINDGEN=/path/to/wasm-bindgen.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
crate="$here"
repo="$(cd "$here/.." && pwd)"
out="${1:-$repo/web/p2p-wasm}"

: "${CARGO_HOME:=${HOME}/.cargo}"
: "${CARGO_TARGET_DIR:=$repo/target/p2p-wasm}"
# rustc needs a wasm linker on PATH (or named explicitly) to link the module.
if [ -z "${CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER:-}" ] && command -v wasm-ld >/dev/null 2>&1; then
  export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER="$(command -v wasm-ld)"
fi

(cd "$crate" && cargo build --release --target wasm32-unknown-unknown)

bindgen="${WASM_BINDGEN:-$(command -v wasm-bindgen || true)}"
if [ -z "$bindgen" ]; then
  echo "wasm-bindgen CLI not found. Install the version the crate pins:" >&2
  grep '^wasm-bindgen = ' "$crate/Cargo.toml" >&2
  echo "  cargo install wasm-bindgen-cli --version <that version>" >&2
  exit 1
fi

rm -rf "$out" && mkdir -p "$out"
"$bindgen" --target web --out-dir "$out" --out-name kant_p2p_wasm \
  "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/kant_p2p_wasm.wasm"
echo "built $out"
