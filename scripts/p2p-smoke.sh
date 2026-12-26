#!/usr/bin/env bash
# Bring the Rust node up on one box and check every path it has.
#
#   relay  <- a serving node reserves a circuit slot through it
#   post / lines  <- one client writes into a room over the circuit, another
#                    polls it from cursor 0
#   fetch <- one block, over the circuit, verified against its CID and stored
#   sync  <- the same feed twice, then once with every peer dead: the second
#            and third runs must be free
#   refusals <- a block nobody has is an error with a non-zero exit
#
# Nothing here touches a shared service or the real store: everything lives in
# a temporary directory that is removed on exit.
#
#   scripts/p2p-smoke.sh
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
port_relay=${PORT_RELAY:-47801}
port_node=${PORT_NODE:-47802}
export CARGO_HOME=${CARGO_HOME:-/tmp/cargo-home}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/mnt/data3/kant/p2p-target}

echo "== build =="
cargo build --quiet --manifest-path "$here/kant-p2p-cli/Cargo.toml"
bin="$CARGO_TARGET_DIR/debug/kant-p2p"

work=$(mktemp -d /tmp/kant-smoke.XXXXXX)
pids=()
cleanup() {
    for pid in "${pids[@]:-}"; do kill "$pid" 2>/dev/null || true; done
    wait 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; echo "--- relay ---" >&2; tail -20 "$work/relay.log" >&2 || true
         echo "--- node ---" >&2; tail -20 "$work/node.log" >&2 || true; exit 1; }

# The announcement line of a process: the first JSON object on stdout that
# carries a peer_id. Keys are sorted by serde_json, so nothing here matches on
# a prefix.
announce() {
    python3 - "$1" <<'PY'
import json, sys
for line in open(sys.argv[1], errors="replace"):
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        d = json.loads(line)
    except ValueError:
        continue
    if isinstance(d, dict) and "peer_id" in d:
        print(line)
        break
PY
}

# wait_announce FILE — block until the process has announced itself, so no step
# depends on a sleep being long enough.
wait_announce() {
    local file=$1 i
    for i in $(seq 1 300); do
        [ -s "$file" ] && [ -n "$(announce "$file")" ] && return 0
        sleep 0.1
    done
    fail "$file has not announced a peer id after 30s"
}

field() { announce "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$2"; }

echo "== seed one block into the serving node's flatfs =="
cid=$(python3 - "$work/node-repo" <<'PY'
import base64, hashlib, os, sys
root = sys.argv[1]
data = b"the smoke test block\n"
mh = bytes([0x12, 0x20]) + hashlib.sha256(data).digest()
key = base64.b32encode(mh).decode().upper().rstrip("=")
os.makedirs(f"{root}/blocks/{key[-3:-1]}", exist_ok=True)
open(f"{root}/blocks/{key[-3:-1]}/{key}.data", "wb").write(data)
print("b" + base64.b32encode(bytes([0x01, 0x55]) + mh).decode().lower().rstrip("="))
PY
)
echo "   $cid"

echo "== relay on :$port_relay =="
"$bin" relay --identity "$work/relay.key" \
    --listen "/ip4/127.0.0.1/tcp/$port_relay" \
    --external "/ip4/127.0.0.1/tcp/$port_relay" \
    --relaxed-limits --log warn > "$work/relay.log" 2>&1 &
pids+=($!)
wait_announce "$work/relay.log"
relay_id=$(field "$work/relay.log" peer_id)
relay="/ip4/127.0.0.1/tcp/$port_relay/p2p/$relay_id"
echo "   $relay"

echo "== serving node reserving a circuit =="
"$bin" node --identity "$work/node.key" --relay "$relay" \
    --store "$work/node-repo" --log warn > "$work/node.log" 2>&1 &
pids+=($!)
wait_announce "$work/node.log"
node_id=$(field "$work/node.log" peer_id)
circuit=$(field "$work/node.log" circuit)
echo "   peer $node_id"
echo "   circuit $circuit"
[ "$circuit" != "null" ] || fail "the node did not get a circuit address"

echo "== post into a room over the circuit =="
out=$("$bin" post --identity "$work/client.key" --relay "$relay" --peer "$node_id" \
    --room smoke --line "hello over the relay" --timeout 25 --log error)
echo "   $out"
[ "$(printf '%s' "$out" | python3 -c 'import json,sys; print(json.load(sys.stdin)["accepted"])')" = "1" ] \
    || fail "post was not accepted"

echo "== poll the same room from cursor 0 =="
out=$("$bin" lines --identity "$work/reader.key" --relay "$relay" --peer "$node_id" \
    --room smoke --since 0 --timeout 25 --log error)
echo "   $out"
printf '%s' "$out" | python3 -c 'import json,sys
d = json.load(sys.stdin)
assert d["lines"] == ["hello over the relay"], d
assert d["cursor"] == 1 and d["truncated"] is False, d' || fail "the room did not return the line"

echo "== fetch the block over the circuit, into a fresh repo =="
out=$("$bin" fetch --identity "$work/fetcher.key" --relay "$relay" --peer "$node_id" \
    --cid "$cid" --store "$work/fetch-repo" --timeout 25 --log error)
echo "   $out"
printf '%s' "$out" | python3 -c 'import json,sys
d = json.load(sys.stdin)
assert d["stored"] is True and d["bytes"] == 21, d' || fail "the block was not fetched"
cmp -s "$work/fetch-repo"/blocks/*/*.data <(printf 'the smoke test block\n') \
    || fail "the fetched bytes are not the block's bytes"

echo "== sync the same block twice, then with every peer dead =="
"$bin" sync --identity "$work/syncer.key" --relay "$relay" --peer "$node_id" \
    --cid "$cid" --store "$work/sync-repo" --timeout 25 --log error
out=$("$bin" sync --identity "$work/syncer.key" --relay "$relay" --peer "$node_id" \
    --cid "$cid" --store "$work/sync-repo" --timeout 25 --log error)
echo "   $out"
printf '%s' "$out" | grep -q '"local":true' || fail "a present block was fetched again"
for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
wait 2>/dev/null || true
pids=()
out=$("$bin" sync --identity "$work/syncer.key" \
    --addr "/ip4/127.0.0.1/tcp/$port_node/p2p/$node_id" \
    --cid "$cid" --store "$work/sync-repo" --timeout 5 --log error)
echo "   offline: $out"
printf '%s' "$out" | grep -q '"local":true' || fail "sync dialled a dead peer for a block it has"

echo "== refusals =="
set +e
"$bin" fetch --identity "$work/fetcher.key" --addr "/ip4/127.0.0.1/tcp/$port_node/p2p/$node_id" \
    --cid bafkreiaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
    --store "$work/fetch-repo" --timeout 5 --log error >/dev/null 2>&1
code=$?
"$bin" fetch --identity "$work/fetcher.key" --addr "/ip4/127.0.0.1/tcp/$port_node/p2p/$node_id" \
    --cid not-a-cid --store "$work/fetch-repo" --timeout 5 --log error >/dev/null 2>&1
code2=$?
set -e
[ "$code" -ne 0 ] || fail "fetching a CID nobody has exited 0"
[ "$code2" -ne 0 ] || fail "fetching an unparseable CID exited 0"

echo
echo "ok: relay, circuit rooms, block fetch, idempotent sync and both refusals"
