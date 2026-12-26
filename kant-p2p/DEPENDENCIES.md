# External p2p dependencies

Three repositories are onboarded for the merged p2p work. They are cloned to
`/mnt/data3/kant/vendor/` by `scripts/fetch-p2p-deps.sh`, pinned by revision,
and never committed into this tree.

| Repo | Pin | Status |
| --- | --- | --- |
| [etheorem/leanp2p](https://github.com/etheorem/leanp2p) | `f7ea7f1969a086f0ff0e77dc05e269d08cc42043` | **build dependency** of `kant-p2p-lean` |
| [ethereum/EthLib](https://github.com/ethereum/EthLib) | `a3eb70acc99943d041438cff8c514c1f76f21b6b` | pinned reference, not yet a build dependency |
| [sourcenetwork/defradb.rs](https://github.com/sourcenetwork/defradb.rs) | `be3b3cc73c82c6635e4c38db2b9712c494042fc7` | pinned reference for the Rust side |

## leanp2p — wired

`kant-p2p-lean/lakefile.toml` requires it by git and revision; Lake fetches it at
build time (LGPL-3.0, so it is fetched, not vendored). The proofs are stated
against its types, not against look-alikes of our own:

* `Multiformats.Cid` is the block key (`KantP2P.Block`), and
  `Cid.decodeEncode` / `Cid.encodeInjective` / `Cid.decodeAtOk` are used as-is;
* `Libp2p.Core.ProtocolId` is the type of the two protocol constants
  (`/kant/block/1`, `/kant/room/1`), so a typo in a constant is a different
  value of the same type the host would route on;
* its `Multiformats` library builds under this box's Lean 4.35.0 even though
  leanp2p pins 4.34.0 — verified by `lake build` (37 jobs).

Its transports (noise, yamux, TCP, QUIC, gossipsub) are **not** used: the Rust
node is the wire. leanp2p is the model the Rust node's *protocol surface* is
stated in.

One consequence worth knowing: the conformance runner (`kant-p2p-lean/Main.lean`)
is interpreted with `lake env lean --run`, not built as a `[[lean_exe]]`. A
native binary links the whole import closure, and leanp2p's native side needs
libsecp256k1 and keccak-tiny vendored (`just hazmat-secp256k1-vendor`) plus
OpenSSL 3.2 headers for `OSSL_SIGNATURE_PARAM_NONCE_TYPE`; neither is on this
box. The format check needs none of those C shims, so it runs the model
instead of linking it.

## EthLib — pinned, not yet imported

EthLib carries Lean models of exactly the framing our protocols sit on:
`EthLib/Networking/Libp2p/{Multistream,Yamux,Mplex}.lean`, plus varint and
protobuf encodings. The obvious next proof is that our two protocol ids survive
`Multistream.encode`/`decode` and answer the way multistream-select requires.

It is not a dependency yet because EthLib requires Mathlib at `v4.35.0`, which
would turn a 20-second proof build into a Mathlib build. The honest state is:
pinned, read, cited — not imported.

## defradb.rs — pinned, used as the Rust cross-check

DefraDB's `crates/p2p` is a libp2p 0.56 node with `relay`, `request-response`,
`websocket` and `identify` enabled — the same four behaviours this crate uses,
one minor version behind (`kant-p2p` is libp2p 0.57). Two things came from
reading it and are now decisions in this tree:

* the relay + request-response + websocket combination is the smallest one that
  gives a dial-only peer a reachable identity — no Kademlia and no bitswap were
  needed for the same job, which is why `kant-p2p` has neither;
* its `crates/bitswap` is the reference for what a block-exchange protocol
  costs when it has to trade with strangers; the `/kant/block/1` request is the
  subset a known-peer pastebin actually uses.

It is not a dependency: nothing is imported from it, and no bitswap is used.

## Refreshing

```sh
scripts/fetch-p2p-deps.sh          # clone or update all three at their pins
cd kant-p2p-lean && lake build     # re-verify the proofs against the pin
```
