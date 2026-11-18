#!/usr/bin/env bash
# cloudflare-deploy.sh — deploy server/wrangler.toml and record what happened.
#
#   scripts/cloudflare-deploy.sh            # deploy, verify /health, write receipt
#   scripts/cloudflare-deploy.sh --dry-run  # whoami only, change nothing
#
# The token comes from the sops registry (the age recipient, so no pinentry).
# A registry in the main checkout is used when this is a linked worktree, since
# `.sops/` is deliberately untracked and exists once per clone.
#
# On success the script writes state/deploy/cloudflare.json. That receipt is
# what /hydration reads: the report says "deployed" because a deploy recorded
# it with a version id and a date, not because a script file exists.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORKER="kant-zk-relay-wasm"
STATE="${KANT_CLOUDFLARE_STATE:-$HERE/state/deploy/cloudflare.json}"

# Where the registry lives. This checkout may be a linked worktree, whose
# common git dir is the main clone; `.sops/` is untracked, so it exists only
# there. git reports the common dir as an absolute path.
registry_root=""
if [ -f "$HERE/.sops/registry.sops.yaml" ]; then
    registry_root="$HERE"
else
    common="$(git -C "$HERE" rev-parse --git-common-dir 2>/dev/null || true)"
    case "$common" in
        /*) candidate="$(cd "$common/.." 2>/dev/null && pwd || true)" ;;
        "") candidate="" ;;
        *)  candidate="$(cd "$HERE/$common/.." 2>/dev/null && pwd || true)" ;;
    esac
    if [ -n "$candidate" ] && [ -f "$candidate/.sops/registry.sops.yaml" ]; then
        registry_root="$candidate"
    fi
fi
if [ -z "$registry_root" ]; then
    printf 'cloudflare-deploy: no .sops/registry.sops.yaml here or in the common git dir\n' >&2
    exit 1
fi
export SOPS_REPO_ROOT="${SOPS_REPO_ROOT:-$registry_root}"

run() {
    (
        cd "$HERE/server"
        "$HERE/scripts/sops-run.sh" npx --no-install wrangler "$@"
    )
}

if [ "${1:-}" = "--dry-run" ]; then
    run whoami
    exit 0
fi

output="$(mktemp)"
trap 'rm -f "$output"' EXIT
run deploy | tee "$output"

url="$(grep -oE 'https://[a-z0-9.-]+\.workers\.dev' "$output" | head -1)"
version="$(grep -oE 'Current Version ID: [0-9a-f-]{8,}' "$output" | awk '{print $NF}' | head -1)"
account="$(grep -oE 'account_id = "[0-9a-f]+"' "$HERE/server/wrangler.toml" | cut -d'"' -f2)"

if [ -z "$url" ]; then
    printf 'cloudflare-deploy: deploy output carried no workers.dev URL\n' >&2
    exit 1
fi

# The worker serving its own health endpoint is the check that the receipt is
# about something running, not just something uploaded.
if ! curl -fsS --max-time 20 "$url/health" >/dev/null; then
    printf 'cloudflare-deploy: %s/health did not answer; receipt not written\n' "$url" >&2
    exit 1
fi

mkdir -p "$(dirname "$STATE")"
python3 - "$STATE" "$WORKER" "$url" "$version" "$account" <<'PY'
import json, sys, datetime
state, worker, url, version, account = sys.argv[1:6]
json.dump(
    {
        "worker": worker,
        "url": url,
        "version_id": version,
        "account_id": account,
        "source": "server/wrangler.toml",
        "deployed_at": datetime.datetime.now(datetime.timezone.utc)
        .replace(microsecond=0)
        .isoformat()
        .replace("+00:00", "Z"),
    },
    open(state, "w"),
    indent=2,
)
open(state, "a").write("\n")
PY

printf 'deployed %s → %s (version %s)\nreceipt: %s\n' "$WORKER" "$url" "$version" "$STATE"
