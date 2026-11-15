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
| `src/bin/github_actions_api.rs` | **separate service**, loopback `127.0.0.1:8460` | the half that acts: talks to `api.github.com`, writes the record store, cuts task dirs, runs `git`. |

Every button POSTs to the gh-actions API. The tile resolves the base once per
page: `<base>/gh-api` (nginx) first, `http://127.0.0.1:8460` when there is no
nginx in front — the same dual-base trick the pipelight tile uses.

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
| `tests/run_github_tile_tests.sh` | the `quick` suite: unit tests + offline E2E |
| `tests/e2e_github_actions.sh` | 46-check E2E: sandbox chain, `LIVE=1` real API, `UI=1` pastebin render |
| `github-actions-api.service` | systemd unit (repo root, next to `kant-pastebin.service`) |
| `github-api.nginx.conf` | nginx location → copy to `/etc/nginx/locations.d/` |

## Running it

```bash
# dev / local (loopback only, tile falls back to 127.0.0.1:8460):
cargo run --bin github-actions-api

# tests:
bash tests/run_github_tile_tests.sh          # quick (unit + sandbox E2E)
LIVE=1 UI=1 bash tests/e2e_github_actions.sh # + real api.github.com + pastebin UI
```

## Deploying

The port is **8460**, allocated from portd (`ports.json: github-actions-api`)
— not 8093, which the live nginx tree still names as the pastebin-beta
upstream (`/pastebin-beta/ → 127.0.0.1:8093`).

```bash
# 1. the location. The live tree is /etc/nginx-sm-merged, and it includes
#    locations.d files BY NAME — there is no glob. pipelight-api.conf at
#    nginx.conf:115 is the precedent for the include line:
sudo cp github-api.nginx.conf /etc/nginx/locations.d/
sudo $EDITOR /etc/nginx-sm-merged/nginx.conf   # add: include /etc/nginx/locations.d/github-api.conf;
sudo nginx -t -c /etc/nginx-sm-merged/nginx.conf
sudo systemctl reload nginx    # the unit's ExecReload tests the merged tree

# 2. the API behind it:
sudo install -m 0755 target/release/github-actions-api /usr/local/bin/
sudo cp github-actions-api.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now github-actions-api
```

With nginx in front, the tile finds `<base>/gh-api` and the loopback fallback
is never tried; without nginx, `127.0.0.1:8460` answers directly (CORS is
permissive, as on the pipeline API). Verify with
`curl https://solana.solfunmeme.com/pastebin/gh-api/health`.

### Environment

| Var | Default | Meaning |
|---|---|---|
| `GH_ACTIONS_ADDR` | `127.0.0.1:8460` | bind address |
| `GH_STATE_FILE` | `~/.local/state/kant-pastebin/github-actions.json` | record store |
| `GH_TASKS_ROOT` | `~/dotagents/tasks` | task dirs |
| `GH_PROJECTS_FILE` | `~/dotagents/projects.json` | project registry |
| `GH_WORKTREE_ROOT` | `/mnt/data3/kant` | worktrees (where the pastebin's live) |
| `GH_MIRROR_ROOT` | `~/git/github.com` | bare mirrors (gitplan rule) |
| `GH_REPO_PATH` | cwd | fallback checkout; `origin` must match before use |
| `GH_CARGO_TARGET_DIR` | — | shared target dir for `unit`/`quick` suites |
| `GH_TEST_TIMEOUT_SECS` | `1800` | per-suite ceiling |
| `GITHUB_TOKEN`/`GH_TOKEN` | — | 5000 req/h instead of 60 |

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
```

Responses are `{"status":"ok","result":…}` or `{"status":"error","error":…}`;
`/test` answers with its own `{status,suite,exit,seconds,output}` because a
failing suite is data the tile prints, not a transport error to hide.
