#!/usr/bin/env bash
# Clone the three onboarded p2p repositories at the revisions the proofs and the
# Rust cross-check were written against. See kant-p2p/DEPENDENCIES.md.
#
#   scripts/fetch-p2p-deps.sh [vendor-dir]
#
# Idempotent: an existing clone is fetched and checked out at the pin, never
# merged, so a local edit in the vendor tree cannot silently change the build.
set -euo pipefail

VENDOR="${1:-/mnt/data3/kant/vendor}"
mkdir -p "$VENDOR"

pin() {
  local repo="$1" rev="$2" dir="$VENDOR/$(basename "$1")"
  if [ ! -d "$dir/.git" ]; then
    git clone -q "https://github.com/$repo" "$dir"
  fi
  local have
  have="$(git -C "$dir" rev-parse HEAD)"
  if [ "$have" != "$rev" ]; then
    git -C "$dir" fetch -q --depth 1 origin "$rev"
    git -C "$dir" checkout -q "$rev"
  fi
  printf '%-12s %s\n' "$(basename "$dir")" "$(git -C "$dir" rev-parse HEAD)"
}

pin ethereum/EthLib a3eb70acc99943d041438cff8c514c1f76f21b6b
pin etheorem/leanp2p f7ea7f1969a086f0ff0e77dc05e269d08cc42043
pin sourcenetwork/defradb.rs be3b3cc73c82c6635e4c38db2b9712c494042fc7
