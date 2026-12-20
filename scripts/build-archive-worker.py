#!/usr/bin/env python3
"""Build the kant-archive Worker assets from the archive manifest.

  python3 scripts/build-archive-worker.py \
    --manifest archive/manifest.json --items archive/items --out build/archive-worker
  # after `wrangler deploy`:
  python3 scripts/build-archive-worker.py ... --verify-only

The output directory holds worker.js (from archive-worker/worker.js),
wrangler.toml, and assets/{manifest.json,files/<cid>}.  No secrets are read.
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

DEFAULT_GATEWAY = "https://kant-archive.jmikedupont2.workers.dev/ipfs"


def build(manifest_path: Path, items_dir: Path, out_dir: Path, worker_src: Path) -> dict:
    manifest = json.loads(manifest_path.read_text()) if manifest_path.is_file() else {"items": []}
    items = manifest.get("items", [])
    if out_dir.exists():
        shutil.rmtree(out_dir)
    assets = out_dir / "assets"
    files = assets / "files"
    files.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(worker_src, out_dir / "worker.js")
    (out_dir / "wrangler.toml").write_text(
        "\n".join(
            [
                'name = "kant-archive"',
                'main = "worker.js"',
                'compatibility_date = "2026-01-01"',
                "workers_dev = true",
                "",
                "[assets]",
                'directory = "./assets"',
                'binding = "ASSETS"',
                "",
            ]
        )
    )
    worker_manifest = {}
    copied = 0
    missing = []
    for item in items:
        cid = item.get("cid")
        if not cid:
            continue
        worker_manifest[cid] = {
            "type": item.get("media_type", "application/octet-stream"),
            "bytes": item.get("bytes", 0),
            "sha256": item.get("sha256", ""),
        }
        src = items_dir / cid
        if src.is_file():
            shutil.copyfile(src, files / cid)
            copied += 1
        else:
            missing.append(cid)
    (assets / "manifest.json").write_text(json.dumps(worker_manifest, indent=2, sort_keys=True) + "\n")
    return {"out": str(out_dir), "items": len(worker_manifest), "files": copied, "missing": missing}


def verify(manifest_path: Path, items_dir: Path, gateway: str) -> int:
    manifest = json.loads(manifest_path.read_text()) if manifest_path.is_file() else {"items": []}
    gateway = gateway.rstrip("/")
    checked = 0
    failed = []
    for item in manifest.get("items", []):
        cid = item.get("cid")
        if not cid:
            continue
        src = items_dir / cid
        if not src.is_file():
            continue
        want = src.read_bytes()
        url = f"{gateway}/{cid}"
        status, got = 0, b""
        # New Worker versions can take a few seconds to propagate; retry
        # failures before reporting them.
        for attempt in range(10):
            try:
                with urllib.request.urlopen(url, timeout=30) as resp:
                    got = resp.read()
                    status = resp.status
            except urllib.error.HTTPError as exc:
                status, got = exc.code, exc.read()
            except Exception as exc:  # noqa: BLE001
                status, got = 0, str(exc).encode()
            if status == 200 and got == want:
                break
            if attempt < 9:
                time.sleep(3)
        checked += 1
        if status != 200 or got != want:
            failed.append({"cid": cid, "status": status, "bytes": len(got), "want": len(want)})
    print(json.dumps({"gateway": gateway, "checked": checked, "failed": failed}, indent=2))
    return 1 if failed else 0


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Build or verify the kant-archive Worker assets.")
    ap.add_argument("--manifest", default="archive/manifest.json")
    ap.add_argument("--items", default="archive/items")
    ap.add_argument("--out", default="build/archive-worker")
    ap.add_argument("--worker-src", default="archive-worker/worker.js")
    ap.add_argument("--gateway-url", default=DEFAULT_GATEWAY)
    ap.add_argument("--verify-only", action="store_true")
    args = ap.parse_args(argv)
    if args.verify_only:
        return verify(Path(args.manifest), Path(args.items), args.gateway_url)
    info = build(Path(args.manifest), Path(args.items), Path(args.out), Path(args.worker_src))
    print(json.dumps(info, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
