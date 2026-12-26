#!/usr/bin/env bash
# Check that the Lean model and the Rust node are the same wire format.
#
# The corpus is kant-p2p/testdata/conformance.tsv. The Lean side lives in
# kant-p2p-lean (KantP2P/Conformance.lean, Main.lean); the Rust side is
# kant-p2p/src/wire.rs. `cargo test --test conformance` builds the Lean model,
# runs it over the corpus, and requires byte-identical output from both.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)

echo "== lean model =="
(cd "$here/kant-p2p-lean" && lake build)

echo "== rust node against the same corpus =="
(cd "$here/kant-p2p" && CARGO_HOME=${CARGO_HOME:-/tmp/cargo-home} \
  CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/mnt/data3/kant/p2p-target} \
  cargo test --test conformance)
