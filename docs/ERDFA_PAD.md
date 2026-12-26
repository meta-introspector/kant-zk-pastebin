# eRDFa Pad, gallery carriers, and local ERDFa NFT minting

The pastebin now embeds the eRDFa Pad (the Sneakernet encoder/decoder and
stego carrier page) and wires the gallery into it. A reader can open a gallery
image in the pad, keep it as the carrier, and mint the result into an ERDFa NFT
enrichment with local IPFS CIDs.

This is a local **ERDFa NFT enrichment**, not an on-chain Solana token. The
repository has no Solana mint program or transaction signer; the mint action
creates the self-contained artwork page, metadata record, witness, gallery
entry, and IPFS blocks described below.

## What was brought in

The source page is the eRDFa Pad from
`/mnt/data1/time-2026/03-march/16/erdfa-clean/wasm/index.html`
(`eRDFa Pad — Sneakernet Encoder/Decoder`). The pastebin embeds it and its WASM
assets in the binary; there is no runtime dependency on the original directory.

| File | Role |
|---|---|
| `web/erdfa_pad.html` | Pad UI, carrier loader, mint form, `basePath` handling |
| `web/erdfa_wasm.js` | WASM bindings for the eRDFa/stego encoder-decoder |
| `web/erdfa_wasm_bg.wasm` | WASM binary |
| `src/erdfa_pad.rs` | `include_str!`/`include_bytes!` and HTTP handlers |

Routes added in `src/main.rs`:

| Route | Handler | Result |
|---|---|---|
| `GET /pad` and `GET /pad/` | `erdfa_pad::pad_page` | Embedded pad HTML, `no-cache` |
| `GET /pad/pkg/erdfa_wasm.js` | `erdfa_pad::pad_asset` | JavaScript bindings |
| `GET /pad/pkg/erdfa_wasm_bg.wasm` | `erdfa_pad::pad_asset` | `application/wasm` binary |
| `POST /gallery/mint` | `handlers::gallery_mint` | Multipart mint endpoint |

The page detects whether it is mounted under `/pastebin` and imports
`${basePath}/pad/pkg/erdfa_wasm.js`, so the same binary works at local `/pad/`
and at public `/pastebin/pad/`. Upload and mint calls use the same `basePath`.
The old placekitten placeholder is replaced by an inline SVG placeholder, so
the page does not reach a third-party host just to render.

## Opening a gallery image as the carrier

`src/gallery_cards.rs` renders both the gallery page and the `gallery` cdylib,
so `/gallery`, `@gallery`, `/tile/gallery`, and `/plugin/gallery/{id}` share one
card renderer.

- NFT enrichment thumbnails link to `{basePath}/pad/?carrier={basePath}/gallery/img/{qid}`.
- Spool media image links go to `{basePath}/pad/?carrier={basePath}/file/{stem}` instead of the paste view.
- The normal paste/data link remains alongside the image, so the metadata and
  print selection still work.

When `/pad/` sees `?carrier=...`, it fetches the image, draws it into
`#stego-canvas`, sets the preview, reports `✅ Loaded from URL`, and attempts a
decode so an existing hidden payload is shown immediately. The mint form uses
that same preview as its carrier.

`GET /gallery/img/{qid}` reads `NFT_DIR/{qid}/source.jpg` first and then
`source.png`, returning `image/jpeg` or `image/png` by magic bytes. It refuses
ids containing `/`, `\`, or `..`.

## Minting

The pad has an `eRDFa` mint section:

- `nft-title` — title, defaulting to a timestamped `eRDFa Stego ...` name
- `nft-creator` — creator or collection
- `nft-desc` — description
- `🪙 Mint NFT` — calls `doMintNft()`

`doMintNft()` runs the pad's existing stego encoder into the carrier canvas,
converts the canvas to a PNG blob, and posts multipart fields `file`, `title`,
`description`, `creator`, and `source_cid` to `${basePath}/gallery/mint`. If
the text input is empty, it encodes the title and description as the payload.

`gallery_mint` requires `multipart/form-data` and validates that the image bytes
start with PNG or JPEG magic; other content gets HTTP 400. It writes a new
directory under `NFT_DIR`:

```
NFT_DIR/mint_<UTC timestamp>_<sha256 prefix>/
  source.png | source.jpg   # the stego carrier image
  index.html                # self-contained schema:VisualArtwork RDFa card
  metadata.rdfa             # key=value record, witness, and IPFS CIDs
```

Metadata fields written by the mint handler:

- `name`, `description`, `creator`, `created`
- `source_cid` (supplied by the pad)
- `image_sha256` (SHA-256 of the carrier bytes)
- `witness` (SHA-256 over the metadata lines before `witness=` is appended)
- `ipfs_html_cid`, `ipfs_nft_cid`, `ipfs_image_cid` when the local IPFS add succeeds

The response JSON contains `id`, `title`, `witness`, `ipfs_html_cid`,
`ipfs_nft_cid`, `url` (the `/ipfs/<html_cid>` page when available), and
`gallery_url`. The gallery reads `metadata.rdfa` on the next render and shows
the new card; its thumbnail opens the pad again with the minted image as the
carrier. The minted image therefore round-trips: the pad decodes the same
payload that was encoded before minting.

The IPFS writes use the pastebin's existing `ipfs::ipfs_add` /
`ipfs_add_bytes` path (`IPFS_PATH`, locally `/mnt/data3/kant/ipfs`), and the
page's image is embedded as a data URI so the HTML remains self-contained even
when fetched from IPFS.

## Build and deployment wiring

The feature must be in the source tree that the build reads; the HTML/WASM
assets are compile-time `include_str!`/`include_bytes!`, so changing them
requires rebuilding `kant-pastebin`.

### flake.nix

`flake.nix` exposes the gallery cdylib as `packages.<system>.gallery-tile`.
A small `gallery-tile-src` staging derivation copies `tiles/gallery-tile/`
and `src/gallery_cards.rs` into one crate root and rewrites the tile's
`#[path = "../../../src/gallery_cards.rs"]` import to the shared file, so the
stacked gallery cards still come from the one source file. The package installs
`libgallery.so` under `$out/lib`, matching the flat `TILES_DIR` scanner
(`lib*.so` registers as `gallery`).

New source files must be known to git for a Nix flake build (`git add` is
enough; a commit is not required for a local working-tree build).

### pipelight.toml

The pastebin `pipelight.toml` has an `erdfa-pad` pipeline that builds both
flake packages and verifies the embedded routes and assets against the local
service. The existing `build-pastebin` pipeline builds `kant-pastebin` and
`gallery-tile` together.

```bash
cd /home/mdupont/projects/pastebin
pipelight run erdfa-pad --attach
```

### system-manager

The production declaration in `system-manager/modules/kant.nix` keeps the
pastebin service's `ExecStart` on the nix-built `kant-pastebin` package and
includes `${pastebin-src.packages.<system>.gallery-tile}/lib` in `TILES_DIR`.
The pastebin-repo `pastebin-system.nix` mirrors the same package/TILES_DIR
wiring for standalone profiles. Existing `/etc/systemd/system/kant-pastebin.service.d`
drop-ins still override production's ExecStart and TILES_DIR on this host; a
system-manager switch removes the need for those manual overrides on a fresh
host.

The system-manager `pastebin-src` input must point at a tree that contains the
new pad files and the `gallery-tile` package. A ref input only sees committed
contents; either pin the feature commit/ref or build from the local flake path
until the change is committed.

### chroot

The chrooted pastebin instances (`kant-pastebin-beta`, `kant-pastebin-staging`,
`kant-pastebin-buffy`) run `/bin/kant-pastebin` inside roots under
`/mnt/data3/kant/pastebin-<name>-root`. A chroot update installs the new
`kant-pastebin` binary in `<root>/bin/kant-pastebin` and restarts the unit; the
binary must carry the interpreter `/lib64/ld-linux-x86-64.so.2` and the root's
`/lib/x86_64-linux-gnu` libraries rather than the host Nix interpreter. The
pad and its WASM assets travel inside the binary, so no extra asset copy is
needed in the root. For the gallery plugin, each chroot root now carries
`/tiles/libgallery.so` and `/tiles/mounts/gallery.json`, and a systemd drop-in
sets `TILES_DIR=/tiles` to match the updated system-manager chroot module.
The chroot binary is built against the host's GLIBC 2.35-compatible target
(max symbol `GLIBC_2.34`); the Nix-built binary targets Nix glibc 2.42 and
needs remapping if used inside these Ubuntu-2.35 roots.

For the fast/ci chroot tooling, `scripts/p2p-chroot-rung.sh` installs a given
`PASTEBIN_BIN` at `$CHROOT/usr/local/bin/kant-pastebin` and binds the host's
glibc; the same binary therefore exposes `/pad/` from inside that rung.

## Verification (2026-12-20)

Measured on the live host after installing the rebuilt binary and gallery `.so`:

- Flake builds succeeded: `.#kant-pastebin` → `/nix/store/hqr08f5zxncwj1pc3aqzkssjj2mqd17l-kant-pastebin-build-0.2.0`
  and `.#gallery-tile` → `/nix/store/dsk5lil2ffapqnim6w5ml4smcd15gbca-gallery-tile-build-0.2.0`.
  Untracked source needed by the flake (`zos-room-plugin/`, `src/bin/paste-publish.rs`,
  `src/bin/room-control.rs`, and untracked `src/` modules) was `git add`ed so the Nix
  git source includes it.
- `pipelight run erdfa-pad --attach` succeeded (pipeline `erdfa-pad`, `manual` action).
- System-manager profile `.#systemConfigs.all-services` built to
  `/nix/store/5aj7ccsn5hfc2q7ilzqdyx41ppvhpvmg-system-manager`, and its chroot
  services evaluate `TILES_DIR=/tiles`.
- `GET http://127.0.0.1:8090/pad/` → HTTP 200, body contains `Mint eRDFa NFT`.
- `GET /pastebin/pad/` through nginx → HTTP 200, same body.
- `/pad/pkg/erdfa_wasm.js` → `application/javascript`, 42,613 bytes.
- `/pad/pkg/erdfa_wasm_bg.wasm` → `application/wasm`, 309,153 bytes.
- `/gallery?cat=image` cards link to `/pastebin/pad/?carrier=/pastebin/file/...`
  and `/pastebin/pad/?carrier=/pastebin/gallery/img/...`.
- Headless Chromium: clicking a gallery media image opened
  `/pastebin/pad/?carrier=...`, WASM reported `✅ WASM loaded`, and the carrier
  preview and canvas both loaded at 512×512.
- Minting test payload `hello erdfa pad mint verification` created
  `mint_20261220_142735_f9b07972081f` with `source.png`, `index.html`, and
  `metadata.rdfa`, returned an `/ipfs/<cid>` page, and appeared in `/gallery`.
- Opening the minted image in the pad decoded `hello erdfa pad mint verification`
  (`✅ Decoded 33 chars`), proving the stego payload survived the mint.
- The temporary verification NFT was removed after the round-trip check.
- Chroot refresh completed for beta (`:8085`), staging (`:8086`), and buffy (`:8099`):
  each root has the patched `/bin/kant-pastebin` (interpreter
  `/lib64/ld-linux-x86-64.so.2`, runpath `/lib/x86_64-linux-gnu:/usr/lib/x86_64-linux-gnu`),
  `/tiles/libgallery.so`, `/tiles/mounts/gallery.json`, and a `20-tiles-dir.conf`
  drop-in with `TILES_DIR=/tiles`. All three units are active; logs show
  `TILE loaded: gallery from "/tiles/libgallery.so" (ping=1)` and
  `TILE MOUNT gallery (cdylib) from tiles/mounts/gallery.json`.
- Chroot route checks all returned HTTP 200 for `/health`, `/pad/`,
  `/pad/pkg/erdfa_wasm.js`, `/pad/pkg/erdfa_wasm_bg.wasm`, `/gallery`, and
  `/tile/gallery`; `/pad/` body contains `Mint eRDFa NFT` on all three.
- The service restart initially failed with `219/CGROUP` because `/sys/fs/cgroup`
  had been unmounted; remounting cgroup2 (`sudo mount -t cgroup2 none /sys/fs/cgroup`)
  restored all three chroot units. `kant-pastebin` production is active and `/pad/` answers 200.

Limitations: this mint action records a local ERDFa NFT enrichment and IPFS
blocks; it does not submit a Solana transaction. The production host still had
manual ExecStart/TILES_DIR drop-ins at verification time, so a system-manager
switch is the reproducible path for a fresh machine. The feature source is still
uncommitted/staged, so a git-ref system-manager or ci-nixos build needs the
feature commit (or a local source override) before it can see the pad changes.
