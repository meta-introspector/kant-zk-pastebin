#!/usr/bin/env python3
"""Minimal Kant room client: parse an invite, derive the room, say a line.

No state file and no key share here.  Used by publish-cloudflare.py and by
GitHub Actions so a runner can update a room from a repository secret.

Invite input: env KANT_ROOM_INVITE (default) or --invite-file FILE.
The invite is a bearer secret and is never printed.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import sys
import urllib.request

MASK64 = (1 << 64) - 1
FNV_OFFSET = 14695981039346656037
FNV_PRIME = 1099511628211
UA = "kant-room/1.0"


def fnv1a(data: bytes) -> int:
    h = FNV_OFFSET
    for b in data:
        h = ((h ^ b) * FNV_PRIME) & MASK64
    return h


def digest(data: bytes) -> bytes:
    out = bytearray()
    for i in range(4):
        out += fnv1a(bytes([i]) + data).to_bytes(8, "big")
    return bytes(out)


def witness(data: bytes) -> str:
    return digest(data).hex()


def nat_to_bytes_be(n: int) -> bytes:
    if n < 0:
        raise ValueError("negative counter")
    if n == 0:
        return b""
    out = bytearray()
    while n > 0:
        out.insert(0, n & 0xFF)
        n >>= 8
    return bytes(out)


def parse_invite(text: str) -> dict:
    """Parse a kzinvite link (fragment) or bare hex envelope code."""
    s = text.strip()
    if "#" in s:
        s = s.rsplit("#", 1)[1]
    # Keep the code characters, like the CLI and the page do.
    end = 0
    while end < len(s) and (s[end] in "0123456789abcdef:"):
        end += 1
    code = s[:end]
    if not code:
        raise ValueError("no kzinvite code found")
    parts = []
    for field in code.split(":"):
        if len(field) % 2:
            raise ValueError("invite field is not hex")
        parts.append(bytes.fromhex(field))
    if len(parts) < 4 or parts[0] != b"kzinvite":
        raise ValueError("not a kzinvite envelope")
    relay = parts[1].decode("ascii")
    secret = parts[2]
    peer = parts[3].decode("ascii", errors="replace")
    if not relay.startswith("http"):
        raise ValueError("invite has no http(s) relay")
    return {"relay": relay.rstrip("/"), "secret": secret, "peer": peer,
            "room": witness(secret)}


def _post_line(relay: str, room: str, line: str) -> dict:
    req = urllib.request.Request(
        f"{relay}/room/{room}", data=line.encode(),
        method="POST", headers={"Content-Type": "text/plain", "User-Agent": UA})
    with urllib.request.urlopen(req, timeout=60) as r:
        body = r.read().decode()
    try:
        return json.loads(body)
    except Exception:
        return {"ok": True, "body": body}


def _get_cursor(relay: str, room: str) -> int:
    req = urllib.request.Request(
        f"{relay}/room/{room}?cursor=0", headers={"User-Agent": UA})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            ans = json.loads(r.read().decode())
        return int(ans.get("cursor", 0))
    except Exception:
        return 0


def compose_line(room: str, sender: str, seq: int, text: str) -> str:
    body = text.encode()
    core = (room.encode() + b"\0" + sender.encode() + b"\0"
            + nat_to_bytes_be(seq) + b"\0" + body)
    fields = [b"kzchat", room.encode(), sender.encode(),
              nat_to_bytes_be(seq), body, witness(core).encode()]
    return ":".join(f.hex() for f in fields)


def say(invite_text: str, sender: str, text: str, seq: int | None = None) -> dict:
    inv = parse_invite(invite_text)
    room = inv["room"]
    relay = inv["relay"]
    if seq is None:
        seq = _get_cursor(relay, room) + 1
    line = compose_line(room, sender, seq, text)
    ans = _post_line(relay, room, line)
    return {"ok": True, "room": room, "relay": relay, "seq": seq,
            "cursor": ans.get("cursor")}


def main(argv: list[str]) -> int:
    # Accept an optional `say` verb so both `kant_room.py --text ...` and
    # `kant_room.py say --text ...` work.
    if argv and argv[0] == "say":
        argv = argv[1:]
    ap = argparse.ArgumentParser(description="Say a line in a Kant room from an invite.")
    ap.add_argument("--text", help="message text (default: $KANT_ROOM_MSG)")
    ap.add_argument("--sender", default=os.environ.get("KANT_ROOM_SENDER", "gh-actions"))
    ap.add_argument("--invite-file", help="file containing the invite link (default: $KANT_ROOM_INVITE)")
    ap.add_argument("--seq", type=int, help="explicit message counter")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)
    invite = os.environ.get("KANT_ROOM_INVITE", "")
    if args.invite_file:
        invite = pathlib.Path(args.invite_file).read_text().strip()
    if not invite:
        print("kant_room: no invite (set KANT_ROOM_INVITE or --invite-file)", file=sys.stderr)
        return 2
    text = args.text if args.text is not None else os.environ.get("KANT_ROOM_MSG", "")
    if not text.strip():
        print("kant_room: empty message", file=sys.stderr)
        return 2
    try:
        out = say(invite, args.sender, text, args.seq)
    except Exception as exc:
        print(f"kant_room: {exc}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps(out, indent=2))
    else:
        print(f"sent seq {out['seq']} to room {out['room']} via {out['relay']}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
