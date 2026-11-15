# kant-tile/1 — mounting a tile

The pastebin is a tile mounting application: its own views and the tiles of
other programs are described by the same document, listed in the same table, and
called with the same request. A zos plugin becomes a tile by answering that
request; it does not link this crate and nothing here has to change.

## What is mounted

A mount is one JSON document, `*.json` in a mounts directory. The host reads
them once at startup (a bad document is listed with its error rather than
taking the host down).

```json
{
  "protocol": "kant-tile/1",
  "name": "plocate",
  "title": "🔎 plocate",
  "version": "0.1.0",
  "description": "Filesystem index search.",
  "provider": { "kind": "exec", "command": ["${MOUNT_DIR}/plocate-tile.py"], "timeout_ms": 4000 },
  "tags": ["search", "zos"],
  "source": "~/zos-server/plugins/omnisearch"
}
```

| field | meaning |
|---|---|
| `protocol` | must be `kant-tile/1`; anything else is refused at load |
| `name` | one lowercase URL segment: `[a-z0-9][a-z0-9._-]*`, ≤ 64 chars; the mount lives at `/tile/<name>` |
| `title`, `version`, `description`, `tags`, `source` | shown in the table and in `/api/tiles` |
| `a11y` | optional six coordinates, the same shape `plugin_a11y_coords` returns |
| `provider` | who renders it (below) |

`${MOUNT_DIR}` in `command`/`path` expands to the directory the document was
read from, so a mount can ship its provider next to it.

## The five providers

| `kind` | shape | who renders |
|---|---|---|
| `builtin` | `{"kind":"builtin","route":"/tile/ipfs"}` | this binary; `/tile/<name>` redirects to `route`, and the table is the catalog entry |
| `cdylib` | `{"kind":"cdylib","path":"/path/libfoo.so"}` | a `.so` exporting the tile C ABI (below) |
| `exec` | `{"kind":"exec","command":["/path/provider"],"timeout_ms":3000}` | any program: request JSON on stdin, response on stdout |
| `http` | `{"kind":"http","base":"http://127.0.0.1:8089","timeout_ms":3000}` | an upstream, reverse-proxied under `/tile/<name>/` |
| `static` | `{"kind":"static","dir":"/srv/site","index":"index.html"}` | this binary serves that directory: the mount is the server |

A `cdylib` that fails to load — missing `tile_ping`, not a library, wrong
architecture — still appears in the table with the reason and answers 502.
No mount is silently dropped.

## The request

Every provider receives the same object, whatever its transport:

```json
{
  "protocol": "kant-tile/1",
  "mount": "plocate",
  "method": "GET",
  "path": "",
  "query": { "q": "nginx" },
  "body": null
}
```

- `path` is the part after `/tile/<name>/`, without a leading slash; `""` is the
  mount root. Segments are checked before use: `..`, a leading `/`, a NUL or a
  backslash are refused with 404, so a mount's path namespace is its own.
- `query` is decoded, one value per key.
- `body` is the request body as text for methods that carry one, else `null`.

How it arrives:

- `exec`: the JSON on stdin (one line), the response on stdout. A `TileRequest`
  is also exported in `TILE_PROTOCOL`, `TILE_MOUNT` and `TILE_PATH`.
- `cdylib`: the JSON as the argument of `tile_render`.
- `http`: as a normal HTTP request to `<base>/<path>?<query>`, methods `GET`,
  `POST`, `PUT`, `DELETE`, body sent as `text/plain` when present.

## The response

```json
{ "status": 200, "content_type": "text/html; charset=utf-8", "headers": {}, "body": "<!DOCTYPE html>…" }
```

`status` defaults to 200, `content_type` to `text/html; charset=utf-8`. A
renderer may also return:

- a JSON object with no `body`/`html`, which is served as `application/json`
  (this is what the existing `.so` tiles already return, so they are mounted
  unchanged);
- plain text, served as `text/plain` — useful for `exec` wrappers that just
  print a command's output.

The host caps a response at 2 MiB (marking `x-tile-truncated`), applies the
mount's deadline to `exec` and `http`, and passes the status through. A provider
that fails is a 502 with its own message; it is never an empty 200.

## Discovery

`KANT_TILE_MOUNTS` is a colon-separated list of directories (an absolute path in
a deployment: the service's working directory is not the repository). With it
unset, `./tiles/mounts` is used when that directory exists.

- `GET /tiles` — the table: mount, renderer, descriptor CID, a try-it form for
  `exec`/`http`, load errors.
- `GET /api/tiles` — the same as JSON, plus `dirs` and `errors`.
- `GET /api/tiles/<name>` — one descriptor.
- `GET|POST /tile/<name>[/<path>]` — the mount.
- `GET /web-tiles`, `GET /api/web-tiles[?probe=1]` — the nginx surfaces, and
  the mounts generated from them.

The descriptor's `cid` is a CIDv1 (raw codec, sha2-256, base32) of the exact
document that was mounted, so the same declaration always has the same address
and a changed one never does.

## Web tiles: the nginx tree, mounted

A host's web surfaces are already written down once — as nginx config. The
pastebin reads the two live trees at startup and mounts what it finds there, so
the same surface is reachable through nginx and through `/tile/<name>/`:

- `/etc/nginx/services.d/*.conf` — one file per upstream service;
- `/etc/nginx/locations.d/*.conf` — one file per mounted web surface (the DASL
tile dashboards, the blaze tile pages, the trackers).

`KANT_NGINX_TILE_DIRS` (colon-separated) replaces those two directories; the
trees are read, never written. A `location` with `proxy_pass` becomes an `http`
mount — **the pastebin is the client**. A `location` with `alias`/`root` becomes
a `static` mount — **the pastebin is the server**.

Naming: a file with one surface uses the file's name (`forgejo.conf` →
`forgejo`). A file with several is a namespace and no surface gets the bare name:
`zone42.conf` → `zone42.hf`, `zone42.game`, …, and `location /` becomes
`<file>.root`. Two trees may name the same file; the second gets `-2`. A
hand-written mount document always wins over a generated one, and the collision
is listed under "Skipped" on `/tiles`.

What is *not* mounted, and why:

- a `location ~` regex — nginx rewrites from its captures and a mount only
  passes a path through, so the surface is reported in the notes;
- a location that proxies to this same service — it is already served here, and
  the catalog marks it `self`;
- an upstream with a `$variable`, which cannot be resolved from the document.

`GET /web-tiles` is the catalog: every surface, its file and line, its upstream,
and the mount that reaches it. `GET /api/web-tiles[?probe=1]` is the same as
JSON. A probe is a 250 ms TCP connect to a loopback upstream, done only when
asked (a remote upstream is marked `remote` and never probed), because
"listed" is not "reachable".

A `static` mount answers `GET`/`HEAD`, serves `index.html` for a directory (a
listing if there is none), resolves the path inside the directory and refuses a
symlink that leaves it. It carries text: an asset that is not text (png, wasm) is
`415` rather than a corrupted body — the nginx front is the place for those.

## A zos plugin as a tile

### 1. It already runs a daemon

Mount it as `http`. This is the zos `omnisearch`/`spool` shape — a `routes`
entry in the plugin manifest pointing at a local port:

```json
{ "protocol": "kant-tile/1", "name": "omnisearch",
  "provider": { "kind": "http", "base": "http://127.0.0.1:8089" } }
```

`/tile/omnisearch/search?q=rust` reaches `http://127.0.0.1:8089/search?q=rust`.

### 2. It is a command-line tool (plocate, omnisearch-multi.sh)

Mount it as `exec`. `tiles/mounts/plocate-tile.py` is the reference: read
`query.q` from stdin, run the tool, print the response object. Twenty lines of
shell or Python, no rebuild of either side.

### 3. It is a `cdylib` with the zos ABI

The zos ABI is `zos_plugin_name` / `zos_plugin_init` / `zos_plugin_destroy`, plus
per-plugin exports such as `zos_plugin_search(query, limit)`. To become a tile,
add the three tile exports and dispatch on `path`:

```rust
use std::os::raw::c_char;

#[no_mangle]
pub extern "C" fn tile_ping() -> i32 { 1 }

#[no_mangle]
pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    let request: serde_json::Value =
        serde_json::from_str(unsafe { std::ffi::CStr::from_ptr(input) }.to_str().unwrap_or("{}"))
            .unwrap_or_default();
    // The plugin's own commands are the tile's paths:
    //   /tile/repo-headers/search?q=…  →  zos_plugin_search("…", limit)
    let body = match request["path"].as_str().unwrap_or("") {
        "search" => {
            let q = request["query"]["q"].as_str().unwrap_or("");
            format!("<pre>{}</pre>", search_html(q))  // your renderer
        }
        _ => "<p>GET /tile/repo-headers/search?q=…</p>".to_string(),
    };
    let out = serde_json::json!({
        "status": 200, "content_type": "text/html; charset=utf-8",
        "headers": {}, "body": body,
    });
    std::ffi::CString::new(out.to_string()).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "C" fn tile_free_result(pointer: *mut c_char) {
    if !pointer.is_null() { unsafe { drop(std::ffi::CString::from_raw(pointer)) } }
}
```

`tile_free_result` is mandatory: the host refuses a library that has
`tile_render` but no deallocator, because it would leak one allocation per
render.

Manifest fields map straight across:

| zos `plugin.toml` / `manifest.json` | mount document |
|---|---|
| `name`, `version`, `description` | same |
| `binary` (`…/libzos_plugin_x.so`), `type: ffi` | `provider: {"kind":"cdylib","path":…}` |
| `routes` (local port) | `provider: {"kind":"http","base":…}` |
| `commands` | the mount's `path` segments |
| `plugin_a11y_coords` | `a11y` |

## Deployment notes (this host)

- `KANT_TILE_MOUNTS` must be absolute; the unit runs with `HOME=/var/empty` and
  no working directory of the repository.
- `PrivateTmp=yes` means a mount cannot live under `/tmp` — the service sees a
  private `/tmp`, and the mount is reported as a missing directory.
- A provider that reads a host index needs the host's access: `plocate`'s index
  is `root:plocate 0640`, and `NoNewPrivileges=yes` disables plocate's setgid
  bit, so the unit carries `SupplementaryGroups=plocate`. Without it the tile
  answers 502 with plocate's `Permission denied`, not an empty result.

## A mount's own hydration

A mount may carry the same completion vocabulary the host uses at `/hydration`.
The block is optional; when present it is validated, and the mount is refused if
it is not honest (an unknown component, a repeated component, or
`not_applicable` with no note):

```json
"hydration": [
  { "id": "interface", "status": "deployed", "evidence": ["GET /tile/plocate?q=nginx → 200"] },
  { "id": "static", "status": "not_applicable", "note": "rendered per request; nothing prebuilt" }
]
```

`/tiles` shows one glyph per entry (● deployed, ◐ declared, ○ missing, — n/a) and
`/api/tiles` returns the block. The host reports what it observes about the
host; a tile reports what it knows about itself, and neither claims the other's
components.

## Honesty rules

- A missing tool is `503 unsupported` from the provider, not an empty result.
- A mount that cannot be loaded appears in `/tiles` with the loader's error.
- Nothing is probed on every page view, so "listed" is not "reachable": an
  `http` mount answers its error when you call it.
- Only documents in `KANT_TILE_MOUNTS` are mounted. A request can choose a mount
  name and a path below it, never a program, a library or an upstream.
