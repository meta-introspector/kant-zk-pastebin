# kant-p2p

> **"Relay" here is a circuit relay, not the Kant rendezvous relay.**
> `RequestProject/Kant/Relay.lean` (on `origin/feature/lean`) specifies an
> append-only *room mailbox* that clients poll with a cursor; `kant-p2p relay`
> forwards transport connections so a dial-only peer can be reached. They solve
> different problems and neither replaces the other. The invariants this crate
> does implement are the ones `Kant/Paste.lean` and `Kant/Sync.lean` prove for
> the block store: a block is served only under its own digest, `put` is
> idempotent, and `Source::libp2p` is one source among IPFS, iroh, torrent,
> archive.org and the UUCP spool — provenance never buys trust.

Rust libp2p for the Kant pastebin. The service in `../src/ipfs*.rs` serves
blocks over HTTP to browsers and gateways; this crate gives the same blocks a
peer-to-peer path so a chroot server, a browser tab and a Cloudflare Worker can
trade them without a public address, a kubo daemon, or a gateway in the middle.

```
        browser (wasm)          Cloudflare Worker (wasm)
              \                        /
               \  wss + /p2p-circuit  /
                \                    /
             relay host  ── circuit v2, stores nothing
                    |
          chroot server (native node, flatfs)
                    |
        /mnt/data3/kant/ipfs  ← same blocks the HTTP node serves
```

## What it can and cannot do

| | |
|---|---|
| Protocols | `/kant/block/1` — one request/response: "the block for this CID". CBOR, 16 MiB cap. `/kant/room/1` — post lines to a room, poll from a cursor. |
| Transports | native: TCP, websocket, QUIC, relayed; wasm: websocket only (dial-only). |
| Discovery | known peer ids. There is no DHT, no gossipsub, no bitswap. |
| Verification | every received block is checked against the CID before it is stored. |
| Reachability | a browser or Worker can only be *dialled through the relay*; it reserves a slot and is reachable as `<relay>/p2p/<relay id>/p2p-circuit/p2p/<node id>`. |

Two consequences worth stating plainly:

* **A relay with no external address is a disabled relay.** rust-libp2p refuses
  every reservation and the client sees a canceled response. `kant-p2p relay`
  therefore advertises its listen addresses when `--external` is not given, and
  a deployment behind nginx must pass the public `wss` address.
* **A browser needs the websocket address, not the TCP one.** Passing
  `/ip4/127.0.0.1/tcp/4101/p2p/…` to a page fails silently: the websocket
  transport has nothing to dial. Use `…/tcp/4102/ws/p2p/…` or the public
  `/dns4/…/tcp/443/tls/ws/p2p/…`.

## Build

Native (needs no special toolchain):

```sh
# kant-p2p-cli is its own package, not a workspace member
cargo build --release --manifest-path kant-p2p-cli/Cargo.toml   # binary: kant-p2p
```

Wasm (needs `wasm32-unknown-unknown` std, `wasm-bindgen` CLI pinned to the
version in `../kant-p2p-wasm/Cargo.toml`, and a `wasm-ld`):

```sh
cd ../kant-p2p-wasm
cargo build --release --target wasm32-unknown-unknown
wasm-bindgen --target nodejs --out-dir pkg-node --out-name kant_p2p_wasm \
  target/wasm32-unknown-unknown/release/kant_p2p_wasm.wasm
```

If this machine's cargo registry mirror is unreachable, point `CARGO_HOME` at an
empty directory so cargo talks to crates.io directly; the existing pastebin
crate still builds from its cache, but new dependencies cannot be resolved
through a mirror that is down.

The wasm-bindgen version is not a free choice: `libp2p-swarm` pins
`wasm-bindgen-futures 0.4.58`, which pins the core crate, and the CLI refuses to
process a mismatched module.

## Run

```sh
# relay host
kant-p2p relay --identity /var/lib/kant-p2p/relay.key \
  --listen /ip4/127.0.0.1/tcp/4101 --listen /ip4/127.0.0.1/tcp/4102/ws \
  --external /dns4/relay.example/tcp/443/tls/ws/p2p/<relay peer id>

# serving node on a chroot server, sharing the pastebin's flatfs store
kant-p2p node --identity /var/lib/kant-p2p/identity.key \
  --listen /ip4/0.0.0.0/tcp/4201 --relay <relay multiaddr> \
  --store /mnt/data3/kant/ipfs

# post lines into a room and poll it, over the same circuit
kant-p2p post  --relay <relay multiaddr> --peer <peer id> --room demo --line "<kzchat line>"
kant-p2p lines --relay <relay multiaddr> --peer <peer id> --room demo --since 0

# merge a feed of CIDs (idempotent: a block already held is not refetched)
kant-p2p sync  --relay <relay multiaddr> --peer <peer id> --cid <cid> --cid <cid>

# nested relays: a relay behind a public relay, and a client reaching it
kant-p2p relay --identity relay.key --listen /ip4/127.0.0.1/tcp/4111 \
  --relay <outer relay multiaddr>
kant-p2p fetch --relay <inner relay multiaddr> --peer <node id> --cid <cid> \
  --via <outer>/p2p/<outer id>/p2p-circuit/p2p/<inner id> \
  --store /mnt/data3/kant/ipfs
# repeat --via for more hops: each value ends in that relay's peer id and is
# dialled before the next hop.

# one-shot fetch (CI, cron, a repair job)
kant-p2p fetch --relay <relay multiaddr> --peer <peer id> --cid <cid> \
  --store /mnt/data3/kant/ipfs

# what is this box's identity
kant-p2p id --identity /var/lib/kant-p2p/identity.key --relay <relay multiaddr>
```

`fetch` exits non-zero if any block was not fetched, and prints one JSON line
per CID. `node` prints its peer id and circuit address on startup and a status
line every minute. `relay` prints `{"peer_id", "listen", "external"}` as its
first line, which is the id every client address has to carry.

To bring all of it up on one box and check every path, in a temporary
directory that is removed afterwards:

```sh
../scripts/p2p-smoke.sh      # relay + circuit rooms + fetch + sync + refusals
```

It starts a relay and a serving node, posts a line into a room over the circuit
and polls it back, fetches a block over the same circuit and compares the bytes
with the original, runs `sync` twice with every peer then dead — a block already
held must cost no dial — and checks that a missing block and a malformed CID
exit non-zero.

Install files live in `deploy/`: `kant-p2p-relay.service`,
`kant-p2p-node.service`, `nginx-p2p-relay.conf`, and `install.sh`, which
installs all of it and starts the two services:

```sh
sudo kant-p2p/deploy/install.sh        # or: make p2p-deploy
```

It is re-runnable: identities and the store are left alone, and every file is
rewritten from the templates beside it. What it sets up:

* `/usr/local/bin/kant-p2p` — the release binary.
* `/var/lib/kant-p2p/{relay,identity}.key` — ed25519 identities, created once.
* `/etc/kant-p2p/{relay,node}.env` — this host's addresses, so the units carry
  no hostname and no peer id. The peer id is only known after the identity
  exists, which is why it cannot be in the unit.
* the relay runs as its own user `kant-p2p` (it needs nothing but its key); the
  node runs as the pastebin's user `kant` and points at
  `IPFS_PATH=/mnt/data3/kant/ipfs`, the same directory the HTTP node writes:
  blocks are content addressed, verified on write, and written with
  temp-file-plus-rename, so the two processes cannot corrupt each other.

On a host whose TLS site already owns :443, the relay is reached over a
websocket *path* rather than a port — browsers cannot open a raw socket, and a
second certificate is not free:

```
relay   /dns4/<host>/tcp/443/tls/x-parity-ws/%2Fkant-relay/p2p/<relay id>
node    <the same>/p2p-circuit/p2p/<node id>
```

The `%2F` is the path, percent-encoded the way a multiaddr spells a websocket
path. Peers on the same machine dial `/ip4/127.0.0.1/tcp/4101/p2p/<relay id>`
and skip nginx entirely. install.sh finds the nginx layout that is actually
running — the plain one that globs `/etc/nginx/locations.d/`, or a hand-merged
config where each route is an explicit `include` — and writes to that one,
testing the config before reloading and backing it up first.

One caveat: the node's own startup line advertises its circuit as the address it
dialled, which on a same-box deployment is `127.0.0.1`. The reachable address is
the public one above, and clients that take the node address from config (which
is how a page or a Worker gets it) are unaffected; peers that learn it from the
node's own advertisement are not.

## Rooms and blocks in one process

The room mailbox previously lived in HTTP relays (`server/relay.mjs`,
`server/lean-relay.mjs`) beside a separate libp2p node. It is now
`room.rs`, part of the same swarm: `post` appends lines, `lines` polls from a
cursor, and both travel over `/kant/room/1` through the same relay as blocks.

The split of responsibility is deliberate and is the relay's trust model:

* the **mailbox** stores lines it never parses (`room.rs`, `store::put` on the
  way in);
* the **reader** recomputes each line's witness and drops anything whose
  witness does not cover its content (`wire.rs::Msg::parse`).

`tests/circuit.rs::room_lines_cross_the_relay_and_poll_losslessly` exercises
exactly that: two lines posted through a circuit are returned intact, a poll
from the cursor returns nothing, and a line edited in flight is returned by the
mailbox but refused by the reader.

## Proofs

`../kant-p2p-lean` proves the properties this crate relies on — envelope
round-trips, append-only mailbox with lossless cursors, idempotent and
commutative block insert, and "anything served hashes to the CID it is served
under" — stated against leanp2p's `Multiformats.Cid` and
`Libp2p.Core.ProtocolId`.

For the wire format the model and this crate are not just two transcriptions
that are meant to agree: they are run against one corpus.

```sh
../scripts/p2p-conformance.sh    # lake build, then the test below
cargo test --test conformance    # only the comparison
```

`testdata/conformance.tsv` holds the cases — lines the JavaScript client
produced, a forged witness, a wrong tag, an empty sequence, a sequence that
overflows a `u64`, upper-case hex. `tests/conformance.rs` runs each record
through `wire.rs`, runs the Lean model over the same file
(`kant-p2p-lean/Main.lean`), and fails unless the two outputs are identical byte
for byte. Edit one side without the other and the test says exactly which record
disagrees. The corpus is the contract; the theorems are why it is worth having.

`lake build` of the proofs and `room.rs`'s mailbox semantics are still checked
by reading: only the wire format has an executable comparison, so a change to
`room.rs` needs the corresponding Lean module updated in the same commit.

## Browser and Worker

`../kant-p2p-wasm` exports one class:

```js
const node = new KantP2p({ relay: "/dns4/relay.example/tcp/443/tls/ws/p2p/…", seed });
node.start();
await node.wait_for_reservation(15000);
const bytes = await node.fetch_block(cid);   // verified against cid
node.provide_block(cid, bytes);              // serve it to others
```

The Cloudflare side is `../kant-p2p-wasm/deploy/worker/`: the same wasm, plus
`shims.mjs`, which supplies what a Worker lacks —

* a `WorkerGlobalScope` marker (the websocket transport asks for a web context
  only to get `setInterval`, and panics without one),
* a `WebSocket` constructor backed by `fetch(url, {headers:{Upgrade:"websocket"}})`
  and `response.webSocket`,
* timer fallbacks.

Routes: `GET /`, `GET /p2p/status`, `GET /p2p/block/<cid>`,
`PUT /p2p/block/<cid>` (refused unless `P2P_WRITE_TOKEN` is set and matches).

## Tests

```sh
cargo test                      # unit: store, protocol, driver, identity
cargo test --test circuit       # two nodes exchange a block through a relay
scripts/../scripts/p2p-smoke.sh # the same, out of process, with the real binary
```

The circuit test is the one that matters: it is the only thing that proves a
dial-only participant can be a peer at all.
