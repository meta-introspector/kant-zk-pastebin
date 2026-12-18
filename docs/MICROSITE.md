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

Optional spec fields:

- `inviteMaxUses` — non-negative integer. The public page is served at most this
  many times (`GET` only; `HEAD` does not count). `0` or absent means no limit.
- `inviteExpires` — ISO date/time (stored as `inviteExpiresUnix`). After it,
  the microsite page returns `410 Gone` and the chat button is disabled.
- `attachments` — `[{ "label": "...", "url": "https://..." }]` enrichment
  links shown on the page and listed in the manifest.
- `tilesBase` — URL of a web tiles server, linked from the page.

Invite use counts live in `<root>/.invite-uses/<slug>.count` next to the built
bundles; the Rust server reads `inviteMaxUses` / `inviteExpiresUnix` from the
bundle's `manifest.json`.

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

## Publish a microsite from a paste

`scripts/publish-microsite.mjs` turns a paste (or inline text) into a spec:

```bash
node scripts/publish-microsite.mjs \
  --slug demo --title "Demo" --paste 20261218_151546_... \
  --room __new__ --encrypt \
  --invite-max-uses 5 --invite-expires 2026-12-31T00:00:00Z \
  --ipfs-base https://solana.solfunmeme.com/ipfs \
  --cf-base https://ipfs-public.jmikedupont2.workers.dev/ipfs \
  --attach 'git=https://github.com/org/repo' \
  --out microsites/demo.json --build
```

Steps:

1. reads content from `--paste <id|url>` (`GET {api}/raw/<id>`), `--content`, or
   `--content-file`;
2. with `--encrypt`, calls `POST {api}/api/rooms/{room|__new__}/publish`
   (redaction, privacy scan, sealing into `KZR1` on IPFS); `--room __new__`
   creates a new room, and the seal response gives `roomPost` and `cipherCid`;
3. gets the public invite/decode link from `POST {api}/api/rooms/{room}/link`
   (or takes `--invite`), which carries the room secret and peer;
4. when there is a ciphertext CID, fetches it from the public IPFS gateway
   (`--ipfs-base`, default `https://solana.solfunmeme.com/ipfs`) and from the
   Cloudflare worker (`--cf-base`) and checks the bytes and SHA-256 against the
   seal response before writing the spec;
5. writes the spec (`--out`, default `microsites/<slug>.json`) with
   `room`, `secret`, `peer`, `relay`, `roomPost`, `cipherCid`, limits,
   attachments and links; with `--build`, runs `build-microsite.mjs`.

The room secret and invite link are only written to the spec file, never
printed. `--dry-run` prints the spec and writes nothing.

## ZOS CLI plugin (every step)

`~/zos-server/plugins/microsite` is a ZOS `ffi` plugin with one operation per
step of this system. It never shells out: HTTP goes through `ureq`, SHA-256
through `sha2`, and `build` is a pure Rust port of
`scripts/build-microsite.mjs` (content CID, room witness, kzinvite invite,
config injection, import closure, manifest).

```
zos invoke microsite publish    paste or content -> room seal -> invite -> public IPFS check -> spec + bundle
zos invoke microsite build      spec -> bundle
zos invoke microsite verify     content CID, room, relay, public copy, manifest, page
zos invoke microsite rebuild    room + post (kzr_...) -> spec + bundle, no local spec
zos invoke microsite bootstrap  rebuilt spec -> next version (<slug>-vN) spec + bundle
```

Example end to end (live, 2026-12-18):

```bash
# 1. publish the system content as a paste, then seal and build
zos paste post --title "microsite system v1" --file /tmp/ms-content.txt
zos invoke microsite publish '{"slug":"microsite-system","paste":"<id>","room":"__new__","encrypt":true,"inviteMaxUses":20,"inviteExpires":"2030-01-01T00:00:00Z","out":"microsites/microsite-system.json","outDir":"dist/microsite","build":true}'
# 2. serve it
./microsite-server/target/release/kant-microsite --dir dist/microsite --bind 127.0.0.1:18097
# 3. rebuild from the published room post alone
zos invoke microsite rebuild '{"room":"<room>","post":"kzr_<room12>_000012","slug":"microsite-system-rebuilt","out":"microsites/microsite-system-rebuilt.json","outDir":"/tmp/ms-rebuild-dist"}'
# 4. bootstrap the next version from the rebuilt spec
zos invoke microsite bootstrap '{"spec":"microsites/microsite-system-rebuilt.json","slug":"microsite-system-v2","out":"microsites/microsite-system-v2.json","outDir":"dist/microsite"}'
```

Measured on 2026-12-18 against `http://127.0.0.1:8090`:

- posted content paste `20261218_190847_microsite_system_v1_hii7rdtyo5uw`
  (paste CID `bafkreihii7rdtyo5uwjxaepdqqm7gdyjj5upitorkwo7grzf4qxrkdszka`; the
  pastebin trims the trailing newline, so `/raw` gives the 728 bytes whose
  content CID is `bafkreihspmtzgdvlpypws7m5zpwrbliolrcrag25k2bfjx7bx52oi5zwi4`);
- `publish`: room `c3594cc2864e3bec6b40e31342538807eac279b70082be06cabb53ad1f09ce49`,
  post `kzr_c3594cc2864e_000012`, ciphertext
  `bafkreidzg45kaedaovon6fvqmrfy33obsdu2ygcswszscpyyhua7bxrwge` (760 bytes,
  sha256 `79373aa01060755cdf16b0644b8dedc190e9ac1852b4b3213f183d01f0de3631`),
  public IPFS copy 200 and matching, bundle `dist/microsite/microsite-system/`;
- Rust server: `/microsite-system/` 200, manifest 200; `verify` all checks ok;
- `rebuild` from `kzr_c3594cc2864e_000012` into `/tmp/ms-rebuild-dist`: same
  content CID and ciphertext, bundle verified ok;
- `bootstrap` from the rebuilt spec: `microsite-system-v2` (version 2,
  previous `microsite-system-rebuilt`), bundle verified ok, served 200.

Plugin builder vs JS builder on the same spec: manifest and page config are
equal (only JSON key order differs; the Rust builder sorts keys). `version` and
`previous` are optional spec fields carried into the config and manifest by
both builders.

## Tests

```bash
cd microsite-server && cargo test --offline
node scripts/microsite-test.mjs
```

`cargo test` covers manifest numbers, expiry and the use counter.
`scripts/microsite-test.mjs` checks the builder's limits/attachments output and
runs the publish script against an in-process stub pastebin, public IPFS and
Cloudflare worker.

To see the limits on the Rust server, build a bundle with `inviteMaxUses: 2`,
start `kant-microsite --dir dist --bind 127.0.0.1:8097`, and request the page
three times: `200`, `200`, `410`. An expired bundle returns `410` at once.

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
in front of it, or serve the same generated directory straight from the
static site root. The unit binds loopback only.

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

## Stage 2 candidates

- Client-side decryption of the IPFS ciphertext using the invite secret.
- Per-microsite theme / multiple content blocks.
- A publish button in the main Kant client that calls `publish-microsite.mjs`.
- Invite rotation: separate public-page limits from the chat invite key.
