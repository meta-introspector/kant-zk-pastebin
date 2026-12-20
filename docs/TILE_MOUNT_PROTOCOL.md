# kant-tile/1 — mounting a tile

The pastebin is a tile mounting application: its own views and the tiles of
other programs are described by the same document, listed in the same table, and
called with the same request. A zos plugin becomes a tile by answering that
request; it does not link this crate and nothing here has to change.

## What is mounted

A mount is one JSON document, `*.json` in a mounts directory. The host reads
them at startup and again whenever one changes (a bad document is listed with
its error rather than taking the host down; see "The table is live" below).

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
  print a command's output;
- `body_base64` instead of `body` when the answer is bytes — see *Bytes, when a
  tile answers an image* below.

The host caps a response at 2 MiB (marking `x-tile-truncated`), applies the
mount's deadline to `exec` and `http`, and passes the status through. A provider
that fails is a 502 with its own message; it is never an empty 200.

## Discovery

`KANT_TILE_MOUNTS` is a colon-separated list of directories (an absolute path in
a deployment: the service's working directory is not the repository). With it
unset, `./tiles/mounts` is used when that directory exists.

- `GET /tiles` — the table: mount, renderer, descriptor CID, a try-it form for
  `exec`/`http`, load errors.
- `GET /api/tiles` — the same as JSON, plus `dirs`, `publish_dir`, `reloads`
  and `errors`.
- `GET /api/tiles/<name>` — one descriptor.
- `PUT /api/tiles/<name>` — publish a document; mounted before the response is
  written (loopback only, with a token).
- `DELETE /api/tiles/<name>` — unpublish what `PUT` wrote.
- `POST /api/tiles/reload` — rebuild the table now.
- `GET|POST /tile/<name>[/<path>]` — the mount.
- `GET /web-tiles`, `GET /api/web-tiles[?probe=1]` — the nginx surfaces, and
  the mounts generated from them.

The descriptor's `cid` is a CIDv1 (raw codec, sha2-256, base32) of the exact
document that was mounted, so the same declaration always has the same address
and a changed one never does.

## The table is live

Mount documents are not read once and kept. On every request the host compares
a fingerprint of the mount directories — each directory's existence and mtime,
and each `*.json`'s length and mtime — with the fingerprint the table was built
from, at most once per 250 ms, and rebuilds when it differs. Three things
follow, and they are the reason the protocol has a host at all:

- a document dropped into a mount directory is mounted on the next request;
- a document written by `PUT /api/tiles/<name>` answers before that response is
  written;
- a `cdylib` is loaded once per descriptor CID and kept across reloads whose
  document did not change — a changed document is a new CID and a new library,
  so a mount never answers from the previous version of itself.

The fingerprint is a stat, not a read. A document rewritten to the same length
inside the same mtime tick is invisible to it, and so is a change to the nginx
tree the generated web mounts come from: `POST /api/tiles/reload` rebuilds
regardless. `/api/tiles` reports `reloads`, the count since the process started.

## Composition: a tile inside a tile

A tile composes another by writing the element in its own output:

```html
<p>Search the index:</p>
<kant-tile name="plocate" path="search" query="q=nginx"></kant-tile>
<kant-tile name="forgejo" />
```

The **host** resolves it: it calls the named mount with `GET <path>?<query>`
and inlines the answer before the outer response leaves. The closing tag is
optional and consumed when present. Attribute values are read as HTML, so a `&`
arrives as `&amp;`, and `query` is decoded per pair. Nothing in the browser has
to understand the element, and neither tile knows about the other — a new
provider joins an existing page by being named in it.

A page is not a program, so composition has rules:

| rule | why |
|---|---|
| only a `200 text/html` answer is inlined | a tile that answers JSON is data, not a fragment |
| depth at most 4 | a page composes a few levels; a tree has an owner |
| the same `mount/path?query` twice on one trail is a cycle | reported, not expanded |
| `..`, a leading `/`, a NUL or a backslash in `path` is refused | the namespace rule of `/tile/<name>/<path>`, unchanged |
| a `builtin` mount cannot be nested | its routes are this binary's own, not a fragment |
| a child that fails becomes a visible `div.kant-tile-error` | a gap in a page must not look like an empty tile |

### Bytes, when a tile answers an image

`body` is a JSON string and cannot carry a PNG. A tile that answers bytes returns
`body_base64` — standard base64 — with `content_type` naming what the bytes are;
the host serves them decoded, and nesting skips such a response (an image is not
a fragment). `/tile/harbormaster/noc.png` is the worked example: a 2400×1040 PNG
whose ledger and SVG travel inside an `iTXt` chunk, so the picture can be posted
anywhere and still be read back into the data that drew it.

### A paste that is a mount

A paste whose body is a `kant-tile/1` document is a tile, not a note about one:
the paste view renders the card **and** the mount answering at its root, so a
reader sees the tile itself. The body stays text (it is escaped like any paste),
which is exactly why the host, not the browser, fetches the tile: the bytes shown
are the bytes `/tile/<name>` would serve, composed the same way.

The response carries `x-tile-nested: <n>` (how many tiles were inlined) and,
when anything failed, `x-tile-nested-errors: <n>`; every failure is logged with
the mount it belongs to, and the box names the mount and the reason.

## Publishing from a new server

A server that has just started announces its tile to a running host:

```bash
curl -X PUT http://127.0.0.1:8090/pastebin/api/tiles/plocate \
  -H "x-tile-token: $KANT_TILE_PUBLISH_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"protocol":"kant-tile/1","name":"plocate","title":"🔎 plocate",
       "provider":{"kind":"http","base":"http://127.0.0.1:8089","timeout_ms":2000}}'
```

The document is written into the publish directory — `KANT_TILE_PUBLISH_DIR`,
else `<first mount directory>/published` — with a write-then-rename, then the
table is rebuilt, so the `cid` and `endpoint` in the response describe a tile
that already answers. `DELETE /api/tiles/<name>` removes a document `PUT`
wrote; a mount that came from anywhere else is not that endpoint's to remove.

Publishing is a local act, and the guard is deliberate: a published document
can name an `exec` provider, which runs with this process's privileges. So the
endpoint requires a loopback peer and `KANT_TILE_PUBLISH_TOKEN` in
`x-tile-token`. With no token set it answers `503` and says so — the honest
path is a file in a mount directory, which also needs no restart. Two ways,
one table.

## Running one: a tile as an actuator

A mount that runs code — `exec`, or a `cdylib` — is a view when it is read and
an act when it is written to. So `GET /tile/<name>` answers anyone, and
`POST /tile/<name>/<tail>` needs a session. Publishing and executing are the
same authority, so they are guarded by the same secret: the deployment's
`KANT_TILE_PUBLISH_TOKEN`.

A browser logs in once and keeps a cookie:

```bash
curl -c jar -X POST http://127.0.0.1:8090/pastebin/api/tiles/login \
  -H 'content-type: application/json' -d '{"token":"'"$KANT_TILE_PUBLISH_TOKEN"'"}'
curl -b jar -X POST http://127.0.0.1:8090/pastebin/tile/repo-onboard/vendormod_deps \
  -H 'content-type: application/json' -d '{"worktree":"/mnt/data1/2023/07/06/magmide"}'
```

The cookie is `kant_tile_session=<expiry>.<mac>` — `HttpOnly`, `SameSite=Strict`,
30 days, and no session table: the mac is keyed by the token, so a restart keeps
every cookie that has not expired and no cookie can be minted without the token.
A script may skip the login and send `x-tile-token` on each call.
`POST /api/tiles/logout` clears the cookie.

Two consequences worth knowing. A mount whose *read* is itself an act declares
`"auth": "session"` in its document and is gated for `GET` too. And composition
is not a way around the guard: a `<kant-tile>` marker inside another tile's body
is not inlined when the nested mount is gated and the page request carried no
session, so a paste naming an actuator cannot execute one for a viewer without
one.

The tile supplies the login box itself. The repo-onboard tile's `run` button
posts to `/tile/repo-onboard/<op>` and, on a `401`, opens a token field in that
row; the token goes to `/api/tiles/login` and the run is retried with the
cookie. The tile never stores it, and the paste never carries it.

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

### The same `.so` is a plugin: `TILES_DIR`

Mounting makes a tile reachable. Registering it as a **plugin** is a second,
separate step, and the host can do it without any host code: `src/tiles.rs`
scans `TILES_DIR` at startup and wraps every tile it finds as a `Plugin`, so it
appears in `/plugins` and can be run at `POST /plugin/<name>/<paste-id>`.

The scan is literal, and worth knowing before naming a crate:

- `TILES_DIR` is a colon-separated list of directories, scanned **flat** — a
  subdirectory is not searched;
- only files matching `lib*.so` are considered;
- each is opened, `tile_ping` must return `1`, and `tile_render` plus
  `tile_free_result` must resolve, else the file is skipped with a warning and
  the host starts anyway;
- the plugin name is the file stem **without the `lib` prefix**, so
  `libvendormod.so` registers as `vendormod`. That is why
  `tiles/vendormod-tile` sets `[lib] name = "vendormod"` instead of taking the
  crate name (`libvendormod_tile.so` would register as `vendormod_tile`).

Discovery happens **once, at startup**. A new `.so` appears in `/plugins` only
after a restart; `PUT /api/tiles/<name>` still mounts it immediately, and the two
registrations cannot disagree, because the mount document names the same file.

On this host the drop-in `zzzzzz-tiles-dir.conf` sets
`TILES_DIR=/mnt/data3/kant/pastebin-cidrefs/tiles/vendormod:/mnt/data3/kant/pastebin-cidrefs/tiles/nora`.
After the restart the journal showed `TILE loaded: vendormod` and `TILE loaded:
nora` (both `ping=1`), `/plugins` listed both, `POST /plugin/<name>/<paste-id>`
answered 200 for each, and the mount table held 173 mounts with 0 errors.

#### A `.so` can deliberately take a built-in's name

`PluginRegistry` is a `HashMap` keyed by `plugin.name()`, and `register` is a
plain `insert`, so a tile discovered from `TILES_DIR` **replaces** a built-in of
the same name — last registration wins, silently. `tiles/nora-tile` uses that on
purpose: the built-in `nora` plugin was four buttons whose every action answered
`nora registry actions disabled: no shell-out allowed`, so `libnora.so` now
occupies the name and `POST /plugin/nora/<paste-id>` returns the measured
registry. After the restart the `/plugins` description for `nora` changed from
`Nora crate registry — browse, search, and pin crates` to the generic
`Dynamically loaded tile plugin from .so`, which is how the replacement is
visible from outside. Nothing hangs off the old actions, but a name is a
namespace, not a label: check `/plugins` before choosing one, and say in the
drop-in comment which built-in you meant to shadow.

### Worked example: the harbormaster — a cdylib that answers bytes

`tiles/harbormaster-tile/` is the whole path end to end: a zos-shaped `cdylib`
that draws a NOC, answers a PNG, and was published onto this host without a
restart. Three dependencies (serde, serde_json, resvg), no host code.

| path | answer |
|---|---|
| `/tile/harbormaster/` | the office as HTML with inline SVG: one ship per service, one lantern each |
| `…/noc.svg` | the same drawing standalone (CSS animation, no script) |
| `…/noc.png` | `body_base64`, 2400×1040, ledger and SVG inside an `iTXt` chunk |
| `…/fleet.json` | the ledger alone |

The fleet is `?ships=forgejo:3000,pastebin:8090` (`name:port`, or
`name:host:port`), or `{"ships":[…]}` in a `POST` body; with neither it is this
host's own quay. A ship is *under way* when a 200 ms TCP connect succeeds, *in
fog* when the name resolves and the port refuses, *aground* when the name does
not resolve. That is a connect, not a health check, and the tile says so.

Build, install, publish — the three commands a new tile needs:

```bash
cargo build --release --manifest-path tiles/harbormaster-tile/Cargo.toml
sudo install -o kant -g kant -m 755 \
  tiles/harbormaster-tile/target/release/libharbormaster_tile.so \
  /mnt/data3/kant/pastebin-cidrefs/tiles/harbormaster/libharbormaster_tile.so

curl -X PUT http://127.0.0.1:8090/api/tiles/harbormaster \
  -H "x-tile-token: $(sudo cat /mnt/data3/kant/tile-publish-token)" \
  -H 'content-type: application/json' \
  --data-binary '{"protocol":"kant-tile/1","name":"harbormaster",
    "provider":{"kind":"cdylib","path":"/mnt/data3/kant/pastebin-cidrefs/tiles/harbormaster/libharbormaster_tile.so"}}'
```

The install directory is the deployment's mount directory, not the checkout:
`PrivateTmp=yes` and `ProtectSystem=strict` mean the unit cannot load a library
out of the repository. `PUT` answers 201 with the `cid` and `endpoint` of a tile
that already serves — the table is rebuilt before the response is written.

The PNG is the shareable form, and the `iTXt` chunk carries the whole ledger, so
a picture posted anywhere can be read back into the data that drew it:

```bash
python3 - <<'PY'
import struct, json
d = open('noc.png','rb').read(); i = 8
while i < len(d):
    n, = struct.unpack('>I', d[i:i+4]); k = d[i+4:i+8]
    if k == b'iTXt':
        b = d[i+8:i+8+n]
        print(json.loads(b[b.index(0)+3:].split(b'\0', 2)[2])['ships'])
    i += 12 + n
PY
```

And a paste that *is* the document shows it: paste the mount document and the
page renders the card — `launch state live · mounted` once the mount answers,
`not queued` with a link to `/priority` while it does not, and the chroot launch
row only for a queued paste whose mount is not live. `skills/kant-tile/SKILL.md`
is the short version of all of this.

### A tile with plugins: the gitmaster

`tiles/gitmaster-tile/` is the other shape a cdylib takes: one library that
reads eight sources and shows them as one office. `plugin.rs` holds the trait —
`id`, `title`, `what`, `probe(&Ctx) -> Finding` — and `plugins/mod.rs` is the
registry, so adding a source is adding a module and a line, not a new tile.
The trait returns `&str`, not `&'static str`, for one reason: a source can be
decomposed. rbit is a 30-member workspace, so each member is a plugin of its own
(`rbit-core`, `rbit-git`, `rbit-server`, …) whose id is the crate name read from
the manifest on disk; `find()` resolves a member only if the workspace really
lists it, and a plausible-looking name that is not a member is a 404. `plugins`
shows the tree, `plugins/<crate>` is one module's manifest, source size,
dependencies and vendored modules.
`conformance.rs` is a second layer over the same findings: gitplan.org's five
properties, measured per unit.

| path | answer |
|---|---|
| `/tile/gitmaster/` | the office: the plan, one lamp per plugin, the scoreboard top |
| `…/plan` | `~/dotagents/gitplan.org`, parsed — headings and the numbered policy |
| `…/plugins` | the registry: what each plugin is evidence for, then rbit decomposed |
| `…/plugins/<id>` | one source; `…/plugins/plocate?q=nginx` is a search |
| `…/plugins/<crate>` | one rbit workspace member — its manifest, source, deps |
| `…/conformance` | the five properties per unit, `?limit=` to widen, `?format=json` |
| `…/fleet.json` | everything above, as JSON |

A `Finding` is a `Status`, one sentence, facts and a table. `Status::Unknown` is
the default answer: shmem has no per-service registration step and SPARQL holds
no unit records, so those two cells stay `unknown` for every unit rather than
turning green because the endpoint answered. `score()` counts passes over
*measurable* cells, which is why a row reads `1/3`, not `1/5`.

Findings are cached for 20 s per plugin, the scoreboard for 60 s: `systemctl
show` per unit and `plocate -c` per term are cheap but not free, and a tile that
polls on every request would make the office a load source. Probes are bounded —
a 400 ms filesystem deadline, `timeout 3 find` for pipeline files, 200 ms per
forgejo lookup — and a truncated scan says so instead of reporting a total it
did not reach.

What it measured on this host, the first time it ran:

- nora 0.9.2 answers with 7 registries, and `/mnt/data1/nora/config/nora.toml`
  still carries `[cargo] proxy = "https://crates.io"` — cached, not offline-pure,
  exactly the caveat gitplan.org records;
- 17 `pipelight.toml` files, and **no `pipelight` binary resolves** — `~/bin` and
  `/run/system-manager/sw/bin` are both empty of it, which is the 203/EXEC class;
- `fast-pipelight-api.service` answers on `:8091`, which is the port gitplan.org
  still lists as SPARQL, so a SPARQL query there returns 404 and the tile says
  "not the SPARQL endpoint" rather than calling it down;
- the Rust forge is called **rbit**, and `rgit` is the name people use for it;
  the plugin now finds both. The source arrived as a 12.9 MB paste attachment
  (`20261119_164309_rbit_main_hphakpe27cz3`, `application/octet-stream` — a zip
  with a flat content type, which is why it is not findable by filename), and
  `cargo build --release -p rbit-server` produced `rbit 0.3.0` (61 MB) which the
  plugin measures with `--version`: 26 crates plus 4 tools (30 workspace
  members, counted from manifests), lockfile, vendored deps. Two things it taught the plugin: this workspace's own
  `.cargo/config.toml` redirects artifacts to `.cargo-build/`, so `target/release`
  alone misses the binary; and rbit's default port `:3000` is the port forgejo
  already answers on here — a real collision, not a hypothetical one;
- a project is not a literal binary name. `rgit` was reported `missing` for a
  day while 52 MB of its source sat on disk, because the probe looked for the
  wrong string; the fix was to search by project, report a source tree as
  `degraded` (not `up`), and only claim `up` when a binary answers;
- **vendormod is two onboardings, and they disagree.** rbit carries `gix-utils`
  and `sqlx-sqlite` in `vendor/rust/`, pinned by path and excluded from the
  workspace — 2 of 2 pinned — while the vendormod registry (2,993 modules,
  `source_dir = /home/mdupont/dasl`) holds **no entry naming rbit**. The plugin
  reports both and stays `degraded`: carrying vendored modules is not the same
  fact as being registered. Measuring it also caught a false positive worth
  recording — a substring test for "rbit" counted `submodules/arbitrary` as an
  rbit entry and flipped the finding to `up`. Only a path segment that *is* the
  project counts;
- the forgejo join has to try the flattened mirror name (`mdupont/github.com__
  <owner>__<repo>`) and then the search API; most units genuinely have no
  project, which is the plan's own measured baseline.

`vendormod` then outgrew its plugin slot: the same measurement is also a
tile and a plugin of its own (`tiles/vendormod-tile/`, mounted at
`/tile/vendormod`, registered as `vendormod`). It reports the two onboardings as
two facts and prints the work that remains — the 74 third-party crates the 30
members name, 0 of which resolve to a vendor path, ordered by how many members
depend on them. "Continue vendorizing" is that list, not a status: the 2 modules
already vendored are transitive patches that no member names, so "2 vendored"
and "0 of the worklist vendored" are both true and must be said separately.

### nora: the registry as a tile, and the purity it cannot prove

`tiles/nora-tile/` is the second plugin promoted out of a host binary. The
built-in `nora` plugin could not answer anything, and the only real reading of
the registry lived inside gitmaster; this crate is both, as a `.so`. It is
mounted at `/tile/nora` and registered as the plugin `nora`, taking that name
from the built-in (see the `TILES_DIR` section above).

| path | answer |
|---|---|
| `/tile/nora/` | health, all seven registries, cache counters, client config |
| `/tile/nora/crate/<name>` | does the sparse index hold a document for this crate, and which versions |
| `?format=json` | either page |

The distinction the tile exists for: `/health` says the registry is answering,
and it is — `status: healthy`, 7/7 registries `ok`, 267,408,812 bytes stored, no
cache misses unserved (cargo hit 5,960 / miss 1,617 when this was written). But
nora's own config still carries `[cargo] proxy = "https://crates.io"`, so a
build is **cached, not offline-pure**. The status is therefore `warn`, and the
directive line says `cached, not offline-pure: proxy = https://crates.io in
/mnt/data1/nora/config/nora.toml`. `/cargo/index/config.json` cannot show this:
it is what the proxy hands the client (`api` and `dl` pointing at
`solana.solfunmeme.com/nora/cargo`). Purity is read from the file on disk, and
`up` requires every claim at once — answering, healthy, all registries ok, no
proxy. An unreadable config is `warn`, never `up`.

`/crate/<name>` is the question a shell-out was standing in for: the index
document cargo would request, at the crates.io prefix path (`serde` →
`se/rd/serde`, `serde_json` → `se/rd/serde_json`, `abc` → `3/a/abc`). A 404 is
`gone` and stated as "the index answered, the crate is absent" — not an outage.
Crate names reach a URL path, so anything that is not `[A-Za-z0-9_-]{1,64}` is
refused before any request is made.

### fast: the workspace the services came from, measured

`tiles/fast-tile/` mounts `~/projects/fast` at `/tile/fast`. That directory is
where this host's own services came from — the pipelight front (:8091), the tile
service (:8870), the GOAP planner (:8842), the findings dashboard (:18100), the
go-live API (:8080) — and it is not a git repository, so there is no commit to
read. The page is therefore a reading of the host, not of a checkout, and it
answers for the six things that directory is made of:

| section | what is measured |
|---|---|
| services | `deploy/units/*.service`: bind, port, and whether that port is listening |
| nix | `nix/flake.lock` inputs and what each is pinned to; `nix/manifests/` |
| nora | each `crates/` workspace member, asked of nora's sparse index |
| pipelight | the declared pipelines and each one's last run |
| forgejo | `GET /api/v1/version` on the forge |
| chroot | the `/mnt/data3/chroot-*` roots, and whether each has its own store |
| ipv6 | global addresses, link-local interfaces, and listeners on `tcp6` |

Three rules it follows, each of which changed an answer:

- **Nothing is spawned.** The web tier does not fork, so "is the unit up" is
  asked as "is its port listening", read from `/proc/net/tcp{,6}`. That is also
  the part a caller cares about; a unit that is `active` with nothing listening
  is not a service.
- **Absent ≠ unknown.** A crate the index does not name is `absent`; an index
  that does not answer is `unknown`, and the page says which. Nine workspace
  crates, none of them in nora when this page was first written, is the
  onboarding finding — it is not an outage, and printing it as one would hide the
  work (the column now reads 8/9, see below).
- **Declared ≠ installed.** Both sets are listed — `deploy/units/*.service` top
  level only, and `/etc/systemd/system/fast-*.service` — and any unit systemd
  has that the repository does not name is printed by name. The seventh
  (`fast-gui2proof-tile.service`) used to be exactly that: running on `:8404`
  with nothing in the repository that would recreate it. It is declared now,
  byte for byte as installed, with a comment block on what is odd about it — a
  `--planner` path of `/nix/store/placeholder` that does not exist, a
  `--planner-dir` spelled `dasl-goap-planar` where the directory is
  `dasl-goap-planner`, and `root` with no `StateDirectory`. Those are recorded
  rather than fixed: correcting them means restarting a live service around a
  planner path the unit file cannot know, and the tile is the second reading of
  the pair, not a deployment. 7 declared, 7 answering, 7 installed, 0
  undeclared — the unit is `active` but `disabled`, so it still will not come
  back after a reboot.

IPv6 is reported as it is: one global address, a ULA on `lo`
(`fd00:64:4::1`), two link-local interfaces, six listeners on `tcp6`. Forgejo is
the one service in the stack that already binds `::`. With no global v6 address
and an A record that points at loopback, the stack is IPv6-capable, not
IPv6-reachable, and the page says that instead of claiming dual-stack.

#### Upgrading a tile's code: the restart was the loader's, not the tiles'

Until now a rebuilt cdylib needed `systemctl restart kant-pastebin`, and the
mount table was not the whole reason. `install` and `cp` rewrite a file in
place, so the `.so` keeps its inode — and dlopen keys an open library by device
and inode, so a second `Library::new` on the same path hands back the code that
was mapped first. The table cached by descriptor CID as well, which is the hash
of the mount *document* and does not change when only the code does.

Both ends now say "this is a different file": each cached entry records the
device, inode, length and mtime-with-nanoseconds of the library it came from,
and a changed stamp loads it again — out of a content-addressed copy in the
process's temporary directory, so the new bytes always have a path dlopen has
never seen. Copies are pruned once nothing answers from them; unlinking a mapped
library leaves the requests already running in it intact, which is why the swap
does not have to wait for them.

Measured on 2026-11-20 against one process (PID 4066930): `libfast.so` rebuilt
in place with a marker in its heading, `POST /api/tiles/reload`, marker served —
three times, `probe-1`, `probe-2`, then the source of record reverted, whose
build came back byte-identical to the library that had been running
(`267d4176…`). Same PID throughout; no restart. A tile upgrade is now

```sh
cargo build --release --manifest-path tiles/<tile>/Cargo.toml
sudo install -o kant -g kant -m 755 tiles/<tile>/target/release/lib<tile>.so \
    /mnt/data3/kant/pastebin-cidrefs/tiles/<tile>/lib<tile>.so
curl -X POST http://127.0.0.1:8090/api/tiles/reload
```

The service was restarted once to move onto the binary with this loader; that
was the last one it needs. For the record, `~/zos-server`'s `hot-reload-dev`
branch does not contain a loader that would have done this — its dev server is
restarted by a file watcher, and `test-hot-swap.sh` starts a second server on a
second port, which swaps processes rather than code.

#### The nora column went from 0/9 to 8/9, and why it was 0

The first reading was not a registry problem. Eight of the nine manifests had no
`version` in `[package]`, so cargo reported `version = 0.0.0, publish = []` and
refused outright (`package.publish must be set to true…`). Two edits made them
publishable, both restorations of what the workspace already said it wanted:

- `version.workspace = true` in each of the eight — `crates/Cargo.toml` has
  declared `[workspace.package] version = "0.1.0"` all along, and nobody
  inherited it;
- `blaze-cache = { path = "../blaze-cache", version = "0.1.0" }` in
  `blaze-build`, because cargo will not publish a path dependency that carries no
  version to fall back on.

Publishing is then `cargo publish -p <crate> --registry nora` from
`crates/`, in dependency order (`blaze-cache` before `blaze-build`), and the tile
is the check: it asks the index for each crate and prints the versions it finds.
Eight are now at `0.1.0`.

The ninth is `findings-server`, and it cannot be published: its `main.rs` has
`include_str!("page.html")` and no `src/page.html` exists anywhere in the
workspace, so the package fails its own verify build (`failed to verify package
tarball`). `--no-verify` would put a crate in the registry that does not
compile; the missing file is the fix. (`tile-service` has a `page_html`
*function* and builds fine — the two look alike only in a grep.)

`~/projects/fast` had no version control, so those edits existed in that
directory and nowhere else. It is a git repository now (`git init -b main`):
import `c428d24` is the tree as found, and `e34f156` is the nine lines above and
nothing else. The 5.6 GB of `target/` output, nora's own crate storage under
`data/` and the pipelight run state are ignored, which leaves 172 tracked files
in 523 KiB.

The pipeline reading is `pipeline::model`, not a second parser: the same code
that decides a run is `stale` when its pid is gone. Linking it meant the
`.so` exports had to become optional — two `tile_render` symbols in one cdylib
is a link error — so `pipeline-tile` now has a `tile-abi` feature, on by default,
and a crate that wants only the reader depends on it with
`default-features = false`.

### pipeline: a tile that starts a build, and the one process allowed to

`tiles/pipeline-tile/` is the first plugin that does something rather than only
read, so it is the first that needs all three surfaces:

| surface | what it is |
|---|---|
| tile | `/tile/pipeline/` — the nora publishers, their last run, and a Run button |
| CLI | `pipeline ls\|status\|logs\|run <name>` — the same data, and a way to start without a browser |
| service | `pipeline serve --allow <names>` — the only process that starts a pipeline |

The split is not ceremony. The host's web tier must not spawn (a run takes
minutes; an actix worker would be held for the whole build), and the tile cannot
tell a loopback reader from a public one — `TileRequest` carries no client
address. So the tile renders, the browser POSTs to
`/tile/pipeline/run/<name>`, the tile forwards that one call to
`127.0.0.1:8092`, and the service decides. Its allowlist is fixed at startup:
a name that is not both declared in `pipelight.toml` **and** named to
`--allow` cannot be started by any caller, whatever the URL says. The form's
POST is public, exactly as the built-in pipelight tile's buttons already are;
what is public is the trigger, not the choice of pipeline.

`pipeline` is also a `.so` in `TILES_DIR`, so `POST /plugin/pipeline/<paste-id>`
runs the index page as a plugin.

#### The status is not pipelight's word

pipelight leaves a run marked `running` when the process that owned it is gone —
on this host 95 of 110 stored documents say `running`, and at most one can be.
The tile reads `event.pid` from the run and checks `/proc/<pid>`: alive is
`running`, gone is **`stale`**, and the page prints "marked running but pid N is
gone". A run that is stale is finished as far as the tile is concerned, and it
is never counted as work in progress.

Within one run pipelight appends a document per state change, all sharing a
start time, so the reader takes the **last** document in the newest file, not
just the newest start time. The step's `duration` and `commands` are frequently
`null` mid-run, which is why they are `Option`s: a required struct there made
every in-progress run unreadable, and the tile showed "never run" for a build
that was running.

There is one more gap, and it is the one that misleads: pipelight writes a run's
first document a moment *after* the process starts, so a page reloaded
immediately after clicking Run still holds the **previous** run — and printed
its `succeeded`, which is a claim about a build that has not begun. The service
knows what it spawned, so the tile asks it (`GET /api/pipelines`) and prints
**`starting`** when the service's pid is not the one in the log. A starting run
shows every step `pending`, never the old run's step states.

#### Keeping it up: `kant-pipeline-tile.service`

The unit lives beside this document (installed to `/etc/systemd/system/`), and
its comments are the reasoning. Two details are worth repeating because both
produce failures that look like pipeline failures:

- **`PATH` must include `/home/mdupont/.nix-profile/bin`.** `cargo` and `rustc`
  are nix-profile binaries and are *not* in `~/.cargo/bin`. Without it every
  step dies in 46 ms with `sh: 1: cargo: not found` and the run is reported as a
  build failure — which is what the first run under this unit did.
- **`ExecStart` points at the worktree's `target/release/pipeline`.** The
  service is the code of that checkout, so the upgrade is `cargo build
  --release` there then `systemctl restart kant-pipeline-tile`; there is no
  installed copy to drift from the source. For the same reason the unit runs as
  `mdupont`: the runs write `.pipelight/` in that worktree and publish using the
  token in `~/.cargo/credentials.toml`.

The unit is `ProtectSystem=strict` with writes only to `/mnt/data3`, `~/.cargo`
and `/tmp`, and it holds on loopback. Verified under the unit: a run started
from the tile, followed by uuid, `succeeded` on all five steps, `NRestarts=0`.

#### The pipeline it exists for: `publish-nora-tiles`

`pipelight.toml` now declares it: build `nora-tile` and `vendormod-tile`,
publish each to nora if that version is not already in the index, then verify by
reading the sparse-index document cargo would request. Publishing is idempotent
and staged from the commit:

- `cargo publish` inside this repository fails with a bare `No such file or
directory` because cargo asks git which files belong to the crate and the
submodule `vendor/rust-ipfs` is not checked out here. `scripts/publish-to-nora.sh`
extracts `HEAD:<crate>` with `git archive` into a scratch directory and publishes
from there — the published bytes are the commit's, not the working tree's.
- The last step reads the index (`/cargo/index/no/ra/nora-tile`), because an
upload answering 200 is not the same as a crate cargo can resolve. nora has no
listing API, so the check is per crate and names the version it found.

Not built here: the wasm client. The service is CORS-open and speaks plain JSON,
so a browser client is a fetch away, but no `wasm32` target is installed on this
host and calling that surface done without compiling it would be a claim, not a
measurement.

### Onboarding is five surfaces, not one

"Onboarded" was the last claim still being made in prose, so the tile now
measures it per surface. A crate can be in the module registry, absent from the
crate registry, unbuildable outside the workspace, invisible in the build
chroot and unknown to systemd all at once; each row is a different fix, and each
is read rather than assumed.

| surface | what is read | state when the tile was last asked |
|---|---|---|
| `vendormod` | registry entries whose path segment is the project | **up** — 30 of 3023 entries name rbit |
| `nora` | the sparse index document cargo would request, per module | **gone** — 0 of 30 have one |
| `flake.nix` | a `flake.nix` in each member and at the workspace root | **gone** — 0 of 30, no root flake |
| `chroot` | the checkout's path as it appears inside the chroot root | **up** — after a bind mount, binary present |
| `systemd` | `rbit*` units, plus the tile's own plugin drop-in | **gone** — no rbit unit; the drop-in is installed |

What the two `up` rows took, and what the three `gone` ones still need:

- **vendormod.** The 30 members were appended to
  `vendormod-registry.json` as `rbit/<crate>` at 0.3.0, pointing at the GitHub
  project. This is an edit to a generated artifact: `cargo-vendormod ingest`
  rebuilds the file from its `source_dir` (`/home/mdupont/dasl`) and would drop
  them, and the tool's `onboard` subcommand is a stub, so there is no add-one
  path yet. A backup sits beside the file, and the entries say `not scanned` in
  `git_status` so a reader can tell them from scanned rows. Onboarding that
  survives regeneration means adding rbit to that source tree, which is a
  decision about someone else's checkout, not a write a tile should make.
- **chroot.** `/mnt/data3/chroot/data/chroot/kant/rgit` did not exist. A bind
  mount of `/mnt/data3/kant/rgit` there makes the checkout, and the 61 MB binary
  at `target/release/rbit`, readable from inside the chroot. It is a mount, so
  it does not survive a reboot; persisting it is a `.mount` unit, and the tile
  reports the path's absence rather than pretending the mount is permanent.
- **nora.** 404 for every module. Publishing is `cargo publish --registry nora`
  in dependency order, which needs a token and 30 ordered publishes; the tile
  says what is missing and does not attempt it.
- **flake.nix.** rbit ships no flake, per member or at the root, so a module
  cannot be built without the workspace's path dependencies.
- **systemd.** The tile's own registration *is* a unit drop-in (`TILES_DIR`);
  rbit has no unit, and inventing one that binds the default `:3000` would
  collide with forgejo on the same host.

Two measurement rules came out of writing it. The nora sweep is one request per
module **in parallel**: nora answers a missing crate in 12–27 ms, so 30
sequential probes outran a 600 ms budget and reported `unknown` for a registry
that had answered every query. And an unreachable index is `unknown`, never
`gone` — "0 of 30" from a refused port is a claim about the crates that the port
did not support.

Environment knobs, all with host defaults: `KANT_GITPLAN_ORG`, `KANT_GIT_MIRRORS`,
`KANT_WORKTREE_ROOTS`, `KANT_TASKS_DIR`, `KANT_NORA_BASE`, `KANT_NORA_CONFIG`,
`KANT_PIPELIGHT_API`, `KANT_PIPELIGHT_ROOTS`, `KANT_FORGEJO_BASE`,
`KANT_SPARQL_URL`.

## Deployment notes (this host)

- `KANT_TILE_MOUNTS` must be absolute; the unit runs with `HOME=/var/empty` and
  no working directory of the repository.
- `PrivateTmp=yes` means a mount cannot live under `/tmp` — the service sees a
  private `/tmp`, and the mount is reported as a missing directory.
- A provider that reads a host index needs the host's access: `plocate`'s index
  is `root:plocate 0640`, and `NoNewPrivileges=yes` disables plocate's setgid
  bit, so the unit carries `SupplementaryGroups=plocate`. Without it the tile
  answers 502 with plocate's `Permission denied`, not an empty result.
- `KANT_TILE_PUBLISH_TOKEN` turns on `PUT /api/tiles/<name>`. Unset is the
  default and answers 503; a deployment that publishes sets it in the unit's
  environment and keeps the host on loopback behind nginx.
- `KANT_TILE_PUBLISH_DIR` must be writable by the unit and outside `/tmp`, for
  the same `PrivateTmp=yes` reason as the mount directories.
- The source the service runs is a git worktree, not a copy:
  `/mnt/data3/kant/pastebin-tiles-prod`, branch `deploy/tiles-prod`, branched
  from the merge commit production was already running. Its `git status` is
  empty and its tip is what `kant-pastebin` was built from, so "what is running"
  has an answer. The tile work first reached this host by rsyncing a dirty tree
  into a build directory with no `.git`; once that tree's uncommitted work was
  committed, the copy earned nothing, so it was removed and only its `target/`
  remains as the shared build cache.
- To deploy: build in that worktree with
  `CARGO_TARGET_DIR=/mnt/data3/kant/gh-tiles-build/target cargo build --release
  --bin kant-pastebin`, `install -m 755` the binary to
  `/mnt/data3/kant/pastebin-tiles-bin/kant-pastebin`, restart the unit, then
  request a tile: `systemctl is-active` says the process is up, not that the
  tile answers. Landing newer mainline work on the deploy branch is a merge, not
  another copy.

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
