# Task: 2026-11-12-p2p-browser-to-pastebin

- **Name:** 2026-11-12-p2p-browser-to-pastebin
- **Priority:** P0
- **Area:** kant-p2p (Rust node), pastebin, browser client, deploy ladder
- **Tags:** p2p, libp2p, wasm, pastebin, nginx, systemd, chroot, cloudflare, github-actions, gui2proof, commit
- **Status:** OPEN — G0 `b6e0d59e`, G1 `d50c57cd`, G2 done, G3 done and re-proven stepwise through gui2proof, G4 done through CF's edge, G6 done local + CF (one commit each); G5 (Actions) is next
- **Opened:** 2026-11-12

**Deliverable.** A user can open the p2p chat in a browser, talk to a peer, and
have the bytes they share land in / come back from the **pastebin on localhost**
— end to end, through every rung we ship on: localhost → chroot → Cloudflare →
GitHub Actions, with the whole flow driven by **gui2proof** (scripted browsers,
screenshots, `result.json`) and only then committed, tested and merged.

The same rungs exist for people who are not us: submit a change, test it in the
browser, then Cloudflare, then GitHub Actions, then chroot — after which it is
committed, tested and merged. Both orders are written out under
[ladders](#the-ladders-in-the-order-they-were-dictated); the gates below are the
same set seen from either side.

The larger goal this serves — merge the p2p pieces into one Rust node and prove
its properties in Lean — stays parked behind this. Running first, proofs after.

## Where things stand (2026-11-12, this host)

Proven, and safe to build on:

| fact | how it was shown |
|---|---|
| `kant-p2p-relay.service` + `kant-p2p-node.service` active, enabled, `NRestarts=0` | `systemctl is-active` / `show` after `make p2p-deploy` |
| relay answers on the public origin at `/kant-relay` | CLI `post` + `lines` over `/dns4/solana.solfunmeme.com/tcp/443/tls/x-parity-ws/%2Fkant-relay` (nginx TLS → ws relay → circuit → node) |
| node serves the real store | status reports `{"blocks":36582}` on `/mnt/data3/kant/ipfs` |
| CLI round-trip | `scripts/p2p-smoke.sh` green (~25 s): relay, circuit rooms, block fetch byte-compare, `sync`×2, offline `sync`, refusals |
| conformance | `kant-p2p/testdata/conformance.tsv` (16 records) agreed by Rust and Lean |
| Lean | `lake build` in `kant-p2p-lean/`, 31 jobs, no `sorry` |
| pastebin itself | `kant-pastebin` active on `127.0.0.1:8090` |

Not proven, and each one is a gate below:

- ~~**No browser has ever talked to the Rust node.**~~ Answered by G1 on
  2026-11-13 (`web/p2p-wasm-e2e.mjs`); `web/p2p.html` itself still speaks the JS
  ws room relay, which is the remaining half of that gap.
- ~~**Nothing is committed.**~~ Answered by G0 (`b6e0d59e`) and G1
  (`d50c57cd`); the p2p tree is committed on `feature/p2p-rust-node`.
- The node advertises its circuit as `/ip4/127.0.0.1/tcp/4101/…` — libp2p derives
  the reservation address from the relay's observed address, and behind nginx
  that is loopback. Reachable address is the public one; the *advertised* one is
  not.
- `scripts/p2p-deploy-check.mjs` and `scripts/kant-file-e2e.mjs` hardcode
  Playwright at `/home/mdupont/projects/arist/gui2lean4/node_modules/playwright`,
  which does not exist on this host today. gui2proof has to be made runnable
  before G5 can mean anything.
- `systemctl reload nginx` is broken here independent of this work: `ExecReload`
  tests a nix-store conf whose `pastebin-deploy.conf` is gone. Reload with
  `nginx -c /etc/nginx-sm-merged/nginx.conf -s reload` (what `deploy/install.sh`
  does).

### What the deployed site does today (checked 2026-11-12)

`https://kant.cicada71.net/#ff810f291f187b808a0183f83c0466874573ef5c4c6d7d9ed430c6f7d710f605`,
opened in a real Chromium (headful on Xvfb — headless is stopped by the CF
managed challenge, `403 Just a moment…`):

- The app loads: *"Kant — a private room you share with one link"*, onboarding
  step one, `Start a room` / `Join with a link`.
- **The fragment is not a room.** `ff810f29…` is `witness "hello"` — sha256 of
  the string `hello` — the specification's example share link, quoted in
  `web/kant.config`, `web/test.mjs`, `web/docs/SITE-CARD.md`. There is no paste
  behind it, so there is nothing for the page to open; staying on step one is
  correct behaviour for this URL.
- **The deployment has no relay.** The page itself says: *"No relay: two tabs of
  THIS browser will find each other, but a second browser or a second device
  will not."* Its origin probe `GET /health` and its `GET /kant.config` both came
  back `403` (the worker answers `/health` 200 by itself, so that 403 is
  Cloudflare in front, not the app). `kant-relay.cicada71.net` still does not
  resolve — the relay-dead host from `tasks/2026-10-02-pastebin-invite-dead-relay`,
  which is why `kant.config` deliberately leaves `relay =` empty.

So the JS web relay (`server/relay.mjs`, `server/worker.js`) is a different
stack from the Rust node, and on this origin it is not in play at all. That is
the gap G1 exists to close, and it is a G4 blocker as well: a CF deployment that
403s `/health` can never be discovered as a relay.

### GUI2Proof is back (2026-11-12)

This is the capture service the ladder means by "open it in the gui2proof". It
was dead twice over:

- `/etc/systemd/system/gui2proof.service` had
  `WorkingDirectory=/mnt/data1/time-2026/05-may/07/arist`, which no longer exists,
  so it died with `MODULE_NOT_FOUND` and had restarted **13,934** times. The only
  surviving implementation is
  `/home/mdupont/.vibe/worktrees/arist-search-feat` (`aristotle-manager` @
  `0285a4eab`, gui2lean4 tracked); forgejo `:3000` refuses connections, so there
  is nothing to re-clone. Unit repointed there, `WorkingDirectory` backed up to
  `gui2proof.service.bak-gone-workdir`.
- `services.d/gui2proof.conf` existed but **no server block included it**, so
  `/gui2proof/` 404'd even with the app up. Include added to the
  `solana.solfunmeme.com` :443 vhost (config backed up first), `nginx -t` clean,
  reloaded.

State now: unit `active`, 0 restarts, `127.0.0.1:9890` serves the UI,
`/api/status` → `{"running":null,"latest":null}`, Playwright 1.63.0 installed and
launching (Chromium 153.0.8010.12). `/gui2proof/` returns **500**, but from the
shared gate, not from this app: `auth_request` calls `127.0.0.1:3313` and nothing
listens there (`twitter-tracker.service` down); `/tracker/` 500s identically.
The proof submission endpoint the capture posts to, `127.0.0.1:9876`, is also
down — so a run today records artifacts but cannot submit a manifest.

To capture the Kant page rather than the default Aristo URL:
`GUI2LEAN4_BASE_URL=https://kant.cicada71.net/` then `POST /api/run`.

### Local harness, no Cloudflare in the way (2026-11-13)

`node server/relay.mjs --port 8787 --static web` serves the app and its own relay
from one origin, so the CF origin and the dead `kant-relay` host stop mattering.
Against that:

- Two **independent browser contexts** (separate storage, separate sockets — the
  "second device" case, not two tabs) chat both ways: A starts a room, reads the
  invite link `#kz invite:origin:room…` from the UI, B pastes it, A sends, B
  receives, B replies, A receives. Harness: `/tmp/kant-chat-e2e.mjs` (Playwright,
  screenshots and `report.json` under `/tmp/kant-chat-e2e/`). It is not committed
  yet because it needs a `playwright` dependency the repo does not declare.
- Relay counters after the run: `{"rooms":1,"lines":8,"sockets":0}`.
- **Bug found and fixed by looking at the screenshots** (`web/index.html`):
  `whenHtml()` returned a whole `<span class="at">…</span>` while
  `PR.lineHtml()` wraps `when` in that same span and escapes it, so the
  transcript rendered `you <span class="at" title="…">19:43:05 just now</span>`
  as literal text, in one 196 px-tall line with no timestamp. The page tests
  passed throughout because they only assert the substring `class="at"`. Now
  `whenText()` returns text; `web/page-test.mjs` 88/88 and `web/pretty-test.mjs`
  48/48 still pass, and the transcript reads `Today / you 19:43:52 just now …`.

This is the JS relay. It proves the browser and invite-link flow work locally, and
it is the harness G1 will rerun with `kant-p2p` underneath instead.

## The ladders, in the order they were dictated

Two people walk these rungs. Same gates, different order — the operator proves
locally before paying for the public rungs, the submitter proves publicly before
anything is allowed near `main`. Each step names the gate that holds its evidence.

### Operator ladder — what we run

| # | step | gate | state |
|---|---|---|---|
| 1 | commit, then test the commit | G0 | done `b6e0d59e` |
| 2 | launch to localhost | G1 | done `d50c57cd` — two browsers chatted over a relay circuit |
| 3 | localhost browser ↔ localhost pastebin, same bytes | G2 | done — 1.5 MiB published, every block served back identical |
| 4 | chroot | G3 | done — same 7 blocks, inside `/mnt/data3/chroot` |
| 5 | Cloudflare | G4 | done via CF edge — page + relay tunnelled; Pages needs a token |
| 6 | open it in gui2proof | G6 | done — `scripts/p2p-chat-gui.mjs` 11/11 local + CF; the same proof as a service spec, 43/43 |
| 7 | **prove p2p chat in the browser, connected to the localhost pastebin, end to end** | G2 + G6 | proven — two browsers chatted over a circuit and the bytes landed in the pastebin's store |
| 8 | commit, test, merge | G8 | last |

### Contributor ladder — what a user runs

| # | step | gate | state |
|---|---|---|---|
| 1 | submit a change | G7 | no submission path yet (branch/PR shape undecided) |
| 2 | test it in the browser | G1/G2/G6 | `node scripts/p2p-chat-gui.mjs --node <peer id>` on loopback, all steps green |
| 3 | test it in Cloudflare | G4 | same as above; still needs a CF token to be a deploy |
| 4 | test it in GitHub Actions | G5 | not started |
| 5 | test it in chroot | G3 | done — `scripts/p2p-chroot-rung.sh` |
| 6 | we commit and test | G8 | last |
| 7 | merge | G8 | last |

`chroot` sits on both ladders, once as a cheap local rung and once as the last
gate before merge, because chroot is where a deployment actually lands. G7 is the
gate that turns the contributor ladder into one command per rung — until it
exists, a submitter has to know peer ids, ports and nginx layout, which is the
thing we are trying to stop requiring.

## Gates

- [x] **G0** Commit the p2p tree so every rung tests a commit, not a worktree
- [x] **G1** Localhost rung: two browsers chat through the Rust relay on loopback (`web/p2p-wasm.html`, harness `web/p2p-wasm-e2e.mjs`)
- [x] **G2** Localhost↔pastebin: bytes shared in the browser live in the pastebin store (`web/p2p-bytes-e2e.mjs`, `/kant/put/1`)
- [x] **G3** Chroot rung: the same round-trip against `/mnt/data3/chroot` (`scripts/p2p-chroot-rung.sh`)
- [x] **G4** Cloudflare rung: page on a CF origin, relay carried by CF's edge, still talking to the local pastebin (`scripts/cf-relay-bridge.mjs`)
- [ ] **G5** GitHub Actions rung: the p2p tests + browser check run in CI
- [x] **G6** gui2proof: the chat flow as a scripted GUI proof, local and CF (`scripts/p2p-chat-gui.mjs`, `data/gui2proof/p2p-chat-{local,cf}/`) — and through the fixed generic service as `scripts/p2p-chat-gui.spec.json` (`data/gui2proof/p2p-chat-service/`)
- [ ] **G7** Contributor ladder: one entrypoint per rung, documented
- [ ] **G8** Final: commit, test, merge — and re-run G6 from `main`

---

## G0 — Commit the p2p tree first

**Why.** Every later gate should name a SHA. Today `git status` mixes the p2p
work with ten other modified files, so "it passed on my machine" cannot be
reproduced by anyone.

**Action.** Separate the p2p change set from the unrelated modifications (do not
sweep `src/db.rs`, `src/handlers.rs`, `src/ipfs*.rs` etc. into it), commit on a
branch off the current tip, and push. Include `kant-p2p/{src,tests,testdata}`,
`kant-p2p-cli`, `kant-p2p-lean`, `kant-p2p-wasm`, `scripts/p2p-*`, the
`deploy/` dir, the `Makefile` target and the README.

**Verify.** From a clean clone at that SHA:
`cargo test -p kant-p2p` and
`cargo test --manifest-path kant-p2p-cli/Cargo.toml` pass;
`lake build` in `kant-p2p-lean/` finishes with no `sorry`;
`bash scripts/p2p-smoke.sh` exits 0.

**Done 2026-11-12.** `b6e0d59e` on `feature/p2p-rust-node` (on top of the task
commit), 45 files: `kant-p2p/`, `kant-p2p-cli/`, `kant-p2p-lean/`,
`kant-p2p-wasm/`, `scripts/{fetch-p2p-deps,p2p-conformance,p2p-smoke}.sh`, the
`Makefile` target and only the p2p hunk of `.gitignore`. The ten unrelated
modified files and the eleven `ipfs_*`/`search*` paths stayed uncommitted, as
intended. The crates have no path dependency outside `kant-p2p*`, so the commit
stands on its own.

Verified in a fresh worktree at that SHA (`/mnt/data3/kant/p2p-clean`), not in
the dirty tree: 27 lib tests, 3 circuit tests, 2 conformance tests (including
the Lean↔Rust cross-check, 95 s) all pass; the CLI builds; `scripts/p2p-smoke.sh`
reports `ok: relay, circuit rooms, block fetch, idempotent sync and both
refusals`.

## G1 — Localhost rung (browser chat through the Rust relay)

**Why.** This is the rung that has never run: `web/p2p.html` against libp2p
rather than the ws room relay. Keep it on loopback so nothing else can be blamed.

**The gap (stated precisely, 2026-11-12).** The browser client and the Rust node
speak different protocols, so this rung is a bridge, not a re-run:

| side | what it speaks |
|---|---|
| `web/kant-p2p.mjs` → `RelayClient` | HTTP: `POST /room/<id>`, `GET /room/<id>?cursor=N`, plus WS `/ws/<id>` — the `server/relay.mjs` / `server/worker.js` protocol |
| `kant-p2p` relay + node | libp2p request/response: `/kant/room/1` and `/kant/block/1`, over tcp/quic/websocket; no HTTP surface at all |
| `kant-p2p/src/wasm_node.rs` | already builds a browser libp2p node on `websocket-websys`; nothing wires it into `web/p2p.html` |

So "the web relay works" (the JS one) proves nothing about the Rust one, and the
reverse. G1 closes that gap on loopback, where nothing else can be blamed.

**Action.** Start relay (`--listen /ip4/127.0.0.1/tcp/4101`) and node, serve
`web/` same-origin (pastebin on `:8090` already serves it), and make
`web/p2p.html` connect through `kant-p2p-wasm` — websocket to the relay's ws
listener on `127.0.0.1:4102`, then a circuit room. Two tabs, two peers: A says a
line, B sees it, B says one back, A sees it.

**Verify.** `node web/p2p-page-test.mjs` (extended for the libp2p path) exits 0,
and manually: two tabs on `http://127.0.0.1:8090/p2p.html`, join the same room,
each sees the other's line within a poll interval. No console errors.

**Done (2026-11-13).** What it took, and what it proved:

- `kant-p2p-wasm` exported only the block protocol, so the page had no way to
  reach a room. Added `room_post` / `room_lines`, plus
  `room_local_post` / `room_local_lines`: a node has no route to itself, and a
  tab that *hosts* a room must write and read its own mailbox. That needed a new
  `Command::LocalRoom` and `NodeHandle::local_room` in `kant-p2p/src/node.rs`,
  handled by the same `room::apply` a remote request reaches — so a local read
  and a remote read cannot disagree.
- `kant-p2p-wasm/build-web.sh` builds the browser bundle reproducibly (cargo →
  wasm32-unknown-unknown → wasm-bindgen `--target web`). The crate pins
  `wasm-bindgen = "=0.2.108"`, and the CLI on this machine is 0.2.129, which
  refuses a 0.2.108 core ("different bindgen format"), so the matching CLI was
  built from the cached crate sources: `cargo install wasm-bindgen-cli
  --version 0.2.108 --root /tmp/wbg --offline` and passed via `WASM_BINDGEN=`.
- The bundle is `web/p2p-wasm/` (4.1 MB), loaded by `web/kant-p2p-wasm.mjs`, used
  by `web/p2p-wasm.html`. Serve `web/` on `:8787` and the page talks to the
  relay's ws listener on `127.0.0.1:4102`.
- **Topology, decided here:** rooms live on a peer, the relay only carries the
  connection. So the two-tab demo is host + client, not two symmetric peers:
  A starts with the peer box empty and hosts; B enters A's peer id, posts into
  A's room and polls it. Both transcripts showed both lines, each marked as its
  own or the peer's.
- Evidence: `node web/p2p-wasm-e2e.mjs http://127.0.0.1:8787` →
  `ok: two browsers chatted through the wasm node over a relay circuit`, with
  both directions checked separately and screenshots in `/tmp/kant-wasm-e2e/`.
  Rust side unchanged and green: 27 lib + 3 circuit + 2 conformance tests.
- Still open on this rung: `web/p2p.html` itself keeps the JS `RelayClient`; the
  wasm path has its own page. Pointing the artifact page at the wasm room needs
  the room line format the page already uses (JSON records), which is the first
  half of G2.

## G2 — Browser bytes land in the pastebin store (the "end to end" claim)

**Why.** Chat alone is a websocket. The requirement is that the browser's shared
bytes are the pastebin's bytes.

**Action.** Browser publishes an artifact (text + a ≥ 1 MiB file, so it exercises
chunking) → the Rust node takes the blocks → the pastebin HTTP API serves them
back (`/ipfs/<cid>` or the paste API, whichever the store already exposes) → a
second peer fetches the same bytes through the browser and byte-compares.

**Verify.** For a fixed payload, the CID the browser computes equals the CID the
node reports and equals `ipfs add --cid-version=1 --raw-leaves` on the same
bytes (kubo 0.40.1 contract already used by `scripts/p2p-browser-check.mjs`);
`curl` of the pastebin URL returns the identical sha256. Second peer's saved
bytes have the same sha256.

**Done 2026-11-13** — after fixing the transport, not around it.

The first attempt put the push inside `/kant/block/1` (`BlockRequest { data }`,
`BlockResponse { stored }`, `answer()` routing writes through `store.put`, so the
receiver's hash check decides what lands). That could not work for a large
request, and the reason is in two crates rather than in our code:

- `libp2p-request-response/src/handler.rs:191` half-closes the stream after
  writing the request, *then* reads the response.
- `libp2p-relay/src/copy_future.rs:147-151` treats that EOF as "source
  finished" and closes the destination, cutting the reply path.

Above ~2 KiB the close wins the race: the node stored the block and the ack
died. Reproduced with the CLI at 4 KiB, so it was never the browser.

The fix is `kant-p2p/src/put.rs` — `/kant/put/1`, the block on its own stream:

```text
"KPUT" 0x01    magic, version
u32 be         cid length
cid            ascii
u64 be         block length
block          the bytes
u8             answer: 0 stored, 1 refused, 2 error
```

Nothing is half-closed before the answer. `libp2p-stream`'s behaviour is
composed into `NodeBehaviour`; `run()` accepts the protocol and serves each
inbound stream in the same loop that drives the swarm (a page has no spawner to
rely on, and the counters stay in one place); `NodeHandle::push` opens a stream,
writes, and waits for the byte. The request/response push path and its
`pending_pushes` / `dialing_pushes` maps are gone. Also added:
`kant-p2p push --file --cid`, for testing without a browser.

Two things from the first attempt stayed, and both were needed: the relay's
circuit cap (libp2p defaults to 128 KiB and 2 minutes, smaller than one 256 KiB
paste block) is raised to 64 MiB / 30 min in `build_relay`, and
`pastebin-wasm` exports `wasm_unixfs_root_block` so the page can build a chunked
file's dag-pb root itself.

Evidence, 2026-11-13:

- native, through the live relay: a 256 KiB push over the circuit returned
  `{"bytes":262144,"pushed":"bafkreibly…"}`, and `fetch` of that CID back from
  the live node returned `{"bytes":262144,"stored":true}`.
- browser: `node web/p2p-bytes-e2e.mjs http://127.0.0.1:8787
  12D3KooWN4feFzdz3T5V2SfKW3khtW2Dgkighwo6sxgY2Ho8dYGx http://127.0.0.1:8090`
  → `ok: the browser's bytes are the pastebin's bytes, block for block`. A
  1.5 MiB file became 6 raw leaves plus a dag-pb root, all 7 pushed over the
  circuit; the pastebin served all 6 leaves (1 572 864 bytes reassembled,
  sha256 `527ac491…`, equal to the file the browser read) and the root block;
  a second browser fetched the root over libp2p and matched it byte for byte.
  Re-run after the payload fix described under G3 — the first payload's six
  leaves were all the same block.
- G1 re-run after the behaviour change: still `ok: two browsers chatted through
  the wasm node over a relay circuit`.
- Rust: 34 lib tests (7 new — framing at 256 KiB, an over-long length refused
  before it can allocate, garbage not mistaken for a frame, a lie refused while
  the stored block survives, a bad cid refused, and the three answers), 3
  circuit, 2 conformance, all green.

**Found, and it matters for G3/G6:** `/ipfs/{cid}` is `ipfs_cat`, a raw flatfs
block read. Asked for a chunked file's root it returns the 308-byte dag-pb root,
not the file, and the pastebin has no DAG-resolving HTTP path. So the end-to-end
assertion compares blocks — the stronger claim — and serving a whole file by CID
is a gateway feature this server does not have. Do not weaken the harness by
comparing against the root block and calling that the file.

## G3 — Chroot rung

**Why.** `deploy.sh`/`deploy-beta.sh` already carry a chroot step
(`/mnt/data2/chroot-v2/bin/kant-pastebin-beta`), so this rung exists in the
shipping path and must not be the first time it is exercised.

**Action.** Install the same commit's binary into the chroot, run the chrooted
pastebin on its own port, and repeat G2 against it: browser on the host, relay on
the host, pastebin inside the chroot.

**Verify.** Same CID/sha256 equality as G2 with the chrooted pastebin as the
server, and `chroot-v2`'s log shows the fetch. If the chroot pastebin needs the
host relay, that dial direction must be written down — a chroot that can only
reach itself is not a rung.

**Done 2026-11-13.** `scripts/p2p-chroot-rung.sh start` installs this commit's
`kant-p2p` and `kant-pastebin` into `/mnt/data3/chroot/usr/local/bin` and starts
both *inside* the chroot with `/srv/g3-store`, `/srv/g3-spool` and
`/srv/g3-identity.key` — the binary, the store, the identity and the logs all
live under `/mnt/data3/chroot`. `… stop` kills them and unmounts.

What is borrowed from the host, and has to be said out loud because it bounds
what this rung proves:

- `chroot` creates no network namespace, so the two dial directions are
  **chroot node → host relay** (`127.0.0.1:4101`, outbound over the host's own
  loopback) and **host browser → chroot pastebin HTTP** (`127.0.0.1:8093`).
  A netns would need a veth and a route, which is a bigger rung than "the deploy
  lands in a chroot".
- read-only binds of `/lib64` and `/lib/x86_64-linux-gnu` (the binaries are
  glibc-linked and the nix rootfs has no glibc), plus `/dev` and `/proc`.

Evidence 2026-11-13 (payload seed 7, six *distinct* 256 KiB leaves):

- `scripts/p2p-chroot-rung.sh start` → chroot peer `12D3KooWAeDK…kVaeb`, HTTP on
  `127.0.0.1:8093`, node advertising
  `["/kant/block/1","/kant/room/1","/kant/put/1"]`.
- `node web/p2p-bytes-e2e.mjs http://127.0.0.1:8787 12D3KooWAeDK…kVaeb http://127.0.0.1:8093`
  → `ok: the browser's bytes are the pastebin's bytes, block for block`: 7 blocks
  published over the circuit, 6/6 leaves served back (1 572 864 bytes, sha256
  `527ac491…`), the 308-byte root block identical, and a second browser's libp2p
  read of it matching.
- `find /mnt/data3/chroot/srv/g3-store/blocks -name '*.data'` → 7 files, so the
  bytes are in the chroot's own filesystem and not the host's store.
- The chroot node's status line, written inside the chroot, went from
  `"blocks":0` to `"blocks":7`. The pastebin logs no access lines at all (it has
  no `Logger` middleware), so the node's counter plus the store contents are the
  chroot-side record of the fetch.

**Stepped through again 2026-11-13, from gui2proof.** The same spec the other
rungs use, aimed at the chroot by two `env` overrides rather than a second copy —
`PASTEBIN_URL=http://127.0.0.1:8093` and `NODE_PEER=<the chroot peer>` — with
payload seed `20261115`, so the replay could not pass on the seven blocks the
first G3 run had already left in the chroot. It ran as a **stepwise session**
(`run-2026-11-13T14-12-56-925Z-p2p-chat`): one HTTP call per step, each step's
checks and screenshot read before the next was kicked off, 38 steps →
**43 checks, 43 `ok:true`** (the `each` step expands to six leaf fetches; the
relay step reads `skipped` because this rung's page is plain http). 1 572 864
bytes, sha256 `5058541…`, root `bafybeigtupp33…`, six distinct leaves, and B — a
second browser — fetched the 308-byte root block over the circuit from the
chroot's own peer.

The store says where the bytes are, which is the whole point of this rung: the
chroot's `/srv/g3-store` went from **14 to 21** blocks (six leaves plus the root),
`/api/ipfs/block/<root>` answers **200 with 308 bytes on 8093**, and the host
pastebin on 8090 answers **404** for the same CID — so none of this pass was
served out of the host's store. Archived in `data/gui2proof/p2p-chat-chroot/`.

**Redeployed, then re-proven against the new binary.** A stop/start at 14:15Z
installed a different `kant-pastebin` (md5 `35677e5c`) than the run above
(`cac2d6d3`): a watcher had rebuilt it at 14:13Z from a tree carrying 1260 lines
of uncommitted changes in `src/`. The binary proves that itself — it contains
strings that exist only in that diff (`block path has no parent`,
`btn-reportbug`) — while reporting `git_commit` `4c0df01d`, so the deployed rung
is HEAD *plus* working-tree state and is not reproducible from any commit. Rather
than assume a rebuild is harmless, the proof was re-run against the deployed
binary with seed `20261116`: **43/43 `ok:true`**, sha256 `e0cf595c…`, root
`bafybeiawi63…`, chroot store 21 → 28 blocks, archived in
`data/gui2proof/p2p-chat-chroot-redeploy/`. The binary's provenance is the open
item: a clean build of HEAD in a scratch worktree — or committing the WIP — is
what makes this rung's deploy reproducible.

**Two things running it caught.**

1. 8091 is taken on this host by a `pipelight-api` whose `/health` is a cheerful
   200. The first attempt health-checked that port, believed the stranger, and
   reported a 404 for a block the chroot node had in fact stored — a false red
   that would have been a false green in any check that only asked "did
   something answer". The script now refuses an already-answering port, and only
   accepts a `/health` whose body says `"service":"kant-pastebin"`.
2. The harness payload was a repeating byte pattern whose period divides
   256 KiB, so all six leaves were the *same* block: seven pushes, two blocks
   stored, and `6/6 leaves` was one block fetched six times. The payload is now
   `sha256("g2:<seed>:<offset>")` chunks, the chroot store holds seven, and both
   G2 and G3 were re-run and re-recorded. The seed is also a knob
   (`PAYLOAD_SEED`), so a rerun cannot pass on a previous run's blocks.

## G4 — Cloudflare rung

**Why.** The public story is the CF twin (`kant-relay-v1`, Durable Object) plus
Pages serving `web/`. The node already dials a public relay over outbound wss, so
"browser on CF ↔ pastebin on localhost" is reachable — but only if the node keeps
its reservation through the CF relay rather than the systemd one.

**Action.** Deploy the same `web/` to Pages (`pages.yml`), point the page at the
CF relay, and have the local node reserve a circuit through it. Then repeat G2
with the browser on the CF origin.

**Verify.** The browser (CF origin) publishes; the local pastebin serves the same
sha256 back through the circuit. Also record what the node advertises in this
configuration — if it still says `127.0.0.1`, say so in the doc rather than
claiming the address works.

**Done 2026-11-13, with its scope named.** The round trip now runs with the page
served from a **Cloudflare origin** and the relay carried by **Cloudflare's
edge** — but the page is a `trycloudflare` tunnel to `web/`, not the Pages
deploy the text above asks for, and the relay is the loopback relay carried over
a tunnel, not the Durable Object. Both substitutions are forced; the reasons are
below, and they are the useful part of this rung.

**What the 2026-11-12 blocker actually was.** `kant.cicada71.net` answers
`403` / `Just a moment...` for `GET /health`, `GET /kant.config` **and `GET /`**
from a plain client: a managed challenge on the whole zone, in front of the
Worker. `server/worker.js` handles `/health` itself, and the Worker twins answer
`200` with no challenge — `kant-zk-relay-wasm.purple-fire-b881.workers.dev`
returns `{"ok":true,"name":"kant-zk-relay",…}` and a real `/kant.config`. So the
403 was never the relay; it is a zone setting only the dashboard or an API token
can change.

**Three findings that gate the rung as written:**

1. **The CF twin cannot be the relay.** `worker.js` serves `/health`,
   `/room/{room}` and `/ws/{room}` — an append-only room log. A libp2p circuit
   relay (v2) needs a peer that stays connected and forwards streams; a Worker
   request has neither a libp2p identity nor a lifetime that outlives the
   request. "Have the local node reserve a circuit through the CF relay" is not
   reachable with this deployment, by design rather than by bug. The relay that
   does this is the systemd node — which is why the tunnel carries *its* socket.
2. **The advertised public address is not public.**
   `/dns4/solana.solfunmeme.com/tcp/443/…` is what the relay advertises, but the
   name resolves to `192.168.68.65` from `1.1.1.1` and `8.8.8.8`, and to
   `127.0.0.1` through `/etc/hosts`. A page on a public origin may not dial
   that: Chrome refuses with
   `ERR_BLOCKED_BY_LOCAL_NETWORK_ACCESS_CHECKS` (public page → private address),
   and the address is not routable from the internet in any case. This, not
   CORS and not the relay, is why a CF-served browser could never have reached
   the node.
3. **Pages serves an old `web/`.** `kant-zk-pastebin.pages.dev` returns the page
   at `/p2p-wasm.html` but answers `/p2p-wasm/pkg/kant_p2p_wasm_bg.wasm` with
   the SPA HTML fallback — the current wasm bundle is not deployed. Deploying it
   needs a CF token (`CLOUDFLARE_API_TOKEN` is unset here and Actions is
   `workflow_dispatch`-only under #216), so it is not doable from this checkout.

**What was proven instead.** Two `cloudflared` tunnels to this host: one to the
static server (`http://127.0.0.1:8787`) serving `web/`, one to
`scripts/cf-relay-bridge.mjs`, which terminates the browser's websocket and
opens a fresh one to the relay's ws listener. The bridge exists because the
relay's listener answers HTTP/1.1 and closes on a plain `GET`, which makes
cloudflared's origin leg report `502 … EOF` when handed the raw socket.

- Page: `https://…trycloudflare.com/p2p-wasm.html` (10 519 B) and its
  4 587 766-byte wasm both served `200` through Cloudflare.
- Relay: `wss://…trycloudflare.com/` opens, and the page dials
  `/dns4/<tunnel>/tcp/443/tls/ws/p2p/12D3KooWEV…`.
- `RELAY=… PAYLOAD_SEED=21 node web/p2p-bytes-e2e.mjs <cf-page> 12D3KooWAeDK…kVaeb http://127.0.0.1:8093`
  → `ok: the browser's bytes are the pastebin's bytes, block for block`: 7
  blocks published from the CF-origin page, 6/6 leaves served back by the
  chroot pastebin (1 572 864 bytes, sha256 `aca1e6f2…`), root block 308 B, and a
  second browser fetched the root over the CF-carried circuit.
- The chroot store went from 7 to 14 blocks, so the CF-origin run's bytes are on
  the chroot's disk.
- Chrome allows the https page to `fetch` `http://127.0.0.1:8093`: loopback is
  exempt from mixed-content blocking, which is why the pastebin half works from
  a public origin at all.

**What the node advertises in this configuration.** The chroot node listens on
`/ip4/127.0.0.1/tcp/4202` and is reachable only through the relay circuit —
which is what the browser used. So the honest record is: the node's own address
is loopback and a remote browser cannot dial it directly; the circuit is the
transport, and it works over Cloudflare's edge once the relay's socket is
CF-carried.

**To make this a real deploy** (not run here): a CF token for `pages deploy web/`
plus either a public relay address or keeping the tunnel. Until then, the
`trycloudflare` page is the only CF-origin client, and it is ephemeral by
design.

**Known constraint.** Actions quota (#216) has forced `workflow_dispatch`-only on
some paths; a CF deploy that needs CI is not available until that is resolved.

## G5 — GitHub Actions rung

**Why.** Users test in Actions before chroot/merge, so CI has to run the thing we
just proved by hand.

**Action.** Add a workflow (or extend `nix-build.yml`) that runs
`cargo test -p kant-p2p`, the CLI tests, the conformance script, builds
`kant-p2p-wasm`, and runs the headless browser check against a locally spawned
relay + pastebin. Upload screenshots and `result.json` as artifacts.

**Verify.** A red run is red when the CID assertion is broken (flip one byte in
the fixture) and green otherwise; artifacts contain the browser output. Green
without the browser step does not count.

## G6 — gui2proof

**Why.** The user-facing proof is a GUI walkthrough, not a curl. gui2proof is the
Playwright-over-Xvfb harness already used in `scripts/kant-file-e2e.mjs`: two
visible browsers, every step screenshotted.

**Action.** Make the harness runnable on this host first (the hardcoded
`arist/gui2lean4/node_modules/playwright` path is dead — resolve Playwright the
way the repo's other checks do, or vendor it). Then write the chat proof: A joins,
B joins by link, A says a line, B sees it, A drops a file, B fetches and
byte-compares, the pastebin serves the CID. Run it against localhost and against
the CF origin; archive to `data/gui2proof/p2p-chat-{local,cf}/`.

**Verify.** Each run leaves `result.json` with every step `ok:true`, screenshots
per step, and a non-zero exit on any failed step.

**Done 2026-11-13, local and CF.** `scripts/p2p-chat-gui.mjs`:

```
node scripts/p2p-chat-gui.mjs --node 12D3KooWN4feFzdz3T5V2SfKW3khtW2Dgkighwo6sxgY2Ho8dYGx \
  --base http://127.0.0.1:8787 --label local
```

Both runs: **11 checks, 11 `ok:true`**, ten screenshots, `result.json`,
`payload.bin` in `data/gui2proof/p2p-chat-local/` and `…-cf/`. The exit code is
non-zero if any check fails, and the run stops at the first failure — a proof
with a red step and a green tail is not a proof.

The steps, in the order the script asserts them:

1. **A loads the page** — `#status` says `wasm ready` (the 4 MB module loaded).
2. **A joins the room** — A's own peer id appears and `#mycircuit` is no longer
   `—`, i.e. the relay granted it a reservation. A wasm node cannot listen, so
   without the circuit there is nothing to join.
3. **A's join link carries the room and A's peer id** — the link's `room`,
   `peer` and (when one is given) `relay` parameters are checked against A.
4. **B joins by opening that link** — B's `#peer` and `#room` are read back out
   of the page *after* navigating, so the link filled them, not the harness; B's
   peer id must differ from A's.
5. **A says a line** — typing into `#say` and clicking `#send`, then a
   `stored locally` / `delivered to` cursor.
6. **B sees A's line** — the text appears in B's `#chat`, which for B means it
   crossed the circuit: B is a client and A's room lives in A's page.
7. **B replies** / 8. **A sees B's reply** — the same, the other way.
9. **A publishes a file into the store node's store** — 1.5 MiB, six distinct
   leaves under a dag-pb root, `stored at the peer`.
10. **The pastebin serves every block of that file** — each leaf fetched from
    `/api/ipfs/block/{cid}` and compared with the payload's bytes at that offset,
    the file reassembled from those leaves and compared with the page's sha256,
    and the 308-byte root block compared with the digest the page computed.
11. **B fetches the root block over the circuit** — over libp2p, not HTTP; the
    bytes must equal what the pastebin serves.

| run | page origin | relay | A / B peers | room | root | reassembled |
|---|---|---|---|---|---|---|
| local | `http://127.0.0.1:8787` | loopback ws (`127.0.0.1:4102`) | `12D3KooWRAkbJE2JS4s1YgWJMsxje7UzVe6LPwAAo64KRZALQpsx` / `12D3KooWM9RqGHZQMdkTNHcLdzGFQdVVE6ExgSpobGGhtdtr3nUA` | `gui2proof-225501` | `bafybeibckzggro5…` | 1 572 864 B, sha256 `3c5298188efa6299…` |
| CF | `https://flood-cross-rack-pit.trycloudflare.com` | `wss` via `…trycloudflare.com` + `scripts/cf-relay-bridge.mjs` | `12D3KooWH7hjZBMEe8fWPvgV39h3HJuVZUtbVoLwZFJQdGUaAwct` / `12D3KooWDTUaU6WEtVXYRKrFZJk6KW48uYMQny2pyXveTC78v3bh` | `gui2proof-280044` | `bafybeic75fbo3qa…` | 1 572 864 B, sha256 `daf16d0eb948792d…` |

The CF run's root block, fetched by B over the circuit, hashed to
`5fe942edc01ebe9f…` and matched the block the pastebin served. Both tunnel
hostnames are dead now — `trycloudflare` names are per-process and the tunnels
were killed after the run; re-running the CF rung means starting two new ones
(`cloudflared tunnel --url http://127.0.0.1:8787` and `…:4182` behind the
bridge) and passing their hostnames as `--base` / `--relay`.

**What changed in the page.** `web/p2p-wasm.html` now reads `?room=`, `?peer=`
and `?relay=` from its URL on load, and shows a **join link** once its node is
up. Without it "B joins by link" was not testable, and the alternative — telling
B a 52-character peer id — is the thing a user gets wrong. The link carries the
relay too, because a page served over HTTPS cannot dial `ws://`.

**Findings.**

- **The GUI2Proof service was fixed, not worked around.** As found, `:9890` was
  a single hardcoded capture of the hosted Aristo deployment UI: `GET /` had one
  *Run proof capture again* button, `POST /api/run` took no body, and the only
  thing it could run was `gui2lean4/capture-proof.mjs` — no parameter for a URL,
  a selector or a script. (No capture had ever been recorded: `/api/status`
  read `{"running":null,"latest":null}`, and `/gui2proof/` is `404` — there is
  no such route. The 500 noted on 2026-11-12 came from the auth backend on
  `:3313`, which is not on this proof's path.)
  The server (`gui2lean4/server.mjs`) and a new step engine
  (`gui2lean4/runner.mjs`) now take a **spec**: `{name, url, viewport, vars,
  steps[]}`, one action per step on a named page (`open`, `fill`, `click`,
  `press`, `files`, `wait`, `text`, `value`, `attr`, `eval`, `prove`, `each`,
  `sleep`, `screenshot`), any number of browser contexts, `{{var}}` /
  `{{env.NAME}}` interpolation, and `prove` steps that run Node code with
  `ctx.fetchBytes`, `ctx.sha256` and `ctx.writeArtifact` — so the byte
  comparisons live in the spec rather than in a harness beside the service. A
  spec may still be `{"script": …}` for proofs that record video, and the Aristo
  capture is still what a bodyless `POST /api/run` runs. `GET /` submits a spec
  and renders the latest result; `/api/schema`, `/api/status`, `/api/runs`,
  `/api/runs/<run>` and `/artifacts/<run>/<file>` expose the rest. Committed in
  the arist worktree as `87942dae2` (the engine), `9fe2e99e9` (`when`) and the
  `url`/`vars` overrides a submitter needs to aim the same spec elsewhere.

  The chat proof is now also **`scripts/p2p-chat-gui.spec.json`**, and the same
  eleven claims run through the service:

  ```
  curl -s -X POST http://127.0.0.1:9890/api/run -H 'content-type: application/json' \
    --data '{"spec": "/mnt/data1/kant/pastebin/scripts/p2p-chat-gui.spec.json",
             "url": "http://127.0.0.1:8787/p2p-wasm.html"}'
  ```

  Both rungs run through it, with no second copy of the proof:

  | service run | origin | relay | checks | bytes | archive |
  |---|---|---|---|---|---|
  | `run-…13-45-25-130Z` | `http://127.0.0.1:8787` | loopback (relay step `skipped`) | 43/43 | 1 572 864 B, seed `20261113`, root `bafybeic3sbp…`, sha256 `09f28ac0…` | `data/gui2proof/p2p-chat-service/` |
  | `run-…13-51-45-582Z` | `https://allows-hampshire-…trycloudflare.com` | `/dns4/nicholas-dealers-…trycloudflare.com/…` via the ws bridge | 44/44 | 1 572 864 B, seed `20261114`, root `bafybeibanlm…`, sha256 `ed58ac24…` | `data/gui2proof/p2p-chat-service-cf/` |

  The CF row is the same `curl` with `"url"` set to the tunnel and `RELAY` in the
  service's environment; the relay step then runs instead of being skipped, which
  is the one extra check. A third CF replay was thrown away rather than
  archived: it reused seed `20261113`, whose blocks the local run had just put in
  the store, so it would have passed with the pushes doing nothing. The archived
  run overrides `vars.payloadSeed`, so those blocks were on disk only because
  that browser published them over the CF-carried circuit. The spec needs that
  discipline every time it is replayed against a warm store.

  It also fails honestly: the two runs before the first archive stopped at a red
  step (`no page named "A"` — the engine required the page before `open` created
  it — then `reassembled 0 bytes` when the reassembly step sat ahead of the leaf
  loop), which is how a proof should behave and how both bugs were found.
- **The Playwright path is not dead here.** `/home/mdupont/.vibe/worktrees/arist-search-feat/gui2lean4/node_modules/playwright`
  exists, and it is what resolved for both runs; the script still tries
  `PLAYWRIGHT_MODULE`, then the repo's own `node_modules`, then that path, then a
  system Chromium, so a machine with only one of them works.
- **Two artifact shapes, named for what they are.** The harness writes
  `gui2lean4-proof/v1`, the contract `scripts/fileshare-capture.mjs` already
  uses. The service writes `gui2proof/v1`, which keeps every field the service's
  old `proof-manifest.json` had — `run`, `capturedAt`, `checks[]`,
  `artifacts{file: {sha256, bytes}}`, `summary` — and adds `name`, `ok`, `log`
  and `skipped`. An older reader still finds what it looked for, and the two
  proofs of this task can be read side by side; they are not byte-identical
  schemas, so they do not claim to be.

**Two entrypoints, on purpose.** `scripts/p2p-chat-gui.mjs` stays: it is the
fast local loop, it resolves Playwright itself, and it needs nothing running but
the relay and the pastebin. The spec is the archived, replayable form — one POST
against the service, the same artifact contract whether the target is this chat
page or somebody else's UI. The spec is the one to run when a result has to be
comparable with an older capture; the harness is the one to run while editing the
page.

**What this does not say.** The screenshots are headless, so nobody watched the
pixels; the two "browsers" are two contexts of one Chromium on one host, so this
is not two machines; step 11 is the one place the harness reaches through
`window.app` (`fetchBlock`) because the page has no control for fetching a block
by CID — every other step is a click or a keystroke; and the store node is the
host node (`36602` blocks, `/mnt/data3/kant/ipfs`), not the chroot one. The
chroot store was proven by G3, not by this run.

## G7 — Contributor ladder

**Why.** The request is not just that we can do this, but that a user can: submit
a change, test it in the browser, then CF, then Actions, then chroot, then we
commit, test and merge.

**Action.** Write the ladder in one place (README section or `docs/WASM_P2P_AND_CI_2026-10-01.md`
follow-up) with exactly one command per rung, the preview URL each rung yields,
and what a submitter must not have to know (peer ids, ports, nginx layout). Link
the G1/G3/G4/G5 entrypoints rather than describing them twice.

**Verify.** A person who has not read this task follows the doc from a clean
clone to a green browser check without asking a question. Any step that needs a
root-only file is named as such.

## G8 — Commit, test, merge

**Action.** With G1–G7 green at a known SHA, run the full suite, merge to `main`,
and land through the deployment path (`deploy.sh` for the pastebin,
`make p2p-deploy` for the relay/node). Re-run G6 from `main` afterwards — the
merged tree is what users get.

**Verify.** `main` at that SHA: `scripts/p2p-smoke.sh` green, `scripts/p2p-conformance.sh`
green, gui2proof `result.json` all `ok:true`, both units active+enabled with a
flat `NRestarts`, and the pastebin and p2p routes both 200 through nginx.

---

## Rules for whoever picks this up

- **A rung passes only when the browser did the thing.** A curl proving the relay
  works says nothing about `web/p2p.html`, and that gap is the whole task.
- **Do not skip G0 to save time.** Every later gate's evidence is a SHA; without
  it, "green on localhost" and "green in chroot" may be different code.
- **CID equality is the end-to-end assertion**, not "the file arrived". Compare
  against the kubo contract, not against what our own browser computed twice.
- **`502` from `/kant-relay` on a plain GET is success** (upstream refusing a
  non-websocket handshake), not a failure. `404` means the route is missing.
- **Do not fix the node's loopback advertisement by hand-editing config** — it is
  derived from the relay's observed address, so it needs a code change. File it
  rather than papering over it in the doc.
- Nothing here needs a credential. If a rung turns out to, stop and file it.

## Provenance

Written 2026-11-12 from this session's deployed state (relay/node units, nginx
route at `/kant-relay`, `make p2p-deploy`, 36 582 blocks, CLI post/lines over the
public wss address), `kant-p2p/README.md`, `scripts/p2p-smoke.sh`,
`scripts/p2p-browser-check.mjs`, `scripts/p2p-deploy-check.mjs`,
`scripts/kant-file-e2e.mjs`, `web/p2p.html`, `docs/WASM_P2P_AND_CI_2026-10-01.md`
§5–6, `deploy.sh`'s chroot step, and `.github/workflows/{pages,nix-build,kant-cli}.yml`.
The two negative checks are reproducible as of writing: no browser transport test
targets the Rust relay, and the Playwright path those scripts import does not
exist on this host.
