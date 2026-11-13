#!/usr/bin/env bash
# Build the wasm the Worker bundles, into ./pkg (wasm-bindgen "bundler" target:
# an ES module that imports the .wasm, which is what wrangler expects).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
crate="$here/../.."
out="${1:-$here/pkg}"

: "${CARGO_HOME:=${HOME}/.cargo}"
: "${CARGO_TARGET_DIR:=$crate/../target/p2p-wasm}"
# The wasm linker is not always on PATH; rustc looks for `wasm-ld`.
if [ -z "${CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER:-}" ]; then
  if command -v wasm-ld >/dev/null 2>&1; then
    export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER="$(command -v wasm-ld)"
  fi
fi

(cd "$crate" && cargo build --release --target wasm32-unknown-unknown)

bindgen="$(command -v wasm-bindgen || true)"
if [ -z "$bindgen" ]; then
  echo "wasm-bindgen CLI not found; install the version pinned in Cargo.toml:" >&2
  grep '^wasm-bindgen = ' "$crate/Cargo.toml" >&2
  exit 1
fi

rm -rf "$out" && mkdir -p "$out"
"$bindgen" --target bundler --out-dir "$out" --out-name kant_p2p_wasm \
  "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/kant_p2p_wasm.wasm"
echo "built $out"
