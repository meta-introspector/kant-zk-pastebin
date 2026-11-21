# Tile & Plugin Surface

What was added on 2026-11-14: seven built-in plugins, the GitHub operation
library, and the isolated tile executor — plus the two tiles that ship with
them.

## 1. Built-in plugins

Registered in `src/main.rs` right after the pre-existing plugins:

```rust
registry.register(Box::new(plugins::task::TaskPlugin::new()));
registry.register(Box::new(plugins::github::GitHubPlugin::new()));
registry.register(Box::new(plugins::lean_ctx::LeanCtxPlugin::new()));
registry.register(Box::new(plugins::lean_worker::LeanWorkerPlugin::new()));
registry.register(Box::new(plugins::planner::PlannerPlugin::new()));
registry.register(Box::new(plugins::shmem::ShmemPlugin::new()));
registry.register(Box::new(plugins::sops::SopsPlugin::new()));
registry.register(Box::new(plugins::tantivy::TantivyPlugin::new()));
```

| Plugin | File | What it answers |
|---|---|---|
| `chroot_activity` | `src/plugins/chroot_activity.rs` | What the chroot root wrote recently — files by region, 1 h and 24 h windows, newest changes |
| `github` | `src/plugins/github.rs` | GitHub issues & PRs — parse refs, render the tile, `fetch`/`attach`/`task`/`pull`/`worktree` actions |
| `lean-ctx` | `src/plugins/lean_ctx.rs` | lean-ctx agent context — MCP tools, memory, knowledge, packages, sessions |
| `lean-worker` | `src/plugins/lean_worker.rs` | Aristotle compilation worker — `run_planner`, `oracle_status` |
| `planner` | `src/plugins/planner.rs` | GOAP A\* plan, tile tasks, narrative, oracle status |
| `resolve` | `src/plugins/resolve.rs` | Content-address a rendered artifact — CIDv1, raw, sha2-256 |
| `shmem` | `src/plugins/shmem.rs` | IPLD CAR shmem — `query`, `list` over the DASL CID blocks |
| `sops` | `src/plugins/sops.rs` | age/GPG encrypted secrets for deploy configs |
| `tantivy` | `src/plugins/tantivy.rs` | full-text search over the paste archive |

Every plugin follows the same shape: `detect` on paste content (returns
`is_*` plus a `tile_html` fragment), then one action per button. They are
reachable at `POST /plugin/<name>/<paste-id>` like the older ones.

Module wiring:

- `src/plugins/mod.rs` declares all seven (it previously listed only
  `approval`, `git`, `git2nora`, `forgejo`, `nora`, `pipelight`, `pipelite`,
  `screenshot`, `task`).
- `src/lib.rs` declares `github_ops`, `tile_executor`, `tile_isolation`
  alongside `tiles`.

## 2. `src/github_ops.rs` — the operation half of the GitHub tile

The tile only renders; this module is what runs when a button is pressed, and
it is a library so the API, the E2E script and the tests share one
implementation. Two rules shape it:

- the only host ever contacted is `github.com` / `api.github.com`, built from
  a validated owner and repo — a paste picks *which* GitHub object, never
  *where* the request goes;
- every subprocess is `git` with argv assembled from validated components —
  no shell, no interpolation, no paste-supplied flag — re-checking
  `is_safe_branch` / `is_safe_component` even though the tile already did.

Locations are env-tunable so E2E can point the whole module at a sandbox.

## 3. Isolated tile execution

| Module | Role |
|---|---|
| `src/tiles.rs` | loads standalone `.so` tiles from `TILES_DIR`, wraps them as `Plugin`s (`tile_ping` / `tile_render` / `tile_free_result`) |
| `src/tile_executor.rs` | resolves `TILE_CHROOTS`, picks native vs isolated, runs the tile and turns its JSON into a `PluginResult` |
| `src/tile_isolation.rs` | `clone(CLONE_NEWUSER\|CLONE_NEWPID\|CLONE_NEWNS)` → chroot → `dlopen` → `tile_render`, JSON over pipes |
| `src/portd.rs` | the client for portd's loopback API: a berth's port is allocated and recorded, not guessed |
| `src/berths.rs` | a zone per isolated process, and the socket the zone and portd's number name |
| `src/plugins/portd.rs` | the registry as a tile (`/tile/plugin/portd`) and an API (`/plugin/portd/<id>`), writes narrowed to `kant-tile-*` |

`TILE_CHROOTS` format: `tile_name:chroot_path:lib_path,...`. A tile with no
entry runs natively (the `.so` is loaded in the parent process).

`LoadedTile` now keeps its `lib_path` (`LoadedTile::lib_path()`) so the
executor can dlopen the same file from inside the chroot.

A wasm host cannot hand a tile a pointer into its own address space, so the
interface has one more symbol, exported by every tile that is built for wasm:

```c
unsigned char *tile_alloc(size_t len);      /* a buffer in the module's memory */
void           tile_dealloc(unsigned char *ptr, size_t len);
```

The host asks for `len` bytes (terminator included), writes the input there,
and calls `tile_render` with that offset — the same call the dlopen'd loader
makes, with a pointer the callee can actually dereference. Native tiles are
unaffected: `tile_alloc` is additive, and a deploy that never asks for wasm
never calls it.

`tile_render` receives the paste's own content as a single string
(`PluginInput::tile_input()`), not a JSON envelope: a tile decides what that
string means — a CID for `ipld-query-tile`, a query for `sparql-query-tile`,
org text for `org-tile`. A tile that writes it into HTML must escape it, as
`ipld-query-tile` does for its input attribute.

A paste's header is not content, so it is not in that string. A tile that wants
it exports a second entry point and receives it as JSON:

```c
/* optional; tiles without it are called through tile_render alone */
char *tile_render_meta(const char *content, const char *meta_json);
```

```json
{"id":"a1b2","url":"http://host/paste/a1b2","title":"graph in the middle",
 "keywords":["rdfa","nested"],
 "fields":{"Title":"graph in the middle","Keywords":"rdfa, nested","Author":"…"}}
```

`title` falls back to the paste's id when the paste has no `Title:`, `keywords`
is split the way the index splits it (commas and whitespace, deduplicated), and
`fields` is the header exactly as written, so a paste can carry a field this
server has never heard of. The metadata is additive: `tile_render` keeps its
one-string meaning, and the isolated path sends both strings NUL-separated on
the same pipe, where a one-string tile reads content up to the first NUL —
byte-for-byte what it read before. `PasteMeta` is the same data in process, for
built-in plugins.

`spawn_tile_execution` wires the two pipes to the child's stdin/stdout
(`dup2` in the clone callback), keeps only the parent ends as `OwnedFd`s, and
leaks the clone stack deliberately — the child runs on it after the spawning
frame returns. Writing the input also closes the parent's write end: EOF is how
the child knows the payload is complete, and the parent is about to wait for its
answer.

A tile named in `TILE_CHROOTS` runs in its own user/pid/mount namespace. Its
filesystem is a **union, not a copy**: the tile owns one small layer, and
inherits everything else from layers shared read-only with the other tiles.

```
TILE_CHROOTS=org_tile                                             # namespaces only, this fs
TILE_CHROOTS=org_tile:/srv/kant/apps/org_tile:/lib/liborg_tile.so  # its own layer
TILE_CHROOT_BASE=/srv/kant/root:/srv/kant/base                    # shared, read-only
```

The child mounts an overlayfs inside its own namespace: the tile's layer
first, then `TILE_CHROOT_BASE`'s layers in order, with a private tmpfs as the
upper. So a tile sees its own `.so` on top of libc, `/etc` and whatever else
the shared layers hold, and anything it writes dies with it. The whole union
lives in a fresh tmpfs at `/tmp/.kant-union` inside the child's mount
namespace — that path does not exist on the host, and every child may use the
same one because each has its own namespace.

A tile needs no operating system of its own. On this host the shared layers are
the chroot environment in `~/projects/fast` — the `system-manager` root at
`/mnt/data3/chroot/system-manager/root`, which is also what its units step into
(see `~/projects/fast/CHROOT.md`) — plus a `lib/` layer holding libc, libm,
libgcc_s and the loader from the fast store. A tile's own layer then holds one
file:

```
/mnt/data3/chroot/kant/apps/org_tile/lib/liborg_tile.so     # the app's entire layer
```

What being in the namespaces means:

- the mount namespace is made private before anything is mounted, so a tile's
  mounts cannot reach the host's
- `proc`, `dev` and `tmp` are mounted inside the merged tree, never on the
  host's own directories; `dev` is a tmpfs because an unprivileged user
  namespace refuses `devtmpfs`, and a tile needs no devices
- the child is mapped into its own user namespace by the parent before it
  starts (`/proc/<pid>/uid_map`, `gid_map`, after `setgroups=deny`). Without
  that mapping its filesystem identity is the unnamed 65534 and creating a
  directory in its own tmpfs fails `EOVERFLOW` — the overlay's upper could
  never be built
- a bare tile name means namespaces over *this* filesystem, and the `.so` is
  loaded where it was discovered; `chroot("/")` is not a chroot and is read as
  "no layer". A layer that is not a directory is an error before anything is
  mounted

On this host the tree is `/mnt/data3/chroot/kant`, beside the chroot
environment it shares:

```
kant/tiles/                     TILES_DIR: the .so files the loader discovers
kant/spool/                     UUCP_SPOOL: the pastes
kant/base/lib/                  the shared lib layer: libc, libm, libgcc_s, ld.so
kant/apps/<tile>/lib/lib<tile>.so   one tile's entire layer
```

```bash
K=/mnt/data3/chroot/kant
TILES_DIR=$K/tiles UUCP_SPOOL=$K/spool \
TILE_CHROOT_BASE=/mnt/data3/chroot/system-manager/root:$K/base \
TILE_CHROOTS="org_tile:$K/apps/org_tile:/lib/liborg_tile.so" \
  ./target/release/kant-pastebin
```

### A berth: an address and a port per process

A port is not an identity when every isolated process shares one address space:
two tiles that both want to listen collide, and a socket cannot be named on its
own. Two registries already exist for exactly this. portd owns port allocation
on the host — its `ports/ports.json`, the marked block in `/etc/services`, and
the refusal of any port that is registered, recorded, or listening — and
`chroot-loopback-aliases.service` gives each jail its own zone
(`127.64.<zone>.1` with `fd00:64:<zone>::1` alongside). So the pastebin asks
portd for the port and keeps the zone, and harbourmaster is where both will end
up.

Every tile that is isolated into namespaces is given a **berth**: a zone and a
port that belong to it alone.

| Field | Example | Meaning |
|---|---|---|
| `BERTH_ZONE` | `128` | the zone, shared by both address forms |
| `BERTH_IPV4` | `127.64.128.1` | the half that is reachable today: all of `127/8` is loopback, no privilege needed |
| `BERTH_IPV6` | `fd00:64:80::1` | the half that names the socket portd and harbourmaster will route |
| `BERTH_PORT` | `8405` | the port portd recorded for this process |
| `BERTH_ADDR` | `[fd00:64:80::1]:8405` | the berth as a socket string |
| `BERTH_URL` | `http://127.64.128.1:8405/` | what a client on this host can open |

The port is portd's answer, not a number this server picked. At registration
(`TileExecutor::new`, so once per process name) `src/portd.rs` posts to
`/ports/allocate` on the loopback API:

```json
{"name":"kant-tile-org_tile","owner":"systemd:kant-pastebin.service",
 "proto":"tcp","scope":"loopback","addr":"127.64.128.1","prefer":8405,"write":true}
```

Three things make that idempotent and honest:

- the name is derived from the tile (`kant-tile-<tile>`, sanitised into portd's
  alphabet), so a restart asks about the same allocation instead of taking a
  second one;
- the zone's address is what the berth is registered *on*, so portd's registry
  and this server name the same socket, and a reader of `ports.json` sees where
  to connect;
- `prefer` carries the port from the last start. If portd still holds the name
  it refuses with `name 'kant-tile-org_tile' is already registered on port
  8405`, and that refusal *is* the answer: the port in it is taken back. If the
  preferred port went to somebody else, the berth asks again for any free port.

portd writes the allocation into its source of truth; `portd render` is what
puts the line in `/etc/services` (`portd` does it at unit start, so a deploy
cannot leave the two disagreeing). After a render, `getent services
kant-tile-org_tile` answers `8405/tcp`.

### portd as a tile, and as an API

A registry only half of every berth lives in is not a service to be asked
about from a shell; it is part of the system. So portd is a tile like any
other — `src/plugins/portd.rs`, registered in the same registry, listed by
`/tiles`, served at `/tile/plugin/portd` — and an API on the route every plugin
already answers: `POST /plugin/portd/<id>` with `{"action": …}`.

| action | answer |
|---|---|
| `view` (default) | every managed allocation, whether `/etc/services` is in step, and the tile's HTML |
| `health` | the daemon's own account: registry, source, capture file, whether writes need a token |
| `allocate` | `{"name","addr"?, "port"?, …}` → the port portd chose |
| `release` | `{"name"}` → gives it back (refused while something listens) |

The tile reads with `src/portd.rs` — the same client the berths allocate with,
so the page and the registration cannot disagree about what the registry says.
Writes are narrowed to the names this server owns: `kant-tile-*`, and nothing
else. portd holds `nginx-front`, `host-ssh` and eighty other rows, and a page
reachable from a paste must not be able to unregister the host's web front, so
`release` and `allocate` refuse any other name before portd is asked. The tile
marks berth rows in cyan and gives only them a button.

The same registry is a **ZOS plugin** too, in `portd/zos-plugin/` of the
system-manager repository: a dependency-free `cdylib` exporting the
`zos_plugin_*` ABI, whose `portd_ports`, `portd_health`, `portd_audit`,
`portd_allocate`, `portd_release` and `portd_render` operations return portd's
own JSON rather than a second spelling of it. It is registered in the ZOS
plugin registry (`~/zos-server/plugins/portd` → that directory,
`discover-plugins.sh` regenerating `zos-plugin-registry.json`), and this server
hosts that registry itself (section 9), so the tile here, the plugin there and
the berth allocator are three faces of one registry instead of three copies of
it.

The zone is not portd's yet — it allocates sockets, not addresses — so
`src/berths.rs` keeps it, persisted to `$KANT_BERTHS` (default
`/mnt/data3/kant-pastebin/berths.json`): zone `128..=254`, clear of the low
zones the chroot aliases hold. A native tile gets no berth: it runs inside the
pastebin process, which already has one.

Configuration is the environment, and every part has a default that works on a
host with portd:

| Variable | Default | Meaning |
|---|---|---|
| `PORTD_URL` | `http://127.0.0.1:8410` | the loopback API |
| `PORTD_TOKEN` | unset | bearer token, when the daemon was given one |
| `PORTD_OWNER` | `systemd:kant-pastebin.service` | the owner portd records |
| `KANT_PORTD` | unset | `off` skips portd entirely |
| `KANT_PORTD_WRITE` | `1` | `0` is a dry run: a port, but unrecorded |

A host without portd — or one that stopped answering — still gets a berth,
because a tile that cannot listen is worse than one listening on a port the
host's registry does not know about: the fallback picks from `20000..=39999`,
kept clear of portd's `8400..=8999` so a fallback can never shadow a recorded
allocation. That is a warning in the log, not a silent substitution.

`berths::bind` takes a berth's socket. The IPv4 listener needs nothing; the IPv6
one sets `IPV6_FREEBIND`, because a berth is not an address the kernel was told
about and a process must be able to take the socket it was given without root
and without waiting for the alias service. Both listeners share the berth's port
(`V6ONLY` keeps them from colliding). Making the IPv6 form connectable *from
this host* still means `ip -6 addr add fd00:64:<zone>::1/128 dev lo` — the alias
service's job today, harbourmaster's once it hands out addresses.

## 4. The forge as a typed layer

`src/forgejo/` reads Forgejo's REST API as a database: `model.rs` is the tables
(repositories, issues, pull requests, comments, labels, milestones, branches,
commits, users) with the keys that join them, `query.rs` is the `Select` that
builds a query without sending it, and `mod.rs` is the client and the transport
seam.

```rust
let forgejo = forgejo::client_from_env();          // FORGEJO_URL, FORGEJO_TOKEN
let repo = forgejo::RepoRef::parse("mdupont/retro-sync-sops")?;

let page = forgejo.issues(&repo).state(AnyState::Open).limit(10).page().await?;
for issue in page.items {
    println!("{} {}", issue.key(), issue.title);  // mdupont/retro-sync-sops#508 …
}
let one = forgejo.issue(&repo, 508).one().await?;
let thread = forgejo.issue_comments(&repo, 508).all().await?;
```

Three properties are the point of it:

- **A paste picks the row, never the host.** `RepoRef` accepts `owner/name`, a
  forge URL, `git@host:owner/name`, a `/forgejo/`-prefixed URL and a `#12` or
  `/issues/12` tail; it rejects anything that climbs or is not a plain
  component. The address comes from `FORGEJO_URL` alone.
- **The transport is a seam.** `Transfer` is the only thing that opens a socket,
  so all 37 tests of this layer run against recorded replies.
- **Rows are tolerant, and a bad reply is an error, not an empty row.** Forgejo
  sends `"labels": null` for an unlabelled issue, objects in one reply and bare
  names in another, and wraps repo search in `{"ok":true,"data":[…]}`; all
  three are decoded rather than dropped.

Two things about *this* deployment that the layer encodes: pull requests are
read through the issues table (`type=pulls`), because `/repos/{o}/{r}/pulls`
answers 404 here while the issues table always works; and the forge's own URLs
carry a `/forgejo/` prefix, so a reference's repository is its last two path
segments, not its first two.

`src/forgejo_api.rs` serves the layer at `/forgejo-api/…`:

| Route | Rows |
|---|---|
| `/forgejo-api/repo/{owner}/{repo}` | the repository, plus its open issues and pulls |
| `/forgejo-api/repo/{owner}/{repo}/issues?state=&labels=&q=&limit=&page=` | issues |
| `/forgejo-api/repo/{owner}/{repo}/issues/{number}` | one issue, its labels and its comments |
| `/forgejo-api/repo/{owner}/{repo}/pulls?state=` | pull requests (the issues table, `type=pulls`) |
| `/forgejo-api/repos?q=` | repository search |
| `/forgejo-api/health` | the forge version, or why it could not be read |

Unknown query parameters are dropped rather than relayed, `limit` is clamped to
100, and the token is used only here — a tile's script never sees it.

## 5. Tiles shipped in this change

- `tiles/chroot-manager/` — `default.nix` + README that build minimal rootfs
  tarballs (`nix build ./tiles/chroot-manager#chroot-glibc231`) so a tile gets
  its own libc version.
- `tiles/vaicu-task-tile/` — a `cdylib` crate exporting the tile C-ABI
  (`tile_ping`, `tile_render`, `tile_free_result`) and rendering the vaicu
  task list.
- `tiles/org-tile/` — the reference two-string tile: it exports
  `tile_render_meta` and takes its title, author and tags from the paste's
  header, keeping whatever the org text states itself (`#+TITLE:`,
  `#+AUTHOR:`, `#+FILETAGS:`) in preference to it.

Three tiles are built into the server rather than loaded as a `.so`, and are
served at `/tile/plugin/<name>/{paste}`:

- `forgejo` — a repository, issue or pull request. The paste names it
  (`mdupont/retro-sync-sops`, `owner/repo#12`, or a forge URL); the card asks
  `/forgejo-api/…` for the rows and fills itself in, so the render stays
  synchronous and the token stays on the server.
- `nora` — the registry view over a paste that names the registry.
- `pipelight` — a pipeline paste; its buttons call the pipeline API, which is
  where a run actually happens.

## 6. Targets: one crate, several artifacts

A tile is a function from two strings to one string, and that ABI is not
Rust-specific: the native `cdylib` and the `wasm32` module export the same
`tile_ping`, `tile_render`, `tile_render_meta` and `tile_free_result`, and the
caller reads a NUL-terminated string out of whichever memory holds it. So one
crate is compiled more than once and nothing in the tile changes:

```
liborg_tile.so                      # cargo build --release
org_tile.wasm                       # cargo build --target wasm32-unknown-unknown --release
```

Both are discovered from `TILES_DIR`, named by the file: `lib<name>.so` is the
native artifact, `<name>.wasm` the wasm one, and either may be absent. All six
tile crates in `tiles/` build both ways today (`zos-circuit-tile` is the
exception: it depends on `erdfa-dasl`, a native crate, so it has no wasm
artifact). Suspiciously, nothing in them had to change — they are functions of
one string, and the only thing a wasm build needs beyond that is `tile_alloc`.

### The reference says which artifact

The composition is the specification, so the target is written on the reference
rather than in the environment:

```html
<link rel="owl:imports" inlist="" href="/tile/plugin/org_tile" />
<link rel="owl:imports" href="/tile/plugin/org_tile?target=wasm" />
<link rel="owl:imports" href="/tile/plugin/org_tile" data-target="wasm" />
```

and in the shorthand headers, `Tiles: org_tile@wasm`. A reference that names no
target means the artifact this process runs, so every composition written before
targets existed still means what it meant. Two references may name the same tile
with different targets: the paste gets both, each rendered through its own
artifact.

The same reference works on the tile's own page, which is how to look at one
artifact alone: `/tile/plugin/org_tile/<paste>?target=wasm`. `/tiles` lists the
artifacts each tile exists as, each linking to that artifact.

### A target that cannot run is refused, not replaced

`tiles::choose_target` is the only place a reference is interpreted, so the
in-process loader and the chrooted executor answer the same paste identically:

| Reference | Answer |
|---|---|
| no target, or `target=native` | the native artifact, in process or in its chroot |
| `target=wasm`, artifact present | the wasm artifact, in a fresh `Store` |
| `target=wasm`, no artifact | refused: says only native exists |
| `target=wasip2` | refused: names the unknown target and the ones this build knows |

Refusal rather than fallback is the point: a paste that asked for one program
must not be quietly shown another. The refusal is an error inside the card, so
the rest of the composition still renders.

### What the wasm host gives a tile

`src/wasm_tile.rs` runs the module with wasmtime: build an `Engine`, compile the
file, instantiate with an empty `Linker`, place the input through `tile_alloc`,
call `tile_render` or `tile_render_meta`, read the NUL-terminated result out of
linear memory, and let the tile free both sides.

Three policies are deliberate:

- **No imports.** A module that imports anything is refused, naming the
  imports: a tile is handed its input, it is not given a host. No WASI, no
  clock, no filesystem — the same guarantee `chroot` gives natively, from the
  other direction.
- **Fuel.** `Store::set_fuel` bounds a render, so a tile that loops is stopped
  instead of holding the request open.
- **The sandbox is the artifact's, not the deployment's.** A wasm artifact runs
  in process even when the native artifact of the same tile is configured for a
  chroot, because the module cannot reach the filesystem to begin with.

Compilation happens per render (~15 ms for the 555 KB org tile) and could be
cached by artifact path and mtime if it ever shows up in a profile.

**Not there yet:** the DAG-CBOR side of a circuit. `ciborium` and `ipld-core`
are already dependencies, so a paste can carry a CID-addressed datagram
document, but the schema of that document (which fields name tiles, targets,
inputs and edges) is a decision, not a default; the RDFa graph is the
specification until it is made.

## 7. Composition on a paste page

A paste is a composition of tiles, and it says so in its own escaped RDFa: one
`owl:imports` per tile, each object the tile's URL. `inlist` is what makes it
ordered — RDFa turns those links into an `rdf:List`, so the order they are
written is the order they render:

```
Title: composition demo

* first item
* second item

&lt;div prefix="owl: http://www.w3.org/2002/07/owl#"&gt;
  &lt;div about="#paste" typeof="owl:Ontology"&gt;
    &lt;link rel="owl:imports" inlist="" href="/tile/plugin/org_tile" /&gt;
    &lt;link rel="owl:imports" inlist="" href="/tile/plugin/ipld_query_tile" /&gt;
  &lt;/div&gt;
&lt;/div&gt;
```

`GET /paste/<id>` renders each tile in a 🧱 Tiles section, fed the paste's body
with the graph cut off it — the graph is the statement about the composition,
not content for the tiles. Each card is itself the triple it renders
(`rel="owl:imports" resource="<url>"`), so the page says what the paste said.

The paste's graph is the element that declares the namespaces the composition is
written in (`prefix="owl: …"` / `xmlns:owl`), and it is cut out of the body by
matching that element's own closing tag. A graph may therefore sit anywhere in a
paste: in the middle of prose, or inside a wrapper of the paste's own, and what
surrounds it survives and is fed to the tiles.

Escaped values stay escaped. The paste is not unescaped wholesale before
matching; each tag is unescaped when it is found, so text that is escaped *one
level deeper* remains a value rather than becoming markup:

- A graph quoted inside `<pre>`, `<code>`, `<textarea>`, `<script>` or
  `<style>` is text the paste is showing, not an import — it is neither imported
  nor cut from the body.
- A graph escaped twice (`&amp;lt;link … /&amp;gt;`) is a value inside a value
  and never matches at all.
- A graph nested inside the paste's own graph is part of the same document graph
  and its links are imports like any other.

- **A tile is a URL.** `href` may be `/tile/plugin/<name>` under any base path,
  an absolute URL on this host, or `tile:<name>`. A URL this process does not
  serve stays a link plus a note in its card: remote tile URLs are never
  fetched from a paste's graph.
- **A name that is not a loaded tile** — or that is a built-in plugin rather
  than a `.so` — gets a note in its card while the rest of the page renders.
- `?tiles=a,b` overrides the graph, so a composition can be previewed on any
  paste without editing it. The older `Tiles: a, b` header still names tiles
  for pastes written before the graph.
- `erdfa:composedOf`, in any prefix or as its full namespace IRI, is accepted
  as the same predicate as `owl:imports`.
- `GET /tiles` lists what is loaded; `GET /tile/plugin/<name>/<id>` is the
  single-tile view of the same render.

### The same composition as a DAG

An `inlist` is a chain, and a chain is a DAG with nothing to say about which
node feeds which. A paste can carry that instead — a circuit, written as a
DAG-CBOR document and detected by its `type`:

```json
{"type": "tile-circuit", "version": "1",
 "nodes": [
   {"id": "text_native", "tile": "org_tile"},
   {"id": "text_module", "tile": "org_tile", "target": "wasm"},
   {"id": "check", "tile": "sparql_query_tile", "target": "wasm",
    "input": "SELECT * WHERE { ?s ?p ?o } LIMIT 5"},
   {"id": "echo", "tile": "org_tile", "target": "wasm", "input_from": "text_module"}
 ],
 "edges": [{"from": "text_native", "to": "check"},
           {"from": "text_module", "to": "echo"}],
 "output": "check"}
```

`src/circuit.rs` reads it, `GET /paste/<id>` renders it. What it enforces:

- **It is a DAG.** `edges` order the render; `order()` is Kahn's algorithm with
  document order as the tie-break, so the same paste renders in the same order
  every time. A loop is refused by name — `a → b → a` — not with "invalid".
- `input_from` is an edge too. It is the one edge that also carries data: the
  downstream node is fed its parent's JSON fields (`html` excluded), which is
  what that tile computed rather than what it drew. An edge alone only orders
  the render, because a tile is a function of one string and there is nothing to
  fan in.
- A node is fed one string: its own `input`, else its `input_from` parent's
  result, else the circuit's `input`, else the paste body. A node that names
  both `input` and `input_from` is refused rather than guessed at.
- Node ids are unique, every edge and `input_from` lands on a node, `output`
  names one, and `target` names an artifact of that tile at render time, with
  the same refusal a `?target=` on a URL gets.
- `version` is checked: a circuit written for a version this build does not read
  is refused by number, not half-read.

**One document, one address.** `Circuit::to_dag_cbor` writes canonical bytes —
map keys sorted length-then-bytes, absent optionals absent — and `cid()` is a
CIDv1 with the dag-cbor codec over a sha2-256 of those bytes. `GET
/paste/<id>/circuit.cbor` returns exactly those bytes, so the address the page
shows can be checked independently:

```
curl -s localhost:8090/paste/circuit/circuit.cbor -o c.cbor
ipfs dag put --input-codec=dag-cbor --store-codec=dag-cbor c.cbor
```

The two CIDs are equal — that is how the varint in the CID header was found to
be CBOR-encoded instead of LEB128, and there is a test pinning `bafyrei…` for
that reason.

The page draws the edges above the cards (`text_native → check`) and repeats
each node's parents in its head, so the graph is readable without reassembling it
from card order.

### A resolver is a plugin, and an element is functions

Resolution is not a layer of its own. Addressing an artifact is `execute` on a
plugin — `resolve` in `src/plugins/resolve.rs` — so it is registered in the same
registry, listed by `/plugins`, and callable the same way:

```
curl -X POST localhost:8090/plugin/resolve/some-paste -d '{}'   # addresses that paste's bytes
```

That makes an element of a circuit a composition of functions rather than one
opaque step. Each node runs:

| Function | Who | What it returns |
|---|---|---|
| `render` | the tile (`registry.execute(node.tile)`) | `html` — the artifact |
| `resolve` | a resolver plugin (`registry.execute(circuit.resolver)`) | `cid`, `mediaType`, `bytes` |

Both are ordinary plugin calls, so either can be swapped without the circuit
renderer learning a second way to do anything. Which resolver addresses the
artifacts is part of the document: `"resolver": "resolve-remote"` on the circuit
names another plugin, and since it is in the document it is in the CID. A
resolver that is not registered is reported on each card — `unaddressed: plugin
'resolve-remote' not found` — and is never quietly omitted or filled in with
some other address.

The two addresses mean different things and are written differently on purpose:

- the circuit's own address is **`bafyrei…`** — CIDv1/dag-cbor over the canonical
  document, what `/paste/<id>/circuit.cbor` serves;
- each node's artifact address is **`bafkrei…`** — CIDv1/raw/sha2-256 over the
  html the tile produced, which is what `ipfs add --raw-leaves --cid-version=1`
  computes for those bytes. Checked that way: the `check` node's chip on the
  live page is `bafkreibzxplx75x5nibjglf6xexzigt3m5y7tmbvvf2phuwai6nlxqgrtm`,
  and `ipfs add` on that tile's html for the same input returns the same string.

Two nodes that render the same bytes carry the same artifact CID, whatever
artifact each used — the native and wasm nodes in the demo paste are addressed
identically because wasm renders what native renders. That equality is a
property of the artifact, not of the target, which is what makes the address
worth recording.

A circuit posted through the API is stored with the server's own RDFa provenance
graph after the text it was given. That tail is the paste's, not the circuit's,
so the document is read up to its JSON value and markup after it is allowed;
anything else after the value is still trailing junk and still refused
(`Circuit::from_paste`, `parse_document`).

### A paste is a tile, so a composition can nest

`owl:imports` names a tile by URL, and a paste has a URL too, so there is no
second kind of nesting to invent: `/paste/<id>` in a composition imports that
paste's own composition. The card gets the class `tile-nested` and the nested
paste renders inside it — its tiles, its circuit, whatever it is — as it would
render alone.

```html
&lt;link rel=&quot;owl:imports&quot; inlist=&quot;&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;
&lt;link rel=&quot;owl:imports&quot; inlist=&quot;&quot; href=&quot;/paste/20261120_142625_a_circuit_…&quot; /&gt;
```

What that buys the resolver work: a circuit's DAG — four node cards, each with
the `bafkrei…` address of the artifact it produced — becomes one tile in another
paste's composition, without either paste knowing what the other contains. The
nested paste is read from the same spool and is fed *its own* body, never the
importer's, so the same paste renders identically in both places.

Three rules keep it a page rather than a graph traversal:

- nesting stops at `NEST_LIMIT` (3) compositions deep, with a note and a link to
  the paste on its own;
- a paste that imports a paste that imports it back is refused where the cycle
  appears (`cycle: paste <id> is already being imported above this card`);
- a nested paste with no graph is read by its `Tiles:` header the way a page
  reads one, so the same paste does not compose differently depending on who
  imported it.

Live example on the dev server: `20261120_143257_a_tile_made_of_a_tile_tiles_
circuit_resolver_nested_composition` composes one plain tile and one nested
circuit paste; the nested card carries the circuit's four artifact addresses.

### A tile that reads the chroot it cannot run in

`chroot_activity` is the complement of a tile: a tile is executed in its own
root and sees its layer, not the host's, so the one thing a tile cannot do is
report on the sandbox around it. This one runs in the server process and reads
the tree directly — `/mnt/data3/chroot` by default, `CHROOT_ACTIVITY_ROOT` to
point it elsewhere — at render time. Every number it prints is a file mtime,
not a log that someone remembered to write.

It is a tile in the ordinary sense: `is_tile()`, served at
`/tile/plugin/chroot_activity`, importable with
`<link rel="owl:imports" href="/tile/plugin/chroot_activity" />`. On a paste it
is a card like any other, rendered from the same walk.

Four rules keep the walk from becoming a filesystem crawl:

- the read-only trees a chroot is built from (`nix`, `usr`, `proc`, `lib…`,
  plus `target`/`node_modules`/`.git`) are not entered — a store of immutable
  files is not activity — and the ones skipped are printed;
- symlinks are not followed, so the walk stays inside the root it was given;
- it is breadth-first and newest-first, so when `MAX_ENTRIES` stops it, the part
  not read is depth and the cold half, not a whole region;
- it says whether the budget was reached. A narrow window that admits it is
  narrower is the point; a view that silently covers less than it claims is the
  failure mode.

The card shows, per region, how many files changed in the last hour and the last
day and how many bytes that was, then the ten newest changes with their age.
Current dev chroot: ~82k files and ~530 changes a day, walked in about a second
cold. `data/tmp` is the loudest region, `data/cargo-target-kant` is the largest,
and `kant/spool` moves in step with the pastebin itself.

Live example: `20261120_151302_what_the_chroot_did_today_chroot_activity_tile_
sandbox_data3`.

### A door: any page, through a renderer, 80x20

A door is a page shown through a fixed text window — 80 columns by 20 rows, the
terminal a BBS caller was given. The rendering is one crate, `tiles/door-core`
(lib `door_core`), and every surface below is that one crate:

| Surface | Where | What it draws |
|---|---|---|
| `GET /door` | `src/door.rs` | Any page of this server: `?url=/tiles&cols=100&rows=30&renderer=source`. A page with the form that made the door to a client that asks for HTML, the frame alone to one that does not (`curl`) or that passes `?format=text`. The frame's geometry comes back as `X-Door-Window`, `X-Door-From`, `X-Door-Lines`, `X-Door-Renderer`, `X-Door-Took-Ms` and `X-Door-Url` headers |
| `GET /door/api` | `src/door.rs` | The same door as data: the page's text, the window (`url`, `cols`, `rows`, `from`), the `links` in it, and any `error`. The server fetches; the caller lays out |
| `GET /door/client` | `src/door.rs` + `assets/door-client.js` | A page whose `<pre>` is empty in the HTML and filled in the browser: `client.js` asks `/door/api` for the text and instantiates `/door/door.wasm` to draw it |
| `GET /door/door.wasm` | `src/door.rs` | That module, `application/wasm`, for the page and for any other host |
| `obscura_door` tile | `tiles/obscura-door` | A paste's door card. The plugin is now only the tile ABI (`tile_ping`, `tile_render`, `tile_render_meta`, `tile_free_result`) over the same crate |
| `door` | `tiles/door-core/src/main.rs` | The same door from a shell, fetching the page itself: `door url=/tiles from=20`, or `door --page - < page.md` for text you already have |
| `door --tui` | `tiles/door-core/src/tui.rs` | The full client: the frame sized to the terminal, scrolled by line or page, the page's links followed with `l` and a digit, `r` to reload |
| `door-wasm` | `tiles/door-wasm` + `scripts/door-wasm.mjs` | The same door compiled to `wasm32-unknown-unknown`, with a node host for the network and the filesystem |
| `door-so` | `tiles/door-wasm` + `scripts/door-so.py` | The same renderer as a native `.so`, `dlopen`ed by `ctypes` — the smallest host there is |

The crate owns the spec, the two renderers, the markdown reduction and the
frame, so a door drawn for a paste and a door drawn for a route cannot drift
apart. The spec is the same on all of them: `url` (a path on this server, or an
absolute URL), `cols`/`rows` (or one `Door: 100x30` value), `renderer`, and
`skip`/`from`.

**Local doors.** `scripts/door-install.sh` builds and installs four artifacts
into `$PREFIX` (default `~/.local`): `door` (native, 872K), `door-wasm` (a 92K
module plus the node host), `door-so` (a 520K `.so` plus the ctypes host) and
`door-client.js` (the browser client, which the server also serves itself). Their
arguments are the route's query string, word for word — `url=/tiles from=20
cols=100` — because the route, the paste door, the binary, the module and the
shared object all build a `Spec` with the same `from_query`. A door found in a
terminal is therefore repeated on the command line unchanged. The installer
finishes by making each artifact draw a 60x10 door: a `.so` that cannot be
loaded and a module that cannot be instantiated both fail silently otherwise.

**Full client.** `door --tui url=/tiles` is the frame and nothing else: the
window is the terminal's size, `j`/`k` (or arrows) move a line, `space`/`b` a
page, `g`/`G` the top and the end, `l` lists the page's links numbered and a
digit follows one, `r` reloads, `q` quits. The page is fetched once and kept, so
scrolling costs no requests, and a resize is followed without a keypress: the
keys are read in a thread, so the drawing loop can wait with a timeout, look at
the size five times a second, and redraw only when it changed — an idle door
touches the terminal not at all. A shrink clears first, because the old frame
is taller than the new one and its bottom lines would otherwise stay. Raw mode is `stty` on `/dev/tty` rather than a
termios binding — the binary has no dependencies, and `stty` is the one program
that already knows how to put a terminal back — and the frame is written to
`/dev/tty` too, so stdout can stay redirected. Links come from
`door_core::links`: `html_to_markdown` keeps an anchor's destination as
`[text](href)`, `door_lines` strips it back to the text for the frame, and the
destinations survive for a client to follow. A link to `/door` itself is not
offered — a door inside a door is the one thing a door refuses.

The wasm module is the renderer alone: a sandbox has neither socket nor browser,
so the host fetches (or reads a file) and hands the bytes in through linear
memory — `door_alloc`, `door_free`, and `door_render`, which returns
`[u64 length][utf-8 frame]`. A page that never arrived and a `renderer=browser`
door both come back as frames with one sentence saying so, for the same reason a
socket refusal does: a door that shows nothing is indistinguishable from a dead
one. The crate also builds natively as a `cdylib`, which is what `door-so` and
the browser client are for.

**Client-side rendering.** `/door/client` is the same door drawn by the reader's
own machine. The server's HTML there is a form and an empty `<pre>`; `client.js`
fetches `/door/api` (the server still does the fetching — only it can reach its
own pages), writes the spec lines and the page text into the module's memory,
and takes the frame back. So the frame in a browser, the frame in `curl` and the
frame in the TUI are produced by the same Rust layout code, one of them compiled
to wasm. The page's links are clickable, and clicking one re-renders in place
without a round trip through the server's renderer.

**Which answer.** Without a `format`, `/door` reads the `Accept` header: a
browser lists `text/html` and gets the page (form, frame, explanations), while
`curl` sends `*/*` and gets the frame. `?format=text` and `?format=html` override
that in either direction, and a script that wants the frame needs no flag at all:
`curl '127.0.0.1:8090/door?url=/tiles&from=20'`.

**Two renderers, one window.**

- `browser` (the default for a paste door) asks [Obscura](https://github.com/h4ckf0r0day/obscura)
  for its markdown dump. This is the renderer that sees a page the way a
  browser does, so its answer is the door's content even when it disagrees with
  the page's own HTML — a disagreement is a bug report about Obscura, not a
  second opinion.
- `source` (the default for `/door`) reads the page's own HTML over a plain
  socket and reduces it to the same markdown shape: headings keep their level,
  table rows keep their pipes, `<script>`/`<style>`/the document head are
  dropped, and entities are decoded. No browser, no child process, no TLS — it
  is what makes `/door` work on a machine with no browser installed, and it
  answers in under a millisecond for a page on this server. `https` URLs are
  refused with a sentence pointing at `renderer=browser`.

Two things in the output decide the shape:

- **markdown, not text.** Obscura's text dump runs table cells together
  (`data/cargo-target-kant222459.0 GB`); its markdown dump keeps the pipes, and
  the HTML reduction produces the same pipes, so columns can be lined up inside
  80 columns.
- **ASCII only.** A glyph that draws two cells (emoji, CJK) would shift every
  column after it, so non-ASCII is dropped rather than mis-measured.

The frame is exactly `rows` lines of exactly `cols` columns: border, title
naming the renderer, target and elapsed time, rule, page, border. A page longer
than the frame ends with `... N more lines` rather than a silent cut, because a
door that hides the rest of the page is worse than a small door.

**A page is read a window at a time.** `... N more lines` is a count, and a
count you cannot spend is a dead end, so the same spec carries where the window
starts: `skip`/`offset` counts lines already seen, `from`/`line` is the line
number a person would say (`From: 41` in a paste, `?from=41` on the route). The
window then opens with `... 40 earlier lines`, the mirror of the marker at the
bottom, so a mid-page door reads as mid-page rather than as a page that begins
mid-sentence. A skip past the end is not an error either: it is a door saying
`nothing at line 501: the page is 27 line(s) long`. The form and both links on
`/door` keep the offset, because a door that forgets its window on the next
click is a door you cannot read with.

**Refusals, all as a rendered door rather than an error page.** A door will not
render the paste that contains it (it would fetch itself), will not render
`/door` (it would open a door inside a door), and `/door` will not fetch another
host unless `DOOR_ALLOW_REMOTE=1` — otherwise the source renderer would let
anyone ask this process to fetch any plain-HTTP address it can reach.

`OBSCURA_BIN` points at the browser (default: the onboarding worktree at
`/mnt/data1/time-2026/11-nov/20/obscura/dist/obscura`). It is set with
`OBSCURA_ALLOW_PRIVATE_NETWORK=1`, because the door only ever names the server
it is served from, and a door that cannot see its own machine is furniture.

**The bug the door found.** The first version timed out at 30 s, and every other
tile page hung with it: `home` and `browse` answered while `/tiles` and
`/tile/plugin/*` did not, which is a lock, not a worker shortage. The registry
was a `Mutex<PluginRegistry>` held across every render, so a tile that fetched
its own server waited for the lock it was holding. The registry is now shared by
`Arc` — nothing registers a plugin after startup — and each plugin carries its
own gate, so two renders of the same `.so` still do not overlap while two
different tiles no longer queue behind each other. `/tiles` answers in under a
millisecond while the door is rendering.

The tile is native only: it spawns a browser, which a wasm artifact cannot do,
so `?target=wasm` is refused by the usual rule rather than silently served from
the native artifact. `/door` itself is not a tile: it takes the request's own
origin, so a door served behind a proxy draws the server it was opened from.

Live: `curl '127.0.0.1:18090/door?url=/tiles&from=20'` (this page as a door,
from its twentieth line, no format flag), `/door/api?url=/tiles` for the data,
`/door/client?url=/tiles` drawn in the browser, `door --tui url=/tiles` for the
full client, and `door url=/tiles from=20`, `door-wasm …` and `door-so …` for
the same frame locally, and the pastes
`20261120_153420_the_activity_tile_as_a_door_obscura_ascii_door_bbs_chroot_browser`
and `20261120_195620_the_tiles_page_from_line_20_api_url` (a paste whose door
says `From: 20`).

## 8. Build & verify

```bash
# whole crate, lib + all binaries + tests
nix develop -c cargo check --all-targets

# the release binary the flake ships
make build            # nix build .#kant-pastebin

# door + --tui, door-wasm, door-so, door-client.js -> ~/.local
scripts/door-install.sh

# the tile as a loadable plugin .so
nix develop -c cargo build --release --manifest-path tiles/vaicu-task-tile/Cargo.toml
# → tiles/vaicu-task-tile/target/release/libvaicu_task_tile.so
# copy it into $TILES_DIR to have it discovered at startup
```

New dependencies in `Cargo.toml`: `nix` (fs, sched, signal, user, mount),
`libc`, `toml`.

## 9. ZOS plugins: this server is the ZOS server

`zos_server` was a second binary whose whole job was to load the plugins
`plugins/discover-plugins.sh` had already found, list their operations, and run
one when asked. That is a pastebin concern — the same registry, the same
`.so`-hosting, the same "one process serves the system" — so it is not a
separate service any more: `src/zos.rs` loads the registry in the server that
serves the pastes, and the plugin list is one list.

### The ABI a plugin has to speak

A ZOS plugin is a `cdylib` exporting `zos_plugin_name`, `zos_plugin_version`,
`zos_plugin_description`, `zos_plugin_init(config_json)`,
`zos_plugin_destroy(handle)`, `zos_plugin_free_string(string)` and
`zos_plugin_invoke(handle, operation, json)`.

Invoke is the only convention a host can drive without knowing the plugin: the
argument is the plugin's own JSON, so `portd_allocate` takes
`{"name": …, "addr": …}` and answers portd's JSON, and this server never has to
have an opinion about either. A plugin that instead exports one symbol per
operation with fixed C types — `zos_dedup_search(query, limit)` — cannot be
called correctly by a host that does not know those types, so it is **refused**
with the reason recorded rather than loaded and called through the wrong
signature. `GET /zos` shows both lists: `plugins`, and `refused` with the reason
each entry did not become one (usually "not built", or "exports no
zos_plugin_invoke").

Operation names come from the plugin's `manifest.json` — the `ffi_exports`
arrays, minus `lifecycle` and the deallocator, with any signature after the
first `(` stripped. The manifest's own `config` object is passed to
`zos_plugin_init` verbatim, so a plugin is configured where it is described
instead of by this server.

### Three ways in, one host

| way | what it is |
|---|---|
| `GET /zos` | the host's account: registry path, each plugin with its path and operations, each refusal with its reason |
| `POST /zos/{plugin}/{operation}` | the operation's JSON in, the plugin's JSON out — forwarded, not reshaped |
| `kant-pastebin zos <operation> [json]` | the command `zos_server <operation>` was; with no operation, lists what loaded |

`GET /plugins` lists them beside the plugins compiled into the binary, with
`"host": "zos"` and their operations — a caller looking for what this server can
do should not have to know which of the two mechanisms produced a plugin.

```console
$ curl -s -X POST localhost:8096/zos/portd/portd_health -d '{}'
{"ok":true,"portd":{"capture":"/var/log/portd/telemetry.jsonl","ok":true,
 "registry":"/etc/services","source":"/etc/portd/ports.json","writes_require_token":false}}

$ curl -s -X POST localhost:8096/zos/portd/portd_allocate \
    -d '{"name":"kant-tile-zos-http","addr":"127.64.130.3"}'
{"ok":true,"portd":{"allocation":{"addr":"127.64.130.3","name":"kant-tile-zos-http",
 "owner":"zos-plugin:portd","port":8406,"proto":"tcp","scope":"loopback","written":true}}}

$ kant-pastebin zos
portd v0.1.0 — portd — the host's port registry: allocate, release, audit, …
  portd_allocate  portd_audit  portd_health  portd_policy  portd_ports …
  /mnt/data3/cargo-target-portd-zos/release/libzos_plugin_portd.so
refused: dedup-search: exports no zos_plugin_invoke; the host can only drive that convention
```

### What it costs, and what it will not do

A plugin is loaded once at startup, like the tiles; there is no reload, and an
entry whose `.so` is missing costs a warning and nothing else — never a route
that can only fail. Calls into one plugin are serialised (a `.so` is not
promised to be re-entrant), and the `Library` is held by the host so the mapping
cannot be unmapped under a function pointer taken from it. `zos_plugin_destroy`
runs when the host drops.

`ZOS_PLUGIN_REGISTRY` names the registry; the default is
`~/zos-server/plugins/zos-plugin-registry.json`, which is where discovery
writes. A server without that file still starts: `GET /zos` answers with a
`note` saying where it looked and found nothing.
