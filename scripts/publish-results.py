#!/usr/bin/env python3
"""Publish collected results to IPFS and update the archive manifest.

Each result file is stored as a raw IPFS block (CIDv1, raw codec, sha2-256)
on the pastebin node with the token-gated block API, then pinned:

  PUT  {api}/api/ipfs/block/{cid}   x-ipfs-token: ...
  POST {api}/api/ipfs/pin/{cid}     x-ipfs-token: ...
  GET  {api}/api/ipfs/block/{cid}   verify bytes

The bytes are also copied to <items>/<cid>, and <manifest>.json gets one entry
per CID with title, kind, media type, sha256, bytes, source and gateway URL.

The token is read from IPFS_WRITE_TOKEN and is never printed.  Use --dry-run
to update the local manifest and items without network writes.

  python3 scripts/publish-results.py --results build/archive-results
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path


def raw_cid(data: bytes) -> str:
    raw = bytes([0x01, 0x55, 0x12, 0x20]) + hashlib.sha256(data).digest()
    return "b" + base64.b32encode(raw).decode("ascii").lower().rstrip("=")


def atomic_write(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_bytes(data)
    os.replace(tmp, path)


def request(url: str, token: str, data: bytes | None = None, method: str = "GET") -> tuple[int, bytes]:
    headers = {"x-ipfs-token": token}
    if data is not None:
        headers["content-type"] = "application/octet-stream"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read()


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Upload results to IPFS and update the archive manifest.")
    ap.add_argument("--results", default="build/archive-results", help="staging dir with staging.json")
    ap.add_argument("--manifest", default="archive/manifest.json")
    ap.add_argument("--items", default="archive/items")
    ap.add_argument("--api", default="", help="optional local IPFS node API for PUT/pin; empty means update manifest only")
    ap.add_argument("--gateway-url", default=os.environ.get("ARCHIVE_GATEWAY_URL", "https://kant-archive.jmikedupont2.workers.dev/ipfs"))
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args(argv)

    results = Path(args.results)
    staging_path = results / "staging.json"
    if not staging_path.is_file():
        print(f"error: staging manifest not found: {staging_path}", file=sys.stderr)
        return 2
    staging = json.loads(staging_path.read_text())
    source = staging.get("source", {})
    created_at = staging.get("created_at") or datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")

    token = os.environ.get("IPFS_WRITE_TOKEN", "")
    api = args.api.rstrip("/")
    upload = bool(api) and not args.dry_run
    if upload and not token:
        print("error: IPFS_WRITE_TOKEN is not set", file=sys.stderr)
        return 2
    gateway = args.gateway_url.rstrip("/")

    manifest_path = Path(args.manifest)
    items_dir = Path(args.items)
    if manifest_path.is_file():
        manifest = json.loads(manifest_path.read_text())
    else:
        manifest = {"schema": 1, "items": []}
    old_entries = [e for e in manifest.get("items", []) if isinstance(e, dict)]

    new_entries = []
    for item in staging.get("items", []):
        src = results / item["file"]
        if not src.is_file():
            print(f"error: result file missing: {src}", file=sys.stderr)
            return 2
        data = src.read_bytes()
        cid = raw_cid(data)
        sha = hashlib.sha256(data).hexdigest()
        if upload:
            status, body = request(f"{api}/api/ipfs/block/{cid}", token, data=data, method="PUT")
            if status != 200:
                print(f"error: PUT block {cid} failed: HTTP {status}: {body[:200]!r}", file=sys.stderr)
                return 1
            status, body = request(f"{api}/api/ipfs/pin/{cid}", token, data=b"", method="POST")
            if status != 200:
                print(f"error: pin {cid} failed: HTTP {status}: {body[:200]!r}", file=sys.stderr)
                return 1
            status, body = request(f"{api}/api/ipfs/block/{cid}", token)
            if status != 200 or body != data:
                print(f"error: read-back of {cid} failed (HTTP {status}, {len(body)} bytes)", file=sys.stderr)
                return 1
        atomic_write(items_dir / cid, data)
        entry = {
            "cid": cid,
            "sha256": sha,
            "bytes": len(data),
            "kind": item.get("kind", "report"),
            "media_type": item.get("media_type", "application/octet-stream"),
            "title": item.get("title", item["file"]),
            "created_at": created_at,
            "source": source,
            "ipfs_url": f"{gateway}/{cid}",
        }
        new_entries.append(entry)

    # Newest first, deduplicated by CID (a new entry replaces the old one).
    new_cids = {e["cid"] for e in new_entries}
    merged = new_entries + [e for e in old_entries if e.get("cid") and e["cid"] not in new_cids]
    seen = set()
    merged = [e for e in merged if not (e["cid"] in seen or seen.add(e["cid"]))]
    manifest = {
        "schema": 1,
        "updated_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "items": merged,
    }
    atomic_write(manifest_path, (json.dumps(manifest, indent=2, sort_keys=False) + "\n").encode())

    print(
        json.dumps(
            {
                "dry_run": args.dry_run,
                "uploaded": upload,
                "manifest": str(manifest_path),
                "items": len(new_entries),
                "published": [
                    {"cid": e["cid"], "bytes": e["bytes"], "kind": e["kind"], "title": e["title"], "ipfs_url": e["ipfs_url"]}
                    for e in new_entries
                ],
            },
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
