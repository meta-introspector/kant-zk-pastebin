#!/usr/bin/env bash
# install-cloudflare.sh — easy installer for a Cloudflare Worker with the
# revived Rust wrangler-legacy binary. No Node/npx needed.
#
#   scripts/install-cloudflare.sh [PROJECT_DIR] [CONFIG]
#
# With no PROJECT_DIR:
#   - if this script is inside the kant-pastebin repo, it deploys
#     cloudflare/pastebin-demo;
#   - otherwise it downloads the demo project tarball and the Rust wrangler
#     binary from the published Worker (verify checksum via site.json), then
#     deploys the demo Worker.
#
# Credentials:
#   CLOUDFLARE_API_TOKEN / CLOUDFLARE_ACCOUNT_ID from the environment, or
#   decrypted from the SOPS registry (cloudflare.api_token / cloudflare.account_id)
#   into the child environment only. Values are never printed.
#
# Env:
#   WRANGLER_BIN          path to the Rust wrangler binary
#   KANT_INSTALL_BASE     installer asset origin (default published Worker)
#   KANT_SOPS_REGISTRY    SOPS registry path
#   SOPS_AGE_KEY_FILE     age key path
#   KANT_SKIP_VERIFY=1    skip the post-deploy HTTP check
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
BASE_URL="${KANT_INSTALL_BASE:-https://kant-pastebin-demo.jmikedupont2.workers.dev}"
CONFIG="${2:-wrangler.toml}"
REGISTRY="${KANT_SOPS_REGISTRY:-/mnt/data1/kant/pastebin/.sops/registry.sops.yaml}"
AGE_KEY="${SOPS_AGE_KEY_FILE:-$HOME/.config/sops/age/keys.txt}"
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/kant-pastebin-demo"
TMP_DIR=""
DOWNLOADED_PROJECT=0

say() { printf '%s\n' "$*" >&2; }
die() { say "install-cloudflare: $1"; exit "${2:-1}"; }
cleanup() { if [ -n "$TMP_DIR" ]; then rm -rf "$TMP_DIR"; fi; }
trap cleanup EXIT

say "install-cloudflare: assets = $BASE_URL"

# 1. Resolve the project directory.
if [ -n "${1:-}" ]; then
    PROJECT_DIR="$1"
    [ -d "$PROJECT_DIR" ] || die "project dir not found: $PROJECT_DIR" 2
    PROJECT_DIR="$(cd "$PROJECT_DIR" && pwd -P)"
elif [ -d "$HERE/cloudflare/pastebin-demo" ]; then
    PROJECT_DIR="$HERE/cloudflare/pastebin-demo"
else
    command -v curl >/dev/null 2>&1 || die "curl is required to download the demo project" 2
    TMP_DIR="$(mktemp -d)"
    say "install-cloudflare: downloading demo project from $BASE_URL/kant-pastebin-demo-project.tar.gz"
    curl -fsSL --max-time 60 "$BASE_URL/kant-pastebin-demo-project.tar.gz" -o "$TMP_DIR/project.tar.gz"
    tar -xzf "$TMP_DIR/project.tar.gz" -C "$TMP_DIR"
    PROJECT_DIR="$TMP_DIR"
    DOWNLOADED_PROJECT=1
fi
case "$CONFIG" in
    /*) CONFIG_PATH="$CONFIG" ;;
    *)  CONFIG_PATH="$PROJECT_DIR/$CONFIG" ;;
esac
[ -f "$CONFIG_PATH" ] || die "config not found: $CONFIG_PATH" 2

# 2. Find (or download) the Rust wrangler-legacy binary.
BIN="${WRANGLER_BIN:-}"
if [ -z "$BIN" ]; then
    if [ "${KANT_WRANGLER_NO_LOCAL:-0}" = 1 ]; then
        CANDIDATES=("$CACHE_DIR/wrangler")
    else
        CANDIDATES=("$CACHE_DIR/wrangler"
            /home/mdupont/projects/fast/wrangler-legacy/target/release/wrangler
            "$HERE/cloudflare/bin/wrangler"
            "$(command -v wrangler 2>/dev/null || true)")
    fi
    for c in "${CANDIDATES[@]}"; do
        if [ -n "$c" ] && [ -x "$c" ] && "$c" --version 2>/dev/null | grep -q 'wrangler 1\.'; then
            BIN="$c"
            break
        fi
    done
fi
if [ -z "$BIN" ]; then
    command -v curl >/dev/null 2>&1 || die "no Rust wrangler binary and no curl to download one (set WRANGLER_BIN)" 2
    mkdir -p "$CACHE_DIR"
    say "install-cloudflare: downloading Rust wrangler-legacy from $BASE_URL/wrangler"
    curl -fsSL --max-time 120 "$BASE_URL/wrangler" -o "$CACHE_DIR/wrangler.part"
    EXPECTED="$(curl -fsSL --max-time 20 "$BASE_URL/site.json" 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("wrangler",{}).get("sha256",""))' 2>/dev/null || true)"
    if [ -n "$EXPECTED" ]; then
        ACTUAL="$(sha256sum "$CACHE_DIR/wrangler.part" | awk '{print $1}')"
        [ "$EXPECTED" = "$ACTUAL" ] || die "downloaded wrangler sha256 mismatch: expected $EXPECTED got $ACTUAL" 1
        say "install-cloudflare: wrangler sha256 verified ($ACTUAL)"
    else
        say "install-cloudflare: warning: site.json had no wrangler.sha256; continuing without checksum check"
    fi
    chmod +x "$CACHE_DIR/wrangler.part"
    mv "$CACHE_DIR/wrangler.part" "$CACHE_DIR/wrangler"
    BIN="$CACHE_DIR/wrangler"
fi
[ -n "$BIN" ] && [ -x "$BIN" ] || die "no Rust wrangler-legacy binary found (set WRANGLER_BIN, or build /home/mdupont/projects/fast/wrangler-legacy with cargo build --release --offline)" 2
say "install-cloudflare: wrangler = $BIN ($("$BIN" --version 2>/dev/null | head -1))"

# 2b. For a downloaded project, restore the full site/ asset set from the
# published Worker so a redeploy does not drop /wrangler or the project tarball.
if [ "$DOWNLOADED_PROJECT" = 1 ]; then
    say "install-cloudflare: fetching site assets from $BASE_URL"
    mkdir -p "$PROJECT_DIR/site"
    cp "$BIN" "$PROJECT_DIR/site/wrangler"
    chmod +x "$PROJECT_DIR/site/wrangler"
    curl -fsSL --max-time 60 "$BASE_URL/" -o "$PROJECT_DIR/site/index.html"
    for f in site.json pastebin_wasm.js pastebin_wasm_bg.wasm install-cloudflare.sh kant-pastebin-demo-project.tar.gz; do
        curl -fsSL --max-time 120 "$BASE_URL/$f" -o "$PROJECT_DIR/site/$f" || die "could not fetch site asset: $f" 1
    done
    chmod +x "$PROJECT_DIR/site/install-cloudflare.sh"
fi

# 3. Credentials (env first, then SOPS; never echoed).
if [ -z "${CLOUDFLARE_API_TOKEN:-}" ] || [ -z "${CLOUDFLARE_ACCOUNT_ID:-}" ]; then
    if command -v sops >/dev/null 2>&1 && [ -f "$REGISTRY" ] && [ -f "$AGE_KEY" ]; then
        SECRETS_JSON="$(SOPS_AGE_KEY_FILE="$AGE_KEY" sops -d --extract '["cloudflare"]' --output-type json "$REGISTRY")"
        if [ -z "${CLOUDFLARE_API_TOKEN:-}" ]; then
            CLOUDFLARE_API_TOKEN="$(printf '%s' "$SECRETS_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("api_token", ""))')"
        fi
        if [ -z "${CLOUDFLARE_ACCOUNT_ID:-}" ]; then
            CLOUDFLARE_ACCOUNT_ID="$(printf '%s' "$SECRETS_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("account_id", ""))')"
        fi
        unset SECRETS_JSON
    fi
fi
[ -n "${CLOUDFLARE_API_TOKEN:-}" ] || die "no CLOUDFLARE_API_TOKEN and no readable SOPS cloudflare.api_token (export CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID)" 2
export CLOUDFLARE_API_TOKEN
if [ -n "${CLOUDFLARE_ACCOUNT_ID:-}" ]; then export CLOUDFLARE_ACCOUNT_ID; fi

# 4. Deploy with the Rust binary.
say "install-cloudflare: deploying $PROJECT_DIR"
OUT_FILE="$(mktemp)"
trap 'rm -f "$OUT_FILE"; cleanup' EXIT
( cd "$PROJECT_DIR" && "$BIN" -c "$CONFIG_PATH" deploy ) | tee "$OUT_FILE"
URL="$(grep -oE 'https://[a-z0-9.-]+\.workers\.dev' "$OUT_FILE" | head -1 || true)"
if [ -z "$URL" ]; then
    NAME="$(sed -n 's/^name[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG_PATH" | head -1)"
    if [ -n "$NAME" ] && [ -n "${CLOUDFLARE_ACCOUNT_ID:-}" ]; then
        SUB="$(curl -fsS --max-time 15 -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
            "https://api.cloudflare.com/client/v4/accounts/$CLOUDFLARE_ACCOUNT_ID/workers/subdomain" \
            | python3 -c 'import json,sys; print(json.load(sys.stdin).get("result",{}).get("subdomain",""))' 2>/dev/null || true)"
        [ -n "$SUB" ] && URL="https://$NAME.$SUB.workers.dev"
    fi
fi
if [ -z "$URL" ]; then
    say "install-cloudflare: deployed, but no workers.dev URL was found in the wrangler output"
    exit 0
fi

# 5. Verify it answers.
if [ "${KANT_SKIP_VERIFY:-0}" != 1 ]; then
    for p in / /api/health; do
        code="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 20 "$URL$p" || true)"
        say "install-cloudflare: GET $URL$p -> $code"
        [ "$code" = 200 ] || die "verification failed for $URL$p" 1
    done
fi
printf '\nInstalled %s\n' "$URL"
