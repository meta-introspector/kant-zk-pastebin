#!/bin/sh
# Deploy the union production pastebin from THIS worktree.
#
#   ./deploy.sh          build + install + restart + verify tiles
#   ./deploy.sh --check  verify production only (no build, no restart)
#
# The guard exists because of what happened on 2026-11-16: another agent's
# live WIP in the shared pastebin-gh-composite tree strips the github/ghzone
# wiring (mods, plugin registrations, handler slots), so a build straight
# from that tree ships a pastebin without these tiles. Building here carries
# both halves — their WIP verbatim plus the wiring re-added — and the check
# proves it before anything is installed.
set -eu
cd "$(dirname "$0")"

BIN=/mnt/data3/kant/pastebin-gh-composite-bin/kant-pastebin
TARGET=/mnt/data3/projects_real/pastebin/target
GH_PASTE=20261115_161555_github_tile_check_hmupmk7qcv4w
ZONE_PASTE=20261115_155622_gh_zone_status_tile_demo_brmnsoarwhvp
SELINUX_PASTE=20261116_171824_selinux_policy_gh_zone_modules_selinux_cevyi5x63szj
ZKPERF_PASTE=20261116_171824_zkperf_bench_github_actions_api_zkperf_audit_c7xkg7f7v5em

has() { case "$1" in *"$2"*) return 0 ;; *) return 1 ;; esac; }

fail=0
ok() { printf '  ok    %s\n' "$1"; }
bad() { printf '  MISS  %s\n' "$1"; fail=1; }

if [ "${1:-}" != "--check" ]; then
  # ── union guard: refuse to build a half-tree ───────────────────────────
  [ -f src/xref.rs ] || { echo "REFUSE: src/xref.rs missing — this tree lacks the other agent's WIP; deploy from pastebin-gh-prod" >&2; exit 1; }
  grep -q github_refs src/handlers.rs || { echo "REFUSE: github wiring missing from handlers.rs — a build here would ship a tile-less pastebin" >&2; exit 1; }
  grep -q GitHubPlugin src/main.rs || { echo "REFUSE: GitHubPlugin not registered in main.rs" >&2; exit 1; }
  grep -q GhZonePlugin src/main.rs || { echo "REFUSE: GhZonePlugin not registered in main.rs" >&2; exit 1; }
  grep -q SelinuxPlugin src/main.rs || { echo "REFUSE: SelinuxPlugin not registered in main.rs" >&2; exit 1; }
  grep -q ZkperfPlugin src/main.rs || { echo "REFUSE: ZkperfPlugin not registered in main.rs" >&2; exit 1; }
  grep -q is_selinux src/handlers.rs || { echo "REFUSE: selinux tile slot missing from handlers.rs" >&2; exit 1; }
  grep -q is_zkperf src/handlers.rs || { echo "REFUSE: zkperf tile slot missing from handlers.rs" >&2; exit 1; }

  CARGO_TARGET_DIR=$TARGET cargo build --release
  sudo install -m755 "$TARGET/release/kant-pastebin" "$BIN"
  sudo systemctl restart kant-pastebin
  sleep 3
fi

systemctl is-active --quiet kant-pastebin && ok "kant-pastebin active" || bad "kant-pastebin not active"

P=$(curl -sS -m 10 "http://127.0.0.1:8090/paste/$GH_PASTE" || true)
for m in github-tile ghPrefillDone links-tile; do
  has "$P" "$m" && ok "github page: $m" || bad "github page: $m"
done

Z=$(curl -sS -m 10 "http://127.0.0.1:8090/paste/$ZONE_PASTE" || true)
has "$Z" ghzone && ok "zone page: ghzone tile" || bad "zone page: ghzone tile"

S=$(curl -sS -m 10 "http://127.0.0.1:8090/paste/$SELINUX_PASTE" || true)
has "$S" selinux-tile && ok "selinux page: tile" || bad "selinux page: tile"

K=$(curl -sS -m 10 "http://127.0.0.1:8090/paste/$ZKPERF_PASTE" || true)
has "$K" zkperf-tile && ok "zkperf page: tile" || bad "zkperf page: tile"

SS=$(curl -sS -m 10 http://127.64.4.1:8460/selinux/status || true)
has "$SS" gh_zone && ok "selinux status (zone)" || bad "selinux status (zone)"

NS=$(curl -sS -m 10 https://solana.solfunmeme.com/pastebin/gh-api/selinux/status || true)
has "$NS" kagenti_agents && ok "selinux status (via nginx)" || bad "selinux status (via nginx)"

ZS=$(curl -sS -m 10 "http://127.64.4.1:8460/zkperf/status" || true)
has "$ZS" bench-github-actions-api && ok "zkperf status (zone)" || bad "zkperf status (zone)"

ZV=$(curl -sS -m 10 -X POST http://127.64.4.1:8460/zkperf/verify || true)
has "$ZV" '"compliant":true' && ok "zkperf verify (zone)" || bad "zkperf verify (zone)"

H=$(curl -sS -m 10 http://127.64.4.1:8460/health || true)
has "$H" '"status":"ok"' && ok "gh-api health (zone)" || bad "gh-api health (zone)"

N=$(curl -sS -m 10 https://solana.solfunmeme.com/pastebin/gh-api/health || true)
has "$N" '"status":"ok"' && ok "gh-api health (via nginx)" || bad "gh-api health (via nginx)"

if [ "$fail" -eq 0 ]; then
  echo "DEPLOY OK — both feature sets live"
else
  echo "DEPLOY FAILED — markers missing. If the tree looks right, production was probably rebuilt from pastebin-gh-composite (its WIP strips the tiles); redeploy with ./deploy.sh" >&2
  exit 1
fi
