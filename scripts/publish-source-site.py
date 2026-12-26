#!/usr/bin/env python3
"""Publish the built pastebin source site to the public ipfs-public Worker.

  python3 scripts/publish-source-site.py --site dist/source-site \
      --repo /mnt/data3/kant/pastebin-long-jobs

Steps:
  1. Read site.json and verify every source file's sha256 and raw CID.
  2. Copy each file and the source archive to the Worker's /ipfs/<cid> blobs
     and merge them into assets/manifest.json; append public.tsv rows.
  3. Copy the site (index.html, site.json, kant-net.js closure, archive) to
     assets/source/ for the /source/ route.
  4. Deploy the Worker with wrangler using the SOPS Cloudflare credentials
     (values are never printed).
  5. Verify every /ipfs/<cid> byte-for-byte, /source/ and its assets,
     /api/list membership, and that /loader and /relay/health still answer.
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import datetime
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request

CF_ROOT = pathlib.Path("/mnt/data3/kant/ipfs-public")
CF_URL = "https://ipfs-public.jmikedupont2.workers.dev"
REGISTRY = "/mnt/data3/kant/pastebin-p2p/.sops/registry.sops.yaml"
AGE_KEY = str(pathlib.Path.home() / ".config/sops/age/keys.txt")
UA = "publish-source-site/1.0"


def die(msg: str, code: int = 1) -> None:
    print(f"publish-source-site: {msg}", file=sys.stderr)
    raise SystemExit(code)


def raw_cid_v1(data: bytes) -> str:
    raw = b"\x01\x55\x12\x20" + hashlib.sha256(data).digest()
    return "b" + base64.b32encode(raw).decode().lower().rstrip("=")


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def write_atomic(path: pathlib.Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f"{path.name}.tmp-{os.getpid()}")
    tmp.write_bytes(data)
    os.replace(tmp, path)


def http_get(url: str, timeout: int = 30) -> tuple[int, bytes, dict]:
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read(), dict(r.headers)
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read(), dict(exc.headers or {})


def find_wrangler(explicit: str | None) -> str:
    if explicit:
        return explicit
    found = shutil.which("wrangler")
    if found:
        return found
    for cand in (
        str(pathlib.Path.home() / ".nix-profile/bin/wrangler"),
        str(pathlib.Path.home() / ".local/bin/wrangler"),
    ):
        if pathlib.Path(cand).is_file():
            return cand
    die("wrangler not found on PATH")


def sops_extract(registry: str, field: str, age_key: str) -> str:
    env = dict(os.environ)
    env.setdefault("SOPS_AGE_KEY_FILE", age_key)
    proc = subprocess.run(
        ["sops", "-d", "--extract", f'["cloudflare"]["{field}"]', registry],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    if proc.returncode != 0:
        die(f"sops extract {field} failed: {proc.stderr.strip()[-300:]}")
    value = proc.stdout.strip()
    if value.startswith('"'):
        try:
            value = json.loads(value)
        except Exception:
            pass
    if not value:
        die(f"sops extract {field} returned an empty value")
    return value


def deploy(cf_root: pathlib.Path, registry: str, age_key: str, wrangler_arg: str | None) -> None:
    cf_dir = cf_root / "cf"
    worker = (cf_dir / "worker.js").read_text()
    if "/source" not in worker:
        die("cf/worker.js has no /source route; apply the source-site worker route before deploying")
    wrangler = find_wrangler(wrangler_arg)
    token = sops_extract(registry, "api_token", age_key)
    account = sops_extract(registry, "account_id", age_key)
    env = dict(os.environ)
    env["SOPS_AGE_KEY_FILE"] = age_key
    env["CLOUDFLARE_API_TOKEN"] = token
    env["CLOUDFLARE_ACCOUNT_ID"] = account
    proc = subprocess.run(
        [wrangler, "deploy", "--config", "wrangler.toml"],
        cwd=str(cf_dir),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    combined = (proc.stdout or "") + (proc.stderr or "")
    combined = combined.replace(token, "<redacted>").replace(account, "<redacted>")
    tail = "\n".join(combined.splitlines()[-15:])
    print(tail)
    if proc.returncode != 0:
        die(f"wrangler deploy failed (exit {proc.returncode})")


def stage(site_dir: pathlib.Path, repo: pathlib.Path, cf_root: pathlib.Path, dry_run: bool) -> dict:
    site = json.loads((site_dir / "site.json").read_text())
    files = site.get("files") or []
    archive = site.get("archive") or {}
    archive_name = archive.get("name")
    if not files or not archive_name:
        die("site.json has no files or archive")
    archive_bytes = (site_dir / archive_name).read_bytes()
    if sha256_hex(archive_bytes) != archive.get("sha256") or raw_cid_v1(archive_bytes) != archive.get("cid"):
        die(f"archive {archive_name} does not match site.json")
    if archive_bytes.__len__() != archive.get("bytes"):
        die(f"archive {archive_name} size does not match site.json")

    assets = cf_root / "cf" / "assets"
    man_path = assets / "manifest.json"
    manifest = {}
    if man_path.is_file():
        manifest = json.loads(man_path.read_text())
    public_tsv = cf_root / "public.tsv"
    seen_cids = set()
    if public_tsv.is_file():
        for line in public_tsv.read_text().splitlines()[1:]:
            if line.split("\t", 1)[0]:
                seen_cids.add(line.split("\t", 1)[0])

    new_blobs = 0
    missing_rows = []
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    def stage_blob(cid: str, data: bytes, mime: str, file_id: str, idx: int) -> None:
        nonlocal new_blobs
        sha = sha256_hex(data)
        existing = manifest.get(cid)
        if existing and existing.get("sha256") not in (None, "", sha):
            die(f"manifest {cid}: sha256 mismatch with existing entry")
        if not dry_run:
            for dest in (cf_root / "files" / cid, assets / "files" / cid):
                if dest.is_file():
                    if sha256_hex(dest.read_bytes()) != sha:
                        die(f"existing blob {dest} does not match {cid}")
                else:
                    write_atomic(dest, data)
        if cid not in manifest:
            new_blobs += 1
        manifest[cid] = {"type": mime, "bytes": len(data), "sha256": sha}
        if cid not in seen_cids:
            missing_rows.append(
                "\t".join([cid, str(len(data)), sha, file_id, "kant-pastebin-source", str(idx), mime, now, now])
            )
            seen_cids.add(cid)

    # Source files: verify bytes, addr, and stage as plain-text IPFS blobs.
    for i, entry in enumerate(files):
        rel = entry["path"]
        src = repo / rel
        if not src.is_file():
            die(f"source file missing for site: {rel}")
        data = src.read_bytes()
        sha = sha256_hex(data)
        cid = raw_cid_v1(data)
        if sha != entry.get("sha256") or cid != entry.get("cid") or len(data) != entry.get("bytes"):
            die(f"{rel}: repo bytes do not match site.json (rebuild the site)")
        stage_blob(cid, data, "text/plain; charset=utf-8", f"kant-pastebin/{rel}", i)
    stage_blob(archive["cid"], archive_bytes, "application/gzip", f"kant-pastebin/{archive_name}", len(files))

    if not dry_run:
        write_atomic(man_path, json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode())
        if missing_rows:
            with public_tsv.open("a") as fh:
                for row in missing_rows:
                    fh.write(row + "\n")

        # Site assets for GET /source/.
        source_dir = assets / "source"
        if source_dir.exists():
            shutil.rmtree(source_dir)
        shutil.copytree(site_dir, source_dir)

    return {
        "files": len(files),
        "archive": archive,
        "new_blobs": new_blobs,
        "manifest_entries": len(manifest),
        "public_rows_added": len(missing_rows),
        "site_files": sorted(
            str(p.relative_to(site_dir)) for p in site_dir.rglob("*") if p.is_file()
        ),
    }


def verify(site_dir: pathlib.Path, site: dict, cf_url: str, deadline_s: int = 120) -> dict:
    cf_url = cf_url.rstrip("/")
    files = site["files"]
    archive = site["archive"]
    start = time.time()

    def wait_for(url: str, want_ok: bool = True) -> tuple[int, bytes, dict]:
        last = (0, b"", {})
        while time.time() - start < deadline_s:
            last = http_get(url, 60)
            if (last[0] == 200) == want_ok:
                return last
            time.sleep(2)
        return last

    # Source site page and assets.
    status, body, headers = wait_for(f"{cf_url}/source/")
    if status != 200 or b"Kant pastebin" not in body:
        die(f"/source/: HTTP {status}, {len(body)} bytes")
    for asset in ("site.json", "kant-net.js", "kantzk.js", "index.html"):
        local = (site_dir / asset).read_bytes()
        st, got, hdrs = 0, b"", {}
        # A fresh deploy can still answer from an edge cache for a few seconds;
        # retry until the live bytes match the local asset or the deadline ends.
        while True:
            st, got, hdrs = wait_for(f"{cf_url}/source/{asset}")
            if st == 200 and got == local:
                break
            if time.time() - start >= deadline_s:
                break
            time.sleep(2)
        if st != 200:
            die(f"/source/{asset}: HTTP {st}")
        if got != local:
            die(f"/source/{asset}: bytes do not match local {len(got)} vs {len(local)}")
        if asset.endswith(".js") and "javascript" not in hdrs.get("Content-Type", "").lower():
            die(f"/source/{asset}: Content-Type is {hdrs.get('Content-Type')!r}")

    # Every IPFS blob, byte for byte.
    entries = [(f["cid"], f["path"], f["sha256"], f["bytes"], "text/plain; charset=utf-8") for f in files]
    entries.append((archive["cid"], archive["name"], archive["sha256"], archive["bytes"], "application/gzip"))
    failed = []
    checked = [0]

    def check(entry):
        cid, name, sha, size, mime = entry
        url = f"{cf_url}/ipfs/{cid}"
        last = ""
        for attempt in range(6):
            st, got, hdrs = http_get(url, 60)
            if st == 200 and len(got) == size and sha256_hex(got) == sha:
                return None
            last = f"{url}: HTTP {st}, {len(got)} bytes, sha {sha256_hex(got)[:12]} (want {sha[:12]})"
            time.sleep(1 + attempt)
        return last

    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        for res in pool.map(check, entries):
            checked[0] += 1
            if res:
                failed.append(res)
    if failed:
        die(f"{len(failed)} IPFS blob check(s) failed; first: {failed[0]}")
    # Spot-check content types.
    st, _, hdrs = http_get(f"{cf_url}/ipfs/{files[0]['cid']}", 30)
    if st != 200 or "text/plain" not in hdrs.get("Content-Type", "").lower():
        die(f"/ipfs source blob content-type unexpected: {hdrs.get('Content-Type')!r}")
    st, _, hdrs = http_get(f"{cf_url}/ipfs/{archive['cid']}", 30)
    if st != 200 or "gzip" not in hdrs.get("Content-Type", "").lower():
        die(f"/ipfs archive content-type unexpected: {hdrs.get('Content-Type')!r}")

    # /api/list membership.
    status, body, _ = http_get(f"{cf_url}/api/list", 60)
    if status != 200:
        die(f"/api/list: HTTP {status}")
    doc = json.loads(body)
    listed = set(doc.get("cids") or [])
    missing_list = [f["cid"] for f in files if f["cid"] not in listed]
    if archive["cid"] not in listed:
        missing_list.append(archive["cid"])
    if missing_list:
        die(f"/api/list is missing {len(missing_list)} cid(s); first: {missing_list[0]}")

    # Existing product routes still answer.
    for path in ("/loader", "/relay/health"):
        st, got, _ = http_get(cf_url + path, 30)
        if st != 200:
            die(f"{path}: HTTP {st} after deploy (regression)")
    return {
        "site_url": f"{cf_url}/source/",
        "site_json": f"{cf_url}/source/site.json",
        "blobs_checked": checked[0],
        "archive_cid": archive["cid"],
        "archive_url": f"{cf_url}/ipfs/{archive['cid']}",
        "list_count": len(listed),
        "loader_ok": True,
        "relay_health_ok": True,
    }


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Publish the pastebin source site to the ipfs-public Worker.")
    ap.add_argument("--site", default="dist/source-site")
    ap.add_argument("--repo", default=str(pathlib.Path.cwd()))
    ap.add_argument("--cf-root", default=str(CF_ROOT))
    ap.add_argument("--cf-url", default=CF_URL)
    ap.add_argument("--registry", default=REGISTRY)
    ap.add_argument("--age-key", default=AGE_KEY)
    ap.add_argument("--wrangler")
    ap.add_argument("--dry-run", action="store_true", help="verify inputs, stage nothing, deploy nothing")
    ap.add_argument("--no-deploy", action="store_true", help="stage assets and manifest, do not deploy or verify")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)

    site_dir = pathlib.Path(args.site).resolve()
    repo = pathlib.Path(args.repo).resolve()
    cf_root = pathlib.Path(args.cf_root)
    dry = args.dry_run
    info = stage(site_dir, repo, cf_root, dry)
    if not dry and not args.no_deploy:
        deploy(cf_root, args.registry, args.age_key, args.wrangler)
    if dry or args.no_deploy:
        out = {"ok": True, "deployed": False, **info}
    else:
        site = json.loads((site_dir / "site.json").read_text())
        # The page was built before deploy; read the live site.json after deploy.
        st, body, _ = http_get(args.cf_url.rstrip("/") + "/source/site.json", 60)
        live_site = json.loads(body) if st == 200 else site
        out = {"ok": True, "deployed": True, **info, **verify(site_dir, live_site, args.cf_url)}
    print(json.dumps(out, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
