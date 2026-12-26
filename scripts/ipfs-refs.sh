#!/usr/bin/env bash
# ipfs-refs.sh — CI/CD for the pastebin's IPFS references.
#
# One script, five commands, no GitHub-only assumptions: the workflow in
# .github/workflows/ipfs-cicd.yml calls `... <command>`, and the same commands
# run inside a chroot jail (set UUCP_SPOOL/IPFS_PATH and use `all`).
#
#   export    Build refs.json: every paste that carries an IPFS CID, either
#             from a spool index.jsonl (host, chroot) or by paging the running
#             service's /api/ipfs-index (GitHub-hosted runner).
#   verify    Check the export: total, availability, missing list, threshold.
#   pin       Ask the pastebin's own IPFS node to mirror every referenced CID
#             (it fetches missing children from public gateways, verifies each
#             block against its CID, then pins). No kubo anywhere.
#   publish   Upload refs.json + verify.json to Cloudflare R2 (and KV when set).
#   all       export, verify, pin, publish — the chroot path.
#
# Environment (all optional except the credentials for the command you run):
#   IPFS_REFS_SOURCE    index.jsonl path, or an /api/ipfs-index URL.
#                       Defaults to $UUCP_SPOOL/index.jsonl when that file
#                       exists, else $PASTEBIN_INDEX_URL.
#   PASTEBIN_INDEX_URL  default https://solana.solfunmeme.com/pastebin/api/ipfs-index
#   IPFS_REFS_OUT       default build/ipfs-refs
#   IPFS_REFS_PAGE      page size when reading over HTTP (default 500, max 500)
#   MIN_AVAILABLE_PCT   verify fails below this percentage (default 85)
#   REQUIRE_AVAILABILITY 1 to fail verify when the source carries no availability
#   PASTEBIN_API        service base URL for `pin`; defaults to PASTEBIN_INDEX_URL
#                       without its /api/ipfs-index suffix
#   IPFS_WRITE_TOKEN    token for POST /api/ipfs/mirror (required by `pin`)
#   PIN_LIMIT           cap CIDs per run (default 0 = all)
#   PIN_BATCH           CIDs per mirror request (default 50, node max 200)
#   PIN_DRY_RUN         1 to list what would be mirrored
#   CF_R2_BUCKET        default kant-ipfs-refs
#   CF_R2_KEY           default ipfs-refs.json (verify report gets .verify.json)
#   CF_KV_NAMESPACE_ID  when set, also write the KV key in CF_KV_KEY
#   CF_KV_KEY           default ipfs-refs
#   CLOUDFLARE_API_TOKEN / CLOUDFLARE_ACCOUNT_ID  required by `publish`
#   PUBLISH_DRY_RUN     1 to print the wrangler commands instead of running them
#
# Exit codes: 0 success, 1 failed check or command, 2 bad usage.

set -euo pipefail

CMD="${1:-}"
[ -n "$CMD" ] || { sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 2; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
OUT="${IPFS_REFS_OUT:-$ROOT/build/ipfs-refs}"
mkdir -p "$OUT"
# One scratch dir for the whole run. A RETURN trap would outlive the function
# that set it and fire on the next return with its variables long gone (which
# `set -u` turns into "tmp: unbound variable").
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
REFS="$OUT/refs.json"
VERIFY="$OUT/verify.json"
MISSING="$OUT/missing.txt"

PASTEBIN_INDEX_URL="${PASTEBIN_INDEX_URL:-https://solana.solfunmeme.com/pastebin/api/ipfs-index}"
PASTEBIN_API="${PASTEBIN_API:-${PASTEBIN_INDEX_URL%/api/ipfs-index}}"
PAGE="${IPFS_REFS_PAGE:-500}"
MIN_AVAILABLE_PCT="${MIN_AVAILABLE_PCT:-85}"
PIN_BATCH="${PIN_BATCH:-50}"
CF_R2_BUCKET="${CF_R2_BUCKET:-kant-ipfs-refs}"
CF_R2_KEY="${CF_R2_KEY:-ipfs-refs.json}"
CF_KV_NAMESPACE_ID="${CF_KV_NAMESPACE_ID:-}"
CF_KV_KEY="${CF_KV_KEY:-ipfs-refs}"

log()  { printf '[ipfs-refs] %s\n' "$*" >&2; }
die()  { printf '[ipfs-refs] error: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "missing required tool: $1"; }

need jq
need curl

# The spool catalogue when this runs on the host/inside the jail, else the
# running service. A URL source has per-row availability computed by the
# service against the real flatfs repo, which is why CI prefers it.
# Resolve once: a URL, an index.jsonl path, or a spool directory (which then
# means its index.jsonl). `$UUCP_SPOOL/index.jsonl` wins over the public URL so
# host and chroot runs never depend on the network.
source_ref() {
  local src="${IPFS_REFS_SOURCE:-}"
  if [ -n "$src" ]; then
    case "$src" in
      http://*|https://*) printf '%s' "$src" ;;
      *) if [ -d "$src" ]; then printf '%s/index.jsonl' "${src%/}"; else printf '%s' "$src"; fi ;;
    esac
    return 0
  fi
  if [ -n "${UUCP_SPOOL:-}" ] && [ -f "${UUCP_SPOOL}/index.jsonl" ]; then
    printf '%s/index.jsonl' "${UUCP_SPOOL%/}"
    return 0
  fi
  printf '%s' "$PASTEBIN_INDEX_URL"
}

source_kind() {
  case "$(source_ref)" in
    http://*|https://*) echo url ;;
    *) echo file ;;
  esac
}

export_from_file() {
  local index="$1"
  [ -f "$index" ] || die "no such catalogue: $index"
  jq -s --arg source "$index" --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '
    [ .[]
      | select(type == "object")
      | select((.ipfs_cid // "") | length > 0)
      | { id, ipfs_cid, title: (.title // ""), timestamp: (.timestamp // ""),
          size: (.size // 0), available: null }
    ]
    | { generated_at: $now, source: $source, total: length, refs: . }
  ' -c < <(tr -d '\r' < "$index") > "$REFS"
}

export_from_url() {
  local url="$1"
  local offset=0 matched=0 page_count=0
  : > "$WORK/refs.jsonl"
  while :; do
    local body="$WORK/page.json"
    curl -fsS --max-time 120 --retry 3 --retry-delay 2 \
      "$url?limit=$PAGE&offset=$offset" -o "$body" \
      || die "fetch failed: $url?limit=$PAGE&offset=$offset"
    matched="$(jq -r '.matched // 0' "$body")"
    page_count="$(jq -r '.count // 0' "$body")"
    jq -c '.results[]? | { id, ipfs_cid, title: (.title // ""), timestamp: (.timestamp // ""),
                          size: (.size // 0), available: (.available // false) }' \
      "$body" >> "$WORK/refs.jsonl"
    offset=$((offset + page_count))
    [ "$page_count" -gt 0 ] || break
    [ "$offset" -lt "$matched" ] || break
  done
  jq -s --arg source "$url" --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '
    { generated_at: $now, source: $source, total: length, refs: . }
  ' -c "$WORK/refs.jsonl" > "$REFS"
  log "paged $matched matches in $(( (offset + PAGE - 1) / PAGE )) request(s)"
}

cmd_export() {
  local source; source="$(source_ref)"
  case "$(source_kind)" in
    file) log "exporting from catalogue $source"; export_from_file "$source" ;;
    url)  log "exporting from service $source"; export_from_url "$source" ;;
  esac
  local total; total="$(jq -r '.total' "$REFS")"
  [ "$total" -gt 0 ] || die "export produced no references"
  log "wrote $REFS ($total refs)"
}

cmd_verify() {
  [ -f "$REFS" ] || die "no $REFS — run export first"
  local total known_available unknown
  total="$(jq -r '.total' "$REFS")"
  known_available="$(jq -r '[.refs[] | select(.available == true)] | length' "$REFS")"
  unknown="$(jq -r '[.refs[] | select(.available == null)] | length' "$REFS")"
  jq -r '.refs[] | select(.available == false) | "\(.ipfs_cid)\t\(.id)"' "$REFS" > "$MISSING"

  local verdict="ok" reason=""
  if [ "$unknown" -gt 0 ]; then
    verdict="unknown"
    reason="source carries no block availability ($unknown of $total rows)"
    if [ "${REQUIRE_AVAILABILITY:-0}" = "1" ]; then
      verdict="failed"
      reason="$reason, and REQUIRE_AVAILABILITY=1"
    fi
  else
    local pct
    pct="$(awk -v a="$known_available" -v t="$total" 'BEGIN { printf "%.1f", (t ? 100 * a / t : 0) }')"
    if awk -v p="$pct" -v m="$MIN_AVAILABLE_PCT" 'BEGIN { exit !(p + 0 < m + 0) }'; then
      verdict="failed"
      reason="available $pct% is below MIN_AVAILABLE_PCT=$MIN_AVAILABLE_PCT"
    fi
  fi

  jq -n --arg verdict "$verdict" --arg reason "$reason" --argjson total "$total" \
        --argjson available "$known_available" --argjson unknown "$unknown" \
        --arg generated_at "$(jq -r '.generated_at' "$REFS")" \
        --arg source "$(jq -r '.source' "$REFS")" \
        --arg min "$MIN_AVAILABLE_PCT" \
        '{ verdict: $verdict, reason: $reason, total: $total, available: $available,
           unknown: $unknown, missing: ($total - $available - $unknown),
           min_available_pct: ($min | tonumber), generated_at: $generated_at,
           source: $source }' > "$VERIFY"

  log "verify: $(jq -c '{verdict,total,available,unknown,missing,reason}' "$VERIFY")"
  [ "$verdict" = "failed" ] && exit 1
  return 0
}

# Mirror the referenced CIDs into the pastebin's own node.
#
# The node does the work: for each CID it walks the dag-pb links, fetches what
# is missing from the gateways, verifies every block against its CID before
# storing it, and pins the root only once the DAG is complete. This script
# just feeds it the list in batches and reports what came back.
#
# A CID no gateway serves is reported in pin-failed.txt and does not fail the
# run: the refs job is the availability gate, this one improves it.
cmd_pin() {
  [ -f "$REFS" ] || die "no $REFS — run export first"
  local api="$PASTEBIN_API"
  [ -n "${IPFS_WRITE_TOKEN:-}" ] \
    || die "IPFS_WRITE_TOKEN is not set; $api/api/ipfs/mirror needs it"
  curl -fsS --max-time 20 "$api/api/ipfs/stats" >/dev/null 2>&1 \
    || die "no IPFS node at $api/api/ipfs/stats"

  jq -r '.refs | sort_by(.timestamp) | .[] | .ipfs_cid' "$REFS" \
    | sort -u > "$OUT/all-cids.txt"
  local limit="${PIN_LIMIT:-0}"
  if [ "$limit" -gt 0 ]; then
    head -n "$limit" "$OUT/all-cids.txt" > "$OUT/unpinned.txt"
  else
    cp "$OUT/all-cids.txt" "$OUT/unpinned.txt"
  fi
  local todo; todo="$(wc -l < "$OUT/unpinned.txt" | tr -d ' ')"
  log "pin: $todo CID(s) to mirror into $api"

  if [ "${PIN_DRY_RUN:-0}" = "1" ]; then
    log "pin: dry run, nothing sent"; return 0
  fi

  : > "$OUT/pin-failed.txt"
  rm -f "$WORK"/mirror-*.json
  split -l "$PIN_BATCH" "$OUT/unpinned.txt" "$WORK/batch-"
  local n=0 batch payload response
  for batch in "$WORK"/batch-*; do
    [ -e "$batch" ] || continue
    n=$((n + 1))
    payload="$(jq -R -s 'split("\n") | map(select(length > 0)) | {cids: .}' < "$batch")"
    response="$WORK/mirror-$n.json"
    curl -fsS --max-time 900 --retry 2 --retry-delay 5 \
      -X POST "$api/api/ipfs/mirror" \
      -H "content-type: application/json" \
      -H "x-ipfs-token: $IPFS_WRITE_TOKEN" \
      --data-binary "$payload" -o "$response" \
      || die "mirror request failed for batch $n"
  done

  jq -s '
    { requests: length,
      requested:  (map(.report.requested)    | add),
      pinned:     (map(.report.pinned)       | add),
      already_pinned: (map(.report.already_pinned) | add),
      fetched_blocks: (map(.report.fetched_blocks) | add),
      fetched_bytes:  (map(.report.fetched_bytes)  | add),
      failed: [ .[] | .report.failed[] ] }
  ' "$WORK"/mirror-*.json > "$OUT/pin-report.json"
  jq -r '.failed[] | "\(.cid)\t\(.error)"' "$OUT/pin-report.json" > "$OUT/pin-failed.txt"
  log "pin: $(jq -c '{pinned,already_pinned,fetched_blocks,fetched_bytes,failed:(.failed|length)}' "$OUT/pin-report.json")"
  return 0
}

cmd_publish() {
  [ -f "$REFS" ] || die "no $REFS — run export first"
  local run=(npx --yes wrangler)
  if [ "${PUBLISH_DRY_RUN:-0}" = "1" ]; then
    run=(echo "would run: npx wrangler")
  fi
  [ -n "${CLOUDFLARE_API_TOKEN:-}" ] || [ "${PUBLISH_DRY_RUN:-0}" = "1" ] \
    || die "CLOUDFLARE_API_TOKEN is not set"

  "${run[@]}" r2 object put "$CF_R2_BUCKET/$CF_R2_KEY" --file "$REFS" --remote
  if [ -f "$VERIFY" ]; then
    "${run[@]}" r2 object put "$CF_R2_BUCKET/${CF_R2_KEY%.json}.verify.json" \
      --file "$VERIFY" --remote
  fi
  if [ -n "$CF_KV_NAMESPACE_ID" ]; then
    "${run[@]}" kv key put --namespace-id "$CF_KV_NAMESPACE_ID" "$CF_KV_KEY" \
      --path "$REFS" --remote
  fi
  log "publish: r2://$CF_R2_BUCKET/$CF_R2_KEY"
}

case "$CMD" in
  export)  cmd_export ;;
  verify)  cmd_verify ;;
  pin)     cmd_pin ;;
  publish) cmd_publish ;;
  all)     cmd_export; cmd_verify; cmd_pin; cmd_publish ;;
  -h|--help|help) sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' ;;
  *) die "unknown command '$CMD' (export|verify|pin|publish|all)" ;;
esac
