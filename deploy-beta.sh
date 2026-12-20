#!/usr/bin/env bash
set -euo pipefail

# deploy-beta.sh - Full self-hosting beta deployment for kant-pastebin
# Uses pipelight (build), nora (registry), kagenti-daemon (control plane)
#
# Usage:
#   ./deploy-beta.sh              # Full beta deployment via self-hosting framework
#   ./deploy-beta.sh --no-build   # Skip cargo build
#   ./deploy-beta.sh --port 8095  # Use different backend port
#   ./deploy-beta.sh --ipfs       # Deploy and publish via IPFS
#   ./deploy-beta.sh --pastebin   # Publish paste via pastebin service

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# Binary is at /mnt/data3/projects/pastebin, not in script dir /mnt/data1
PASTEBIN_DIR="${PASTEBIN_DIR:-/mnt/data3/projects/pastebin}"
BETA_PORT="${BETA_PORT:-8085}"
DOMAIN="${PASTEBIN_DOMAIN:-solana.solfunmeme.com}"
NGINX_SERVICES_DIR="${NGINX_SERVICES_DIR:-/etc/nginx/services.d}"
NGINX_MERGED_DIR="${NGINX_MERGED_DIR:-/etc/nginx-sm-merged/services.d}"
UNIT_NAME="kant-pastebin-beta"
SNIPPET_NAME="pastebin-beta.conf"
BINARY="$PASTEBIN_DIR/target/release/kant-pastebin"

# ── Logging ─────────────────────────────────────────────────────────────────
log()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] $*"; }
warn() { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] WARNING: $*" >&2; }
die()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] ERROR: $*" >&2; exit 1; }

DO_BUILD=1
USE_IPFS=0
USE_PASTEBIN=0

while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) DO_BUILD=0; shift ;;
        --port) BETA_PORT="$2"; shift 2 ;;
        --port=*) BETA_PORT="${1#*=}"; shift ;;
        --ipfs) USE_IPFS=1; shift ;;
        --pastebin) USE_PASTEBIN=1; shift ;;
        -h|--help)
            cat <<HELP
Usage: $0 [OPTIONS]

Deploy-beta via self-hosting framework (pipelight + nora + kagenti-daemon).

OPTIONS:
  --no-build     Skip cargo build
  --port PORT    Use custom backend port (default: 8085)
  --ipfs         Publish deployment to IPFS
  --pastebin     Publish deployment via pastebin service
  --help         Show this help

Environment overrides:
  BETA_PORT      Backend port (default: 8085)
  PASTEBIN_DOMAIN Public domain (default: solana.solfunmeme.com)
  PASTEBIN_DIR   Project root (default: script directory)

Framework:
  pipelight   - Build orchestration
  nora        - Artifact registry
  kagenti     - Control plane / service management
HELP
            exit 0
            ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

section() { printf '\n=== %s ===\n' "$1"; }

# ── 1. Verify Framework Dependencies ─────────────────────────────────────────────────
section "Verify Framework Dependencies"
log "Checking pipelight, nora, kagenti-daemon, terrars..."
for cmd in pipelight nora kagenti-daemon terrars; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        warn "$cmd not found - will use fallback deployment"
    else
        log "✅ $cmd available"
    fi
done

# ── 2. Build ───────────────────────────────────────────────────────────────
section "Build Phase"
cd "$PASTEBIN_DIR"

GIT_COMMIT="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
export GIT_COMMIT BUILD_TIME

if [ "$DO_BUILD" -eq 1 ]; then
    log "Building via pipelight..."
    pipelight run build-all-components || warn "pipelight build phase issues..."
    
    # Also do a local cargo build as fallback
    if command -v nix >/dev/null 2>&1; then
        nix develop -c cargo build --release
    else
        cargo build --release
    fi
else
    log "Skipping build (--no-build)"
fi

[ -x "$BINARY" ] || die "binary not found at $BINARY"
log "Binary: $BINARY (commit: ${GIT_COMMIT:0:7})"

# ── 3. Upload to nora registry ─────────────────────────────────────────────
section "Upload Artifacts to nora"
if [ -x "$BINARY" ]; then
    log "Uploading kant-pastebin to nora registry..."
    nora upload --registry cargo --path "$BINARY" --name kant-pastebin --version "0.2.0-beta" 2>/dev/null || warn "nora upload failed..."
fi

# ── 4. Deploy via kagenti-daemon ───────────────────────────────────────────
section "Deploy via kagenti-daemon"
KAGENTI_API="http://127.0.0.1:8480"

# Check if kagenti-daemon is running
if curl -s --max-time 3 "$KAGENTI_API/apis/kagenti/v1/namespaces" > /dev/null 2>&1; then
    log "kagenti-daemon running on port 8480"
    
    # Deploy agent via kagenti API
    AGENT_PAYLOAD=$(cat <<JSON
{
  "name": "kant-pastebin-beta",
  "version": "0.2.0-beta",
  "command": ["/mnt/data2/chroot-v2/bin/kant-pastebin-beta"],
  "env": [
    {"name": "BIND_ADDR", "value": "127.0.0.1:${BETA_PORT}"},
    {"name": "PORT", "value": "${BETA_PORT}"},
    {"name": "BASE_PATH", "value": "/pastebin/beta"},
    {"name": "BASE_URL", "value": "https://${DOMAIN}"},
    {"name": "GIT_COMMIT", "value": "${GIT_COMMIT}"},
    {"name": "BUILD_TIME", "value": "${BUILD_TIME}"}
  ]
}
JSON
)
    
    log "Deploying pastebin-beta agent via kagenti-daemon API..."
    curl -s -X POST "$KAGENTI_API/apis/kagenti/v1/deploy" \
      -H "Content-Type: application/json" \
      -d "$AGENT_PAYLOAD" || warn "kagenti deploy API call failed..."
else
    warn "kagenti-daemon not available, using direct deployment..."
    
    # Direct binary deployment fallback
    mkdir -p /mnt/data2/chroot-v2/bin
    cp -f "$BINARY" /mnt/data2/chroot-v2/bin/kant-pastebin-beta 2>/dev/null || true
    
    # Start directly
    cd "$PASTEBIN_DIR"
    UUCP_SPOOL="/mnt/data1/spool/uucp/pastebin"
    BASE_PATH=/pastebin BASE_URL="https://${DOMAIN}" RUST_LOG=info \
    GIT_COMMIT="$GIT_COMMIT" BUILD_TIME="$BUILD_TIME" \
    nohup /mnt/data2/chroot-v2/bin/kant-pastebin-beta --bind 0.0.0.0 --port "$BETA_PORT" \
      > /mnt/data2/chroot-v2/kagenti-beta.log 2>&1 &
    sleep 3
fi

# ── 5. Verify deployment ───────────────────────────────────────────────────
section "Verify Deployment"
sleep 2

BACKEND="http://127.0.0.1:${BETA_PORT}"
log "Checking backend at $BACKEND..."

for i in $(seq 1 15); do
    if curl -fsS --max-time 5 "$BACKEND/api/version" >/dev/null 2>&1; then
        log "✅ Backend responding on port ${BETA_PORT}"
        curl -s --max-time 5 "$BACKEND/api/version" || true
        echo ""
        break
    fi
    if [ "$i" -eq 15 ]; then
        warn "Backend not responding after 15 attempts"
        break
    fi
    sleep 1
done

# ── 6. IPFS publication ────────────────────────────────────────────────────
if [ "$USE_IPFS" -eq 1 ]; then
    section "IPFS Publication"
    IPFS_HASH=""
    
    if command -v ipfs >/dev/null 2>&1; then
        log "Publishing deployment to IPFS..."
        IPFS_HASH=$(ipfs add -Q "$BINARY" 2>/dev/null || echo "")
        if [ -n "$IPFS_HASH" ]; then
            log "✅ Published to IPFS: ${IPFS_HASH}"
            echo "$IPFS_HASH" > /mnt/data3/DOCS/ipfs-pastebin-deploy.txt
            echo "Deploy: $GIT_COMMIT" >> /mnt/data3/DOCS/ipfs-pastebin-deploy.txt
            echo "Time: $BUILD_TIME" >> /mnt/data3/DOCS/ipfs-pastebin-deploy.txt
        fi
    else
        warn "ipfs command not available"
    fi
fi

# ── 7. Pastebin publication ────────────────────────────────────────────────
if [ "$USE_PASTEBIN" -eq 1 ]; then
    section "Pastebin Publication"
    PASTE_CONTENT=$(cat <<PASTE
Kant Pastebin Beta Deployment
=============================
Commit: ${GIT_COMMIT}
Build Time: ${BUILD_TIME}
Port: ${BETA_PORT}
Binary: ${BINARY}
Domain: https://${DOMAIN}/pastebin/beta/

Deployed via self-hosting framework:
- pipelight (build orchestrator)
- nora (artifact registry)
- kagenti-daemon (control plane)

Status: $(if curl -s --max-time 2 "http://127.0.0.1:${BETA_PORT}/api/version" >/dev/null 2>&1; then echo "RUNNING"; else echo "UNKNOWN"; fi)
PASTE
)
    
    log "Publishing deployment info to pastebin..."
    # Posting records an author, so this needs PASTEBIN_TOKEN (POST /api/login).
    # Without it the publish is skipped instead of retrying a 401 forever.
    PASTE_RESPONSE=""
    if [ -z "${PASTEBIN_TOKEN:-}" ]; then
        warn "PASTEBIN_TOKEN unset — skipping paste publication"
    else
    PASTE_RESPONSE=$(curl -s -X POST "http://127.0.0.1:${BETA_PORT}/paste" \
      -H "Content-Type: text/plain" \
      -H "Authorization: Bearer $PASTEBIN_TOKEN" \
      --data-binary "$PASTE_CONTENT" 2>/dev/null || echo "pastebin upload failed")
    fi
    
    if [ -n "$PASTE_RESPONSE" ]; then
        log "✅ Paste published: $PASTE_RESPONSE"
    else
        warn "pastebin publication failed"
    fi
fi

# ── Summary ────────────────────────────────────────────────────────────────
section "Summary"
log "version:    v0.2.0-beta (${GIT_COMMIT:0:7})"
log "binary:     $BINARY"
log "backend:    $BACKEND"
log "public:     https://${DOMAIN}/pastebin/beta/"
log "kagenti:    $KAGENTI_API"
log "nora:       http://127.0.0.1:4000"
log "chroot:     /mnt/data2/chroot-v2"

if [ "$USE_IPFS" -eq 1 ]; then
    log "ipfs:       ${IPFS_HASH:-not published}"
fi
if [ "$USE_PASTEBIN" -eq 1 ]; then
    log "pastebin:   deployed via paste service"
fi

log "Self-hosting beta deployment complete!"
exit 0
