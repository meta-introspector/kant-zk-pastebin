#!/usr/bin/env python3
"""Publish one file to the Cloudflare IPFS worker, publicly or as a private room share.

  --public   upload the plaintext file as a raw CIDv1 block to the Worker assets,
             update manifest.json, deploy with wrangler, and verify /ipfs/<cid>
  --private  encrypt with a fresh key, upload the ciphertext to the Worker, and
             post a KZPUB1 key-share line in the room.  Key material comes from
             either:
               --room-state FILE   a joined kant-chat state (uses the zos plugin), or
               the invite          --room-invite-file FILE / $KANT_ROOM_INVITE
                                   (self-contained; needs PyNaCl)

The two modes can be used together.  The output never contains the per-file key,
the KZPUB1 message, an invite link, or a Cloudflare credential.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import kant_room  # noqa: E402

CF_ROOT = "/mnt/data3/kant/ipfs-public"
CF_URL = "https://ipfs-public.jmikedupont2.workers.dev"
REGISTRY = "/mnt/data1/kant/pastebin/.sops/registry.sops.yaml"
AGE_KEY = str(pathlib.Path.home() / ".config/sops/age/keys.txt")
PASTEBIN_API = "http://127.0.0.1:8090"
UA = "publish-cloudflare/1.0"

MIME = {
    ".md": "text/markdown",
    ".txt": "text/plain",
    ".json": "application/json",
    ".html": "text/html",
    ".htm": "text/html",
    ".css": "text/css",
    ".js": "text/javascript",
    ".mjs": "text/javascript",
    ".pdf": "application/pdf",
    ".tar": "application/x-tar",
    ".gz": "application/gzip",
    ".tgz": "application/gzip",
    ".zst": "application/zstd",
    ".zip": "application/zip",
    ".wasm": "application/wasm",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
}


def die(msg: str, code: int = 1):
    print(f"publish-cloudflare: {msg}", file=sys.stderr)
    raise SystemExit(code)


def guess_mime(name: str) -> str:
    return MIME.get(pathlib.Path(name).suffix.lower(), "application/octet-stream")


def raw_cid_v1(data: bytes) -> str:
    raw = b"\x01\x55\x12\x20" + hashlib.sha256(data).digest()
    return "b" + base64.b32encode(raw).decode().lower().rstrip("=")


def write_atomic(path: pathlib.Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".tmp-{os.getpid()}")
    tmp.write_bytes(data)
    os.replace(tmp, path)


def http_get(url: str, timeout: int = 30) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.read()


def sops_extract(registry: str, field: str, age_key: str) -> str:
    env = dict(os.environ)
    env.setdefault("SOPS_AGE_KEY_FILE", age_key)
    proc = subprocess.run(
        ["sops", "-d", "--extract", f'["cloudflare"]["{field}"]', registry],
        capture_output=True, text=True, env=env, check=False,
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


def find_wrangler(explicit: str | None) -> str:
    if explicit:
        return explicit
    found = shutil.which("wrangler")
    if found:
        return found
    for cand in (str(pathlib.Path.home() / ".nix-profile/bin/wrangler"),
                 str(pathlib.Path.home() / ".local/bin/wrangler")):
        if pathlib.Path(cand).is_file():
            return cand
    die("wrangler not found on PATH")


def deploy_and_verify(cf_root: pathlib.Path, cf_url: str, cid: str,
                      sha: str, registry: str, age_key: str,
                      wrangler_arg: str | None) -> str:
    cf_dir = cf_root / "cf"
    wrangler = find_wrangler(wrangler_arg)
    env = dict(os.environ)
    token = env.get("CLOUDFLARE_API_TOKEN") or sops_extract(registry, "api_token", age_key)
    account = env.get("CLOUDFLARE_ACCOUNT_ID") or sops_extract(registry, "account_id", age_key)
    env["CLOUDFLARE_API_TOKEN"] = token
    env["CLOUDFLARE_ACCOUNT_ID"] = account
    if not env.get("SOPS_AGE_KEY_FILE") and pathlib.Path(age_key).is_file():
        env["SOPS_AGE_KEY_FILE"] = age_key
    proc = subprocess.run([wrangler, "deploy"], cwd=str(cf_dir), env=env,
                          capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        tail = (proc.stdout + proc.stderr)[-800:].replace(token, "<redacted>").replace(account, "<redacted>")
        die(f"wrangler deploy failed: {tail}")
    combined = proc.stdout + proc.stderr
    base = cf_url
    idx = combined.find("https://")
    if idx >= 0:
        rest = combined[idx:]
        end = len(rest)
        for i, ch in enumerate(rest):
            if ch.isspace() or ch in "/)'\",]>":
                end = i
                break
        cand = rest[:end]
        if cand.endswith(".workers.dev"):
            base = cand
    base = base.rstrip("/")
    url = f"{base}/ipfs/{cid}"
    last = ""
    for attempt in range(30):
        try:
            got = http_get(url, 30)
            if hashlib.sha256(got).hexdigest() == sha:
                return url
            last = f"sha256 mismatch at {url}: {len(got)} bytes"
        except Exception as exc:
            last = str(exc)
        time.sleep(1 if attempt < 5 else 2)
    die(f"Cloudflare verify failed after deploy retries: {last}")


def upload_blob(data: bytes, mime: str, cf_root: pathlib.Path, cf_url: str,
                registry: str, age_key: str, wrangler_arg: str | None) -> dict:
    cid = raw_cid_v1(data)
    sha = hashlib.sha256(data).hexdigest()
    write_atomic(cf_root / "files" / cid, data)
    assets = cf_root / "cf" / "assets"
    write_atomic(assets / "files" / cid, data)
    man_path = assets / "manifest.json"
    manifest = {}
    if man_path.is_file():
        try:
            manifest = json.loads(man_path.read_text())
        except Exception as exc:
            die(f"read {man_path}: {exc}")
    manifest[cid] = {"type": mime, "bytes": len(data), "sha256": sha}
    write_atomic(man_path, json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode())
    url = deploy_and_verify(cf_root, cf_url, cid, sha, registry, age_key, wrangler_arg)
    return {"cid": cid, "url": url, "bytes": len(data), "sha256": sha}


def publish_public(data: bytes, name: str, mime: str, cf_root: pathlib.Path,
                   cf_url: str, registry: str, age_key: str,
                   wrangler_arg: str | None) -> dict:
    info = upload_blob(data, mime, cf_root, cf_url, registry, age_key, wrangler_arg)
    return {**info, "name": name, "mime": mime, "deployed": True}


def publish_private_via_zos(file_path: pathlib.Path, name: str, mime: str,
                            state: str, zos: str) -> dict:
    payload = {"state": state, "path": str(file_path), "name": name, "mime": mime}
    proc = subprocess.run([zos, "invoke", "kant-chat", "publish", json.dumps(payload)],
                          capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        die(f"kant-chat publish failed: {proc.stderr.strip()[-500:]}")
    try:
        ans = json.loads(proc.stdout)
    except Exception:
        die("kant-chat publish returned non-JSON output")
    if not ans.get("ok"):
        die(f"kant-chat publish error: {ans.get('error', 'unknown')}")
    # Keep only safe fields; never return key or message.
    return {
        "cid": ans.get("cid", ""),
        "url": ans.get("url", ""),
        "bytes": ans.get("size", 0),
        "sha256": ans.get("sha256", ""),
        "cipher_sha256": ans.get("cipher_sha256", ""),
        "name": ans.get("name", name),
        "mime": ans.get("mime", mime),
        "room": ans.get("room", ""),
        "seq": ans.get("seq"),
    }


def publish_private_invite(data: bytes, name: str, mime: str, invite: str,
                           sender: str, cf_root: pathlib.Path, cf_url: str,
                           registry: str, age_key: str,
                           wrangler_arg: str | None) -> dict:
    try:
        from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_encrypt
    except Exception:
        die("PyNaCl is needed for invite-mode private publish (pip install pynacl)")
    key = os.urandom(32)
    nonce = os.urandom(24)
    tag = crypto_aead_xchacha20poly1305_ietf_encrypt(data, None, nonce, key)
    blob = b"KZC1" + nonce + tag
    info = upload_blob(blob, mime, cf_root, cf_url, registry, age_key, wrangler_arg)
    plain_sha = hashlib.sha256(data).hexdigest()
    meta = {
        "v": 1, "cid": info["cid"], "url": info["url"], "key": key.hex(),
        "name": name, "mime": mime, "size": len(data), "sha256": plain_sha,
        "cipher_sha256": info["sha256"], "alg": "xchacha20poly1305",
        "blob": "KZC1",
    }
    message = "KZPUB1 " + json.dumps(meta, separators=(",", ":"))
    sent = kant_room.say(invite, sender, message)
    return {
        "cid": info["cid"], "url": info["url"], "bytes": len(data),
        "sha256": plain_sha, "cipher_sha256": info["sha256"],
        "name": name, "mime": mime, "room": sent["room"],
        "seq": sent["seq"],
    }


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(
        description="Publish a file to Cloudflare IPFS publicly and/or as a private room share.")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--file", help="local file to publish")
    src.add_argument("--paste", help="pastebin paste id or URL (GET /raw/<id>)")
    ap.add_argument("--name", help="display name (default: file basename / paste id)")
    ap.add_argument("--mime", help="content type (default: guessed from the name)")
    ap.add_argument("--public", action="store_true", help="upload plaintext as a public CF IPFS copy")
    ap.add_argument("--private", action="store_true", help="encrypt, upload ciphertext to CF IPFS and share the key in the room")
    ap.add_argument("--room-state", help="kant-chat state file of the joined room (local zos plugin)")
    ap.add_argument("--room-invite-file", help="file with the invite link (default: $KANT_ROOM_INVITE)")
    ap.add_argument("--sender", default=os.environ.get("KANT_ROOM_SENDER", "github-actions"),
                    help="sender name for an invite-mode room line")
    ap.add_argument("--cf-root", default=os.environ.get("IPFS_CF_ROOT", CF_ROOT))
    ap.add_argument("--cf-url", default=os.environ.get("IPFS_CF_URL", CF_URL))
    ap.add_argument("--registry", default=os.environ.get("KANT_SOPS_REGISTRY", REGISTRY))
    ap.add_argument("--age-key", default=os.environ.get("SOPS_AGE_KEY_FILE", AGE_KEY))
    ap.add_argument("--wrangler", help="wrangler executable")
    ap.add_argument("--zos", default="zos")
    ap.add_argument("--json", action="store_true", help="print one JSON object")
    args = ap.parse_args(argv)

    if not args.public and not args.private:
        args.public = True
    if args.private:
        invite = os.environ.get("KANT_ROOM_INVITE", "")
        if args.room_invite_file:
            invite = pathlib.Path(args.room_invite_file).read_text().strip()
        if not args.room_state and not invite:
            die("--private needs --room-state, --room-invite-file, or $KANT_ROOM_INVITE")

    tmp_path = None
    if args.paste:
        value = args.paste.strip().rstrip("/")
        paste_id = value.split("/")[-1]
        if not paste_id:
            die("--paste needs a paste id or URL")
        try:
            data = http_get(f"{PASTEBIN_API}/raw/{paste_id}", 30)
        except urllib.error.HTTPError as exc:
            die(f"GET paste {paste_id}: HTTP {exc.code}")
        except Exception as exc:
            die(f"GET paste {paste_id}: {exc}")
        name = args.name or paste_id + ".txt"
        file_path = None
    else:
        file_path = pathlib.Path(args.file)
        if not file_path.is_file():
            die(f"file not found: {file_path}")
        data = file_path.read_bytes()
        name = args.name or file_path.name

    if not data:
        die("file is empty")
    mime = args.mime or guess_mime(name)
    out = {"ok": True, "name": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
    cf_root = pathlib.Path(args.cf_root)

    if args.public:
        out["public"] = publish_public(
            data, name, mime, cf_root, args.cf_url, args.registry,
            args.age_key, args.wrangler)

    if args.private:
        if args.room_state:
            if file_path is None:
                fd, tmp_path = tempfile.mkstemp(prefix="publish-cloudflare-", suffix=pathlib.Path(name).suffix)
                with os.fdopen(fd, "wb") as fh:
                    fh.write(data)
                file_path = pathlib.Path(tmp_path)
            try:
                out["private"] = publish_private_via_zos(
                    file_path, name, mime, args.room_state, args.zos)
            finally:
                if tmp_path:
                    pathlib.Path(tmp_path).unlink(missing_ok=True)
        else:
            out["private"] = publish_private_invite(
                data, name, mime, invite, args.sender, cf_root, args.cf_url,
                args.registry, args.age_key, args.wrangler)

    if args.json:
        print(json.dumps(out, indent=2))
    else:
        if "public" in out:
            p = out["public"]
            print(f"public  {p['url']}  {p['bytes']} bytes  sha256 {p['sha256']}")
        if "private" in out:
            p = out["private"]
            print(f"private {p['url']}  {p['bytes']} bytes  room {p['room']}  seq {p['seq']} (key only in room)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
