# kant-p2p-lean

Proofs about the Rust node in `../kant-p2p`, stated against
[leanp2p](https://github.com/etheorem/leanp2p) — the libp2p implementation in
Lean, pinned in `lakefile.toml` and fetched at build time.

```sh
lake build      # ~20 s once leanp2p and its deps are fetched
```

No Mathlib: every proof is a list induction over a concrete encoding, which is
why this builds in seconds while the relay's original Lean development
(`RequestProject/Kant/`, Mathlib) takes minutes.

## What is proved

| Module | Theorems | Why they matter |
| --- | --- | --- |
| `KantP2P/Wire.lean` | `hexDecode_hexEncode`, `decode_encode`, `parse_print`, `print_injective`, `stripZeros_idem` | A line on the wire is the line that was printed: a relay cannot show one message under another's line. |
| `KantP2P/Room.lean` | `post_prefix`, `fetch_at_cursor`, `poll_steps`, `window_complete`, `window_truncated` | The mailbox is append-only; a cursor never skips or repeats; a bounded window reports loss instead of hiding it. |
| `KantP2P/Sync.lean` | `insert_serves_self`, `insert_preserves_other`, `insert_idem`, `insert_comm`, `serves_sound`, `merge_serves` | Receiving the same block twice is free, source order does not matter, and **anything served hashes to the CID it is served under**. |
| `KantP2P/Block.lean` | `blockProtocol_text`, `protocol_ids_distinct`, `cid_decode_single`, `cid_encode_injective`, `served_block_matches_key` | The protocol constants are what the Rust side negotiates, a CID field carries no smuggled payload, and the store invariant composes into the answer a peer receives. |

## Checked against the Rust, not just written twice

The wire format here and `../kant-p2p/src/wire.rs` are the same format written
twice. `KantP2P/Conformance.lean` and `Main.lean` are the Lean half of a
comparison that makes that a checked fact rather than a claim:

```sh
lake build
lake env lean --run Main.lean ../kant-p2p/testdata/conformance.tsv
```

The Rust half lives in `../kant-p2p/tests/conformance.rs`; run both at once with
`../scripts/p2p-conformance.sh`. Each record in the shared corpus is printed (or
parsed) by both implementations and the outputs must be identical, byte for
byte — including the witness, so a difference in the digest is caught too.

That comparison is why `Msg.parse` here refuses a sequence wider than eight
bytes and strips leading zeros from one that is not: a `u64` in the Rust node
can hold nothing else, and the corpus holds both cases.

The model is interpreted rather than linked into a native binary: a Lean `exe`
would link leanp2p's C shims (libsecp256k1, keccak-tiny, OpenSSL), which are not
vendored on this machine, and none of them touch the format.

## What this is not

It is not a proof that the libp2p stack is correct, and the corpus above covers
the wire format, not the mailbox or the block store: for those, the Rust modules
are ports of the definitions here and nothing executes the comparison.

Theorems are about the definitions, so `Room.lean` and `Sync.lean` still rely on
the port being faithful. Only the format has the executable check.

`KantP2P.Sync` takes the hash function as a parameter (`Hash : Bytes → Cid`), so
the theorems hold for whatever the node computes, but the claim that the node's
SHA-256 implementation *is* that function is not proved here.

## Dependency

leanp2p is LGPL-3.0, so it is a Lake git dependency rather than vendored code.
Its `Multiformats.Cid` is the block key and `Libp2p.Core.ProtocolId` is the id
type; see `../kant-p2p/DEPENDENCIES.md` for the pin and for what is (and is not)
wired from EthLib and defradb.rs.
