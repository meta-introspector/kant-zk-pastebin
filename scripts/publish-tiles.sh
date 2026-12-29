#!/usr/bin/env bash
# publish-tiles.sh — Publish ZOS tiles + Nix packages to all targets
#
# Usage:
#   ./scripts/publish-tiles.sh <target> [options]
#
# Targets:
#   nora        Publish tiles-control crate to the nora cargo registry
#               (https://solana.solfunmeme.com/nora/cargo)
#   cloudflare  Publish control panel + tile JSON to Cloudflare via wrangler
#   archive.org Upload tile artifacts + docs to archive.org
#   nix-store   Publish tile .so files + nix expression to local Nix store
#   all         Run all four targets in order
#
# Environment:
#   NORA_TOKEN        Bearer token for nora publish (required for `nora`)
#   CLOUDFLARE_API_TOKEN / CLOUDFLARE_ACCOUNT_ID / CLOUDFLARE_ZONE_ID
#   ARCHIVE_ORG_IDENTIFIER   archive.org collection/item identifier
#   NIX_STORE_ROOT  Local nix store path (default /nix/store)
#
set -euo pipefail

ROOT="/mnt/data2/pastebin-tile-pages"
TILES_DIR="$ROOT/tiles/tiles-control"
NIX_STORE_ROOT="${NIX_STORE_ROOT:-/nix/store}"
NORA_INDEX="${NORA_INDEX:-https://solana.solfunmeme.com/nora/cargo/index/}"
NORA_DL="${NORA_DL:-https://solana.solfunmeme.com/nora/cargo/api/v1/crates/{crate}/{version}/download}"

log() { printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }

# ---------------------------------------------------------------------------
# 1️⃣ Nora — publish tiles-control crate to the local cargo registry
# ---------------------------------------------------------------------------
publish_nora() {
  log "[nora] Publishing tiles-control crate to nora registry"
  local token="${NORA_TOKEN:-}"
  if [[ -z "$token" ]]; then
    log "[nora] ERROR: NORA_TOKEN not set. Export it and retry."
    return 1
  fi

  cd "$TILES_DIR"

  # Cargo publish requires a registry index URL set in .cargo/config.toml
  mkdir -p "$HOME/.cargo"
  cat > "$HOME/.cargo/config.toml" <<EOF
[source.nora]
replace-with = "nora-local"

[source.nora-local]
registry = "https://solana.solfunmeme.com/nora/cargo/index/"

[registries.nora-local]
index = "https://solana.solfunmeme.com/nora/cargo/index/"
EOF

  # Set auth token
  cat > "$HOME/.cargo/credentials.toml" <<EOF
[registries.nora-local]
token = "$token"
EOF

  cargo publish --registry nora-local --dry-run 2>&1 | tail -20
  log "[nora] Dry-run complete. Run again without --dry-run to actually publish."

  # Optionally publish the nix expression alongside:
  #   nix build -f ./tiles.nix tiles-all --print-out-paths
}

# ---------------------------------------------------------------------------
# 2️⃣ Cloudflare — publish control panel + tile JSON via wrangler
# ---------------------------------------------------------------------------
publish_cloudflare() {
  log "[cloudflare] Publishing tiles control panel to Cloudflare Pages"
  local token="${CLOUDFLARE_API_TOKEN:-}"
  local account="${CLOUDFLARE_ACCOUNT_ID:-}"
  local zone="${CLOUDFLARE_ZONE_ID:-}"
  if [[ -z "$token" || -z "$account" ]]; then
    log "[cloudflare] ERROR: CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID required."
    return 1
  fi

  cd "$ROOT"

  # Create a wrangler.toml if missing
  if [[ ! -f wrangler.toml ]]; then
    cat > wrangler.toml <<EOF
name = "zos-tiles-control"
compatibility_date = "2026-12-26"
[pages]
functions = "./functions"
build_output = "dist"
EOF
    log "[cloudflare] Created wrangler.toml stub."
  fi

  # Build the static site into ./dist
  mkdir -p dist
  cp "$TILES_DIR/html/control.html" dist/index.html
  cp "$ROOT/scripts/tiles-control.mjs" dist/tiles-control.mjs 2>/dev/null || true

  export CLOUDFLARE_API_TOKEN="$token"
  export CLOUDFLARE_ACCOUNT_ID="$account"
  wrangler pages deploy dist --project-name zos-tiles-control 2>&1 | tail -20
  log "[cloudflare] Deploy complete at https://zos-tiles-control.pages.dev"
}

# ---------------------------------------------------------------------------
# 3️⃣ archive.org — upload tile artifacts + docs
# ---------------------------------------------------------------------------
publish_archive_org() {
  log "[archive.org] Uploading tile artifacts + docs"

  local ident="${ARCHIVE_ORG_IDENTIFIER:-zos-tiles-$(date -u +%Y%m%d%H%M%S)}"
  local server="${ARCHIVE_ORG_SERVER:-https://archive.org}"

  if [[ -z "${ARCHIVE_ORG_ACCESS_KEY:-}" || -z "${ARCHIVE_ORG_SECRET_KEY:-}" ]]; then
    log "[archive.org] ERROR: ARCHIVE_ORG_ACCESS_KEY and ARCHIVE_ORG_SECRET_KEY required."
    return 1
  fi

  # Build a tar of tile artifacts + nix expression + docs
  local bundle="/tmp/zos-tiles-${ident}.tar.gz"
  tar -czf "$bundle" \
    -C "$ROOT" \
    tiles/tiles-control \
    tiles.nix \
    kant-pastebin.service \
    tiles-dashboard.md \
    tiles-nix-cleanup.md \
    zos-cli-webpages-tiles-post.md 2>/dev/null || true

  # Initiate upload via archive.org API (S3-like)
  local upload_url="${server}/upload/${ident}"
  curl -X PUT -T "$bundle" \
    -H "x-archive-eta: zos-tiles-bundle" \
    -H "x-archive-queue-derive: 0" \
    -u "${ARCHIVE_ORG_ACCESS_KEY}:${ARCHIVE_ORG_SECRET_KEY}" \
    "$upload_url" 2>&1 | tail -20

  log "[archive.org] Upload complete: ${ident}"
  log "[archive.org] Item URL: https://archive.org/details/${ident}"
  rm -f "$bundle"
}

# ---------------------------------------------------------------------------
# 4️⃣ Nix store — publish .so files + nix expression to local Nix store
# ---------------------------------------------------------------------------
publish_nix_store() {
  log "[nix-store] Publishing tile .so files + nix expression to local Nix store"

  # Build tiles-all (canonical lib dir)
  cd "$ROOT"
  local out
  out=$(nix build -f ./tiles.nix tiles-all --print-out-paths --no-link 2>&1 | tail -1 | tr -d '\n')
  log "[nix-store] tiles-all: $out"

  # Build tiles-chroots
  local chroots_out
  chroots_out=$(nix build -f ./tiles.nix tiles-chroots --print-out-paths --no-link 2>&1 | tail -n +1 | tr -d '\n' | head -20)
  log "[nix-store] tiles-chroots: $chroots_out"

  # Install tiles-all to user profile (so it's on PATH-like for discovery)
  nix profile install -f ./tiles.nix tiles-all 2>&1 | tail -5
  log "[nix-store] tiles-all installed to ~/.nix-profile"

  # Export the nix expression as a standalone flake input
  mkdir -p "$ROOT/dist/nix"
  cp "$ROOT/tiles.nix" "$ROOT/dist/nix/tiles.nix"
  cp "$ROOT/kant-pastebin.service" "$ROOT/dist/nix/kant-pastebin.service"
  log "[nix-store] Nix expressions exported to $ROOT/dist/nix/"

  # Print TILES_DIR for the service
  echo ""
  log "[nix-store] TILES_DIR=$out/lib"
  log "[nix-store] Add to your systemd unit Environment block:"
  log "[nix-store]   Environment=\"TILES_DIR=$out/lib\""
  log "[nix-store]   Environment=\"TILE_CHROOTS=<tile>:<chroot>:/lib/lib<crate>.so,...\""
}

# ---------------------------------------------------------------------------
# 5️⃣ All targets
# ---------------------------------------------------------------------------
publish_all() {
  log "[all] Publishing to nora, cloudflare, archive.org, nix-store"
  publish_nix_store   || log "[all] nix-store failed (continuing)"
  publish_nora        || log "[all] nora failed (continuing)"
  publish_cloudflare  || log "[all] cloudflare failed (continuing)"
  publish_archive_org || log "[all] archive.org failed (continuing)"
  log "[all] All targets attempted."
}

# ---------------------------------------------------------------------------
# Dispatch
# ---------------------------------------------------------------------------
target="${1:-}"
case "$target" in
  nora)          publish_nora ;;
  cloudflare)    publish_cloudflare ;;
  archive.org)   publish_archive_org ;;
  nix-store)     publish_nix_store ;;
  all)           publish_all ;;
  *)
    echo "Usage: $0 {nora|cloudflare|archive.org|nix-store|all}"
    echo ""
    echo "Environment variables:"
    echo "  NORA_TOKEN              - bearer token for nora registry"
    echo "  CLOUDFLARE_API_TOKEN    - Cloudflare API token"
    echo "  CLOUDFLARE_ACCOUNT_ID   - Cloudflare account ID"
    echo "  CLOUDFLARE_ZONE_ID      - Cloudflare zone ID (optional)"
    echo "  ARCHIVE_ORG_IDENTIFIER  - archive.org item identifier (optional)"
    echo "  ARCHIVE_ORG_ACCESS_KEY  - archive.org access key"
    echo "  ARCHIVE_ORG_SECRET_KEY  - archive.org secret key"
    exit 1 ;;
esac
