#!/usr/bin/env python3
"""Collect perf data and a build report for the archive.

Writes two result files and a staging manifest:

  <stamp>-perf.json      measured micro-benchmarks and run environment
  <stamp>-report.md      short report with the measurements and checks
  staging.json           list of files, kinds, media types, and run source

No secrets are read or written.  Run with:

  python3 scripts/collect-results.py --out build/archive-results
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path


def git_value(args: list[str]) -> str:
    try:
        out = subprocess.check_output(["git", *args], text=True, stderr=subprocess.DEVNULL)
        return out.strip()
    except Exception:
        return ""


def run_source() -> dict:
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    repo = os.environ.get("GITHUB_REPOSITORY", "")
    run_id = os.environ.get("GITHUB_RUN_ID", "")
    run_url = f"{server}/{repo}/actions/runs/{run_id}" if repo and run_id else ""
    return {
        "repo": repo or git_value(["config", "--get", "remote.origin.url"]),
        "branch": os.environ.get("GITHUB_REF_NAME", git_value(["rev-parse", "--abbrev-ref", "HEAD"])),
        "commit": os.environ.get("GITHUB_SHA", git_value(["rev-parse", "HEAD"])),
        "run_id": run_id,
        "run_url": run_url,
        "workflow": os.environ.get("GITHUB_WORKFLOW", ""),
    }


def time_median(fn, repeat: int = 3) -> float:
    samples = []
    for _ in range(repeat):
        t0 = time.perf_counter()
        fn()
        samples.append(time.perf_counter() - t0)
    return statistics.median(samples)


def measure_perf() -> dict:
    blob = b"kant-archive-perf\n" * (5 * 1024 * 1024 // 18 + 1)

    def hash_once() -> None:
        hashlib.sha256(blob).digest()

    hash_s = time_median(hash_once, 3)
    sample = {"items": [{"id": i, "value": f"v{i}", "ok": i % 2 == 0} for i in range(1000)]}

    def json_once() -> None:
        json.loads(json.dumps(sample))

    json_s = time_median(json_once, 5)

    def startup_once() -> None:
        subprocess.run([sys.executable, "-c", "pass"], check=True, stdout=subprocess.DEVNULL)

    startup_s = time_median(startup_once, 3)

    with tempfile.TemporaryDirectory() as td:
        path = Path(td) / "write.bin"

        def write_once() -> None:
            path.write_bytes(blob[: 1024 * 1024])

        write_s = time_median(write_once, 3)

    return {
        "sha256_5mb_mb_per_s": round((len(blob) / (1024 * 1024)) / hash_s, 3),
        "sha256_5mb_ms": round(hash_s * 1000, 3),
        "json_roundtrip_1000_ms": round(json_s * 1000, 3),
        "python_startup_ms": round(startup_s * 1000, 3),
        "disk_write_1mb_mb_per_s": round(1.0 / write_s, 3),
    }


def run_check(args: list[str]) -> dict:
    try:
        proc = subprocess.run(args, text=True, capture_output=True, cwd=Path(__file__).resolve().parent.parent, timeout=120)
        tail = (proc.stdout + proc.stderr).strip()[-300:]
        return {"cmd": " ".join(args), "ok": proc.returncode == 0, "tail": tail}
    except Exception as exc:  # noqa: BLE001 - report the failure, do not crash
        return {"cmd": " ".join(args), "ok": False, "tail": str(exc)}


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Collect perf data and a report for the archive.")
    ap.add_argument("--out", default="build/archive-results", help="staging directory")
    ap.add_argument("--note", default="", help="optional note for the report")
    ap.add_argument("--extra", action="append", default=[], help="extra report file to include")
    args = ap.parse_args(argv)

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    source = run_source()
    short = (source["commit"] or "unknown")[:12]

    env = {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "loadavg_1m": round(os.getloadavg()[0], 3) if hasattr(os, "getloadavg") else None,
        "github_runner_os": os.environ.get("RUNNER_OS", ""),
        "github_runner_arch": os.environ.get("RUNNER_ARCH", ""),
    }
    perf = measure_perf()
    perf_doc = {
        "schema": 1,
        "kind": "perf",
        "created_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "source": source,
        "environment": env,
        "measurements": perf,
    }
    perf_file = out / f"{stamp}-perf.json"
    perf_file.write_text(json.dumps(perf_doc, indent=2, sort_keys=True) + "\n")

    pychecks = [
        run_check([sys.executable, "-m", "py_compile", "scripts/kant_room.py", "scripts/publish-results.py", "scripts/publish-cloudflare.py"]),
    ]
    witness = None
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import kant_room  # type: ignore

        secret = bytes.fromhex("b0627c240cbe6c2ca8ba47eb1b5ade913be2314a58bf5924d3ea295b8c4b8f2c")
        witness = kant_room.witness(secret) == "e00487c5cf5fdf1ac0cc35dedfa7ada5129d2c6a5216768c19ff6da7a3c9628f"
    except Exception:  # noqa: BLE001
        witness = False

    report_file = out / f"{stamp}-report.md"
    lines = [
        f"# Archive report {stamp}",
        "",
        f"- Repo: `{source['repo']}`",
        f"- Branch: `{source['branch']}`",
        f"- Commit: `{source['commit']}`",
        f"- Workflow/run: `{source['workflow']}` {source['run_url']}",
        f"- Runner: `{env['platform']}` Python {env['python']} CPUs={env['cpu_count']}",
        f"- Note: {args.note}" if args.note else "",
        "",
        "## Measurements",
        "",
        "| Metric | Value |",
        "|---|---|",
    ]
    for key, value in perf.items():
        lines.append(f"| `{key}` | {value} |")
    lines += [
        "",
        "## Checks",
        "",
        f"- `py_compile` ok: {pychecks[0]['ok']}",
        f"- room witness vector ok: {witness}",
        "",
    ]
    for extra in args.extra:
        src = Path(extra)
        if not src.is_file():
            print(f"warning: extra report not found: {src}", file=sys.stderr)
            continue
        shutil_copy = src.read_bytes()
        out_path = out / src.name
        if out_path.exists() and src.resolve() != out_path.resolve():
            out_path = out / f"{stamp}-{src.name}"
        out_path.write_bytes(shutil_copy)
        lines.append(f"Included report: `{out_path.name}` ({len(shutil_copy)} bytes)")
    report_file.write_text("\n".join(lines) + "\n")

    items = [
        {
            "file": perf_file.name,
            "title": f"Perf data {stamp} ({source['branch']}@{short})",
            "kind": "perf",
            "media_type": "application/json",
        },
        {
            "file": report_file.name,
            "title": f"Archive report {stamp} ({source['branch']}@{short})",
            "kind": "report",
            "media_type": "text/markdown",
        },
    ]
    for extra in args.extra:
        src = Path(extra)
        if not src.is_file():
            continue
        name = out / src.name
        if not name.exists():
            name = out / f"{stamp}-{src.name}"
        items.append(
            {
                "file": name.name,
                "title": src.name,
                "kind": "report",
                "media_type": "text/plain",
            }
        )

    staging = {
        "schema": 1,
        "created_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "source": source,
        "note": args.note,
        "items": items,
    }
    (out / "staging.json").write_text(json.dumps(staging, indent=2) + "\n")
    print(json.dumps({"out": str(out), "files": [i["file"] for i in items], "checks": {"py_compile": pychecks[0]["ok"], "witness": witness}}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
