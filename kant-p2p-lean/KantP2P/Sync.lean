/-
# Replication, proved

This is the Lean model of the merge the Rust node performs when it accepts a
block from a peer (`kant-p2p/src/store.rs` plus the `fetch`/`sync` paths). It is
the `Kant.Sync` story restated for the merged node: a store is a partial map
from `Cid` (leanp2p's `Multiformats.Cid`, the same key the block protocol
carries) to bytes, and a block is only served after it hashes to the key it
claims.

Proved here:

* `insert_serves_self` — after inserting, the block can be served under its CID;
* `insert_preserves_other` — inserting one block never changes what is served
  under another CID;
* `insert_idem` — receiving the same block twice is the same as receiving it
  once, which is what makes re-fetching from a second source free;
* `insert_comm` — two inserts of different blocks commute, so the order sources
  answered in does not affect the store;
* `serves_sound` — **anything served hashes to the CID it is served under**,
  given the store's invariant. This is the property that makes a peer's
  provenance irrelevant;
* `merge_serves` — after merging a feed, every block in it is served, and what
  is served verifies.

`Hash` is the node's verification function (a SHA-256 multihash in the Rust
build). It is a parameter here rather than a definition so the theorems hold for
whatever the node actually computes; `KantP2P.Block` ties the parameter to
leanp2p's `Cid` encoding and to the protocol id.
-/
import Multiformats.Cid

namespace KantP2P

open Multiformats

abbrev Bytes := List UInt8

/-- A block as a peer sends it: a claimed CID and the bytes. -/
structure Block where
  cid : Cid
  bytes : Bytes
  deriving DecidableEq, Repr

/-- Verification: the node's hash function maps the bytes to the claimed CID.
A block that fails this is never served, so it is never trusted. -/
abbrev Block.wellFormed (Hash : Bytes → Cid) (b : Block) : Prop := Hash b.bytes = b.cid

/-- A store is a partial map from CID to block. -/
def Store := Cid → Option Block

def Store.empty : Store := fun _ => none

/-- Serve a block only when it verifies and only under its own CID. There is no
branch that stores bytes without checking them: an unverified block leaves the
store exactly as it was. -/
def Store.insert (Hash : Bytes → Cid) (s : Store) (b : Block) : Store :=
  fun c => if Hash b.bytes = b.cid ∧ c = b.cid then some b else s c

theorem insert_serves_self (Hash : Bytes → Cid) (s : Store) {b : Block}
    (hw : b.wellFormed Hash) : s.insert Hash b b.cid = some b := by
  have hw' : Hash b.bytes = b.cid := hw
  simp [Store.insert, hw']

theorem insert_preserves_other (Hash : Bytes → Cid) (s : Store) {b : Block}
    {c : Cid} (hne : c ≠ b.cid) : s.insert Hash b c = s c := by
  simp [Store.insert, hne]

theorem insert_idem (Hash : Bytes → Cid) (s : Store) {b : Block}
    (hw : b.wellFormed Hash) : (s.insert Hash b).insert Hash b = s.insert Hash b := by
  have hw' : Hash b.bytes = b.cid := hw
  funext c
  by_cases hc : c = b.cid
  · subst hc
    simp [Store.insert, hw']
  · simp [Store.insert, hc]

theorem insert_comm (Hash : Bytes → Cid) (s : Store) {a b : Block}
    (ha : a.wellFormed Hash) (hb : b.wellFormed Hash) (hne : a.cid ≠ b.cid) :
    (s.insert Hash a).insert Hash b = (s.insert Hash b).insert Hash a := by
  have ha' : Hash a.bytes = a.cid := ha
  have hb' : Hash b.bytes = b.cid := hb
  funext c
  by_cases hca : c = a.cid
  · subst hca
    simp [Store.insert, ha', hb', hne]
  · by_cases hcb : c = b.cid
    · subst hcb
      simp [Store.insert, ha', hb', hca]
    · simp [Store.insert, hca, hcb, hne]

/-! ## The store invariant -/

/-- Every block in the store verifies. -/
def Store.Sound (Hash : Bytes → Cid) (s : Store) : Prop :=
  ∀ c b, s c = some b → b.wellFormed Hash

/-- Every block in the store is filed under its own CID. -/
def Store.Keyed (s : Store) : Prop :=
  ∀ c b, s c = some b → b.cid = c

theorem empty_sound (Hash : Bytes → Cid) : Store.Sound Hash Store.empty := by
  intro c b h
  simp [Store.empty] at h

theorem empty_keyed : Store.Keyed Store.empty := by
  intro c b h
  simp [Store.empty] at h

theorem insert_sound (Hash : Bytes → Cid) (s : Store) {b : Block}
    (hs : s.Sound Hash) (hw : b.wellFormed Hash) : (s.insert Hash b).Sound Hash := by
  have hw' : Hash b.bytes = b.cid := hw
  intro c x h
  by_cases hc : c = b.cid
  · subst hc
    simp [Store.insert, hw'] at h
    exact h ▸ hw
  · simp [Store.insert, hw', hc] at h
    exact hs c x h

theorem insert_keyed (Hash : Bytes → Cid) (s : Store) {b : Block}
    (hk : s.Keyed) : (s.insert Hash b).Keyed := by
  intro c x h
  by_cases hw' : Hash b.bytes = b.cid
  · by_cases hc : c = b.cid
    · subst hc
      simp [Store.insert, hw'] at h
      exact h ▸ rfl
    · simp [Store.insert, hw', hc] at h
      exact hk c x h
  · simp [Store.insert, hw'] at h
    exact hk c x h

/-- **Anything served hashes to the CID it is served under.** A peer's
provenance never buys trust: the bytes are checked, and the check is what the
store's invariant records. -/
theorem serves_sound (Hash : Bytes → Cid) (s : Store)
    (hs : s.Sound Hash) (hk : s.Keyed) {c : Cid} {b : Block} (h : s c = some b) :
    Hash b.bytes = c := by
  have hw : b.wellFormed Hash := hs c b h
  have hc : b.cid = c := hk c b h
  unfold Block.wellFormed at hw
  rw [hw, hc]

/-! ## Merging a feed -/

/-- Merge a feed of blocks, in the order the peer offered them. -/
def Store.merge (Hash : Bytes → Cid) (s : Store) (feed : List Block) : Store :=
  feed.foldl (fun s b => s.insert Hash b) s

theorem merge_nil (Hash : Bytes → Cid) (s : Store) : s.merge Hash [] = s := rfl

theorem merge_cons (Hash : Bytes → Cid) (s : Store) (b : Block) (rest : List Block) :
    s.merge Hash (b :: rest) = (s.insert Hash b).merge Hash rest := rfl

theorem merge_append (Hash : Bytes → Cid) (s : Store) (f g : List Block) :
    s.merge Hash (f ++ g) = (s.merge Hash f).merge Hash g := by
  simp [Store.merge, List.foldl_append]

theorem merge_sound (Hash : Bytes → Cid) (s : Store) {feed : List Block}
    (hs : s.Sound Hash) (hf : ∀ b ∈ feed, b.wellFormed Hash) : (s.merge Hash feed).Sound Hash := by
  induction feed generalizing s with
  | nil => simpa [merge_nil] using hs
  | cons b rest ih =>
    have hb : b.wellFormed Hash := hf b (by simp)
    have hrest : ∀ x ∈ rest, x.wellFormed Hash := fun x hx => hf x (by simp [hx])
    exact ih (s.insert Hash b) (insert_sound Hash s hs hb) hrest

theorem merge_keyed (Hash : Bytes → Cid) (s : Store) {feed : List Block}
    (hk : s.Keyed) : (s.merge Hash feed).Keyed := by
  induction feed generalizing s with
  | nil => simpa [merge_nil] using hk
  | cons b rest ih =>
    exact ih (s.insert Hash b) (insert_keyed Hash s hk)

/-- Inserting never removes a key that was already served. -/
theorem insert_keeps_some (Hash : Bytes → Cid) (s : Store) (b : Block) {c : Cid}
    (h : (s c).isSome) : (s.insert Hash b c).isSome := by
  by_cases hc : c = b.cid
  · subst hc
    by_cases hw : Hash b.bytes = b.cid
    · simp [Store.insert, hw]
    · simp [Store.insert, hw]; exact h
  · rw [insert_preserves_other Hash s hc]
    exact h

theorem merge_keeps_some (Hash : Bytes → Cid) (s : Store) (feed : List Block) {c : Cid}
    (h : (s c).isSome) : (s.merge Hash feed c).isSome := by
  induction feed generalizing s with
  | nil => simpa [merge_nil] using h
  | cons x xs ih =>
    exact ih (s.insert Hash x) (insert_keeps_some Hash s x h)

/-- **After merging a feed, every block in it is served, and what is served
verifies.** The feed's own bytes are not necessarily the bytes served — a later
block under the same CID wins — but whatever is served passes `serves_sound`, so
a recipient is never handed unchecked bytes. -/
theorem merge_serves (Hash : Bytes → Cid) (s : Store) (feed : List Block)
    (hs : s.Sound Hash) (hk : s.Keyed) (hf : ∀ b ∈ feed, b.wellFormed Hash) :
    ∀ b ∈ feed, ∃ b', s.merge Hash feed b.cid = some b' ∧ Hash b'.bytes = b.cid := by
  induction feed generalizing s with
  | nil => intro b hb; simp at hb
  | cons x rest ih =>
    intro b hb
    have hx : x.wellFormed Hash := hf x (by simp)
    have hrest : ∀ y ∈ rest, y.wellFormed Hash := fun y hy => hf y (by simp [hy])
    have hs' : (s.insert Hash x).Sound Hash := insert_sound Hash s hs hx
    have hk' : (s.insert Hash x).Keyed := insert_keyed Hash s hk
    rcases List.mem_cons.mp hb with hhead | hb
    · have hsome : ((s.insert Hash x).merge Hash rest b.cid).isSome := by
        rw [hhead]
        exact merge_keeps_some Hash (s.insert Hash x) rest
          (by rw [insert_serves_self Hash s hx]; rfl)
      obtain ⟨b', hb'⟩ := Option.isSome_iff_exists.mp hsome
      refine ⟨b', ?_, ?_⟩
      · rw [merge_cons]; exact hb'
      · exact serves_sound Hash ((s.insert Hash x).merge Hash rest)
          (merge_sound Hash (s.insert Hash x) hs' hrest)
          (merge_keyed Hash (s.insert Hash x) hk') hb'
    · have := ih (s.insert Hash x) hs' hk' hrest b hb
      obtain ⟨b', hb', hsound⟩ := this
      refine ⟨b', ?_, hsound⟩
      rw [merge_cons]; exact hb'

end KantP2P
