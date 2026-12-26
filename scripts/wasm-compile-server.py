#!/usr/bin/env python3
"""Wasm compile service for the static source-site Rust tester.

  POST /compile  {"code": "<rust source>"}
    -> {"ok": true, "wasm_base64": "...", "bytes": N, "sha256": "...", "stderr": "...", "ms": N}
    -> {"ok": false, "error": "...", "stderr": "...", "stdout": "...", "ms": N}

Runs the host's rustc for wasm32-unknown-unknown (cdylib) on the posted source.
The compile happens on the host; the wasm is returned to the browser, where it
is loaded, viewed, and traced. Request bodies are capped at 128 KiB and rustc
runs with a 30 s timeout in a fresh temp directory.

  python3 scripts/wasm-compile-server.py --port 8125
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import glob
import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MAX_CODE_BYTES = 128 * 1024
RUSTC_TIMEOUT_S = 30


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
    ap = argparse.ArgumentParser(description="Kant wasm compile service (rustc wasm32).")
    ap.add_argument("--port", type=int, default=8125)
    ap.add_argument("--bind", default="127.0.0.1")
    args = ap.parse_args()
    server = ThreadingHTTPServer((args.bind, args.port), Handler)
    print(f"wasm-compile: listening on http://{args.bind}:{args.port} (rustc={find_rustc()}, wasm-ld={find_wasm_ld()})", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
