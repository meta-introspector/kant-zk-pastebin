# ipfs-public — self-contained loader, relay, and IPFS Worker

This directory is the source for the public Cloudflare Worker at
`https://ipfs-public.jmikedupont2.workers.dev`, which serves:

- `/loader`, `/loader.html`, `/loader.js`, `/loader-sw.js` — the minimal browser
  loader for a private Kant room.
- `/relay/*` — the Kant room relay, implemented as a Durable Object (`Room`)
  on the same Worker.
- `/ipfs/<cid>` and `/api/list` — published IPFS blobs from the Worker assets.
- `/` — the published CID list.

Everything the loader needs is on one origin: the invite URL points at the
Worker's `/loader` and `/relay`, and the blobs are at `/ipfs/<cid>`.

## Layout

| Path | Role |
|---|---|
| `cf/worker.js` | Worker entry: routes to the static assets and relay |
| `cf/relay.js` | Durable Object room relay (same-origin `/relay/`) |
| `cf/store.js` | Relay room state/store helpers |
| `cf/wrangler.toml` | Worker config, assets binding, `ROOMS` DO binding |
| `loader/loader.html` | Loader page (`/loader`) |
| `loader/loader.js` | Crypto, invite/room parsing, UI, adaptive room poll |
| `loader/loader-sw.js` | Service worker that serves the room site under `/v/` |
| `loader/README.md` | Loader design and URL/invite format |
| `loader/test.mjs` | Node crypto/room round-trip test |
| `loader/keepalive.sh` | Posts a room keepalive line |

## Deploy

The live deploy tree is `/mnt/data3/kant/ipfs-public`:

- Source edits go in `/home/mdupont/projects/ipfs-loader/` and are copied to
  `/mnt/data3/kant/ipfs-public/cf/assets/` (and mirrored here under `loader/`).
- Worker/relay edits go in `/mnt/data3/kant/ipfs-public/cf/` (mirrored here
  under `cf/`). Do not commit the generated `assets/files/`, `manifest.json`,
  `public.tsv`, backups, or `.wrangler/`.
- Deploy with `wrangler deploy --config wrangler.toml` using the Cloudflare
  token/account from the SOPS registry
  `/mnt/data3/kant/pastebin-p2p/.sops/registry.sops.yaml`
  (`cloudflare.api_token`, `cloudflare.account_id`). Never print the token.

## Publishing a paste/invite to the Worker

1. Copy the exact bytes to `/mnt/data3/kant/ipfs-public/files/<cid>` and
   `/mnt/data3/kant/ipfs-public/cf/assets/files/<cid>`.
2. Add the CID entry to `/mnt/data3/kant/ipfs-public/cf/assets/manifest.json`
   (`bytes`, `sha256`, `type`) and append a matching row to
   `/mnt/data3/kant/ipfs-public/public.tsv`.
3. Redeploy the Worker and verify `/ipfs/<cid>` returns HTTP 200 with the
   recorded byte count and SHA-256. `/api/list` should include the CID.

The Worker caches the manifest for 15 seconds, so verify after that window.

## Operations record

See `~/DOCS/SOPS/CRQ-2026-12-19-014-ipfs-public-self-contained-relay.md` and
`~/DOCS/SOPS/CRQ-2026-12-19-015-loader-auto-refresh.md`.
