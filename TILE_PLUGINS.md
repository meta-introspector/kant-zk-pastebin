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
| `github` | `src/plugins/github.rs` | GitHub issues & PRs — parse refs, render the tile, `fetch`/`attach`/`task`/`pull`/`worktree` actions |
| `lean-ctx` | `src/plugins/lean_ctx.rs` | lean-ctx agent context — MCP tools, memory, knowledge, packages, sessions |
| `lean-worker` | `src/plugins/lean_worker.rs` | Aristotle compilation worker — `run_planner`, `oracle_status` |
| `planner` | `src/plugins/planner.rs` | GOAP A\* plan, tile tasks, narrative, oracle status |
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

`TILE_CHROOTS` format: `tile_name:chroot_path:lib_path,...`. A tile with no
entry runs natively (the `.so` is loaded in the parent process).

`LoadedTile` now keeps its `lib_path` (`LoadedTile::lib_path()`) so the
executor can dlopen the same file from inside the chroot.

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

A tile named in `TILE_CHROOTS` runs in its own user/pid/mount namespace. The
entry says what filesystem it gets:

```
TILE_CHROOTS=org_tile                              # its own namespaces, this filesystem
TILE_CHROOTS=zos_tile:/nix/store/…-glibc-2.31:/lib/libzos.so   # a rootfs, and the
                                                  # library at that path inside it
```

A bare name isolates the tile as it is: the child loads the `.so` at the path it
was discovered at, so a tile kept under `/tmp` still runs. A rootfs is only
entered when the entry names one — `chroot("/")` is not a chroot, and is read
as "no rootfs". Being in its own namespaces still means:

- the mount namespace is made private before anything is mounted, so a tile's
  mounts cannot reach the host's
- the mounts belong to the rootfs: `proc`, `dev` and `tmp` are mounted at
  `<rootfs>/proc`, `<rootfs>/dev` and `<rootfs>/tmp` and become visible to the
  tile when it enters, rather than rearranging the host's own directories
- `dev` is a fresh tmpfs (an unprivileged user namespace cannot mount
  `devtmpfs`); a tile needs no devices

## 4. Tiles shipped in this change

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

## 5. Composition on a paste page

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

## 6. Build & verify

```bash
# whole crate, lib + all binaries + tests
nix develop -c cargo check --all-targets

# the release binary the flake ships
make build            # nix build .#kant-pastebin

# the tile as a loadable plugin .so
nix develop -c cargo build --release --manifest-path tiles/vaicu-task-tile/Cargo.toml
# → tiles/vaicu-task-tile/target/release/libvaicu_task_tile.so
# copy it into $TILES_DIR to have it discovered at startup
```

New dependencies in `Cargo.toml`: `nix` (fs, sched, signal, user, mount),
`libc`, `toml`.
