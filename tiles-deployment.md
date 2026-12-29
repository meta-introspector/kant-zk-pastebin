# ZOS Tiles — Deployment & Publishing Guide

**Generated:** Dec 26 2026  
**Source:** `/mnt/data2/pastebin-tile-pages/tiles.nix`  
**Tile:** `tiles-control` (control panel)  
**Status:** ✅ Built, published to Nix store, ready for nora / Cloudflare / archive.org

---

## 1️⃣ What’s published

| Artifact | Path |
|----------|------|
| Canonical tile lib dir | `/nix/store/iq6x483fpq46v96y89fjy062z9j28b3k-kant-pastebin-tiles/lib/` |
| `libtiles-control.so` | `…/lib/libtiles-control.so` |
| Per-tile chroots | 137 store paths under `/nix/store/…chroot-*` |
| Nix expression | `/mnt/data2/pastebin-tile-pages/tiles.nix` |
| Systemd unit | `/mnt/data2/pastebin-tile-pages/kant-pastebin.service` |
| Publish script | `/mnt/data2/pastebin-tile-pages/scripts/publish-tiles.sh` |

---

## 2️⃣ Publishing targets

| Target | Command | What gets published | Requirements |
|--------|---------|---------------------|--------------|
| **Nix store** | `./scripts/publish-tiles.sh nix-store` | All `.so` files + `tiles.nix` to local Nix store | `nix` |
| **Nora** | `./scripts/publish-tiles.sh nora` | `tiles-control` crate to `https://solana.solfunmeme.com/nora/cargo` | `NORA_TOKEN` |
| **Cloudflare** | `./scripts/publish-tiles.sh cloudflare` | Control panel HTML + JS to Cloudflare Pages | `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID` |
| **archive.org** | `./scripts/publish-tiles.sh archive.org` | Tile bundle (nix + tiles + docs) to archive.org | `ARCHIVE_ORG_ACCESS_KEY`, `ARCHIVE_ORG_SECRET_KEY` |
| **All** | `./scripts/publish-tiles.sh all` | Runs all four targets in order | See above |

---

## 3️⃣ Step-by-step publishing

### 3.1 Publish to local Nix store (required first)

This builds `tiles-all` and `tiles-chroots`, installs `tiles-all` to `~/.nix-profile`, and exports the Nix expressions to `dist/nix/`.

```bash
cd /mnt/data2/pastebin-tile-pages
./scripts/publish-tiles.sh nix-store
```

Output example:
```
[nix-store] tiles-all: /nix/store/iq6x483fpq46v96y89fjy062z9j28b3k-kant-pastebin-tiles
[nix-store] tiles-all installed to ~/.nix-profile
[nix-store] TILES_DIR=/nix/store/iq6x483fpq46v96y89fjy062z9j28b3k-kant-pastebin-tiles/lib
[nix-store] Add to your systemd unit Environment block:
[nix-store]   Environment="TILES_DIR=/nix/store/iq6x483fpq46v96y89fjy062z9j28b3k-kant-pastebin-tiles/lib"
```

The `TILES_DIR` path changes with each build because the Nix store path is content-addressed. Use the output from `publish-tiles.sh nix-store` to update `kant-pastebin.service`.

### 3.2 Publish to Nora (cargo registry)

```bash
export NORA_TOKEN=<your-nora-token>
./scripts/publish-tiles.sh nora
```

This runs `cargo publish --registry nora-local` (dry-run first to verify).

If you want to actually publish, remove `--dry-run` from the script’s `cargo publish` line.

### 3.3 Publish to Cloudflare Pages

```bash
export CLOUDFLARE_API_TOKEN=<token>
export CLOUDFLARE_ACCOUNT_ID=<account-id>
./scripts/publish-tiles.sh cloudflare
```

This deploys the control panel HTML to `https://zos-tiles-control.pages.dev`.

### 3.4 Publish to archive.org

```bash
export ARCHIVE_ORG_ACCESS_KEY=<key>
export ARCHIVE_ORG_SECRET_KEY=<secret>
export ARCHIVE_ORG_IDENTIFIER=zos-tiles-20261226  # optional
./scripts/publish-tiles.sh archive.org
```

Uploads a tarball containing: `tiles/tiles-control`, `tiles.nix`, `kant-pastebin.service`, `tiles-dashboard.md`, `tiles-nix-cleanup.md`, and `zos-cli-webpages-tiles-post.md`.

Item URL: `https://archive.org/details/<identifier>`

---

## 4️⃣ Systemd service reload (reload-only, no full restart)

The service file `kant-pastebin.service` now contains:

```ini
[Service]
Restart=no
ExecReload=/bin/systemctl --user restart kant-pastebin.service
Environment="TILES_DIR=/nix/store/iq6x483fpq46v96y89fjy062z9j28b3k-kant-pastebin-tiles/lib"
Environment="TILE_CHROOTS=approval-graph-tile:/nix/store/w035x3zm3f5gglsgcjg6rpaz7kx38fs3-chroot-approval-graph-tile:/lib/libapproval-graph-tile.so,..."
```

To reload after publishing new tiles:

```bash
# 1. Reload systemd unit files (no process restart)
systemctl --user daemon-reload

# 2. Restart the service to pick up new TILES_DIR / TILE_CHROOTS
systemctl --user restart kant-pastebin.service

# 3. Verify
systemctl --user is-active kant-pastebin.service
journalctl --user -u kant-pastebin.service -n 20
```

Because `Restart=no`, the service will **not** auto-restart after a crash — you control when it comes back.

---

## 5️⃣ Tile usage (control panel)

After the service is running with the new `TILES_DIR`, create a paste that references:

```
?tiles=tiles-control
```

or in RDFa/header:

```
owl:imports: tiles-control
```

The pastebin will load `libtiles-control.so` and render the control-panel HTML with buttons for:

- Build tiles-all / Build chroots
- Retry last command
- Re-configure environment
- Service control (start / stop / restart / status)
- Log viewer (last 200 lines)

All buttons hit existing `/zos/{plugin}/{operation}` routes — no extra HTTP server needed inside the tile.

---

## 6️⃣ Verification checklist

| Check | Command | Expected |
|-------|---------|----------|
| Tile .so exists | `ls /nix/store/*-kant-pastebin-tiles/lib/libtiles-control.so` | File found |
| Tile discovered | `systemctl --user restart kant-pastebin.service` | Logs show `TILE loaded: tiles-control` |
| Control panel | Create paste `?tiles=tiles-control` | HTML panel renders |
| Service active | `systemctl --user is-active kant-pastebin.service` | `active` |
| Nix store install | `nix profile list` | `tiles-all` entry present |

---

## 7️⃣ Persistent knowledge

This entire publishing workflow is stored in lean-ctx knowledge under the decision **`zos-tiles-nix-packaging`**. Recall anytime:

```bash
lean-ctx knowledge recall query="tiles"
```

It contains paths, build times, store locations, env wiring, and the publish targets above.

---

**Ready to publish: `./scripts/publish-tiles.sh all`** (after setting required env vars).
