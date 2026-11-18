#!/usr/bin/env python3
"""kant-tile/1 exec provider: plocate as a tile.

The host writes one TileRequest JSON to stdin and serves what comes back. This
is the whole integration a zos plugin needs to become a tile: no link against
the pastebin, no route registered in it.

    echo '{"mount":"plocate","query":{"q":"nginx"}}' | ./plocate-tile.py

If plocate is not installed the tile says `unsupported` and exits 0; it never
pretends an empty result is a successful search.
"""

import html
import json
import shutil
import subprocess
import sys

LIMIT_DEFAULT = 40
LIMIT_MAX = 200


def page(title: str, body: str, q: str = "") -> str:
    return f"""<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{html.escape(title)}</title>
<style>
body{{font-family:monospace;max-width:1100px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}} a:hover{{text-decoration:underline}}
h1{{font-size:1.2em}} code{{color:#0a0}} .dim{{color:#888}}
form input{{background:#111;color:#0f0;border:1px solid #2c4a2c;font-family:monospace;padding:4px 6px;width:60%}}
form button{{background:#0f0;color:#000;border:none;font-family:monospace;padding:4px 10px}}
li{{margin:2px 0}} ul{{padding-left:20px}}
</style></head><body>
<h1>🔎 plocate <span class="dim">— filesystem index as a tile</span></h1>
<form action="" method="get"><input name="q" value="{html.escape(q)}" placeholder="pattern"> \
<button type="submit">search</button></form>
{body}
<p class="dim">provider: exec · protocol kant-tile/1 · backend `plocate -i`</p>
</body></html>"""


def respond(status: int, body: str, content_type: str = "text/html; charset=utf-8") -> None:
    json.dump(
        {"status": status, "content_type": content_type, "headers": {}, "body": body},
        sys.stdout,
    )
    sys.stdout.write("\n")


def main() -> int:
    try:
        request = json.load(sys.stdin)
    except Exception as error:  # noqa: BLE001 - the protocol says report, not crash
        respond(400, f"bad TileRequest: {error}", "text/plain; charset=utf-8")
        return 0

    query = request.get("query") or {}
    q = str(query.get("q", "")).strip()
    try:
        limit = max(1, min(LIMIT_MAX, int(query.get("limit", LIMIT_DEFAULT))))
    except (TypeError, ValueError):
        limit = LIMIT_DEFAULT

    if not q:
        respond(
            200,
            page("plocate", '<p class="dim">give the tile a query: <code>?q=nginx</code></p>'),
        )
        return 0

    if shutil.which("plocate") is None:
        respond(503, page("plocate", '<p class="dim">unsupported: plocate is not installed '
                                       "on this host</p>", q))
        return 0

    try:
        proc = subprocess.run(
            ["plocate", "-i", "-l", str(limit), "--", q],
            capture_output=True,
            text=True,
            timeout=2.5,
        )
    except subprocess.TimeoutExpired:
        respond(504, page("plocate", f'<p class="dim">timed out on <code>{html.escape(q)}</code></p>', q))
        return 0

    # 0 = hits, 1 = none. Exit 1 with a message is not "none": plocate prints
    # e.g. "plocate.db: Permission denied" when the index is unreadable, and an
    # empty result there would claim the filesystem has no match.
    if proc.returncode not in (0, 1) or proc.stderr.strip():
        respond(
            502,
            page("plocate", f'<p class="dim">plocate failed ({proc.returncode}): '
                            f'<code>{html.escape(proc.stderr.strip()[:400])}</code></p>', q),
        )
        return 0

    hits = [line for line in proc.stdout.splitlines() if line.strip()]
    if not hits:
        respond(200, page("plocate", f'<p class="dim">no path matches <code>{html.escape(q)}</code></p>', q))
        return 0

    items = "\n".join(
        f'<li><code>{html.escape(path)}</code></li>' for path in hits
    )
    respond(
        200,
        page(
            "plocate",
            f'<p class="dim">{len(hits)} path(s) matching <code>{html.escape(q)}</code> '
            f"(limit {limit})</p><ul>{items}</ul>",
            q,
        ),
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
