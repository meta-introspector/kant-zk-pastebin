#!/usr/bin/env bash
# Publish nix build outputs to nora (raw package) and IPFS (kant-ipfs).
#
#   bash scripts/nix-publish-nora-ipfs.sh /nix/store/<hash>-kant-ipfs [MORE...]
#
# For each store path:
#   - hash it with `nix hash path` (sha256-<base32>, the NAR hash)
#   - tar.gz the store path
#   - PUT the tarball to <nora>/raw/nix/<name>/<nar hash>.tar.gz
#   - POST the tarball to <kant-ipfs>/api/ipfs/add -> CID (stored, pinned,
#     provided by kant-ipfs)
#   - append one JSON line to the manifest
# The manifest goes to <nora>/raw/nix/manifest.jsonl and to IPFS.
#
# The nix store path is the origin: nora and IPFS receive the exact tarball
# of /nix/store/<hash>-<name> (CRQ-2026-12-20-001).
set -euo pipefail

NORA_URL="${NORA_URL:-http://127.0.0.1:4000}"
IPFS_URL="${IPFS_URL:-http://127.0.0.1:8094}"
MANIFEST="${MANIFEST:-/tmp/nix-nora-ipfs-manifest.jsonl}"
WORK="${WORK:-$(mktemp -d)}"
# Seed the manifest with what nora already holds so a later publish adds rows
# instead of replacing the earlier ones.
if ! curl -fsS --max-time 5 "$NORA_URL/raw/nix/manifest.jsonl" -o "$MANIFEST" 2>/dev/null; then
  : > "$MANIFEST"
fi

# nora's raw PUT creates new keys and answers 409 for an existing one unless
# the request proves it means to replace it: If-Match: * overwrites (raw.rs).
# Artifacts are addressed by NAR hash, so a 409 there is the same bytes again.
nora_put() {
  local key="$1" file="$2" code
  code="$(curl -s -o /dev/null -w '%{http_code}' -T "$file" "$NORA_URL/raw/$key")"
  if [ "$code" = 409 ]; then
    code="$(curl -s -o /dev/null -w '%{http_code}' -H 'If-Match: *' -T "$file" "$NORA_URL/raw/$key")"
  fi
  printf '%s' "$code"
}

if [ "$#" -eq 0 ]; then
  echo "usage: $0 OUT_PATH..." >&2
  exit 2
fi

if ! curl -fsS --max-time 5 "$NORA_URL/health" >/dev/null 2>&1; then
  echo "nora is not reachable at $NORA_URL" >&2
  exit 1
fi
if ! curl -fsS --max-time 5 "$IPFS_URL/health" >/dev/null 2>&1; then
  echo "kant-ipfs is not reachable at $IPFS_URL" >&2
  exit 1
fi

for out in "$@"; do
  out="${out%/}"
  if [ ! -d "$out" ]; then
    echo "skip (not a directory): $out" >&2
    continue
  fi
  base="$(basename "$out")"
  # store name: <32-char hash>-<pname>-<version>; drop the hash and version
  name="$(printf '%s' "$base" | sed -E 's/^[0-9a-z]{32}-//; s/-[0-9][0-9.]*$//')"
  # base32 without padding: no '/' or '+' (the default SRI base64 has both)
  nar="$(nix hash path --base32 "$out")"
  tar="$WORK/$name-$nar.tar.gz"
  # Deterministic tarball: the same NAR hash must give the same bytes/CID.
  # Store file mtimes differ between rebuilds, so zero them and gzip -n.
  tar -C "$(dirname "$out")" --sort=name --mtime='@0' --owner=0 --group=0 \
      --numeric-owner -cf - "$base" | gzip -n > "$tar"
  key="nix/$name/$nar.tar.gz"
  code="$(nora_put "$key" "$tar")"
  echo "nora $key -> HTTP $code"
  case "$code" in
    200|201|204) ;;
    *) echo "nora push failed for $key" >&2; exit 1 ;;
  esac
  cid="$(curl -fsS -X POST --data-binary @"$tar" "$IPFS_URL/api/ipfs/add" \
    | python3 -c 'import sys,json; print(json.load(sys.stdin)["cid"])')"
  echo "ipfs $cid -> $key"
  size="$(stat -c %s "$tar")"
  python3 - "$name" "$out" "$nar" "$size" "$NORA_URL/raw/$key" "$cid" >> "$MANIFEST" <<'PY'
import json, sys
name, store_path, nar, size, nora, cid = sys.argv[1:7]
print(json.dumps({"name": name, "store_path": store_path, "nar_hash": nar,
                  "bytes": int(size), "nora": nora, "cid": cid}))
PY
done

# Keep one row per artifact. A re-publish seeds the remote manifest and appends
# the same (name, nar hash, cid) rows again; drop earlier duplicates, keep the
# newest row and first-seen order.
python3 - "$MANIFEST" <<'PY'
import json, sys
path = sys.argv[1]
seen, order = {}, []
for line in open(path):
    line = line.strip()
    if not line:
        continue
    try:
        row = json.loads(line)
    except Exception:
        continue
    key = (row.get("name"), row.get("nar_hash"))
    if key not in seen:
        order.append(key)
    seen[key] = line
with open(path, "w") as out:
    for key in order:
        out.write(seen[key] + "\n")
PY

mkey="nix/manifest.jsonl"
mcode="$(nora_put "$mkey" "$MANIFEST")"
echo "nora $mkey -> HTTP $mcode"
case "$mcode" in
  200|201|204) ;;
  *) echo "nora push failed for $mkey" >&2; exit 1 ;;
esac
mcid="$(curl -fsS -X POST --data-binary @"$MANIFEST" "$IPFS_URL/api/ipfs/add" \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["cid"])')"
echo "ipfs manifest $mcid"
