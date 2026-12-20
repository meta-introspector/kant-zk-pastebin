#!/usr/bin/env python3
"""Sync archived results into the local IPFS node (run on the host).

Reads archive/manifest.json and archive/items/<cid>, stores each missing block
with the token-gated block API, pins it, and verifies the bytes.  The token is
read from IPFS_WRITE_TOKEN and never printed.

  python3 scripts/sync-archive-ipfs.py --api http://127.0.0.1:8090
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path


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
    ap = argparse.ArgumentParser(description="Sync archive items into the local IPFS node.")
    ap.add_argument("--manifest", default="archive/manifest.json")
    ap.add_argument("--items", default="archive/items")
    ap.add_argument("--api", default=os.environ.get("PASTEBIN_API", "http://127.0.0.1:8090"))
    args = ap.parse_args(argv)
    token = os.environ.get("IPFS_WRITE_TOKEN", "")
    if not token:
        print("error: IPFS_WRITE_TOKEN is not set", file=sys.stderr)
        return 2
    api = args.api.rstrip("/")
    manifest = json.loads(Path(args.manifest).read_text())
    synced, already, failed = [], [], []
    for item in manifest.get("items", []):
        cid = item.get("cid")
        if not cid:
            continue
        src = Path(args.items) / cid
        if not src.is_file():
            failed.append({"cid": cid, "error": "local item file missing"})
            continue
        data = src.read_bytes()
        status, got = request(f"{api}/api/ipfs/block/{cid}", token)
        if status == 200 and got == data:
            already.append(cid)
            continue
        status, body = request(f"{api}/api/ipfs/block/{cid}", token, data=data, method="PUT")
        if status != 200:
            failed.append({"cid": cid, "error": f"PUT HTTP {status}: {body[:160]!r}"})
            continue
        status, body = request(f"{api}/api/ipfs/pin/{cid}", token, data=b"", method="POST")
        if status != 200:
            failed.append({"cid": cid, "error": f"pin HTTP {status}: {body[:160]!r}"})
            continue
        status, got = request(f"{api}/api/ipfs/block/{cid}", token)
        if status != 200 or got != data:
            failed.append({"cid": cid, "error": f"read-back failed: HTTP {status}, {len(got)} bytes"})
            continue
        synced.append(cid)
    print(json.dumps({"api": api, "synced": synced, "already": already, "failed": failed}, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
