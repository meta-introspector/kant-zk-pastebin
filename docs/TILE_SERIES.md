# Tiles as a numbered series: sealed on Cloudflare, addressed by IPFS

`tile-series` publishes the 200 tiles as one **series**: every tile is sealed
with `age`, stored under its own CID, and named by a DAG-CBOR **layer root**.
A collector downloads the members from IPFS in any order, decrypts them with
the series key, and reassembles the layers. Cloudflare R2 holds the ciphertext.

```bash
cargo build --release --bin tile-series

# seal every tile, publish the records and the layer roots to kubo, pin them
tile-series pack --tiles http://127.0.0.1:8090/api/tiles \
                 --out /mnt/data3/kant/tile-series/tiles-2026-11-26 \
                 --series tiles-2026-11-26

# the manifest itself, as a CID a stranger can fetch
tile-series index --series /mnt/data3/kant/tile-series/tiles-2026-11-26

# upload the ciphertext only
tile-series publish --series … [--bucket kant-tile-series] [--dry-run]

# what a collector runs: fetch by CID, decrypt, verify, write the layers
tile-series assemble --series … --out … [--identity ~/.config/sops/age/keys.txt]

# re-check: manifest invariants and every member against its CIDs
tile-series verify --series …
```

## Why the item is the tile *record*, not the tile's advertised CID

`/api/tiles` reports each tile with a `cid`. That CID was in **no** store:
kubo answered `block was not found locally (offline)`, and because `block/get`
without `offline=true` treats a missing block as something to fetch over
bitswap, asking for it hung — a five-item pack did not finish in 180 s.

Measured on all 200 tiles: the advertised CID is also **not the address of the
record that carries it**. Every item's note says so, e.g.

```
agentaps: advertised bafkreigwgazc2ba5… but this record hashes to bafkreif63eerv2s3b…
```

So the series seals the record and computes its address from the bytes
(`ipfs::local_cid`), keeping the advertised CID inside the record where a
reader can judge it. 200 notes, 0 secrets: this is a finding about
`/api/tiles`, not a failure of the pack.

## Two addresses per item, one root per layer

| | plaintext CID | ciphertext CID |
|---|---|---|
| what | the tile record, `application/json` | the age blob of those bytes |
| who can read it | anyone (`/ipfs/{cid}`) | holders of the series key |
| where | IPFS | IPFS now, R2 after `publish` |

The **public** layer names the ciphertext CIDs; the **payload** layer names the
plaintext CIDs. Neither root names the other layer's CIDs — the rule the publish
lattice work (PB-42) records as "a shared manifest names every gated CID".
Roots are DAG-CBOR (`bafyrei…`), items are raw (`bafkrei…`), so a root cannot be
mistaken for a blob of JSON that happens to match.

Measured 2026-11-26, series `tiles-2026-11-26`:

```
pack     200 tiles in 2m42s   (400 block puts + 400 pins)
verify   200 items, 2 layers, 0 hash mismatches, 0 unreachable
assemble 200 items in 0.69 s, 0 failed, sha256_ok true
sheet    /ipfs/bafkreib4f7yuxsmqlgfdr4iquymrqxkj3ue3xpvnyx2pmddc3uhemvgc7q
         200 publicly, 146 KB, layers [public, payload]
```

`assemble` does not read `items/*.age` from disk: it fetches by CID through
`ipfs_get` (store → node → gateway) and checks `sha256_cipher` and
`sha256_plain` against the manifest. Editing a local file therefore changes
nothing, which is the point; editing the manifest is what a tamper test must
do. Done, and refused:

```
item 2 (agentsview): ciphertext hash does not match the manifest    exit 1
```

## The key

The series is sealed to an **age recipient** (`age1…`), public and printed in
the manifest. Decryption needs the identity (`~/.config/sops/age/keys.txt` by
default, `--identity` to point elsewhere). Nothing here mints a key or writes
one down: the same decision the 2026-10-04 publish task reached — the key
arrives from outside the artefact, because an immutable public artefact cannot
carry a rotating secret.

To add a buyer, pack with their recipient (`--recipient age1…`); to let them
read an existing series, re-pack with both recipients. There is no revocation:
a series already handed out stays readable by whoever holds a matching
identity. TTL, not revocation, is the only lever in the publish lattice, and
this follows it.

## Publishing to Cloudflare is blocked on a credential

`publish` needs `CLOUDFLARE_API_TOKEN` (or `CF_API_TOKEN`) and `wrangler`; the
bucket defaults to `kant-tile-series`, prefix `tiles/<series>/`, and objects are
`items/NNNN.age` plus `series.json`. With no token it prints the plan and exits
**3**, not 0:

```
tile-series: not published: CLOUDFLARE_API_TOKEN (or CF_API_TOKEN) is unset
```

That is the only unfinished step. Everything the collector needs is already
public over IPFS, so the series is usable before R2 is written to; R2 is the
durable sealed mirror, not the front door.

## Limits, stated

* A CID that no source has still costs one gateway round: a valid but absent
  CID answered 404 in **15.9 s** (down from ~45 s before `offline=true`; the
  remaining time is one public gateway timing out). A string that is not a CID
  is still refused in milliseconds.
* The manifest is public by design and carries every plaintext CID, sizes and
  hashes. It carries **no** key material and no plaintext.
* Layers are named, not gated: this series has one key for all members. Layer
  scoping belongs to the publish lattice, and wiring a per-layer capability
  into this CLI is not done.
* `publish` is sequential (one `wrangler` process per object); 201 objects.
  That is fine for an artefact published once, and it is not a rate-limit
  problem worth pre-solving.
