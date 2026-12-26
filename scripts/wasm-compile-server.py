#!/usr/bin/env python3
"""Kant wasm compile service (systemd side) for the static source-site Rust tester.

Two ways in, one compiler (rustc --target wasm32-unknown-unknown, cdylib):

  1. Relay room (default): poll the Kant relay (Cloudflare Worker DO at
     https://ipfs-public.jmikedupont2.workers.dev/relay, or any local relay
     with the same /room/<room> protocol) for compile jobs. The Worker (or a
     browser) posts a job line; this service compiles it and posts the result
     (header + base64 chunks) back into the room. Room: kant-wasm-compile-v1.

  2. Local HTTP: POST /compile {"code": "..."} on 127.0.0.1:8125 (behind nginx
     /wasm-compile/), for LAN/direct use.

  python3 scripts/wasm-compile-server.py --port 8125 \
      --relay-url https://ipfs-public.jmikedupont2.workers.dev/relay \
      --room kant-wasm-compile-v1

Request bodies are capped at 128 KiB and rustc runs with a 30 s timeout in a
fresh temp directory.
"""

from __future__ import annotations

import argparse
import base64
import glob
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MAX_CODE_BYTES = 128 * 1024
RUSTC_TIMEOUT_S = 30
RELAY_CHUNK_CHARS = 120000
RELAY_MAX_CHUNKS = 6
RELAY_MAX_AGE_S = 300
UA = "kant-wasm-compile/1.0"


def find_wasm_ld() -> str | None:
    found = shutil.which("wasm-ld")
    if found:
        return found
    for cand in sorted(glob.glob("/nix/store/*lld*/bin/wasm-ld")):
        if os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    return None


def find_rustc() -> str:
    found = shutil.which("rustc")
    if found:
        return found
    cand = str(pathlib.Path.home() / ".nix-profile/bin/rustc")
    if os.path.isfile(cand):
        return cand
    return "rustc"


def compile_rust(code: str) -> tuple[int, dict]:
    start = time.time()
    if not code.strip():
        return 400, {"ok": False, "error": "empty source"}
    if len(code.encode("utf-8")) > MAX_CODE_BYTES:
        return 413, {"ok": False, "error": f"source too large (limit {MAX_CODE_BYTES} bytes)"}
    rustc = find_rustc()
    wasm_ld = find_wasm_ld()
    with tempfile.TemporaryDirectory(prefix="kant-wasm-compile-") as td:
        src = pathlib.Path(td) / "main.rs"
        out = pathlib.Path(td) / "out.wasm"
        src.write_text(code, encoding="utf-8")
        cmd = [
            rustc,
            "--edition=2021",
            "--crate-type=cdylib",
            "--target=wasm32-unknown-unknown",
            "-C", "panic=abort",
            "-o", str(out),
            str(src),
        ]
        if wasm_ld:
            cmd[4:4] = ["-C", f"linker={wasm_ld}"]
        env = dict(os.environ)
        env.setdefault("HOME", str(pathlib.Path.home()))
        try:
            proc = subprocess.run(
                cmd,
                cwd=td,
                env=env,
                capture_output=True,
                text=True,
                timeout=RUSTC_TIMEOUT_S,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return 504, {"ok": False, "error": f"rustc timed out after {RUSTC_TIMEOUT_S} s"}
        except Exception as exc:  # noqa: BLE001 - report the failure as JSON
            return 500, {"ok": False, "error": f"could not run rustc: {exc}"}
        ms = int((time.time() - start) * 1000)
        stderr = (proc.stderr or "")[-8000:]
        stdout = (proc.stdout or "")[-2000:]
        if proc.returncode != 0 or not out.is_file():
            return 422, {
                "ok": False,
                "error": f"rustc failed (exit {proc.returncode})",
                "stderr": stderr,
                "stdout": stdout,
                "ms": ms,
            }
        wasm = out.read_bytes()
        return 200, {
            "ok": True,
            "wasm_base64": base64.b64encode(wasm).decode("ascii"),
            "bytes": len(wasm),
            "sha256": hashlib.sha256(wasm).hexdigest(),
            "stderr": stderr,
            "stdout": stdout,
            "ms": ms,
        }


# ── relay line format: kzchat:<flags>:<sender-hex>:<json> ───────────────────
# The relay rate-limits passless posts by the kzchat sender in the line; a
# unique sender per job gives each compile request its own bucket.

def encode_kz_line(sender: str, obj: dict) -> str:
    hx = lambda s: s.encode("utf-8").hex()  # noqa: E731
    return hx("kzchat") + ":00:" + hx(sender) + ":" + json.dumps(obj, separators=(",", ":"))


def parse_kz_line(line: str) -> dict | None:
    parts = line.split(":")
    if len(parts) < 4:
        return None
    try:
        msg = json.loads(":".join(parts[3:]))
    except Exception:  # noqa: BLE001
        return None
    return msg if isinstance(msg, dict) else None


def relay_get(relay_url: str, room: str, cursor: int, wait: int) -> dict:
    url = f"{relay_url.rstrip('/')}/room/{urllib.parse.quote(room)}?cursor={cursor}&wait={wait}"
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=wait + 20) as r:
        return json.loads(r.read().decode("utf-8"))


def relay_post(relay_url: str, room: str, lines: list[str]) -> dict:
    url = f"{relay_url.rstrip('/')}/room/{urllib.parse.quote(room)}"
    body = "\n".join(lines).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=body,
        method="POST",
        headers={"User-Agent": UA, "Content-Type": "text/plain"},
    )
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.loads(r.read().decode("utf-8"))


def load_cursor(path: pathlib.Path, relay_url: str, room: str) -> int | None:
    try:
        doc = json.loads(path.read_text())
        if doc.get("relay_url") == relay_url and doc.get("room") == room and isinstance(doc.get("cursor"), int):
            return doc["cursor"]
    except Exception:  # noqa: BLE001
        pass
    return None


def save_cursor(path: pathlib.Path, relay_url: str, room: str, cursor: int) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_name(path.name + ".tmp")
        tmp.write_text(json.dumps({"relay_url": relay_url, "room": room, "cursor": cursor}) + "\n")
        os.replace(tmp, path)
    except Exception as exc:  # noqa: BLE001
        print(f"wasm-compile: could not save cursor: {exc}", flush=True)


def result_lines(job_id: str, status: int, result: dict) -> list[str]:
    sender = "compiler-" + job_id
    if not result.get("ok"):
        header = {
            "type": "result", "id": job_id, "ok": False,
            "error": result.get("error", f"compile failed (HTTP {status})"),
            "stderr": result.get("stderr", ""), "stdout": result.get("stdout", ""),
            "ms": result.get("ms", 0),
        }
        return [encode_kz_line(sender, header)]
    b64 = result.get("wasm_base64", "")
    chunks = [b64[i:i + RELAY_CHUNK_CHARS] for i in range(0, len(b64), RELAY_CHUNK_CHARS)] or [""]
    if len(chunks) > RELAY_MAX_CHUNKS:
        header = {
            "type": "result", "id": job_id, "ok": False,
            "error": f"compiled wasm too large to return through the relay ({result.get('bytes', 0)} bytes)",
            "stderr": result.get("stderr", ""), "stdout": "", "ms": result.get("ms", 0),
        }
        return [encode_kz_line(sender, header)]
    header = {
        "type": "result", "id": job_id, "ok": True, "chunks": len(chunks),
        "bytes": result.get("bytes", 0), "sha256": result.get("sha256", ""),
        "stderr": result.get("stderr", ""), "stdout": result.get("stdout", ""),
        "ms": result.get("ms", 0),
    }
    lines = [encode_kz_line(sender, header)]
    for i, data in enumerate(chunks):
        lines.append(encode_kz_line(sender, {"type": "chunk", "id": job_id, "i": i, "data": data}))
    return lines


def relay_loop(relay_url: str, room: str, state_file: pathlib.Path, stop: threading.Event) -> None:
    cursor = load_cursor(state_file, relay_url, room)
    if cursor is None:
        # First run: find the current end of the room (wait=0 so nothing is skipped).
        try:
            probe = relay_get(relay_url, room, 1 << 50, 0)
            cursor = int(probe.get("cursor", 0))
            save_cursor(state_file, relay_url, room, cursor)
        except Exception as exc:  # noqa: BLE001
            print(f"wasm-compile: relay probe failed: {exc}", flush=True)
            cursor = 0
    seen: set[str] = set()
    print(f"wasm-compile: relay worker polling {relay_url} room={room} cursor={cursor}", flush=True)
    while not stop.is_set():
        try:
            data = relay_get(relay_url, room, cursor, 20)
        except Exception as exc:  # noqa: BLE001
            print(f"wasm-compile: relay GET failed: {exc}", flush=True)
            time.sleep(2)
            continue
        if isinstance(data.get("cursor"), int):
            cursor = data["cursor"]
            save_cursor(state_file, relay_url, room, cursor)
        for raw in data.get("lines") or []:
            msg = parse_kz_line(str(raw))
            if not msg or msg.get("type") != "compile":
                continue
            job_id = str(msg.get("id") or "")
            if not job_id or job_id in seen:
                continue
            seen.add(job_id)
            if len(seen) > 2000:
                seen = set(list(seen)[-1000:])
            ts = msg.get("ts")
            if isinstance(ts, (int, float)) and time.time() * 1000 - ts > RELAY_MAX_AGE_S * 1000:
                print(f"wasm-compile: skip stale job {job_id}", flush=True)
                continue
            code = msg.get("code")
            if not isinstance(code, str):
                continue
            t0 = time.time()
            status, result = compile_rust(code)
            lines = result_lines(job_id, status, result)
            try:
                post = relay_post(relay_url, room, lines)
                print(
                    f"wasm-compile: job {job_id} status={status} ok={result.get('ok')} "
                    f"bytes={result.get('bytes', 0)} ms={int((time.time() - t0) * 1000)} cursor={post.get('cursor')}",
                    flush=True,
                )
            except Exception as exc:  # noqa: BLE001
                print(f"wasm-compile: relay POST failed for {job_id}: {exc}", flush=True)
                time.sleep(1)


class Handler(BaseHTTPRequestHandler):
    server_version = "kant-wasm-compile/1.0"

    def log_message(self, fmt, *args):  # noqa: A002 - stdlib signature
        print("wasm-compile: " + (fmt % args), flush=True)

    def _send(self, status: int, body: bytes, mime: str = "application/json") -> None:
        self.send_response(status)
        self.send_header("Content-Type", mime + "; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Headers", "Content-Type")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _json(self, status: int, obj: dict) -> None:
        self._send(status, json.dumps(obj).encode("utf-8"))

    def do_OPTIONS(self):  # noqa: N802 - stdlib name
        self._send(204, b"", "text/plain")

    def do_GET(self):  # noqa: N802 - stdlib name
        if self.path.rstrip("/") in ("/health", ""):
            self._json(200, {"ok": True, "service": "kant-wasm-compile", "rustc": find_rustc(), "wasm_ld": find_wasm_ld()})
            return
        self._json(404, {"ok": False, "error": "not found"})

    def do_POST(self):  # noqa: N802 - stdlib name
        path = self.path.split("?", 1)[0].rstrip("/")
        if path not in ("/compile", ""):
            self._json(404, {"ok": False, "error": "not found"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        if length <= 0 or length > MAX_CODE_BYTES * 2:
            self._json(413, {"ok": False, "error": "request body missing or too large"})
            return
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw.decode("utf-8"))
            code = payload.get("code", "")
            if not isinstance(code, str):
                raise ValueError("code must be a string")
        except Exception as exc:  # noqa: BLE001
            self._json(400, {"ok": False, "error": f"bad JSON body: {exc}"})
            return
        status, result = compile_rust(code)
        self._json(status, result)


def main() -> int:
    ap = argparse.ArgumentParser(description="Kant wasm compile service (rustc wasm32, relay + HTTP).")
    ap.add_argument("--port", type=int, default=8125)
    ap.add_argument("--bind", default="127.0.0.1")
    ap.add_argument("--relay-url", default=os.environ.get(
        "KANT_COMPILE_RELAY_URL", "https://ipfs-public.jmikedupont2.workers.dev/relay"))
    ap.add_argument("--room", default=os.environ.get("KANT_COMPILE_RELAY_ROOM", "kant-wasm-compile-v1"))
    ap.add_argument("--state-file", default="/mnt/data3/kant/wasm-compile/relay-state.json")
    ap.add_argument("--no-relay", action="store_true", help="serve only the local HTTP endpoint")
    ap.add_argument("--no-http", action="store_true", help="run only the relay worker")
    args = ap.parse_args()

    stop = threading.Event()
    if not args.no_relay and args.relay_url:
        th = threading.Thread(
            target=relay_loop,
            args=(args.relay_url, args.room, pathlib.Path(args.state_file), stop),
            daemon=True,
        )
        th.start()
    if args.no_http:
        try:
            while True:
                time.sleep(3600)
        except KeyboardInterrupt:
            stop.set()
        return 0
    server = ThreadingHTTPServer((args.bind, args.port), Handler)
    print(f"wasm-compile: listening on http://{args.bind}:{args.port} (rustc={find_rustc()}, wasm-ld={find_wasm_ld()})", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
