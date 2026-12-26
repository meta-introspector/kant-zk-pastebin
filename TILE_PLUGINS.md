# Tile & Plugin Surface

What was added on 2026-11-14: seven built-in plugins, the GitHub operation
library, and the isolated tile executor — plus the two tiles that ship with
them. The 2026-11-18 merge (`fix/merge-fixes` and the branches it brought in)
added `goap`, `links`, `gui2proof`, `p2p`, `ghzone`, `selinux`, `zkperf`, and
moved the GitHub plugin to `src/github_refs.rs`; `shmem` was rewritten to read
the live pool over HTTP.

## 1. Built-in plugins

Registered in `src/main.rs` right after the pre-existing plugins:

```rust
registry.register(Box::new(plugins::task::TaskPlugin::new()));
registry.register(Box::new(github_refs::GitHubPlugin::new()));
registry.register(Box::new(plugins::lean_ctx::LeanCtxPlugin::new()));
registry.register(Box::new(plugins::lean_worker::LeanWorkerPlugin::new()));
registry.register(Box::new(plugins::planner::PlannerPlugin::new()));
registry.register(Box::new(plugins::shmem::ShmemPlugin::new()));
registry.register(Box::new(plugins::sops::SopsPlugin::new()));
registry.register(Box::new(plugins::tantivy::TantivyPlugin::new()));
```

| Plugin | File | What it answers |
|---|---|---|
| `github` | `src/github_refs.rs` | GitHub issues & PRs — parse refs, render the tile, `fetch`/`attach`/`task`/`pull`/`worktree` actions |
| `lean-ctx` | `src/plugins/lean_ctx.rs` | lean-ctx agent context — MCP tools, memory, knowledge, packages, sessions |
| `lean-worker` | `src/plugins/lean_worker.rs` | Aristotle compilation worker — `run_planner`, `oracle_status` |
| `planner` | `src/plugins/planner.rs` | GOAP A\* plan, tile tasks, narrative, oracle status |
| `shmem` | `src/plugins/shmem.rs` | IPLD CAR shmem — `health`/`query`/`list` against a live pool's HTTP API (`/health`, `/blocks`), at `KANT_SHMEM_HTTP` when set, otherwise `127.0.0.1:8153` (the pastebin's own pool, "pastes"; the repos pool is 8155) |
| `sops` | `src/plugins/sops.rs` | age/GPG encrypted secrets for deploy configs |
| `tantivy` | `src/plugins/tantivy.rs` | full-text search over the paste archive |
| `goap` | `src/plugins/goap.rs` | GOAP tile buttons (State / Plan / Tile-Tasks / Agents / Narrative / Unregistered) → the goap-tile API on `:8842` |
| `links` | `src/plugins/links.rs` | code-link build requests — tile plus review gate, queue state from `priority` |
| `gui2proof` | `src/plugins/gui2proof.rs` | GoLive launch-dialog proof — Health / Proof / Checks / Dashboard → `:8843` |
| `p2p` | `src/plugins/p2p.rs` | ZOS-compatible peer-to-peer frames — encode/decode with witness, index, total |
| `fs-dedup` | `src/plugins/fs_dedup.rs` | content-addressed tree inventory — run summary, duplicate groups, ELF build-ids, Nix store paths; reads `runs/fs-dedup/*` and `fsmeta/<sha256>` through `letta-ipld-memory` |
| `composition` | `src/plugins/composition.rs` | `composition/1` view tile — a paste that says what to build is shown as its compile plan, compiled by the tile service |

> **`github` lives at `src/github_refs.rs`, not `src/plugins/github.rs`.**
> The two existed in parallel after the 2026-11-18 merge — same plugin name
> (`"github"`), both registered, two distinct `RefKind` types — so the older
> `plugins/github.rs` was deleted and everything imports `github_refs`
> (`src/github_ops.rs` included). `plugins::github::*` no longer resolves.

Every plugin follows the same shape: `detect` on paste content (returns
`is_*` plus a `tile_html` fragment), then one action per button. They are
reachable at `POST /plugin/<name>/<paste-id>` like the older ones.

### The `composition` view tile

A `composition/1` paste is a build recipe: tiles to compose, Nix expressions,
Rust crates to augment, modules to vendor. The compiler is **not** in this
crate — it is the tile service (`POST /tiles/composition`, `/api/compose`,
`GET /api/compiler`), and the paste view is the view half of the same tile:
`src/plugins/composition.rs` recognises the protocol, posts the paste's own
bytes, and splices the fragment the service returns. Nothing in the web tier
parses TOML or Nix a second time, so the page and `POST /api/compose` cannot
disagree about the same paste.

The card is server-rendered, no `<script>`: it appears inline in the paste view
right below the content, with a provenance line naming the endpoint and the
compile time. `GET /paste/<id>` was 37,226 B with an 8,135 B card — two composed
parts, one `parse-nix` plan row and the pipelight run button — rendered in
0.06 s.

Three answers, all honest:

| what happened | what the card says |
|---|---|
| the service compiled it | `compile plan ready`, then diagnostics, parts, plan, artifacts |
| the service declined it (422) | `declined by the compiler`, with its own message and status |
| the service is not listening | `compiler unreachable`, the connect error and the endpoint; never a stale plan |

`TILE_SERVICE_URL` moves the compiler (default `http://127.0.0.1:8870`).
Actions: `{"action":"compile"}` returns `/api/compose`'s report as JSON,
`{"action":"backends"}` returns `/api/compiler?probe=1` — the measured table of
which delegates answer now, not one baked into the page.

Two wire details worth knowing: the spool file carries the `--- id ---` header
and the sheaf's RDFa footer, while `/raw` cuts both; `paste_body` applies the
same two cuts so the view, the tile page and the API all compile identical
bytes. And the request is `HTTP/1.0` + `Connection: close` with 800 ms connect
and 1.5 s read timeouts, because this call runs inside a paste view and a dead
service must not hold the page.

Module wiring:

- `src/plugins/mod.rs` declares every plugin above (it previously listed only
  `approval`, `git`, `git2nora`, `forgejo`, `nora`, `pipelight`, `pipelite`,
  `screenshot`, `task`).
- `src/lib.rs` declares `github_ops`, `github_refs`, `tile_executor`,
  `tile_isolation` alongside `tiles`.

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

`spawn_tile_execution` wires the two pipes to the child's stdin/stdout
(`dup2` in the clone callback), keeps only the parent ends as `OwnedFd`s, and
leaks the clone stack deliberately — the child runs on it after the spawning
frame returns.

## 4. Tiles shipped in this change

- `tiles/chroot-manager/` — `default.nix` + README that build minimal rootfs
  tarballs (`nix build ./tiles/chroot-manager#chroot-glibc231`) so a tile gets
  its own libc version.
- `tiles/vaicu-task-tile/` — a `cdylib` crate exporting the tile C-ABI
  (`tile_ping`, `tile_render`, `tile_free_result`) and rendering the vaicu
  task list.
- `tiles/kagenti-tile/` — the agent plane's read side. One `.so` exports both
  ABIs, the way `harbormaster-tile` does: the tile face renders
  `/tile/kagenti/` (namespaces, agents, status) and hands the same data back as
  `fleet.json`; the plugin face answers `kagenti_health`, `kagenti_namespaces`,
  `kagenti_agents`, `kagenti_fleet` through `zos_plugin_invoke`. It reads
  kagenti-native's own loopback API — no client crate, so the tile still loads
  and can say "the plane is down" when the daemon is not running. The default
  control plane is `127.0.0.1:8480` (the host daemon); `?addr=127.64.2.1:8413`
  or `{"addr": …}` reads a harbour's own instance instead, which is reachable
  from here because the harbour jails share the host network namespace.
  Publish it with the usual `PUT /api/tiles/kagenti` — `manifest.json` carries
  the operations, the installed `.so` path and the terrars declaration it
  belongs to.

## 5. Build & verify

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
