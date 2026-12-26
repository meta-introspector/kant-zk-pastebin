#!/usr/bin/env bash
# run_github_tile_tests.sh — the quick suite for the GitHub tile.
#
# This is the file 🧪 Test runs when the tile's suite selector says "quick":
# first the in-crate unit tests for parse/render/ops (fast, no network, no
# server), then the offline E2E phase against the real github-actions-api
# binary. Network (`LIVE=1`) and the pastebin UI phase (`UI=1`) are opt-in so
# a worktree test never depends on github.com being up.
#
#   cargo test --lib github      — unit tests (github_refs + github_ops)
#   bash tests/e2e_github_actions.sh — sandbox E2E (attach→task→pull→worktree→test)

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

fail=0

echo "━━ unit tests ━━"
cargo test --lib github || fail=1

echo ""
echo "━━ e2e (offline sandbox) ━━"
bash tests/e2e_github_actions.sh || fail=1

if [ "$fail" -ne 0 ]; then
  echo ""
  echo "❌ github tile: FAILURES"
  exit 1
fi
echo ""
echo "✅ github tile: all suites green"
