#!/usr/bin/env bash
# Sandbox check for the IPFS index and paste rendering.
#
# Runs kant-pastebin against a throwaway UUCP spool and a throwaway IPFS flatfs
# repo, so nothing here touches the real /mnt/data1/spool or /mnt/data1/ipfs.
# It then asserts, over HTTP:
#
#   1. /api/ipfs-index lists the seeded paste and reports its block available
#   2. /ipfs lists the same paste and offers a sandboxed Preview button
#   3. /ipfs/{cid} returns the exact block bytes, with a CSP sandbox on HTML
#   4. a paste whose title and body contain <script> is escaped, not executed
#   5. the Preview button renders through a sandbox="" iframe
#   6. with index.jsonl removed, the .meta sidecars are used instead
#
# Usage:
#   bash scripts/sandbox-ipfs-render.sh
#   PASTEBIN_BIN=result/bin/kant-pastebin bash scripts/sandbox-ipfs-render.sh
#   SANDBOX_PORT=8299 SANDBOX_KEEP=1 bash scripts/sandbox-ipfs-render.sh
#
# Requires: bash, curl, python3 (for the block/CID seed only).

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BIN=${PASTEBIN_BIN:-$ROOT/target/debug/kant-pastebin}
PORT=${SANDBOX_PORT:-8199}
BASE="http://127.0.0.1:$PORT"
KEEP=${SANDBOX_KEEP:-0}

if [[ ! -x "$BIN" ]]; then
  echo "sandbox: binary not found: $BIN" >&2
  echo "sandbox: build it first (cargo build, or nix build + PASTEBIN_BIN=result/bin/kant-pastebin)" >&2
  exit 2
fi
command -v python3 >/dev/null || { echo "sandbox: python3 is required" >&2; exit 2; }
command -v curl >/dev/null || { echo "sandbox: curl is required" >&2; exit 2; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/kant-sandbox.XXXXXX")
SPOOL=$WORK/spool
REPO=$WORK/ipfs
mkdir -p "$SPOOL" "$REPO/blocks" "$WORK/home" "$WORK/mesh"

SERVER_PID=
FAILED=0
cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  if [[ "$FAILED" == "0" && "$KEEP" != "1" ]]; then
    rm -rf "$WORK"
  else
    echo "sandbox: kept $WORK" >&2
  fi
}
trap cleanup EXIT

fail() {
  FAILED=1
  echo "FAIL: $*" >&2
  echo "--- server log (tail) ---" >&2
  tail -n 40 "$WORK/server.log" >&2 || true
  exit 1
}

# --- seed one flatfs block ------------------------------------------------
# The block is written the way go-ipfs/kubo lays out flatfs, and the CID is the
# block's own hash, so a fetch through /ipfs/{cid} proves the lookup path.
PAYLOAD=$WORK/block.html
printf '<html><body><script>alert("block")</script><p>sandbox block</p></body></html>' >"$PAYLOAD"
CID=$(python3 - "$REPO" "$PAYLOAD" <<'PY'
import base64, hashlib, os, sys

repo, payload = sys.argv[1], sys.argv[2]
data = open(payload, "rb").read()
mh = b"\x12\x20" + hashlib.sha256(data).digest()      # sha2-256 multihash
raw = b"\x01\x55" + mh                                # CIDv1, raw codec
cid = "b" + base64.b32encode(raw).decode().lower().rstrip("=")
key = base64.b32encode(mh).decode().rstrip("=")
os.makedirs(f"{repo}/blocks/{key[-3:-1]}", exist_ok=True)
with open(f"{repo}/blocks/{key[-3:-1]}/{key}.data", "wb") as fh:
    fh.write(data)
print(cid)
PY
)
[[ -n "$CID" ]] || fail "could not compute the seed CID"

# A well-formed CID nobody wrote a block for: the index must say "missing".
MISSING_CID=bafkreiaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

XSS_ID=20261112_000000_xss
cat >"$SPOOL/$XSS_ID.txt" <<'EOF'
--- 20261112_000000_xss ---
Title: "><script>alert('t')</script>
Description: sandbox escaping probe
Keywords: sandbox
CID: bafkdeadbeef
Witness: deadbeef
IPFS: bafkreiaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
DASL: 0x0
Reply-To: 

<script>alert(1)</script> & <img src=x onerror=alert(2)>
EOF

cat >"$SPOOL/index.jsonl" <<EOF
{"id":"$XSS_ID","title":"sandbox escaping probe","description":"probe","keywords":["sandbox"],"cid":"bafkdeadbeef","witness":"deadbeef","timestamp":"20261112_000000","size":84,"ipfs_cid":"$CID"}
{"id":"20261112_000001_missing","title":"no block here","description":"","keywords":[],"cid":"bafk0","witness":"","timestamp":"20261112_000001","size":12,"ipfs_cid":"$MISSING_CID"}
{"id":"20261112_000002_nocid","title":"no ipfs at all","description":"","keywords":[],"cid":"bafk1","witness":"","timestamp":"20261112_000002","size":5}
EOF

# Only used by the fallback phase (index.jsonl moved aside).
cat >"$SPOOL/20261112_000003_metaonly.tar.gz.meta" <<EOF
--- 20261112_000003_metaonly ---
Title: meta only post
Description: sidecar fallback
Mime: application/gzip
CID: bafkmeta
IPFS: $CID
Size: 99
EOF

# --- start the server -----------------------------------------------------
env -i \
  PATH="$PATH" \
  HOME="$WORK/home" \
  UUCP_SPOOL="$SPOOL" \
  IPFS_PATH="$REPO" \
  BIND_ADDR="127.0.0.1:$PORT" \
  BASE_PATH="" \
  BASE_URL="$BASE" \
  TILES_DIR="" \
  MESH_DATA_DIR="$WORK/mesh" \
  RUST_LOG=warn \
  "$BIN" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

ready=0
for _ in $(seq 1 100); do
  if curl -fsS -m 2 "$BASE/health" >/dev/null 2>&1; then ready=1; break; fi
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then fail "server exited during startup"; fi
  sleep 0.1
done
[[ "$ready" == "1" ]] || fail "server did not answer /health on $BASE"

get() { curl -fsS -m 10 "$BASE$1" || fail "GET $1 failed"; }
want() {
  local what=$1 url=$2 needle=$3 body
  body=$(get "$url")
  grep -qF -- "$needle" <<<"$body" || fail "$what: $url is missing: $needle"
}
reject() {
  local what=$1 url=$2 needle=$3 body
  body=$(get "$url")
  if grep -qF -- "$needle" <<<"$body"; then fail "$what: $url contains forbidden: $needle"; fi
}

# 1. the JSON index
want "api index" "/api/ipfs-index?q=sandbox" "\"source\":\"index.jsonl\""
want "api index" "/api/ipfs-index?q=sandbox" "$CID"
want "api index" "/api/ipfs-index?q=sandbox" "\"available\":true"
want "api index" "/api/ipfs-index?q=missing" "\"available\":false"

# 2. the HTML index and its preview affordance
want "ipfs page" "/ipfs" "IPFS index"
want "ipfs page" "/ipfs?q=sandbox" "$CID"
want "ipfs page" "/ipfs" "sandbox=\"\""                  # iframe is sandboxed
want "ipfs page" "/ipfs" "onclick=\"openPreview(this.dataset.cid)\""
want "ipfs page" "/ipfs" "not in local repo"             # missing block is called out

# 3. the block itself, byte for byte
curl -fsS -m 10 -o "$WORK/fetched.bin" "$BASE/ipfs/$CID" || fail "GET /ipfs/$CID failed"
cmp -s "$PAYLOAD" "$WORK/fetched.bin" || fail "block bytes differ from the seeded payload"
headers=$(curl -fsS -m 10 -D - -o /dev/null "$BASE/ipfs/$CID")
grep -qi 'content-security-policy:.*sandbox' <<<"$headers" \
  || fail "HTML block is served without a CSP sandbox"
grep -qi 'x-content-type-options: nosniff' <<<"$headers" \
  || fail "block is served without nosniff"

# 4. escaping: markup in a title and body is text, not elements
want "escaped body" "/paste/$XSS_ID" '&lt;script&gt;alert(1)&lt;/script&gt;'
want "escaped body" "/paste/$XSS_ID" '&amp; &lt;img src=x onerror=alert(2)&gt;'
want "escaped title" "/paste/$XSS_ID" '&lt;script&gt;alert(&#39;t&#39;)&lt;/script&gt;'
reject "escaped body" "/paste/$XSS_ID" '<script>alert(1)</script>'
reject "escaped title" "/paste/$XSS_ID" '<script>alert('
# the title reaches the script block as a JSON literal, so no quote can break out
want "js literal title" "/paste/$XSS_ID" 'const title = "\"\u003e\u003cscript\u003e'

# 5. the Preview button exists and its iframe is sandboxed in the page JS
want "preview button" "/paste/$XSS_ID" 'onclick="showPreview()"'
want "preview button" "/paste/$XSS_ID" "frame.setAttribute('sandbox', '')"
want "preview button" "/paste/$XSS_ID" 'buildPreviewDocument'

# 6. fallback to .meta sidecars when index.jsonl is absent
mv "$SPOOL/index.jsonl" "$SPOOL/index.jsonl.hidden"
want "meta fallback" "/api/ipfs-index" "\"source\":\"spool metadata\""
want "meta fallback" "/api/ipfs-index" "20261112_000003_metaonly.tar.gz"
mv "$SPOOL/index.jsonl.hidden" "$SPOOL/index.jsonl"

echo "sandbox: all checks passed (binary $BIN, cid $CID)"
