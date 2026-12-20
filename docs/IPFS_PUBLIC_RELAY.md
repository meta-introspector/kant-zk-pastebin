# ipfs-public — single-origin loader, relay and IPFS Worker

**Worker:** <https://ipfs-public.jmikedupont2.workers.dev>
**Source mirror:** `ipfs-public/` in this repo (branch `build-fixes-fw2`)
**Loader source:** `/home/mdupont/projects/ipfs-loader/`
**SOPs:** `~/DOCS/SOPS/CRQ-2026-12-19-014-ipfs-public-self-contained-relay.md`,
`~/DOCS/SOPS/CRQ-2026-12-19-015-loader-auto-refresh.md`

## What it serves

| Route | Meaning |
|---|---|
| `/loader`, `/loader.html` | Minimal loader page; invite travels in the `#fragment` |
| `/loader.js` | Crypto, invite/room parsing, adaptive room poll, UI |
| `/loader-sw.js` | Service worker serving room files under `/v/` |
| `/relay/*` | Same-origin Durable Object relay (`/relay/health`, `/relay/room/<room>`) |
| `/ipfs/<cid>` | Published bytes from Worker assets, checked against `manifest.json` |
| `/api/list`, `/` | Published CID list (`count`, `cids`) |

The loader, chat relay and blob store share one origin so an invite only names
one server. Invites use the `kzinvite` hex envelope:
`https://ipfs-public.jmikedupont2.workers.dev/loader#<hex>`.

## Public invite and paste

- Invite: `https://ipfs-public.jmikedupont2.workers.dev/loader#6b7a...` (the
  full link is in `CRQ-2026-12-19-013` and the loader pastebin post).
- Paste CID: `bafkreifo7doew2iyquwhfjufbuyd4jk57suwjzg6mpz4ktxgkqwrzd7tey`
  (708 B, sha256 `aef8dc4b6918852c72a6850d303e255dfca964e4de63f3c54ee6542d1c8ff326`).

## Adaptive auto-refresh

The new loader polls `{relay}/room/{room}?cursor=N&wait=20` using the pacing
ported from the old chat room's `KantNode.startPolling` (branch
`feat/land-unreleased-relay-work`, now merged here as `4b4410d9`):

- **Busy** (`lines.length > 0`): next poll gap 100–200 ms (`200 ms` base).
- **Idle**: `pollIdleMs` doubles from 4 s to a 5 min cap.
- **Failure**: backoff `min(200 ms × failures, 15 s)` plus jitter.
- **Jitter**: `0.5–1.0 × base`, preventing a herd of idle clients.
- **Wake**: `wakePoll()` clears the timer and polls immediately on chat send,
  tab `visibilitychange` to visible, and browser `online`.

Constants live in `ipfs-public/loader/loader.js`: `POLL_WAIT_S=20`,
`POLL_INTERVAL_MS=200`, `POLL_IDLE_MS=4000`, `POLL_MAX_IDLE_MS=300000`,
`POLL_MAX_BACKOFF_MS=15000`; `pollGapMs({failures, idleMs}, rng)` is the pure
gap helper.

The old implementation on disk is
`/mnt/data3/kant/pastebin-buffy-ann/web/kant-net.mjs` (`startPolling`, wait 25);
its test is `web/poll-pacing-test.mjs` in this repo (5/5 passing).

## Publishing a paste/invite to the Worker

1. Copy exact bytes to both `/mnt/data3/kant/ipfs-public/files/<cid>` and
   `/mnt/data3/kant/ipfs-public/cf/assets/files/<cid>`.
2. Add `<cid>: {bytes, sha256, type}` to
   `/mnt/data3/kant/ipfs-public/cf/assets/manifest.json`.
3. Append a matching row to `/mnt/data3/kant/ipfs-public/public.tsv`.
4. Deploy from `/mnt/data3/kant/ipfs-public/cf` with SOPS creds from
   `/mnt/data3/kant/pastebin-p2p/.sops/registry.sops.yaml`
   (`SOPS_AGE_KEY_FILE=/home/mdupont/.config/sops/age/keys.txt`); never print
   the token. Last deploy Version ID:
   `adf0c663-d896-4450-bd1d-3d5a02588473`.
5. Wait ≥15 s for the manifest cache, then verify `/ipfs/<cid>` HTTP 200,
   bytes/sha256 and `/api/list` membership.

Generated files (`assets/files/`, `manifest.json`, `public.tsv`, `.wrangler/`,
backups) stay in `/mnt/data3/kant/ipfs-public` and are not committed here.

## Rendering with Vesper Studio

The rendering stack is the public `vesper-studio` repository:
<https://github.com/meta-introspector/vesper-studio> (the `hesper` engine / GUI2Proof
site). The supersingular examples are tracked under
<https://github.com/meta-introspector/vesper-studio/tree/main/examples/supersingular>
— 19 files at `main` commit `3d53afc7488bad64ab9de6dc1fed756b86cea03e`
(`31to41.vesper.js`, `visual-proof-v2.vesper.js`, `torus.html`,
`weierstrass.vesper.js`, etc.). The public studio is <https://vesper.cicada71.net/>;
its **Import SVG** button turns an SVG into a playbook `svg { … }` layer, so
`~/DOCS/notebooklm/ipfs-public-relay-flow.svg` can be imported/rendered there.

## Verification

```bash
NODE=/nix/store/b71pp6v8i9v6cjv6d3qnhbsb29p73bcz-nodejs-24.22.3/bin/node
cd /home/mdupont/projects/ipfs-loader
$NODE --check loader.js && $NODE test.mjs
cd /mnt/data3/kant/pastebin-p2p && $NODE web/poll-pacing-test.mjs
curl -sS https://ipfs-public.jmikedupont2.workers.dev/loader.js -o /tmp/live-loader.js
cmp /home/mdupont/projects/ipfs-loader/loader.js /tmp/live-loader.js
curl -sS https://ipfs-public.jmikedupont2.workers.dev/relay/health
```

Measured 2026-12-19: `test.mjs` ok (crypto vector, invite room, 11 chat lines,
chat encode/post); `poll-pacing-test.mjs` 5 passed, 0 failed; live `/loader.js`
42,987 bytes, SHA-256
`953189dac664638440f91e45e8294d3e3c18772691ec9e32867b555a6509bf86`;
`/relay/health` `ok:true durable:true mode:mailbox`.
