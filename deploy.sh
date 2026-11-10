#!/usr/bin/env bash
set -euo pipefail

# deploy.sh - Kant Pastebin self-hosting using pipelight + nora + kagenti-native + terrars framework
# Uses self-hosting infrastructure (pipelight -> nora -> kagenti-native -> terrars)
# Binary is at /mnt/data3/projects/pastebin, not in script dir /mnt/data1
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# Default to /mnt/data3/projects/pastebin unless overridden
PASTEBIN_DIR="${PASTEBIN_DIR:-/mnt/data3/projects/pastebin}"
PASTEBIN_DOMAIN="${PASTEBIN_DOMAIN:-solana.solfunmeme.com}"

log()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] $*"; }
warn() { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] WARNING: $*" >&2; }
die()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] ERROR: $*" >&2; exit 1; }

usage() {
    cat <<USAGE
Usage: $0 [--target TARGET] [--help]

Self-hosting kant-pastebin using pipelight + nora + kagenti-native + terrars framework.

Arguments:
  --target TARGET   Deployment target: deploy-beta, beta, or <branch>
  --help            Show this help message.

Environment overrides:
  PASTEBIN_DIR       Project root (default: script directory)
  PASTEBIN_DOMAIN  Public domain (default: solana.solfunmeme.com)
USAGE
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target)
            DEPLOY_TARGET="$2"
            shift 2
            ;;
        --target=*)
            DEPLOY_TARGET="${1#*=}"
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            die "Unknown option: $1"
            ;;
    esac
done

# Check dependencies
log "Checking framework dependencies..."
for cmd in pipelight nora kagenti-daemon terrars; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        warn "$cmd not found - will use fallback deployment"
    else
        log "✅ $cmd available"
    fi
done

# Verify we have a binary to deploy
if [ ! -f "$PASTEBIN_DIR/target/release/kant-pastebin" ]; then
    log "Binary not found at $PASTEBIN_DIR/target/release/kant-pastebin"
    log "Please run 'cargo build --release' first or use pipelight pipeline"
    exit 1
fi

# Check if nora is available for artifact upload
if command -v nora >/dev/null 2>&1; then
    log "✅ nora registry available"
else
    warn "nora not available - will use local copy instead"
fi

# Build via pipelight (preferred) or cargo as fallback
if command -v pipelight >/dev/null 2>&1; then
    log "Building via pipelight..."
    pipelight run build-all-components || warn "pipelight build phase issues..."

    # Also do a local cargo build as fallback
    if command -v nix >/dev/null 2>&1; then
        nix develop -c cargo build --release
    else
        cargo build --release
    fi
else
    log "pipelight not available, using cargo build as fallback"
    cargo build --release
fi

# Verify we have a binary to deploy
if [ ! -f "$PASTEBIN_DIR/target/release/kant-pastebin" ]; then
    log "Binary not found at $PASTEBIN_DIR/target/release/kant-pastebin"
    log "Please run 'cargo build --release' first or use pipelight pipeline"
    exit 1
fi

# Upload to nora registry (optional)
if command -v nora >/dev/null 2>&1; then
    log "Uploading kant-pastebin to nora registry..."
    nora upload --registry cargo --path "$PASTEBIN_DIR/target/release/kant-pastebin" --name kant-pastebin --version "0.2.0-beta" 2>/dev/null || warn "nora upload failed..."
fi

# Deploy based on target
case "$DEPLOY_TARGET" in
    deploy-beta|beta)
        log "Deploying beta service..."
        BETA_PORT="${BETA_PORT:-8085}"

        # Upload to nora registry (already done above)

        # Deploy via kagenti-daemon API
        KAGENTI_API="http://127.0.0.1:8480"

        # Create deployment payload
        DEPLOY_PAYLOAD=$(cat <<EOF
{
  "name": "kant-pastebin-beta",
  "version": "0.2.0-beta",
  "command": ["/mnt/data2/chroot-v2/bin/kant-pastebin-beta"],
  "env": [
    {"name": "BIND_ADDR", "value": "127.0.0.1:${BETA_PORT}"},
    {"name": "PORT", "value": "${BETA_PORT}"},
    {"name": "BASE_PATH", "value": "/pastebin/beta"},
    {"name": "BASE_URL", "value": "https://${PASTEBIN_DOMAIN}"},
    {"name": "GIT_COMMIT", "value": "$(git -C "$PASTEBIN_DIR" rev-parse HEAD 2>/dev/null || echo unknown)"},
    {"name": "BUILD_TIME", "value": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"}
  ]
}
EOF
)

        log "Deploying via kagenti-daemon API..."
        curl -s -X POST "$KAGENTI_API/apis/kagenti/v1/deploy" \
          -H "Content-Type: application/json" \
          -d "$DEPLOY_PAYLOAD" 2>/dev/null || warn "kagenti deploy API call failed..."

        # Start service locally if kagenti not available
        if ! command -v kagenti-daemon >/dev/null 2>&1; then
            log "kagenti-daemon not available, starting locally..."
            mkdir -p /mnt/data2/chroot-v2/bin
            cp -f "$PASTEBIN_DIR/target/release/kant-pastebin" /mnt/data2/chroot-v2/bin/kant-pastebin-beta 2>/dev/null || true
            /mnt/data2/chroot-v2/bin/kant-pastebin-beta > /mnt/data2/chroot-v2/kagenti-beta.log 2>&1 &
            log "Started local kant-pastebin-beta service"
        fi
        ;;
    "")
        log "Deploying via git push..."
        CURRENT_BRANCH="$(git -C "$PASTEBIN_DIR" rev-parse --abbrev-ref HEAD 2>/dev/null || echo "unknown")"
        git -C "$PASTEBIN_DIR" push origin "$CURRENT_BRANCH" 2>/dev/null || die "Git push failed"
        ;;
    *)
        log "Deploying to branch: $DEPLOY_TARGET..."
        git -C "$PASTEBIN_DIR" push origin "$DEPLOY_TARGET" 2>/dev/null || die "Git push to $DEPLOY_TARGET failed"
        ;;
esac

log "Self-hosting deployment complete!"
exit 0