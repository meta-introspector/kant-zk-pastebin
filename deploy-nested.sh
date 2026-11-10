#!/usr/bin/env bash
# deploy-nested.sh — the deploy.sh / deploy-beta.sh flow, retargeted to the fast
# disks and to the nested chroot nginx.
#
# What changed and why:
#   * the old script wrote the systemd unit and the snippet into /etc/nginx and
#     /etc/nginx-sm-merged (outer rootfs, 98% full). The outer nginx cannot reload
#     at all — its config includes 21 files from a GC'd /nix/store path — so a
#     snippet dropped there is dead on arrival. The nested edge
#     (/mnt/data3/chroot/etc/nginx, portd name `nested-nginx`, 127.0.0.1:8413)
#     serves the same routes from the fast disk and *can* reload.
#   * the binary lands on /mnt/data3, not in a chroot under /mnt/data2, so a
#     deploy never writes to the root filesystem.
#   * the port is read from portd; nothing here picks a number by hand.
#   * no unit file is written. Units come from system-manager; a hand-written one
#     in /etc is exactly the debt this replaces.
#
# Usage:
#   ./deploy-nested.sh                 # build, install, reload the nested edge, verify
#   ./deploy-nested.sh --no-build      # install an existing target/release binary
#   ./deploy-nested.sh --dry-run       # print every action, change nothing
#   ./deploy-nested.sh --target data2  # also copy the binary to /mnt/data2/chroot-v2/bin
#
# Environment overrides: PASTEBIN_DIR, DATA3, DATA2, CHROOT, NGINX_CONF_D,
# PASTEBIN_DOMAIN, PORT_NAME.
set -euo pipefail

PASTEBIN_DIR="${PASTEBIN_DIR:-/mnt/data1/kant/pastebin}"
DATA3="${DATA3:-/mnt/data3/kant-pastebin}"
DATA2="${DATA2:-/mnt/data2/chroot-v2/bin}"
CHROOT="${CHROOT:-/mnt/data3/chroot}"
NGINX_CONF_D="${NGINX_CONF_D:-${CHROOT}/etc/nginx/conf.d}"
NGINX_BIN="${NGINX_BIN:-/nix/store/f2b19sgk23558sj6dc2p3qhcil5v9gfb-nginx-1.30.4/bin/nginx}"
PORTD="${PORTD:-/nix/store/58zanmw8bkgz8371nhgc2cacrbmcp0dl-portd-0.1.0/bin/portd}"
# portd resolves its source relative to cwd, so name it explicitly: this script is
# run from anywhere, and a silent 'no such file' would look like 'no allocation'.
PORTD_SOURCE="${PORTD_SOURCE:-/mnt/data3/projects_real/system-manager/ports/ports.json}"
DOMAIN="${PASTEBIN_DOMAIN:-solana.solfunmeme.com}"
PORT_NAME="${PORT_NAME:-pastebin-beta}"
NESTED_PORT="${NESTED_PORT:-8413}"

BASE_PATH="/pastebin/beta"
DO_BUILD=1
DRY_RUN=0
TARGET=data3
PORT=""
SNIPPET_NAME=""
BINARY_OVERRIDE=""

log()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] $*"; }
warn() { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] WARNING: $*" >&2; }
die()  { echo "[$(date -u +%Y-%m-%dT%H:%M:%SZ)] ERROR: $*" >&2; exit 1; }
run()  { if [ "$DRY_RUN" -eq 1 ]; then echo "  would: $*"; else "$@"; fi; }
# did(): a status line that stays honest under --dry-run.
did()  { if [ "$DRY_RUN" -eq 1 ]; then echo "  would: $*"; else log "$*"; fi; }

usage() { sed -n '2,26p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }

while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) DO_BUILD=0; shift ;;
        --dry-run)  DRY_RUN=1; shift ;;
        --target)   TARGET="${2:?--target needs data2|data3}"; shift 2 ;;
        --target=*) TARGET="${1#*=}"; shift ;;
        --port)     PORT="${2:?--port needs a number}"; shift 2 ;;
        --port=*)   PORT="${1#*=}"; shift ;;
        # Deploy a binary that already exists (a store path, a previous build):
        # useful when the source tree has no target/release.
        --binary)   BINARY_OVERRIDE="${2:?--binary needs a path}"; DO_BUILD=0; shift 2 ;;
        --binary=*) BINARY_OVERRIDE="${1#*=}"; DO_BUILD=0; shift ;;
        -h|--help)  usage; exit 0 ;;
        *)          die "unknown option: $1" ;;
    esac
done

case "$TARGET" in data2|data3) ;; *) die "--target must be data2 or data3"; esac
SNIPPET_NAME="$(echo "$PORT_NAME" | tr '[:upper:]' '[:lower:]').conf"

# ── 1. the port comes from portd, never from this script ────────────────────
if [ -z "$PORT" ]; then
    [ -x "$PORTD" ] || die "portd not executable at $PORTD"
    # '|| true' matters: without it `set -e` aborts the substitution silently and
    # the script dies with no message when portd cannot read its source.
    PORT="$(PORTD_SOURCE="$PORTD_SOURCE" "$PORTD" list 2>/dev/null | awk -v n="$PORT_NAME" '$3 == n && $1 ~ /^[0-9]+$/ {print $1; exit}' || true)"
    [ -n "$PORT" ] || die "no portd allocation named '$PORT_NAME'. Allocate first:
  $PORTD allocate --name $PORT_NAME --owner kant-pastebin --scope loopback --justification 'kant-pastebin nested deploy' --write"
fi
log "port $PORT (portd allocation: $PORT_NAME)"

# ── 2. build ───────────────────────────────────────────────────────────────
BINARY="${BINARY_OVERRIDE:-$PASTEBIN_DIR/target/release/kant-pastebin}"
if [ "$DO_BUILD" -eq 1 ]; then
    log "building in $PASTEBIN_DIR (cargo, target/release)"
    [ -d "$PASTEBIN_DIR" ] || die "no source tree at $PASTEBIN_DIR"
    run bash -c "cd '$PASTEBIN_DIR' && cargo build --release"
else
    log "skipping build (--no-build)"
fi
[ -x "$BINARY" ] || die "no binary at $BINARY (build it, or point PASTEBIN_DIR at a tree that has one)"
GIT_COMMIT="$(git -C "$PASTEBIN_DIR" rev-parse HEAD 2>/dev/null || echo unknown)"
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
log "binary: $BINARY (commit ${GIT_COMMIT:0:7})"

# ── 3. install the binary on the fast disk ─────────────────────────────────
DEST="$DATA3/bin/kant-pastebin"
run mkdir -p "$DATA3/bin" "$DATA3/logs"
run install -m 0755 "$BINARY" "$DEST"
did "installed: $DEST"
if [ "$TARGET" = data2 ]; then
    run mkdir -p "$DATA2"
    run install -m 0755 "$BINARY" "$DATA2/kant-pastebin-beta"
    did "installed: $DATA2/kant-pastebin-beta"
fi

# ── 4. the snippet goes to the nested edge, not /etc/nginx ─────────────────
TMP_SNIPPET="$(mktemp)"
cat > "$TMP_SNIPPET" <<SNIP
# ${SNIPPET_NAME} — written by ~/pastebin/deploy-nested.sh
# Served by the nested edge inside ${CHROOT} (port ${NESTED_PORT}), not by the
# outer nginx: the outer config cannot reload while it still includes GC'd
# /nix/store paths. Binary and logs live on /mnt/data3 with the config.
location = ${BASE_PATH} {
    return 301 ${BASE_PATH}/;
}

location ${BASE_PATH}/ {
    proxy_pass http://127.0.0.1:${PORT}/;
    proxy_http_version 1.1;
    proxy_set_header Host \$host;
    proxy_set_header X-Real-IP \$remote_addr;
    proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto \$scheme;
    proxy_read_timeout 120s;
    client_max_body_size 64m;
}
SNIP

# The same route can exist twice on disk: conf.d/<name> (from the merged tree)
# and /etc/nginx-sm-merged/services.d/<name>, which pastebin-lean.conf includes.
# Installing into one leaves a duplicate `location`, so write to whichever path
# is actually included and move the other aside (backed up under $DATA3).
DUP_SNIPPET=""
TARGET_SNIPPET="$NGINX_CONF_D/$SNIPPET_NAME"
INJAIL_MERGED="/etc/nginx-sm-merged/services.d/$SNIPPET_NAME"
MERGED_SNIPPET="${CHROOT}${INJAIL_MERGED}"
# The include, not the file's existence, decides: a previous run may have moved
# the file aside and left pastebin-lean.conf naming it, which is precisely the
# state a redeploy must repair.
# The include inside the snippet is chroot-relative (`/etc/nginx-sm-merged/...`),
# so match that spelling — the host path never appears in the config text.
if sudo grep -rqs "include ${INJAIL_MERGED}" "$NGINX_CONF_D" 2>/dev/null; then
    # This path is included by name (pastebin-lean.conf line 25), so it — not a
    # new file in conf.d — is the effective snippet. Write there: creating a
    # second definition of the location is exactly the duplicate that broke the
    # first attempt, and deleting this one breaks the include that names it.
    TARGET_SNIPPET="$MERGED_SNIPPET"
    if [ -f "$NGINX_CONF_D/$SNIPPET_NAME" ]; then DUP_SNIPPET="$NGINX_CONF_D/$SNIPPET_NAME"; fi
else
    if [ -f "$MERGED_SNIPPET" ]; then DUP_SNIPPET="$MERGED_SNIPPET"; fi
fi
[ -f "$TARGET_SNIPPET" ] || log "note: $TARGET_SNIPPET does not exist yet, creating it"
BACKUP=""
if [ -f "$TARGET_SNIPPET" ] && [ "$DRY_RUN" -eq 0 ]; then
    BACKUP="$(mktemp)"; sudo cp "$TARGET_SNIPPET" "$BACKUP"
fi
run sudo install -m 0644 "$TMP_SNIPPET" "$TARGET_SNIPPET"
log "snippet: $TARGET_SNIPPET → 127.0.0.1:$PORT"
if [ -n "$DUP_SNIPPET" ] && [ -f "$DUP_SNIPPET" ]; then
    run sudo mkdir -p "$DATA3/backups"
    run sudo mv "$DUP_SNIPPET" "$DATA3/backups/$(basename "$DUP_SNIPPET").$(date -u +%Y%m%dT%H%M%SZ)"
    log "moved aside the stale duplicate: $DUP_SNIPPET"
fi

# ── 5. test, then reload — and put the old snippet back if the test fails ──
if [ "$DRY_RUN" -eq 0 ]; then
    if ! sudo chroot "$CHROOT" "$NGINX_BIN" -t -c /etc/nginx/nginx.conf >/tmp/nginx-nested-test.log 2>&1; then
        tail -3 /tmp/nginx-nested-test.log >&2
        [ -n "$BACKUP" ] && sudo cp "$BACKUP" "$TARGET_SNIPPET" || sudo rm -f "$TARGET_SNIPPET"
        die "nginx -t failed inside $CHROOT; restored the previous snippet"
    fi
    sudo chroot "$CHROOT" "$NGINX_BIN" -s reload -c /etc/nginx/nginx.conf
    log "nested edge reloaded"
else
    run sudo chroot "$CHROOT" "$NGINX_BIN" -t -c /etc/nginx/nginx.conf
    run sudo chroot "$CHROOT" "$NGINX_BIN" -s reload -c /etc/nginx/nginx.conf
fi

# ── 6. start it only if the port is not already served ────────────────────
if ss -ltn 2>/dev/null | awk '{print $4}' | grep -q ":${PORT}\$"; then
    log "port $PORT already listening — not starting a second instance"
else
    run mkdir -p "$DATA3/logs"
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "  would: BIND_ADDR=127.0.0.1:$PORT PORT=$PORT BASE_PATH=$BASE_PATH setsid nohup $DEST >> $DATA3/logs/$PORT_NAME.log"
    else
        # This build has no --bind/--port: the address comes from BIND_ADDR/PORT
        # (the same pair the old kagenti payload set as env). Passing flags is a
        # clap error, which is how the first ported deploy failed to start.
        # `sudo VAR=... cmd` sets the variable for sudo, not for cmd; `sudo env`
        # is the form that actually reaches the process. BIND_ADDR/PORT/BASE_PATH
        # are read at runtime. The build metadata the service reports (git_commit,
        # build_time) is baked in at compile time by this build, so it stays
        # "unknown" no matter what is exported here — not a bug in the script.
        sudo env BASE_PATH="$BASE_PATH" BASE_URL="https://$DOMAIN" RUST_LOG=info \
            BIND_ADDR="127.0.0.1:$PORT" PORT="$PORT" \
            GIT_COMMIT="$GIT_COMMIT" BUILD_TIME="$BUILD_TIME" \
            setsid nohup "$DEST" \
            >> "$DATA3/logs/$PORT_NAME.log" 2>&1 < /dev/null &
        log "started: $DEST (log $DATA3/logs/$PORT_NAME.log)"
    fi
fi

# ── 7. verify both hops: the backend, then the nested edge ────────────────
if [ "$DRY_RUN" -eq 0 ]; then
    ok=0
    for _ in $(seq 1 15); do
        if curl -fsS --max-time 3 "http://127.0.0.1:${PORT}/api/version" >/dev/null 2>&1; then ok=1; break; fi
        sleep 1
    done
    [ "$ok" -eq 1 ] || die "backend on 127.0.0.1:$PORT never answered /api/version"
    log "backend ok: $(curl -s --max-time 3 "http://127.0.0.1:${PORT}/api/version" | head -c 120)"

    code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 8 "http://127.0.0.1:${NESTED_PORT}${BASE_PATH}/api/version")"
    log "through the nested edge: ${BASE_PATH}/api/version → $code"
    [ "$code" = "200" ] || warn "nested edge returned $code — check $DATA3/logs/$PORT_NAME.log and the snippet"
    log "public: https://${DOMAIN}${BASE_PATH}/ (only when the outer edge points here)"
else
    log "dry run: nothing installed, nothing reloaded, nothing started"
fi

log "no systemd unit written by design — declare this service in system-manager"
log "done"
