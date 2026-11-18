# The GitHub tile — issues & PRs from a paste, actions in their own process

Paste a paste that mentions `github.com/owner/repo/issues/N`,
`…/pull/N`, or just a repo, and the paste view renders the 🐙 GitHub tile:
one row per ref with **🔍 Fetch · 📎 Attach · 📋 Task · 🔀 Pull branch**, plus a
control bar for **📄 State · 🥾 Worktree · 🧪 Test**.

## The split, and why

The crate rule stands: *the web tier is a data server — no process spawns from
a tile action* (the same rule `src/plugins/pipelight.rs` documents). So:

| Layer | Process | Does |
|---|---|---|
| `src/github_refs.rs` | web tier (kant-pastebin) | scan the paste, validate every paste-supplied component, render the tile + its script. Pure data. |
| `src/github_ops.rs` | library | one implementation of fetch/attach/task/pull/worktree/test, used by the API binary, the E2E script and the tests alike. |
| `src/bin/github_actions_api.rs` | **separate service**, gh zone `127.64.4.1:8460` (chrooted, AppArmor-confined) | the half that acts: talks to `api.github.com`, writes the record store, cuts task dirs, runs `git`. |

Every button POSTs to the gh-actions API. The tile resolves the base once per
page: `<base>/gh-api` (nginx) first, `http://127.64.4.1:8460` (the zone) when
there is no nginx in front — the same dual-base trick the pipelight tile uses.

Why a separate process, not an endpoint on the pastebin: a `cargo test` run
takes minutes and must not hold an actix worker of the public pastebin
hostage; and "what may act" should live behind a port, not inside the code
that renders pages.

## What each button does

- **🔍 Fetch** — `GET api.github.com` (reqwest, `GITHUB_TOKEN`/`GH_TOKEN` if
  set, else 60 req/h). An issue/PR comes back shaped for a tile; a repo comes
  back with its 5 newest open issues and PRs.
- **📎 Attach** — upserts a record in the state store
  (`{owner}/{repo}#kind-number` → project, title, later task/branch/worktree).
- **📋 Task** — creates `~/dotagents/tasks/<date>-gh-<kind>-<n>-<slug>/` with a
  `SYSTEM.md` in the house shape (the same shape the issue-mirror tasks use, so
  `task-runner info` reads it), and registers the dir in
  `~/dotagents/projects.json` under the tile's project — that is what
  "attached to a project" means in this machine's vocabulary. `global` skips
  the registry; any other project must exist there or the call fails with the
  available list.
- **🔀 Pull branch** (PR rows only) — resolves the repo **mirror-first**
  (`~/git/github.com/<owner>/<repo>.git`, the gitplan.org mirror rule; a local
  checkout is used only when its `origin` really is this owner/repo) and fetches
  `refs/pull/N/head` into a local `gh-pr-<N>` branch — network fetch, with the
  mirror's already-present pull ref as the offline fallback.
- **🥾 Worktree** — `git worktree add <GH_WORKTREE_ROOT>/<name>` on that branch
  (created if missing, reused if present), attached to the record.
- **🧪 Test** — runs a suite inside that worktree, bounded by
  `GH_TEST_TIMEOUT_SECS`: `quick` (`tests/run_github_tile_tests.sh`),
  `unit` (`cargo test --lib github`), `e2e` (`tests/e2e_github_actions.sh`).
- **📄 State** — the record store, so the tile can show what the other buttons
  built.

## Safety

Nothing a paste supplies reaches a shell or a path unchecked:
`is_safe_component` (ASCII, no `..`, no leading `.`/`-`) and `is_safe_branch`
(also no empty segments, no leading `-`) are re-checked in the API *and* in
`github_ops` — the API is a network surface of its own. git invocations are
`Command` with argv assembled from validated pieces (no shell), the only host
ever contacted is `github.com`/`api.github.com` built from a validated
owner/repo, test runs are confined under `GH_WORKTREE_ROOT`, and the tile never
references `/plugin/github/` — buttons call out, nothing runs in the web tier.

## Files

| File | Role |
|---|---|
| `src/github_refs.rs` | parse + validate + tile HTML + `GitHubPlugin` (for `/plugin/github/{id}`) |
| `src/github_ops.rs` | the operations library + unit tests |
| `src/bin/github_actions_api.rs` | the action API service |
| `src/plugins/ghzone.rs` | the 🐙 GitHub Zone status tile (live preview, content-triggered) |
| `tests/run_github_tile_tests.sh` | the `quick` suite: unit tests + offline E2E |
| `tests/e2e_github_actions.sh` | 46-check E2E: sandbox chain, `LIVE=1` real API, `UI=1` pastebin render |
| `github-actions-api.service` | systemd unit (repo root, next to `kant-pastebin.service`) — chrooted via `RootDirectory=` |
| `apparmor/github-actions-api` | AppArmor profile (enforce) — copy to `/etc/apparmor.d/` |
| `github-api.nginx.conf` | nginx location → copy to `/etc/nginx/locations.d/` |

## Running it

```bash
# dev / local (the tile falls back to the zone, 127.64.4.1:8460; bind the
# zone yourself with `ip addr replace` or set GH_ACTIONS_ADDR=127.0.0.1:8460):
cargo run --bin github-actions-api

# tests:
bash tests/run_github_tile_tests.sh          # quick (unit + sandbox E2E)
LIVE=1 UI=1 bash tests/e2e_github_actions.sh # + real api.github.com + pastebin UI
```

## Deploying

The port is **8460**, allocated from portd (`ports.json: github-actions-api`)
— not 8093, which the live nginx tree still names as the pastebin-beta
upstream (`/pastebin-beta/ → 127.0.0.1:8093`). The row's `addr` is
`127.64.4.1`: the service binds the **gh zone**, not plain loopback.

### The gh zone, the chroot, and the confinement

| Piece | Where |
|---|---|
| Zone addresses | `127.64.4.1/32` + ULA `fd00:64:4::1/128` on `lo`, added to `chroot-loopback-aliases.service` (the house cascade: ci=`127.64.2.1`, mirror=`127.64.3.1`, gh=`127.64.4.1`) |
| Rootfs | `/mnt/data3/chroot-gh` — binary + minimal `/etc`; every host path the API touches is bound back at its **host-identical** path (mirrors, dotagents, `/mnt/data3/kant`, the shared cargo target, `/nix`, the nix profile, DNS + CA certs), so artifacts it creates (worktree `.git` files, task dirs) resolve outside the chroot too |
| systemd | `RootDirectory=/mnt/data3/chroot-gh` + `BindPaths=` + sandboxing (`ProtectSystem=strict`, `PrivateTmp`, `NoNewPrivileges`, `RestrictAddressFamilies`, …); state in its own rw bind `BindPaths=/mnt/data3/chroot-gh/var/lib/github-actions-api:/var/lib/github-actions-api` (its own workdir — `ReadWritePaths=` is **not** RootDirectory-prefixed on systemd 249, it pointed at a nonexistent host path and state writes hit EROFS) |
| AppArmor | `apparmor/github-actions-api` loaded in **enforce** — paths are the post-chroot view, children (git/cargo/rustc/test binaries) inherit via `ix` |
| Front | nginx `/pastebin/gh-api/ → http://127.64.4.1:8460/`; the zone address is also the tile's no-nginx fallback |

SELinux is disabled system-wide on this host; the MAC layer here is AppArmor
(the loaded Ubuntu MAC) + systemd sandboxing + the chroot. The deferred
SELinux follow-up now has its policy: **`selinux/`** in this worktree —
`gh_zone.te` (module: `init_t` → `gh_api_t` domain transition, bind/connect
for :8460 + github/resolver, the `gh_api_state_t` record store, the
`gh_api_root_t` chroot catch-all, journald via `devlog_t`, the bind-mounted
workspace, no capabilities — 8460 > 1024) and `gh_zone.fc` (state store +
executable get their own types inside the chroot catch-all). Build/install
with `selinux/build.sh` (`--check` compiles without touching the store).
The module is **loaded in the policy store** (`semodule -l | grep gh_zone`);
enforcement starts when SELinux is actually booted (config already says
`SELINUX=permissive`, runtime is `Disabled` — enabling needs a full relabel
+ boot, still its own project). Same story for `kagenti_agents`
(system-manager `tasks/install-selinux-policies`, loaded 2026-11-16).

```bash
# 1. the location. The live tree is /etc/nginx-sm-merged, and it includes
#    locations.d files BY NAME — there is no glob. pipelight-api.conf at
#    nginx.conf:115 is the precedent for the include line:
sudo cp github-api.nginx.conf /etc/nginx/locations.d/
sudo $EDITOR /etc/nginx-sm-merged/nginx.conf   # add: include /etc/nginx/locations.d/github-api.conf;
sudo nginx -t -c /etc/nginx-sm-merged/nginx.conf
sudo systemctl reload nginx    # the unit's ExecReload tests the merged tree

# 2. the API, into the chroot, under the profile:
sudo install -m 0755 target/release/github-actions-api /mnt/data3/chroot-gh/usr/local/bin/
sudo install -m 0644 apparmor/github-actions-api /etc/apparmor.d/
sudo apparmor_parser -r /etc/apparmor.d/github-actions-api
sudo install -m 0644 github-actions-api.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now github-actions-api
```

With nginx in front, the tile finds `<base>/gh-api` and the zone fallback
is never tried; without nginx, `127.64.4.1:8460` answers directly (CORS is
permissive, as on the pipeline API). Verify with
`curl https://solana.solfunmeme.com/pastebin/gh-api/health`.

### Production pastebin: the composite drop-in

Production `kant-pastebin` runs as a stack of `zz-*` drop-ins under
`kant-pastebin.service.d/` (cid-collections binary, spool-v2, tasks-surface,
tile-mounts). The github/zone tiles are merged **on top**, not instead: the
composite lives in worktree `/mnt/data3/kant/pastebin-gh-composite`
(`feat/gh-composite` = cid-collections state + `feat/github-tile`), its
binary installs to `/mnt/data3/kant/pastebin-gh-composite-bin/kant-pastebin`,
and `zzz-gh-composite.conf` (sorts last, so it also re-points
`KANT_ARTIFACT`) selects it. **Rollback:** delete that drop-in and the
service falls back to `zz-cidrefs.conf`'s binary.

**Build from `/mnt/data3/kant/pastebin-gh-prod` (branch `feat/gh-prod`),
not from the composite worktree.** The composite worktree is shared with
another agent's live uncommitted work; their WIP snapshot currently strips
the github/ghzone wiring (mods, plugin registrations, handler slots), so a
build straight from that tree ships a pastebin *without* these tiles. The
prod worktree carries their WIP verbatim plus the wiring re-added — 241 lib
tests green, all bins compile (their WIP also leaves `github-actions-api`
unbuildable). Deploy:

```
cd /mnt/data3/kant/pastebin-gh-prod
CARGO_TARGET_DIR=/mnt/data3/projects_real/pastebin/target cargo build --release
sudo install -m755 /mnt/data3/projects_real/pastebin/target/release/kant-pastebin \
  /mnt/data3/kant/pastebin-gh-composite-bin/kant-pastebin
sudo systemctl restart kant-pastebin
```

Or run `./deploy.sh` from that worktree: it refuses to build unless the tree
carries **both** halves (their `src/xref.rs` WIP *and* the github/ghzone
wiring — the guard that stops a wrong-tree deploy from silently shipping a
tile-less pastebin), then installs, restarts, and verifies the tile markers
and `<base>/gh-api` health end to end. `./deploy.sh --check` runs only the
verification — use it as a canary after anyone else rebuilds production.

### The 🐙 GitHub Zone status tile

`src/plugins/ghzone.rs` fronts this deployment in the pastebin UI:
content-triggered (a paste naming `127.64.4.1`, `fd00:64:4`, or
`gh-zone://`) it renders a live status preview — health dot, version, and
the record store's top entries (title / branch / worktree / task),
browser-polled every 5s against `<base>/gh-api` with the zone fallback.
Same rule as every tile: the browser does the fetching, the web tier only
renders HTML.

### The status tiles: 🛡️ SELinux store & 🧬 zkperf pipeline

Two more content-triggered tiles front the SELinux work, both browser-polled
through `<base>/gh-api` every 30s like the zone tile:

- **`src/plugins/selinux.rs`** — a paste with `neverallow` /
  `policy_module(` / `checkmodule` / `selinux://` renders the policy store:
  enforcement state and policy from `/etc/selinux/config`, chips for the
  house modules (`gh_zone`, `github_actions_api_bench`, `kagenti_agents`)
  against the full `semodule -l` list, and the snapshot's age. The store is
  root-only and the API runs as mdupont in the chroot, so a root-side helper
  — `selinux-status-snapshot` (source in `scripts/`, installed at
  `/usr/local/bin`) — materializes the snapshot into the API's state dir.
  Rerun it after any `semodule -i/-r/-D`; staleness stays visible as the
  timestamp rather than silent.
- **`src/plugins/zkperf.rs`** — a bench recording (`files_read`,
  `audit_*.cbor`) renders the pipeline: the five phases computed from what
  the bench dir actually holds (record → generate → lean → semodule →
  chain), the shard list, the last recorded commitment, and a **verify**
  button that runs `zkperf-audit verify` through the zone. The bench lives
  on `/mnt/data1` (read-only bind into the chroot); the binary sits in the
  rootfs at `/usr/local/bin/zkperf-audit`.

Demo pastes: `20261116_171824_selinux_policy_gh_zone_modules_selinux_cevyi5x63szj`
(the three policy sources) and
`20261116_171824_zkperf_bench_github_actions_api_zkperf_audit_c7xkg7f7v5em`
(access.json + chain + verify output). Browser proof through nginx:
`NODE_PATH=<worktree>/node_modules node tests/status_tiles_test.js <selinux-id> <zkperf-id>`.

### Environment

| Var | Default | Meaning |
|---|---|---|
| `GH_ACTIONS_ADDR` | `127.0.0.1:8460` (dev); `127.64.4.1:8460` in the production unit | bind address |
| `GH_STATE_FILE` | `~/.local/state/kant-pastebin/github-actions.json` | record store |
| `GH_TASKS_ROOT` | `~/dotagents/tasks` | task dirs |
| `GH_PROJECTS_FILE` | `~/dotagents/projects.json` | project registry |
| `GH_WORKTREE_ROOT` | `/mnt/data3/kant` | worktrees (where the pastebin's live) |
| `GH_MIRROR_ROOT` | `~/git/github.com` | bare mirrors (gitplan rule) |
| `GH_REPO_PATH` | cwd | fallback checkout; `origin` must match before use |
| `GH_CARGO_TARGET_DIR` | — | shared target dir for `unit`/`quick` suites |
| `GH_TEST_TIMEOUT_SECS` | `1800` | per-suite ceiling |
| `GITHUB_TOKEN`/`GH_TOKEN` | — | 5000 req/h instead of 60 |
| `GH_SELINUX_STATUS` | `/var/lib/github-actions-api/selinux-status.json` | root-side snapshot the selinux tile serves |
| `GH_ZKPERF_ROOT` | `/mnt/data1/time-2026/04-april/01/zkperf-clean/data` | bench root the zkperf tile reads (RO bind) |

## Endpoints

```
GET  /health      liveness
GET  /state       the record store
GET  /projects    projects a task may attach to
POST /fetch       {owner,repo,kind,number?}
POST /attach      {owner,repo,kind,number?,project?,title?}
POST /task        {owner,repo,kind,number?,project?,title?}
POST /pull        {owner,repo,number,branch?}
POST /worktree    {name,branch,owner?,repo?}
POST /test        {worktree,suite?}   suite: quick | unit | e2e
GET  /selinux/status  the root-side policy snapshot (semodule -l + config)
GET  /zkperf/status   newest (or ?dir=) bench: files, shards, commitment
POST /zkperf/verify   run zkperf-audit verify → compliant + chain root
```

Responses are `{"status":"ok","result":…}` or `{"status":"error","error":…}`;
`/test` answers with its own `{status,suite,exit,seconds,output}` because a
failing suite is data the tile prints, not a transport error to hide.
