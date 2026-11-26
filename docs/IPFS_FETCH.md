# `/ipfs/{cid}` fetches instead of guessing

Written 2026-11-26, after a link to
`/pastebin/ipfs/bafybeieoftaskknt66o3ewyasbvluphjhq7c6unktx7hx32dyc6r33qdme`
answered `404 IPFS CID not found` while that CID sat in the host's own IPFS
node on the same machine (807 bytes, a 14-entry directory).

> Follow-up the same day, from the tile series: a block the node does **not**
> hold made `block/get` hang, because kubo without `offline=true` treats a miss
> as a bitswap fetch. The node request now says `offline=true`, and a verified
> block whose cache write is refused (an ordinary user, a read-only mount) is
> served rather than turned into a 404. The hash gate is unchanged:
> `verify_block` runs before either. See [`TILE_SERIES.md`](TILE_SERIES.md).

## What was wrong

`ipfs_proxy` read the flatfs store at `/mnt/data3/kant/ipfs` and nothing else.
That store is the one this service writes, so a CID imported by any other
route — `ipfs add`, a peer, the kubo repo at `/mnt/data1/ipfs` — was a 404 even
though a process on loopback could serve it. Two separate bugs came out of the
same line:

1. **No fetch.** A miss was an answer instead of a request to the sources the
   host already has.
2. **A directory was dumped, not listed.** A dag-pb directory's bytes are
   protobuf structure; served as `application/octet-stream` they are an answer
   nobody can read, and there was no route for a path *inside* a directory.

## What it does now

`src/ipfs_get.rs` resolves one CID in this order, and records which one
answered:

| # | source | how |
|---|---|---|
| 1 | store | `/mnt/data3/kant/ipfs/blocks`, the node this service owns |
| 2 | node | internal kubo RPC on `127.0.0.1:5001` (`$IPFS_NODE_API` overrides), `block/get` |
| 3 | gateways | `IPFS_GATEWAYS`, `?format=raw` — only for a CID this host has never seen |

Every block from 2 or 3 goes through `ipfs::put_verified`, which hashes it
against the CID before writing, so a gateway that answers with the wrong bytes
is refused rather than cached. The second request for a CID never leaves the
host; the listing says which source served it (`served from the node`, `…
store`, `… gateway`).

A string that does not parse as a CID is refused before any source is asked —
otherwise a typo costs three 15-second timeouts.

## Routes

| route | answer |
|---|---|
| `GET /ipfs/{cid}` | a directory listing (HTML) or the file's bytes |
| `GET /ipfs/{cid}/{path}` | follows the path segment by segment through the DAG, then answers like the row above |

A directory listing links each entry by path under the same root CID
(`/ipfs/<root>/README.md`), so a reader never has to copy a child CID. A file is
served with a content type from its extension and then from its bytes: `README.md`
is `text/markdown`, a raw block of plain words is `text/plain`, anything with a
NUL stays `application/octet-stream`. Attacker-controlled HTML keeps the
existing `nosniff` + CSP `sandbox`; the generated listing does not need it.

A dag-pb *file* that this service did not write is assembled by the internal
node's `cat` (it walks the merkle tree), because its dag-pb wrapper is framing,
not content. A block already in the store is served exactly as stored, so
pastes that worked before are byte-identical.

## The ZOS verb

`src/plugins/ipfs.rs` registers `ipfs`, so the same fetch is callable without
an HTTP round trip through nginx:

```sh
curl -s -X POST -H 'content-type: application/json' \
  -d '{"action":"links","cid":"bafybei…"}' \
  http://127.0.0.1:8090/plugin/ipfs/_
```

| action | answer |
|---|---|
| `detect` | is the content/id a CID, and is it in the store |
| `stat` | kind (file/directory/hamt-shard/block), sizes, source |
| `fetch` | fetch and cache it, then the stat keys |
| `links` | `entry0…entryN`, each `name<TAB>cid` |
| `cat` | the file's text (first 4 KiB) and where it came from |

The plugin is token-gated like every other plugin route
(`POST /api/tiles/login` once, then the cookie). `execute` is synchronous and
the fetch is async, so each call runs its future on a single-threaded runtime of
its own: blocking on a runtime from inside an actix worker would deadlock the
worker.

## Measured

```
before  GET /pastebin/ipfs/bafybei…qdme        404  "IPFS CID not found"
after   GET /pastebin/ipfs/bafybei…qdme        200  14 entries · served from the node
        GET /pastebin/ipfs/bafybei…qdme/README.md  200  text/markdown, 2552 B
        GET /pastebin/ipfs/bafybei…qdme/tools     200  1 entry (a subdirectory)
        GET /pastebin/ipfs/bafkrei…(typo)          404  "not a CID", 0.04 s
        POST /plugin/ipfs/_ {"action":"stat"}  {"kind":"directory","entries":"14",
                                                "source":"store","bytes":"807"}
```

The first request for the CID answered `served from the node`; every request
after it answered `served from the store`, which is what the cache is for.

## Deploy note

The running binary is `/mnt/data3/kant/pastebin-tiles-bin/kant-pastebin`
(unit drop-in `zzzzz-tile-protocol.conf`), which is built from this tree at
`feat/runner-plan`, not from `deploy/tiles-prod`: the live `/plugins` lists
`composition`, `pr-queue`, `fs-dedup` and `repo-onboard`, and those exist only
here. Deploying is `install -m 0755 target/release/kant-pastebin` over it with a
`.prev-<stamp>` copy and `systemctl restart kant-pastebin` — and then asking a
tile/`/plugins`, because `systemctl is-active` says the process is up, not that
it answers.
