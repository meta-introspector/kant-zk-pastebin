# kant-tile Skill — writing, mounting and publishing a tile

**Name**: `kant-tile`
**Version**: 1.0
**Type**: Protocol / authoring
**Reference doc**: `docs/TILE_MOUNT_PROTOCOL.md`
**Worked example**: `tiles/harbormaster-tile/` (live at `/tile/harbormaster/`)

## When to use this

- A new surface should be reachable at `/tile/<name>/`.
- An existing program (daemon, CLI, `.so` plugin) should be readable without new host code.
- A tile must answer an image (PNG/SVG) and be shareable outside the host.
- A paste should *be* a tile rather than a note about one.

## The model, in one paragraph

A **mount document** is JSON naming a namespace (`name`) and something that answers
(`provider`). The host keeps a table of documents from `KANT_TILE_MOUNTS`
directories plus whatever was published over `PUT`, re-reads it when a file's
fingerprint changes, and routes `/tile/<name>/<path>?<query>` into the provider —
`http`, `static`, `exec`, `cdylib`, `builtin`. The provider returns one JSON
response object; the host serves it. There is no per-tile host code: adding a tile
is adding a document, and the document's descriptor CID identifies it.

## Steps

### 1. Write the tile

Pick the cheapest provider that fits:

| you have | provider |
|---|---|
| a daemon with an HTTP surface | `http` — `{"kind":"http","base":"http://127.0.0.1:PORT"}` |
| a directory of files | `static` — `{"kind":"static","root":"/abs/path"}` |
| a CLI that reads stdin | `exec` — `{"kind":"exec","command":["/abs/tool","--flag"]}` |
| a zos plugin (`cdylib`) | `cdylib` — `{"kind":"cdylib","path":"/abs/lib.so"}` |

A `cdylib` tile adds three exports to the existing zos ABI:

```rust
#[no_mangle] pub extern "C" fn tile_ping() -> i32 { 1 }

#[no_mangle] pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    let request: serde_json::Value = /* parse input: protocol, mount, method, path, query, body */;
    let out = serde_json::json!({
        "status": 200,
        "content_type": "text/html; charset=utf-8",
        "headers": {},
        "body": "<!DOCTYPE html>…"
    });
    std::ffi::CString::new(out.to_string()).unwrap_or_default().into_raw()
}

#[no_mangle] pub extern "C" fn tile_free_result(pointer: *mut c_char) {
    if !pointer.is_null() { unsafe { drop(std::ffi::CString::from_raw(pointer)) } }
}
```

`tile_free_result` is mandatory — a library with `tile_render` and no deallocator
is refused, because it would leak one allocation per render. Dispatch on
`request["path"]` and `request["query"]`; the plugin's own commands become the
tile's paths.

**Bytes** (a PNG, a PDF) cannot travel in `body`, which is a JSON string. Return
`body_base64` with a `content_type` naming the bytes; the host serves them
decoded. Nesting skips such a response: an image is not a fragment.

Keep the tile self-describing: its root should answer a short usage page naming
its paths, and every failure should be a real status with a message.

### 2. Build and install

The service runs under `ProtectSystem=strict` with `PrivateTmp=yes`, so a tile
library or root must live in the deployment's mount area — not in the checkout,
not in `/tmp`.

```bash
cargo build --release --manifest-path tiles/harbormaster-tile/Cargo.toml
sudo install -d -o kant -g kant -m 755 /mnt/data3/kant/pastebin-cidrefs/tiles/harbormaster
sudo install -o kant -g kant -m 755 \
  tiles/harbormaster-tile/target/release/libharbormaster_tile.so \
  /mnt/data3/kant/pastebin-cidrefs/tiles/harbormaster/libharbormaster_tile.so
```

The same `.so` can also be a host **plugin** (`/plugins`), not only a mount: at
startup `src/tiles.rs` scans `TILES_DIR` — a flat, colon-separated list of
directories — wraps every `lib*.so` whose `tile_ping` returns 1 and whose render
and free symbols resolve, and registers it under the file stem **minus `lib`**.
Name the library for the plugin you want: `tiles/vendormod-tile` sets
`[lib] name = "vendormod"` so it registers as `vendormod`, not
`vendormod_tile`. Discovery is once per start, so adding a plugin means a
restart (`systemctl restart kant-pastebin`) while adding a mount does not. Keep
one directory per plugin and set it in a drop-in, e.g.
`Environment="TILES_DIR=/mnt/data3/kant/pastebin-cidrefs/tiles/vendormod"`.

### 3. Publish or drop

Two ways, one table.

```bash
# the document, kept next to you — both routes below and the paste step reuse it
cat > harbormaster.json <<'JSON'
{"protocol":"kant-tile/1","name":"harbormaster","title":"⚓ Harbourmaster's Office",
 "provider":{"kind":"cdylib","path":"/mnt/data3/kant/pastebin-cidrefs/tiles/harbormaster/libharbormaster_tile.so"}}
JSON

# (a) drop it in a mount directory — pick this when there is no token
install -m 644 harbormaster.json \
  /mnt/data3/kant/pastebin-cidrefs/tiles/mounts/harbormaster.json

# (b) publish from a process that has the token — mounted before the response
curl -X PUT http://127.0.0.1:8090/api/tiles/harbormaster \
  -H "x-tile-token: $(sudo cat /mnt/data3/kant/tile-publish-token)" \
  -H 'content-type: application/json' --data-binary @harbormaster.json   # (b)
```

`PUT` needs a loopback peer and `KANT_TILE_PUBLISH_TOKEN`; with no token set it
answers 503 and says so. Publishing is deliberately local: a document can name an
`exec` provider, which runs with the service's privileges. `DELETE
/api/tiles/<name>` removes only what `PUT` wrote. Neither needs a restart — the
table is live.

### 4. Verify, then claim

```bash
curl -s -o /dev/null -w '%{http_code} %{content_type}\n' http://127.0.0.1:8090/tile/harbormaster/
curl -s http://127.0.0.1:8090/api/tiles | jq '.mounts[] | select(.name=="harbormaster")'
curl -s -o /dev/null -w '%{http_code} %{content_type} %{size_download}\n' \
  http://127.0.0.1:8090/tile/harbormaster/noc.png          # 200 image/png 109729
```

`/api/tiles` also carries `dirs`, `publish_dir`, `reloads` and `errors` — a mount
that fails to load appears there with the loader's message, not as a 404.
`GET /tiles` is the human table. Public URL is `<nginx-base>/tile/<name>/` (on
this host `https://solana.solfunmeme.com/pastebin/tile/<name>/`; nginx strips the
`/pastebin` prefix before the service sees it, so the service itself is
unprefixed on `127.0.0.1:8090`).

### 5. Compose

A tile may embed another with `<kant-tile name="plocate" path="search" query="q=nginx">`.
The host replaces it with the child's `200 text/html` answer, at most 4 deep,
refusing a cycle (same `mount/path?query` twice on the trail), refusing `..`, a
leading `/`, a NUL or a backslash, and refusing a `builtin` child. A child that
fails becomes a visible `div.kant-tile-error` naming the mount and the reason.
The response then carries `x-tile-nested: <n>` and, if anything failed,
`x-tile-nested-errors: <n>`.

### 6. Paste it

A paste whose body contains a `kant-tile/1` document is a tile paste. The page
shows the card and, above it, the mount answering at its root — fetched by the
host, so the HTML is the bytes `/tile/<name>` serves, not text the paste injected.
The card reads: `live · mounted` (green) when the mount answers; `not queued` with
a link to `/priority` when it has not been scanned into the queue; and the chroot
launch row only for a queued paste whose mount is not live. Those buttons act on a
queue entry, so a card without one must not render them.

```bash
curl -X POST http://127.0.0.1:8090/paste -H 'content-type: application/json' \
  -d "$(jq -n --rawfile c harbormaster.json '{title:"⚓ Harbourmaster", content:$c}')"
```

`POST /paste` needs `Content-Type: application/json` with `Paste` fields
(`content`, `title`, `description`, `reply_to`).

## Worked example: the harbormaster

`tiles/harbormaster-tile/` — a `cdylib` tile that is also a zos plugin, ~600 lines,
dependencies serde/serde_json/resvg, no host code.

| path | answer |
|---|---|
| `/` | the office: night sky, moon, quay, one ship per service, lanterns blinking |
| `/noc.svg` | the same drawing standalone (CSS `@keyframes`, `prefers-reduced-motion` honoured) |
| `/noc.png` | 2400×1040 via resvg, ledger and SVG inside an `iTXt` chunk |
| `/fleet.json` | the ledger alone |

Fleet: `?ships=forgejo:3000,pastebin:8090`, or `{"ships":[…]}` in a `POST` body,
else this host's own quay. A 200 ms `TcpStream::connect_timeout` per ship, on
threads: *under way* = connect, *in fog* = name resolves and port refuses,
*aground* = name does not resolve. Read the PNG back with a 6-line Python snippet
in the protocol doc's worked example.

## A tile with plugins

When one tile must read several sources (a plan, a registry, an orchestrator,
an index, the unit list), make the sources plugins inside the library rather
than separate tiles or host code. `tiles/gitmaster-tile/` is the pattern:

```rust
pub trait Plugin: Send + Sync {
    fn id(&self) -> &str;            // route: /plugins/<id> — &str, not &'static str
    fn title(&self) -> &str;         // so a crate name read from a manifest fits
    fn what(&self) -> &str;          // one line: what it is evidence for
    fn probe(&self, cx: &Ctx) -> Finding;  // read, never write
}
```

- `Finding` carries a `Status` (`Up`, `Degraded`, `Down`, `Missing`, `Unknown`),
  a sentence, facts and an optional table. Render the same value to HTML and to
  JSON so a page and `?format=json` cannot disagree.
- **Unmeasured is not a pass.** `Unknown` must mean "not measured", never
  "fine". gitmaster's shmem and SPARQL cells are `unknown` for every unit
  because no per-service measurement exists; its score counts passes over
  measurable cells only.
- **Cache with a TTL** (20 s per plugin, 60 s for a heavy report). Every probe
  runs on the request path: a tile that shells out per render becomes a load
  source for the services it is watching.
- **Bound every scan**: a deadline for filesystem walks, `timeout N find` for
  whole-tree searches, a cap on units, and a `truncated` fact when the cap was
  hit — a floor must not be printed as a total.
- **A mount and a plugin are two registrations.** `PUT /api/tiles/<name>` makes
  a tile reachable; `TILES_DIR` at startup makes the same `.so` a plugin that
  `/plugins` lists. Neither implies the other, and only the plugin one needs a
  restart — report which of the two you actually verified.
- **A tile that starts work needs a service, and the tile must not spawn.**
  `TileRequest` has no client address and the web tier must not hold a worker
  for a build, so the tile forwards a POST to a loopback service whose
  `--allow` list is fixed at startup. `tiles/pipeline-tile/` is the pattern:
tile + CLI + `serve` from one crate, sharing one reader.
- **pipelight's `running` is a claim, not a fact.** Check `event.pid` against
  `/proc`: a run whose process is gone is `stale`, and printing it as running is
  the failure the tile exists to avoid.
- **A `.so` can shadow a built-in plugin, on purpose.** `PluginRegistry` is a
  `HashMap` and `register` is `insert`, so a `TILES_DIR` tile named like a
  built-in replaces it, last one wins and silently. That is a legitimate way to
  retire a plugin that cannot answer — but verify the replacement from outside
  (`/plugins` description changes, `POST /plugin/<name>/<id>` returns the new
  shape), and write the shadowed name into the drop-in comment.
- **"Onboarded" is a conjunction of surfaces.** Registry entry, crate index,
  flake, chroot visibility and a unit are five independent facts about one
  module; measure each with its own probe and print them as five rows. When the
  surface you wrote is a *generated* artifact (a registry rebuilt by `ingest`),
  say in the same breath that the append can vanish — otherwise the green row
  is a promise the next scan breaks. Probe many hosts in parallel and treat a
  refused connection as `unknown`, never as "0 of N".
- **Two half-steps are not one fact.** "2 modules vendored by path" and "0 of the
  74 third-party crates a member names resolve to a vendor path" are both true
  of rbit: the vendored modules are transitive patches nothing names directly.
  Count them apart, with the list that says which is which, instead of adding
  them into one reassuring number.
- **Exec is allowed and should be visible.** `systemctl show`, `plocate -c`,
  `git --version` run as the unit's user with the unit's supplementary groups;
  a stored library replaced under a loaded tile needs `DELETE`+`PUT` (a plain
  `/api/tiles/reload` keeps the old mapping).
- **Decompose a workspace instead of summarising it.** rbit is 30 workspace
  members; one plugin saying "the binary is built" cannot say which module a
  fact belongs to. Give each member its own plugin whose id is the crate name,
  resolve the route only for members the workspace actually lists, and let the
  parent page show the tree. This is the one place `Plugin::id` must return
  `&str` rather than `&'static str`.
- **A substring match is not an identity.** For "onboarded in the vendormod
  registry", `name.contains("rbit")` matched `submodules/arbitrary` and turned a
  `degraded` host into `up`. Match a whole path segment.
- **A symlink to a directory is not a file.** `symlink_metadata().is_dir()` is
  false for a link, so a readable linked checkout reported as `file` and the
  plugin fell through to a stale registry. Report `dir (symlink)` and say
  `unreadable here` when the link's target cannot be opened.
- **Probe by project, not by literal name.** A plugin that looked for a binary
  named `rgit` reported `missing` while 52 MB of that forge's source (it is
  called `rbit`) sat on disk. Look for every name the project ships, then for
  its source workspace, and rank the answer: `up` only when a binary answers
  `--version`, `degraded` for a source tree, `missing` for neither.
- **A built binary is not where the textbook says.** This workspace's
  `.cargo/config.toml` set `build-dir`, so artifacts landed in `.cargo-build/`
  and `target/release/` stayed empty; the probe checks both.
- Env knobs with defaults (`KANT_GITPLAN_ORG`, `KANT_NORA_BASE`,
  `KANT_PIPELIGHT_API`, `KANT_FORGEJO_BASE`, `KANT_SPARQL_URL`, …) so the tile
  runs from a mount document without host changes.

A worked publish is the same three commands as above, with
`{"kind":"cdylib","path":"…/libgitmaster_tile.so"}`; the tile answers at
`/tile/gitmaster/`, `/plan`, `/plugins/<id>`, `/conformance`, `/fleet.json`.

## Pitfalls worth the keystrokes

- `KANT_TILE_MOUNTS` must be absolute; the unit has `HOME=/var/empty` and no
  working directory.
- `PrivateTmp=yes` — a mount under `/tmp` is a missing directory.
- A provider needing a host index needs the host's group: plocate's index is
  `root:plocate 0640` and `NoNewPrivileges=yes` kills its setgid bit, so the unit
  carries `SupplementaryGroups=plocate`. Without it: 502 with `Permission denied`.
- `KANT_TILE_PUBLISH_DIR` must be writable by the unit and outside `/tmp`.
- Rust raw strings: `="#` closes `r#"…"#`. Hex colour attributes in inline SVG
  are safer as single quotes.
- A response is capped at 2 MiB (`x-tile-truncated`); the mount's deadline applies
  to `exec` and `http`. A provider failure is a 502 with its message, never an
  empty 200.
- Two things must agree: what the tile claims in its root page and what it
  actually serves. A tile that lists six ships must connect to six ships.

## Honesty rules

- A missing tool is `503 unsupported` from the provider, not an empty result.
- A mount that cannot load is listed with the loader's error — never a silent
  omission.
- A connect is not a health check. Say which one the tile measured.
- Do not claim a deployment you did not verify with a request to the running
  service.
