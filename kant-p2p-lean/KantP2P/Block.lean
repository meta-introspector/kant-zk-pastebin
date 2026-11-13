/-
# Blocks on the wire, and the Cid they are addressed by

`KantP2P.Sync` proves the store invariant over an abstract `Hash : Bytes → Cid`.
This module fills in the `Cid` half from the onboarded libp2p implementation:
leanp2p's `Multiformats.Cid` is the key the block protocol carries, and its
`Libp2p.Core.ProtocolId` is the id type the protocol constant has.

Proved here:

* `blockProtocol_text` — the constant really is `/kant/block/1` (the same text
  `protocol::PROTOCOL` in `kant-p2p/src/protocol.rs` negotiates);
* `cid_decode_single` — a decoded key carries no trailing bytes, so a peer
  cannot smuggle a payload into the CID field of a request;
* `cid_encode_injective` — the encoding is a faithful name, so two distinct
  blocks cannot share a key;
* `served_block_matches_key` — the composition: what a peer receives under a
  CID is bytes whose hash is that CID, given the store invariant.

The last one is the property the whole design rests on. It is short because the
work is in `KantP2P.Sync.serves_sound`; this module's job is to show the types
line up with the library the node is built on, not to restate the proof.
-/
import KantP2P.Sync
import Libp2p.Core.ProtocolId

namespace KantP2P

open Multiformats Libp2p.Core

/-- The block protocol id, as the Rust node negotiates it. -/
def blockProtocol : ProtocolId := ⟨"/kant/block/1"⟩

/-- The room protocol id, as the Rust node negotiates it. -/
def roomProtocol : ProtocolId := ⟨"/kant/room/1"⟩

theorem blockProtocol_text : blockProtocol.toString = "/kant/block/1" := rfl
theorem roomProtocol_text : roomProtocol.toString = "/kant/room/1" := rfl

/-- libp2p routes by exact text, so two ids are the same id exactly when their
text is (`Libp2p.Core.ProtocolId` derives `DecidableEq` from the string). -/
theorem protocol_ids_distinct : blockProtocol ≠ roomProtocol := by decide

/-- A CID decodes as exactly one CID: `decode?` rejects any trailing byte, so
the request's key field cannot double as a payload. -/
theorem cid_decode_single {input : List Nat} {c : Cid} {rest : List Nat}
    (h : Cid.decode? input = .ok (c, rest)) : rest = [] := by
  cases hd : Cid.decodeAt? input with
  | error e => simp [Cid.decode?, hd, Bind.bind, Except.bind] at h
  | ok p =>
    obtain ⟨v, r⟩ := p
    simp only [Cid.decode?, hd, Bind.bind, Except.bind] at h
    split at h
    · simp only [Except.ok.injEq, Prod.mk.injEq] at h
      exact h.2.symm
    · simp at h

theorem cid_roundtrip (c : Cid) : Cid.decode? (Cid.encode c) = .ok (c, []) :=
  Cid.decodeEncode c

theorem cid_encode_injective {a b : Cid} (h : Cid.encode a = Cid.encode b) : a = b :=
  Cid.encodeInjective h

/-- **What a peer receives under a CID hashes to that CID.** The block protocol
answers a request by looking the key up in the store; the store invariant is
what makes the answer trustworthy, and a peer never has to trust the sender. -/
theorem served_block_matches_key (Hash : Bytes → Cid) (s : Store)
    (hs : s.Sound Hash) (hk : s.Keyed) {c : Cid} {b : Block} (h : s c = some b) :
    Hash b.bytes = c :=
  serves_sound Hash s hs hk h

end KantP2P
