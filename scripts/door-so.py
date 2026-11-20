#!/usr/bin/env python3
"""The door as a shared object: dlopen the layout, hand it a page.

`tiles/door-wasm` is a cdylib, so the same crate that builds `door.wasm` also
builds a native `.so` with the same three exports. This is the smallest host for
it — python's `ctypes`, no build step, no node, no wasm runtime — and it is what
`scripts/door-install.sh` runs to prove the installed `.so` works.

    door-so.py url=/tiles from=20
    door-so.py --page notes.md url=notes.md
    door-so.py --page - < notes.md

Arguments are the /door query string, as in `door` and `door-wasm`. The module is
found via `--lib`, `$DOOR_SO`, `/usr/local/lib/door/libdoor.so`, then
`~/.local/lib/door/libdoor.so`.
"""

import ctypes
import os
import sys
import urllib.request

DEFAULT_ORIGIN = "http://127.0.0.1:8090"

USAGE = """door-so.py — a page in an ASCII frame, drawn by a shared object

  door-so.py url=/tiles                  fetch /tiles and draw it
  door-so.py url=/tiles from=20          the same page, from line 20
  door-so.py --page notes.md url=notes.md
  door-so.py --page - < notes.md         stdin

arguments  url= cols= rows= from= skip= origin=   (the /door query string)
options    --page FILE   hand over a page instead of fetching; `-` is stdin
           --lib FILE    the .so (default: $DOOR_SO, then the install paths)
           --help        this"""


def find_lib(named):
    candidates = [
        named,
        os.environ.get("DOOR_SO"),
        "/usr/local/lib/door/libdoor.so",
        os.path.expanduser("~/.local/lib/door/libdoor.so"),
    ]
    for candidate in candidates:
        if candidate and os.path.isfile(candidate):
            return candidate
    raise SystemExit(
        "no libdoor.so: run scripts/door-install.sh, build tiles/door-wasm "
        "natively, or pass --lib"
    )


def parse(argv):
    pairs, page, lib = [], None, None
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg in ("--help", "-h"):
            print(USAGE)
            raise SystemExit(0)
        if arg.startswith("--"):
            flag, inline = (arg.split("=", 1) + [None])[:2]
            if inline is None:
                i += 1
                if i >= len(argv):
                    raise SystemExit(f"{flag} needs a value")
                inline = argv[i]
            if flag == "--page":
                page = inline
            elif flag == "--lib":
                lib = inline
            else:
                pairs.append((flag[2:], inline))
        elif "=" in arg:
            key, value = arg.split("=", 1)
            pairs.append((key, value))
        else:
            pairs.append(("url", arg))
        i += 1
    return pairs, page, lib


def page_bytes(page, origin, target):
    if page == "-":
        return sys.stdin.buffer.read(), None
    if page:
        with open(page, "rb") as handle:
            return handle.read(), None
    url = target if target.startswith(("http://", "https://")) else (
        origin.rstrip("/") + (target if target.startswith("/") else "/" + target)
    )
    with urllib.request.urlopen(url, timeout=10) as response:
        return response.read(), response.headers.get("content-type")


def main(argv):
    pairs, page, lib = parse(argv)
    field = {key.lower(): value for key, value in pairs}
    origin = field.get("origin") or os.environ.get("DOOR_ORIGIN") or DEFAULT_ORIGIN
    target = field.get("url", "/")

    body, content_type = page_bytes(page, origin, target)

    spec = "\n".join(
        [f"{key}={value}" for key, value in pairs]
        + [f"origin={origin}"]
        + ([f"content-type={content_type}"] if content_type else [])
    )

    door = ctypes.CDLL(find_lib(lib))
    door.door_alloc.restype = ctypes.c_void_p
    door.door_alloc.argtypes = [ctypes.c_size_t]
    door.door_free.restype = None
    door.door_free.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    door.door_render.restype = ctypes.c_void_p
    door.door_render.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]

    def put(data):
        buffer = ctypes.create_string_buffer(data, max(len(data), 1))
        ptr = door.door_alloc(max(len(data), 1))
        ctypes.memmove(ptr, ctypes.addressof(buffer), len(data))
        return ptr, len(data)

    spec_ptr, spec_len = put(spec.encode())
    page_ptr, page_len = put(body)
    out = door.door_render(spec_ptr, spec_len, page_ptr, page_len)
    door.door_free(spec_ptr, spec_len)
    door.door_free(page_ptr, page_len)
    if not out:
        raise SystemExit("the module returned no frame")

    # [u64 little-endian length][utf-8 frame]
    length = ctypes.c_uint64.from_address(out).value
    frame = ctypes.string_at(out + 8, length).decode()
    door.door_free(out, 8 + length)
    print(frame)


if __name__ == "__main__":
    main(sys.argv[1:])
