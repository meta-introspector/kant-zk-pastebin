#!/usr/bin/env bash
# Install the p2p relay and serving node on this host.
#
#   sudo kant-p2p/deploy/install.sh
#   sudo KANT_P2P_PUBLIC_HOST=relay.example kant-p2p/deploy/install.sh
#
# What it puts where:
#   /usr/local/bin/kant-p2p              the release binary
#   /var/lib/kant-p2p/{relay,identity}.key   ed25519 identities (created once)
#   /etc/kant-p2p/{relay,node}.env       this host's addresses, so the units
#                                        stay free of hostnames and peer ids
#   /etc/systemd/system/kant-p2p-*.service
#   /etc/nginx/locations.d/kant-relay.conf   websocket route into the live site
#
# The relay runs as its own user, because it needs nothing but its key; the node
# runs as the pastebin's user, because it reads and writes the pastebin's store.
#
# Re-running is safe: identities and the store are left alone, and every file is
# rewritten from the templates in this directory.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd -P)
bin_src=${KANT_P2P_BIN:-/mnt/data3/kant/p2p-target/release/kant-p2p}
bin_dst=/usr/local/bin/kant-p2p
state=/var/lib/kant-p2p
conf=/etc/kant-p2p
store=${KANT_P2P_STORE:-/mnt/data3/kant/ipfs}
public_host=${KANT_P2P_PUBLIC_HOST:-solana.solfunmeme.com}
ws_path=${KANT_P2P_WS_PATH:-/kant-relay}
relay_user=kant-p2p
node_user=kant

log()  { echo "[install] $*"; }
die()  { echo "[install] ERROR: $*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || exec sudo -E -- "$0" "$@"
[ -x "$bin_src" ] || die "no binary at $bin_src — build it with:
  CARGO_HOME=/tmp/cargo-home cargo build --release --manifest-path kant-p2p-cli/Cargo.toml"
[ -d "$store/blocks" ] || die "no flatfs store at $store/blocks"

peer_id() {
    "$bin_dst" id --identity "$1" \
        | python3 -c 'import json,sys; print(json.load(sys.stdin)["peer_id"])'
}

log "binary -> $bin_dst"
install -m 0755 "$bin_src" "$bin_dst"

log "relay user $relay_user, state $state"
getent group "$relay_user" >/dev/null || groupadd --system "$relay_user"
id -u "$relay_user" >/dev/null 2>&1 || useradd --system --gid "$relay_user" \
    --home-dir "$state" --no-create-home --shell "$(command -v nologin || echo /usr/sbin/nologin)" "$relay_user"
# The node needs to write its identity next to the relay's key.
id -nG "$node_user" | tr ' ' '\n' | grep -qx "$relay_user" || usermod -aG "$relay_user" "$node_user"
install -d -m 2770 -o "$relay_user" -g "$relay_user" "$state"
install -d -m 0750 "$conf"

if [ ! -f "$state/relay.key" ]; then
    log "creating the relay identity"
    "$bin_dst" id --identity "$state/relay.key" >/dev/null
    chown "$relay_user:$relay_user" "$state/relay.key"
    chmod 0600 "$state/relay.key"
fi
if [ ! -f "$state/identity.key" ]; then
    log "creating the node identity"
    "$bin_dst" id --identity "$state/identity.key" >/dev/null
    chown "$node_user:$relay_user" "$state/identity.key"
    chmod 0600 "$state/identity.key"
fi
relay_id=$(peer_id "$state/relay.key")
node_id=$(peer_id "$state/identity.key")

# The websocket path is percent-encoded in a multiaddr: /kant-relay -> %2Fkant-relay.
ws_pct=$(printf '%s' "$ws_path" | sed 's|/|%2F|g')
public="/dns4/$public_host/tcp/443/tls/x-parity-ws/$ws_pct/p2p/$relay_id"
local_relay="/ip4/127.0.0.1/tcp/4101/p2p/$relay_id"

log "relay external address $public"
printf 'KANT_P2P_EXTERNAL=%s\n' "$public" > "$conf/relay.env"
printf 'KANT_P2P_RELAY=%s\n' "$local_relay" > "$conf/node.env"
chmod 0644 "$conf/relay.env" "$conf/node.env"

log "units"
install -m 0644 "$here/kant-p2p-relay.service" /etc/systemd/system/kant-p2p-relay.service
install -m 0644 "$here/kant-p2p-node.service" /etc/systemd/system/kant-p2p-node.service

# Two nginx layouts exist on this machine's deployments: the plain one, where
# the site globs /etc/nginx/locations.d/*.conf, and the hand-merged one this box
# actually runs, where every route is an explicit include in one file. Determine
# which by what the master owning :443 reads, not by what is on disk — this box
# runs three nginx masters and only one of them serves the site.
master=$(ss -ltnpH 'sport = :443' 2>/dev/null | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2)
live_conf=/etc/nginx/nginx.conf
if [ -n "$master" ]; then
    # nginx rewrites its argv into a single string, so -c is not its own field.
    running_conf=$(tr '\0' ' ' < "/proc/$master/cmdline" | sed -n 's/.*-c \([^ ]*\).*/\1/p')
    [ -n "$running_conf" ] && live_conf=$running_conf
fi

if command -v nginx >/dev/null 2>&1 && [ -f "$live_conf" ]; then
    log "nginx route $ws_path -> 127.0.0.1:4102 (config $live_conf)"
    snippet=nginx-p2p-relay.conf
    if [ "$live_conf" = /etc/nginx-sm-merged/nginx.conf ]; then
        # Included by pastebin-lean.conf's server block only if named in it, so
        # the route needs both the snippet and its include line.
        dir=/etc/nginx-sm-merged/services.d
        target=$dir/kant-p2p-relay.conf
        install -d -m 0755 "$dir"
    else
        target=/etc/nginx/locations.d/kant-relay.conf
        install -d -m 0755 "$(dirname "$target")"
    fi
    sed "s|@WS_PATH@|$ws_path|" "$here/$snippet" > "$target"
    cp -a "$live_conf" "$live_conf.bak-kant-p2p-$(date -u +%Y%m%d%H%M%S)"
    if ! grep -q "$target" "$live_conf"; then
        log "adding the include to $live_conf"
        awk -v inc="$target" -v want="$(basename "$target")" '
            { print }
            !seen && /pastebin-lean\.conf;/ {
                match($0, /^[[:space:]]*/); print substr($0, 1, RLENGTH) "include " inc ";"; seen = 1
            }
        ' "$live_conf" > "$live_conf.new" && cat "$live_conf.new" > "$live_conf" && rm -f "$live_conf.new"
        grep -q "$target" "$live_conf" || die "could not add $target to $live_conf"
    fi
    if ! nginx -t -c "$live_conf" 2>&1 | tail -3; then
        die "nginx rejected the config; $live_conf was backed up next to it"
    fi
    nginx -c "$live_conf" -s reload
else
    log "no live nginx configuration found: skipping the websocket route"
fi

log "starting"
systemctl daemon-reload
systemctl enable kant-p2p-relay.service kant-p2p-node.service >/dev/null
systemctl restart kant-p2p-relay.service
# The node's circuit reservation is refused until the relay is listening, and it
# does not retry within a run: give the relay a moment before starting it.
sleep 2
systemctl restart kant-p2p-node.service

announced() {   # unit — the startup JSON line, once it is there
    journalctl -u "$1" -n 40 --no-pager -o cat 2>/dev/null \
        | python3 -c 'import json,sys
for line in sys.stdin:
    line = line.strip()
    if not line.startswith("{"): continue
    try: d = json.loads(line)
    except ValueError: continue
    if isinstance(d, dict) and "peer_id" in d: print(line); break'
}

for unit in kant-p2p-relay.service kant-p2p-node.service; do
    for _ in $(seq 1 50); do
        [ -n "$(announced "$unit")" ] && break
        sleep 0.4
    done
    if [ -z "$(announced "$unit")" ]; then
        journalctl -u "$unit" -n 20 --no-pager -o cat >&2 || true
        die "$unit did not announce itself"
    fi
    log "$unit: $(systemctl show -p ActiveState --value "$unit")"
done

echo
echo "relay  $public"
echo "node   $public/p2p-circuit/p2p/$node_id"
echo "local  $local_relay"
