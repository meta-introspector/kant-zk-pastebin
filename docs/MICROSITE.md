# Kant public microsites — stage 1

A public microsite is one standalone page for one piece of content. It carries:

- the **content** itself (public plaintext),
- its **IPFS provenance** (the encrypted block CID and public IPFS URL),
- a **Rust WASM check** that recomputes the plaintext CID in the visitor's browser,
- a **small chat client** joined to the content's room over the Kant relay,
- a copyable **room invite link** (which contains the room key).

The existing `/channel/<room>` page is the pastebin's logged-in/room-member
view. A microsite is the opposite shape: a static, cacheable public page that
can live on GitHub Pages, a Cloudflare Worker asset tree, or the small Rust
server in this repo, while the chat still runs against the shared relay.

This is stage 1: one generated bundle per spec, one example (`microsites/test.json`),
and no new protocol. Everything reuses the relay, invite codec, and Rust WASM
core that are already in the repository.

## Pieces

| Piece | Where | Role |
|---|---|---|
| Webpage + chat client | `web/microsite.html` | Public content page, invite copy button, minimal relay chat UI |
| Bundle generator | `scripts/build-microsite.mjs` | Injects config, derives the invite, checks the content CID, copies the JS/WASM closure |
| Site spec | `microsites/*.json` | Public metadata, content, relay, room secret/peer, IPFS CID |
| Rust systemd server | `microsite-server/` | Std-only HTTP server for generated bundles; `/health`, `/`, `/<slug>/` |
| Systemd unit | `microsite-server/kant-microsite.service` | Runs the Rust server on `127.0.0.1:8097` |
| nginx snippet | `microsite-server/nginx.kant-microsite.conf` | Proxies `/microsite/` to the Rust server; redirects the test room channel URL to the public page |
| Pastebin drop-in | `microsite-server/kant-pastebin-microsite.conf` | Gives `kant-pastebin.service` the microsite output/spec paths, Node binary, builder script and relay |
| Cloudflare light server | `server/worker.js` + `server/wrangler.toml` | Existing Worker: relay Durable Object and static `web/` assets |
| Public client WASM | `web/pastebin_wasm_bg.wasm` + `web/pastebin_wasm.js` | Rust core loaded by `kant-ipfs.mjs`; the page verifies the content CID with it |
| Chat relay invite | `web/kant-net.mjs` (`kzinvite`) | `relay`, 32-byte room secret, peer; the room is derived from the secret |
| GitHub Pages | `.github/workflows/pages.yml` | Builds `dist/microsite` next to `dist/` and uploads the whole site |

The chat client is `kant-net.mjs`'s `KantNode` with polling only: no new
transport, no WebRTC requirement. Every line is still checked against its own
`kzchat` witness before it is displayed. The page does not write plaintext to
the relay; chat messages are the only thing posted, as ordinary signed room
lines.

## Generate a microsite

```bash
node scripts/build-microsite.mjs --all --out dist/microsite
# or one spec
node scripts/build-microsite.mjs --spec microsites/test.json --out dist/microsite
```

A spec looks like `microsites/test.json`:

```json
{
  "slug": "test",
  "title": "test",
  "content": "test",
  "room": "2925526a13fd8c3e2bde6eb4f410bf11e0285bcbab01ec1404241ea98242e647",
  "secret": "942991d2b2377e233a038c3ffb448d544ae1503e559bdfb2d3e2c59d89fc51ec",
  "peer": "agent-2cd817e2",
  "relay": "https://kant-zk-relay-wasm.jmikedupont2.workers.dev",
  "cipherCid": "bafkreibuoouckmpwteb4g3wpdmegnsjqxk6a3snm2fsyowvllnufwptbli",
  "ipfsBase": "https://solana.solfunmeme.com/pastebin/ipfs",
  "sourcePaste": "https://solana.solfunmeme.com/pastebin/paste/20260626_180409_test_e7q3iidccmpv",
  "fullClient": "https://solana.solfunmeme.com/pastebin/"
}
```

The builder:

1. derives `room = witness(secret)` and refuses a spec whose declared `room`
   does not match;
2. rebuilds the `kzinvite` code around the configured `relay` so a dead relay
   in an old invite does not strand visitors (the room is unchanged because it
   depends only on the secret);
3. computes the plaintext CID with `web/kant-ipfs.mjs` (the Rust WASM core
   when available) and refuses a mismatched `contentCid`;
4. writes `index.html` with the config embedded in a JSON script block;
5. copies the page's whole import closure plus `pastebin_wasm.js`,
   `pastebin_wasm_bg.wasm`, and `kant-logo.svg`, emitting the source `.mjs`
   modules as `.js` so simple static hosts serve them with a JavaScript MIME
   type;
6. writes a public `manifest.json` with no secret beyond the room invite.

The generated directory is self-contained. Serving `dist/microsite/test/` at
any origin gives `https://<origin>/test/`; opening it auto-joins the room and
renders the page.

## Publish from the pastebin

Every paste page now has a **Publish public microsite** button next to the
room-share controls (optional slug field; leave it blank to derive a slug from
the paste title). It calls:

```
POST /api/microsite/publish
{"paste_id": "20260626_180409_test_e7q3iidccmpv", "slug": "optional"}
```

The endpoint:

1. resolves the paste and scrubs secret-shaped tokens;
2. runs the existing PII/secret privacy scan and refuses with `422` if anything
   remains (nothing is sealed or built in that case);
3. creates a new room from the paste title/tags (or uses `room` when supplied);
4. seals the post with the room key and pins the ciphertext on IPFS via the
   existing room disposal path;
5. writes a private spec to `KANT_MICROSITE_SPEC_DIR/<slug>.json`;
6. runs `KANT_MICROSITE_NODE KANT_MICROSITE_SCRIPT --spec ... --out
   KANT_MICROSITE_DIR`;
7. returns `microsite_url`, `invite_link`, `room`, `room_post` and
   `cipher_cid`. Re-publishing the same paste with the same slug returns the
   existing page instead of creating another room.

The pastebin service needs these environment variables (a systemd drop-in is
fine):

```
KANT_MICROSITE_DIR=/var/lib/kant-microsite
KANT_MICROSITE_SPEC_DIR=/mnt/data3/pastebin-spool-v2/.microsites
KANT_MICROSITE_NODE=/nix/store/.../bin/node
KANT_MICROSITE_SCRIPT=/mnt/data3/projects_real/pastebin/scripts/build-microsite.mjs
KANT_MICROSITE_RELAY=https://kant-zk-relay-wasm.jmikedupont2.workers.dev
```

`microsite-server/kant-pastebin-microsite.conf` is the drop-in with these
values. `KANT_MICROSITE_RELAY` is optional; without it new rooms use the
working Worker relay rather than the room-zos default, which is behind a
Cloudflare challenge. Re-invite links for an existing room are rewritten to
the chosen relay without changing the room.

The service user must be able to write `KANT_MICROSITE_DIR` and read the
repository's `scripts/` and `web/` trees. The generated bundle is immediately
served by `kant-microsite.service` through nginx at `/microsite/<slug>/`.

## Serve locally with the Rust server

```bash
cd microsite-server
cargo build --release --offline
./target/release/kant-microsite --dir ../dist/microsite --bind 127.0.0.1:8097
```

Routes:

- `GET /health` — `{ "ok": true, "service": "kant-microsite", "pages": ["test"] }`
- `GET /` — index of built microsites
- `GET /test/` — the generated page
- `GET /microsite/test/` — the same tree behind an edge prefix
- `GET /test/manifest.json` — the public manifest

Install as a systemd service:

```bash
cargo build --release --offline
sudo install -m 0755 target/release/kant-microsite /usr/local/bin/kant-microsite
sudo install -m 0644 kant-microsite.service /etc/systemd/system/kant-microsite.service
sudo mkdir -p /var/lib/kant-microsite
sudo cp -r ../dist/microsite/. /var/lib/kant-microsite/
sudo systemctl daemon-reload
sudo systemctl enable --now kant-microsite.service
```

The unit serves `/var/lib/kant-microsite` on loopback `127.0.0.1:8097`, so
rebuilds only need copying the generated files there (or point
`KANT_MICROSITE_DIR` at another directory). Put nginx (or another TLS front)
in front of it:

```bash
sudo install -m 0644 microsite-server/nginx.kant-microsite.conf \
  /etc/nginx-sm-merged/kant-microsite.conf
# add inside the solana.solfunmeme.com server block:
#   include /etc/nginx-sm-merged/kant-microsite.conf;
sudo nginx -t -c /etc/nginx-sm-merged/nginx.conf
sudo kill -HUP <nginx-master-pid>
```

The snippet proxies `/microsite/` to `127.0.0.1:8097/` and redirects the test
room's `/pastebin/channel/<room>` URL to `/microsite/test/`. The unit binds
loopback only.

## Deploy to GitHub Pages

`.github/workflows/pages.yml` runs the same generator into `dist/microsite`
before uploading the Pages artifact. On a push to `main`/`master` the page is
published at:

```
https://meta-introspector.github.io/kant-zk-pastebin/microsite/test/
```

(Adjust for the repository's Pages base path.) The page uses absolute URLs for
the relay and IPFS, so it works from the Pages origin without CORS setup on
those links; chat uses the relay's existing `access-control-allow-origin: *`.

## Deploy with the Cloudflare Worker

`deploy-cloudflare-worker.sh` builds the microsites into the Worker's copied
`web/` tree as `web/microsite/` before `wrangler deploy`. The Worker already
serves its assets and the Durable Object relay from one origin, so the
microsite is available at:

```
https://kant-zk-relay-wasm.<account>.workers.dev/microsite/test/
```

and continues to talk to the same Worker relay. The relay is the existing
light server; no second Worker is introduced in stage 1.

## IPFS

The encrypted room post is already published on the pastebin IPFS block
endpoint. The microsite links to it and shows its CID; it does not re-upload
or decrypt it. The plaintext is embedded as public content and its CID is
recomputed in the browser by the Rust WASM core. If a later stage wants to
decrypt on the client, the room key derivation and ciphertext layout are in
`src/room_control.rs` (`KZR1 || nonce || AEAD`, key =
`SHA-256("kant-room-ipfs-key-v1\0" || secret)`).

## Deployed stage-1 instance

The `test` microsite is live at:

```
https://solana.solfunmeme.com/microsite/test/
```

It is served by the Rust systemd service (`kant-microsite.service`,
`/var/lib/kant-microsite/test/`, loopback `127.0.0.1:8097`) through nginx at
`/microsite/`. The old channel URL
(`/pastebin/channel/2925526a13fd…`) now 302-redirects to the microsite. The
generated invite points at the Cloudflare relay
`https://kant-zk-relay-wasm.jmikedupont2.workers.dev`; the room is the
`2925526a13fd…` room from `microsites/test.json`.

## Security notes

- The room invite (and therefore the room key) is in the public page and in
  the copyable invite link. This is intentional for a public microsite: anyone
  with the page can join and chat. Do not use this for private rooms without
  a separate invite-only flow.
- The page embeds the content verbatim; treat every spec as public data.
- The builder validates `slug`, URLs, and the secret length, escapes `<`/`>`/`&`
  inside the embedded JSON config, and the page sets text via `textContent`.
- The Rust server rejects dot-dot components, backslashes, NUL bytes, and any
  canonical path outside its root; it binds loopback by default.

## Optional post-publish capabilities

The spool file for this work listed optional capabilities. Current status:

| Optional capability | Status |
|---|---|
| Encrypt the post | Yes — the room post is ChaCha20-Poly1305 sealed; plaintext stays in the public microsite by design |
| Redact PII/tokens for separate channels | Tokens are scrubbed; PII/secret-shaped text blocks publication with the scan report (no PII masking yet) |
| Publish to Cloudflare | The relay is the existing Worker; Worker-hosted microsite assets are wired in `deploy-cloudflare-worker.sh` but not yet deployed from this branch |
| Serve via public IPFS | Ciphertext is pinned on the pastebin's IPFS store and linked at `/pastebin/ipfs/<cid>` |
| Share in p2p chat | Yes — the microsite chat client joins the room over the relay |
| Share keys in chat securely | Room keys travel inside the `kzinvite` code; the public microsite intentionally exposes its public room invite |
| Create public invite links | Yes — the generated page includes the copyable invite link |
| Limit links by usage count or date | Not implemented; current pages are open public pages |
| Enrich with git/chats/tasks/Nora packages | Existing paste tiles and room package tagging remain on the pastebin; the microsite page does not render them yet |
| Attach enrichments to the post | Room packages can be sealed and tagged; the microsite has no attachments section yet |
| Use the web tiles server | Existing `/web-tiles` and tile mounts are unchanged; not embedded in the microsite yet |

## Stage 2 candidates

- Client-side decryption of the IPFS ciphertext using the invite secret.
- Per-microsite theme / multiple content blocks / attachments.
- Optional invite rotation and chat moderation tools.
- Expiring or usage-limited public invite links.
- Embed git/chat/task/package enrichments and web tiles on the microsite.
