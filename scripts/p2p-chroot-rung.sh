#!/usr/bin/env bash
# p2p-chroot-rung.sh — G3: run the p2p node and the pastebin *inside* a chroot,
# then repeat G2 against them from the host.
#
#   scripts/p2p-chroot-rung.sh start     # install, start, print the peer id
#   node web/p2p-bytes-e2e.mjs http://127.0.0.1:8787 <peer_id> http://127.0.0.1:8091
#   scripts/p2p-chroot-rung.sh stop      # kill them and unmount
#
# The chroot is the nix rootfs at $CHROOT (/mnt/data3/chroot). What is *inside*:
# the two binaries, the flatfs store, the identity key, the spool and the logs —
# all under $CHROOT/srv, so a pass means the bytes really landed in the chroot's
# filesystem and not in the host's.
#
# What is borrowed from the host, and why it has to be:
#   * the network namespace. `chroot` does not create one, so the chrooted node
#     reaches the host relay at 127.0.0.1:4101 over the host's own loopback, and
#     the host's browser reaches the chrooted HTTP API at 127.0.0.1:8091. That is
#     the dial direction this rung proves: chroot → host relay, host browser →
#     chroot pastebin HTTP. A netns would need a veth and a route, which is a
#     different (bigger) rung than "the deploy lands in a chroot".
#   * the dynamic loader and libc, bind-mounted read-only, because the binaries
#     are built against the host's glibc and the nix rootfs has none. /proc and
#     /dev likewise (tokio wants /dev/urandom).
set -euo pipefail

CHROOT=${CHROOT:-/mnt/data3/chroot}
REPO=${REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
P2P_BIN=${P2P_BIN:-${CARGO_TARGET_DIR:-/mnt/data3/kant/p2p-target}/release/kant-p2p}
PASTEBIN_BIN=${PASTEBIN_BIN:-$REPO/target/release/kant-pastebin}
RELAY=${RELAY:-/ip4/127.0.0.1/tcp/4101/p2p/12D3KooWEVAsyuVJw9Jv61AT2vMeGL7srKrKw3k7MPSFoY6cYdwN}
NODE_PORT=${NODE_PORT:-4202}
HTTP_PORT=${HTTP_PORT:-8091}
RUN="$CHROOT/srv/g3-run"

if [ "$(id -u)" -ne 0 ]; then exec sudo --preserve-env=CHROOT,REPO,P2P_BIN,PASTEBIN_BIN,RELAY,NODE_PORT,HTTP_PORT "$0" "$@"; fi

log() { echo "[$(date -u +%H:%M:%SZ)] $*"; }
die() { echo "error: $*" >&2; exit 1; }

# A bind mount that is already mounted stays as it is; one that is not gets made.
# Every mount this script makes is recorded, because `stop` must unmount exactly
# those: a mountpoint at one of these paths may have been there before the rung
# ran, and unmounting someone else's mount because it happens to sit at our path
# is how a cleanup step breaks the thing it was tidying.
bind_ro() { # host_path chroot_subpath
  local src="$1" dst="$CHROOT$2"
  mkdir -p "$dst"
  if ! mountpoint -q "$dst"; then
    mount --bind -o ro "$src" "$dst"
    echo "$2" >> "$RUN/mounted"
    log "bound $src → $dst (ro)"
  fi
}
bind_rw() {
  local src="$1" dst="$CHROOT$2"
  mkdir -p "$dst"
  if ! mountpoint -q "$dst"; then
    mount --bind "$src" "$dst"
    echo "$2" >> "$RUN/mounted"
    log "bound $src → $dst"
  fi
}

unmount_all() {
  [ -f "$RUN/mounted" ] || return 0
  # Reverse order, so a mount nested under another goes first.
  tac "$RUN/mounted" | while read -r m; do
    [ -n "$m" ] || continue
    if ! mountpoint -q "$CHROOT$m"; then
      log "$m was already unmounted"
      continue
    fi
    if umount "$CHROOT$m" 2>/dev/null; then
      log "unmounted $m"
    else
      log "could not unmount $m (still in use) — left mounted"
      echo "$m" >> "$RUN/mounted.busy"
    fi
  done
  cp "$RUN/mounted.busy" "$RUN/mounted" 2>/dev/null || rm -f "$RUN/mounted"
  rm -f "$RUN/mounted.busy"
}

stop() {
  for name in node pastebin; do
    if [ -f "$RUN/$name.pid" ]; then
      pid=$(cat "$RUN/$name.pid")
      if kill -0 "$pid" 2>/dev/null; then
        kill "$pid" && log "stopped $name ($pid)"
        # Wait for it to actually exit: unmounting a bind the process still has
        # open fails with "target is busy", and a cleanup that half-works is
        # worse than one that waits two seconds.
        for _ in $(seq 1 20); do
          kill -0 "$pid" 2>/dev/null || break
          sleep 0.25
        done
        if kill -0 "$pid" 2>/dev/null; then
          kill -9 "$pid" 2>/dev/null && log "$name ($pid) ignored SIGTERM, killed"
          sleep 0.5
        fi
      fi
      rm -f "$RUN/$name.pid"
    fi
  done
  unmount_all
}

start() {
  [ -x "$P2P_BIN" ] || die "no kant-p2p at $P2P_BIN (build it, or set P2P_BIN)"
  [ -x "$PASTEBIN_BIN" ] || die "no kant-pastebin at $PASTEBIN_BIN (build it, or set PASTEBIN_BIN)"
  mountpoint -q "$CHROOT" || [ -d "$CHROOT" ] || die "no chroot at $CHROOT"

  # The same commit's binaries go in, plus everything they need that is not the
  # host's: store, spool, identity, logs.
  install -D -m 0755 "$P2P_BIN" "$CHROOT/usr/local/bin/kant-p2p"
  install -D -m 0755 "$PASTEBIN_BIN" "$CHROOT/usr/local/bin/kant-pastebin"
  mkdir -p "$CHROOT/srv/g3-store/blocks" "$CHROOT/srv/g3-spool" "$RUN"
  log "installed $(md5sum "$P2P_BIN" | cut -c1-8) / $(md5sum "$PASTEBIN_BIN" | cut -c1-8) into $CHROOT/usr/local/bin"

  bind_rw /dev /dev
  bind_rw /proc /proc
  bind_ro /lib64 /lib64
  bind_ro /lib/x86_64-linux-gnu /lib/x86_64-linux-gnu

  stop_quiet
  : > "$RUN/node.log"
  : > "$RUN/pastebin.log"

  # 1. The node: store and identity inside the chroot, relay on the host.
  nohup chroot "$CHROOT" /usr/local/bin/kant-p2p node \
    --identity /srv/g3-identity.key \
    --listen "/ip4/127.0.0.1/tcp/$NODE_PORT" \
    --relay "$RELAY" \
    --store /srv/g3-store \
    --log info >> "$RUN/node.log" 2>&1 &
  echo $! > "$RUN/node.pid"

  peer=""
  for _ in $(seq 1 60); do
    peer=$(grep -o '"peer_id":"[^"]*"' "$RUN/node.log" 2>/dev/null | head -1 | cut -d'"' -f4 || true)
    [ -n "$peer" ] && break
    sleep 0.5
  done
  [ -n "$peer" ] || { tail -20 "$RUN/node.log" >&2; die "the chrooted node never reported a peer id"; }

  # 2. The pastebin: its HTTP API serves the same store the node writes. The env
  # is set on the chroot call, so the paths are the chroot's (/srv/...), not the
  # host's ($CHROOT/srv/...) — one store, named twice.
  #
  # A port that already answers is not ours: 8091 on this host is a pipelight
  # API whose /health is a cheerful 200, and believing it turned a dead pastebin
  # into a green run once. Ask who is there before starting, and after.
  if curl -sS -m 2 "http://127.0.0.1:$HTTP_PORT/health" >/dev/null 2>&1; then
    die "port $HTTP_PORT is already answering; set HTTP_PORT"
  fi

  nohup env \
    BIND_ADDR="127.0.0.1:$HTTP_PORT" \
    IPFS_PATH=/srv/g3-store \
    UUCP_SPOOL=/srv/g3-spool \
    BASE_PATH=/pastebin \
    RUST_LOG=info \
    chroot "$CHROOT" /usr/local/bin/kant-pastebin >> "$RUN/pastebin.log" 2>&1 &
  echo $! > "$RUN/pastebin.pid"

  ours=""
  for _ in $(seq 1 60); do
    if curl -sS -m 2 "http://127.0.0.1:$HTTP_PORT/health" 2>/dev/null | grep -q '"service":"kant-pastebin"'; then
      ours=1
      break
    fi
    kill -0 "$(cat "$RUN/pastebin.pid")" 2>/dev/null || break
    sleep 0.5
  done
  [ -n "$ours" ] || { tail -20 "$RUN/pastebin.log" >&2; die "the chrooted pastebin is not answering on $HTTP_PORT"; }

  log "chrooted node + pastebin up (peer $peer)"
  echo
  echo "peer_id: $peer"
  echo "http:    http://127.0.0.1:$HTTP_PORT"
  echo "store:   $CHROOT/srv/g3-store (inside: /srv/g3-store)"
  echo "logs:    $RUN/node.log $RUN/pastebin.log"
  echo
  echo "run: node web/p2p-bytes-e2e.mjs http://127.0.0.1:8787 $peer http://127.0.0.1:$HTTP_PORT"
  echo "stop: $0 stop"
}

# Restarting must not leave a second copy holding the port.
stop_quiet() {
  for name in node pastebin; do
    if [ -f "$RUN/$name.pid" ]; then
      pid=$(cat "$RUN/$name.pid")
      kill "$pid" 2>/dev/null || true
      for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
      kill -9 "$pid" 2>/dev/null || true
      rm -f "$RUN/$name.pid"
    fi
  done
}

case "${1:-start}" in
  start) start ;;
  stop) stop ;;
  restart) stop; sleep 0.5; start ;;
  *) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
