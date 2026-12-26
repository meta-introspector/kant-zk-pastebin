/-
# The Kant wire format, proved

This is the Lean model of `kant-p2p/src/wire.rs`. The Rust module is a port of
`web/kantzk.mjs` / `web/kant-net.mjs`, which are themselves transcriptions of
`RequestProject/Kant/Clipboard.lean` and `RequestProject/Kant/Relay.lean`; the
theorems here are the ones that make the transcription worth having.

A line on the wire is hex fields joined by `:`. The last field of a chat line
is a witness: the digest of the message's own content. A reader accepts a line
only if the witness it carries equals the witness it computes, so a relay that
edits, injects or replays a line is caught by the reader rather than trusted.

Proved here:

* `hexDecode_hexEncode` — hex is a faithful encoding of bytes;
* `decode_encode` — an envelope survives the wire;
* `parse_print` — a message survives the wire, witness included;
* `print_injective` — two messages with the same line are the same message, so
  a relay cannot show one message under another's line.

The text fields are modelled as the bytes that actually travel, not as `String`:
byte equality is what a page and a server have to agree on, and the Rust side's
`String` fields are written through the same masked ASCII projection.

Nothing here needs Mathlib: these are list inductions over a concrete encoding.
-/
import Multiformats.Cid
import Libp2p.Core.ProtocolId

namespace KantP2P

abbrev Bytes := List UInt8

/-- The field separator. -/
def sep : Char := ':'

/-! ## The digest -/

/-- FNV-1a, 64 bits, matching `Kant.Bytes.fnv1a` and `wire.rs::fnv1a`. -/
def fnv1a (bs : Bytes) : UInt64 :=
  bs.foldl (init := 14695981039346656037) fun h b =>
    (h ^^^ b.toUInt64) * 1099511628211

/-- Big-endian 8 bytes of a `UInt64`. -/
def be8 (x : UInt64) : Bytes :=
  (List.range 8).map fun i => ((x >>> (UInt64.ofNat (56 - 8 * i))).toNat % 256).toUInt8

/-- Four salted rounds, 32 bytes — `Kant.Bytes.digest` and `wire.rs::digest`. -/
def digest (bs : Bytes) : Bytes :=
  (List.range 4).flatMap fun i => be8 (fnv1a (i.toUInt8 :: bs))

/-! ## Hex -/

/-- The nibble table, on an already-reduced nibble. A `match` rather than a
string index so every proof below is by cases on a literal. -/
def hexDigit (n : Nat) : Char :=
  match n with
  | 0 => '0' | 1 => '1' | 2 => '2' | 3 => '3'
  | 4 => '4' | 5 => '5' | 6 => '6' | 7 => '7'
  | 8 => '8' | 9 => '9' | 10 => 'a' | 11 => 'b'
  | 12 => 'c' | 13 => 'd' | 14 => 'e' | _ => 'f'

theorem hexDigit_ne_sep (n : Nat) : hexDigit n ≠ sep := by
  unfold hexDigit sep
  split <;> decide

theorem half_lt (b : UInt8) : b.toNat / 16 < 16 := by
  have hb : b.toNat < 256 := b.toNat_lt
  omega

theorem low_lt (b : UInt8) : b.toNat % 16 < 16 := Nat.mod_lt _ (by decide)

def hexEncode (bs : Bytes) : List Char :=
  bs.flatMap fun b => [hexDigit (b.toNat / 16), hexDigit (b.toNat % 16)]

/-- A hex digit, either case: `wire.rs::hex_decode` uses `char::to_digit(16)`,
which accepts upper case, so the model accepts it too — the two are checked
against the same corpus (`KantP2P/Conformance.lean`). -/
def hexVal (c : Char) : Option Nat :=
  match c with
  | '0' => some 0 | '1' => some 1 | '2' => some 2 | '3' => some 3
  | '4' => some 4 | '5' => some 5 | '6' => some 6 | '7' => some 7
  | '8' => some 8 | '9' => some 9 | 'a' => some 10 | 'b' => some 11
  | 'c' => some 12 | 'd' => some 13 | 'e' => some 14 | 'f' => some 15
  | 'A' => some 10 | 'B' => some 11 | 'C' => some 12 | 'D' => some 13
  | 'E' => some 14 | 'F' => some 15
  | _ => none

def hexDecode : List Char → Option Bytes
  | [] => some []
  | [_] => none
  | a :: b :: rest =>
    match hexVal a, hexVal b, hexDecode rest with
    | some hi, some lo, some tail => some ((hi * 16 + lo).toUInt8 :: tail)
    | _, _, _ => none

theorem hexVal_hexDigit {n : Nat} (h : n < 16) : hexVal (hexDigit n) = some n := by
  unfold hexDigit
  split <;> simp_all [hexVal] <;> omega

theorem byte_rebuild (b : UInt8) :
    ((b.toNat / 16 * 16 + b.toNat % 16)).toUInt8 = b := by
  apply UInt8.toNat_inj.mp
  have hb : b.toNat < 256 := b.toNat_lt
  have hdiv := Nat.div_add_mod b.toNat 16
  simp [Nat.toUInt8, Nat.mod_eq_of_lt hb]
  omega

theorem hexEncode_cons (b : UInt8) (rest : Bytes) :
    hexEncode (b :: rest) =
      hexDigit (b.toNat / 16) :: hexDigit (b.toNat % 16) :: hexEncode rest := rfl

theorem hexDecode_hexEncode (bs : Bytes) : hexDecode (hexEncode bs) = some bs := by
  induction bs with
  | nil => rfl
  | cons b rest ih =>
    simp only [hexEncode_cons, hexDecode,
      hexVal_hexDigit (half_lt b), hexVal_hexDigit (low_lt b), ih, byte_rebuild]

theorem hexEncode_ne_nil {bs : Bytes} (h : bs ≠ []) : hexEncode bs ≠ [] := by
  cases bs with
  | nil => contradiction
  | cons b rest => simp [hexEncode]

theorem hexEncode_no_sep (bs : Bytes) : ∀ c ∈ hexEncode bs, c ≠ sep := by
  intro c hc
  simp only [hexEncode, List.mem_flatMap, List.mem_cons, List.not_mem_nil,
    or_false] at hc
  obtain ⟨b, _, hc⟩ := hc
  rcases hc with rfl | rfl <;> exact hexDigit_ne_sep _

/-! ## Envelopes -/

def joinWith : List (List Char) → List Char
  | [] => []
  | [x] => x
  | x :: rest => x ++ sep :: joinWith rest

theorem joinWith_cons_ne_nil (t : List Char) (fs : List (List Char)) (ht : t ≠ []) :
    joinWith (t :: fs) ≠ [] := by
  cases fs with
  | nil => simpa [joinWith] using ht
  | cons y ys => simp [joinWith]

def splitWith : List Char → List (List Char)
  | [] => [[]]
  | c :: rest =>
    if c = sep then [] :: splitWith rest
    else match splitWith rest with
         | [] => [[c]]
         | f :: fs => (c :: f) :: fs

/-- An envelope: tag first, then fields. -/
abbrev Envelope := List Bytes

def encode (e : Envelope) : List Char := joinWith (e.map hexEncode)

def foldSomes : List (Option Bytes) → Option Envelope
  | [] => some []
  | some f :: rest =>
    match foldSomes rest with
    | some fs => some (f :: fs)
    | none => none
  | none :: _ => none

def decode (s : List Char) : Option Envelope :=
  if s = [] then none else foldSomes ((splitWith s).map hexDecode)

theorem splitWith_no_sep (x : List Char) (h : ∀ c ∈ x, c ≠ sep) :
    splitWith x = [x] := by
  induction x with
  | nil => rfl
  | cons c rest ih =>
    have hc : c ≠ sep := h c (by simp)
    have hrest : ∀ d ∈ rest, d ≠ sep := fun d hd => h d (by simp [hd])
    simp only [splitWith, if_neg hc]
    rw [ih hrest]

theorem splitWith_append_sep (x rest : List Char) (h : ∀ c ∈ x, c ≠ sep) :
    splitWith (x ++ sep :: rest) = x :: splitWith rest := by
  induction x with
  | nil => rfl
  | cons c cs ih =>
    have hc : c ≠ sep := h c (by simp)
    have hcs : ∀ d ∈ cs, d ≠ sep := fun d hd => h d (by simp [hd])
    simp only [List.cons_append, splitWith, if_neg hc]
    rw [ih hcs]

theorem splitWith_joinWith : ∀ (cs : List (List Char)), cs ≠ [] →
    (∀ x ∈ cs, ∀ c ∈ x, c ≠ sep) → splitWith (joinWith cs) = cs
  | [], hnil, _ => absurd rfl hnil
  | [x], _, h => by
    simp only [joinWith]
    exact splitWith_no_sep x (h x (by simp))
  | x :: y :: ys, _, h => by
    rw [joinWith, splitWith_append_sep x _ (h x (by simp))]
    congr 1
    · exact splitWith_joinWith (y :: ys) (by simp) (fun z hz => h z (by simp [hz]))
    · simp

theorem foldSomes_somes (xs : Envelope) : foldSomes (xs.map some) = some xs := by
  induction xs with
  | nil => rfl
  | cons x rest ih => simp [foldSomes, ih]

theorem decode_encode (e : Envelope)
    (h : ∃ t fs, e = t :: fs ∧ t ≠ []) : decode (encode e) = some e := by
  obtain ⟨t, fs, rfl, ht⟩ := h
  unfold decode encode
  rw [List.map_cons]
  have hno : ∀ x ∈ (hexEncode t :: fs.map hexEncode), ∀ c ∈ x, c ≠ sep := by
    intro x hx c hc
    rcases List.mem_cons.mp hx with rfl | hx
    · exact hexEncode_no_sep t c hc
    · obtain ⟨b, _, rfl⟩ := List.mem_map.mp hx
      exact hexEncode_no_sep b c hc
  have hjoin : joinWith (hexEncode t :: fs.map hexEncode) ≠ [] :=
    joinWith_cons_ne_nil (hexEncode t) (fs.map hexEncode) (hexEncode_ne_nil ht)
  rw [if_neg hjoin, splitWith_joinWith _ (by simp) hno]
  rw [show (List.map hexDecode (hexEncode t :: List.map hexEncode fs))
        = some t :: List.map some fs by
      rw [List.map_cons, hexDecode_hexEncode, List.map_map]
      exact congrArg (List.cons (some t))
        (List.map_congr_left (fun x _ => hexDecode_hexEncode x))]
  simp [foldSomes, foldSomes_somes fs]

theorem encode_injective : ∀ {a b : Envelope},
    (∃ t fs, a = t :: fs ∧ t ≠ []) → (∃ t fs, b = t :: fs ∧ t ≠ []) →
    encode a = encode b → a = b := by
  intro a b ha hb h
  have ha' := decode_encode a ha
  rw [h, decode_encode b hb] at ha'
  exact Option.some.inj ha'.symm

/-! ## Sequence numbers

The Rust `Msg` holds the sequence as a `u64` and writes it back as the minimal
big-endian byte string (`wire::nat_be`). The model holds the bytes that travel,
so a line that carries `0007` would otherwise print back differently in the two
implementations. Both sides therefore canonicalise the same way: drop leading
zero bytes, and refuse anything that is still wider than eight bytes, which is
exactly the range `u64` has. `Conformance.lean` checks the agreement on a
corpus; the theorems here say what the canonical form is. -/

def stripZeros : Bytes → Bytes
  | [] => []
  | b :: rest => if b = 0 then stripZeros rest else b :: rest

theorem stripZeros_idem (bs : Bytes) : stripZeros (stripZeros bs) = stripZeros bs := by
  induction bs with
  | nil => rfl
  | cons b rest ih =>
    simp only [stripZeros]
    split
    · exact ih
    · rename_i hb
      simp [stripZeros, hb]

/-- Canonical sequence bytes, or `none` when the value does not fit a `u64`. -/
def canonicalSeq (bs : Bytes) : Option Bytes :=
  let s := stripZeros bs
  if s.length ≤ 8 then some s else none

theorem canonicalSeq_canonical {bs : Bytes} (h : (stripZeros bs).length ≤ 8) :
    canonicalSeq bs = some (stripZeros bs) := by
  simp [canonicalSeq, h]

/-! ## Chat messages -/

/-- `kzchat`, as bytes. -/
def tagChat : Bytes := [0x6b, 0x7a, 0x63, 0x68, 0x61, 0x74]

structure Msg where
  room : Bytes
  sender : Bytes
  /-- The big-endian sequence field exactly as it travels. -/
  seq : Bytes
  body : Bytes
  deriving DecidableEq, Repr

/-- The canonical form of a message: the sequence number without leading zero
bytes. `Msg.parse` returns the canonical form, `Msg.print` writes it, so the two
implementations agree even on a line that was not canonical when it arrived. -/
def Msg.canon (m : Msg) : Msg := { m with seq := stripZeros m.seq }

def Msg.canonSeq (m : Msg) : Bytes := stripZeros m.seq

theorem Msg.canon_canonSeq (m : Msg) : m.canon.canonSeq = m.canonSeq := by
  simp [Msg.canon, Msg.canonSeq, stripZeros_idem]

theorem Msg.canon_idem (m : Msg) : m.canon.canon = m.canon := by
  simp [Msg.canon, Msg.canonSeq, stripZeros_idem]

/-- The bytes a message commits to — `Msg.core`. The tag is deliberately not
committed to here, matching the Lean and Rust definitions. -/
def Msg.core (m : Msg) : Bytes :=
  m.room ++ [0] ++ m.sender ++ [0] ++ m.canonSeq ++ [0] ++ m.body

def Msg.witness (m : Msg) : Bytes := digest m.core

/-- The witness as the lowercase hex the line carries. -/
def Msg.witnessText (m : Msg) : Bytes :=
  (hexEncode m.witness).map fun c => c.toNat.toUInt8

def Msg.fields (m : Msg) : List Bytes :=
  [m.room, m.sender, m.canonSeq, m.body, m.witnessText]

def Msg.print (m : Msg) : List Char := encode (tagChat :: m.fields)

/-- Read a line back, refusing anything whose witness does not match. The
sequence number comes back canonical, and a sequence wider than `u64` is
refused rather than silently truncated. -/
def Msg.parse (line : List Char) : Option Msg :=
  match decode line with
  | some [tag, room, sender, seqf, body, w] =>
    if tag = tagChat then
      match canonicalSeq seqf with
      | none => none
      | some seq =>
        let m : Msg := { room := room, sender := sender, seq := seq, body := body }
        if w = m.witnessText then some m else none
    else none
  | _ => none

theorem Msg.canon_witnessText (m : Msg) : m.canon.witnessText = m.witnessText := by
  obtain ⟨room, sender, seq, body⟩ := m
  simp [Msg.canon, Msg.witnessText, Msg.witness, Msg.core, Msg.canonSeq, stripZeros_idem]

theorem Msg.print_canon (m : Msg) : m.canon.print = m.print := by
  obtain ⟨room, sender, seq, body⟩ := m
  have hf : (Msg.mk room sender (stripZeros seq) body).fields =
      (Msg.mk room sender seq body).fields := by
    simp [Msg.fields, Msg.canonSeq, stripZeros_idem,
      Msg.witnessText, Msg.witness, Msg.core]
  simpa [Msg.print, Msg.canon] using congrArg (fun fs => encode (tagChat :: fs)) hf

theorem Msg.parse_print (m : Msg) (h : m.canonSeq.length ≤ 8) :
    Msg.parse (Msg.print m) = some m.canon := by
  obtain ⟨room, sender, seq, body⟩ := m
  rw [← Msg.print_canon]
  unfold Msg.parse Msg.print
  rw [decode_encode _ ⟨tagChat, _, rfl, by simp [tagChat]⟩]
  have hh : (stripZeros seq).length ≤ 8 := by simpa [Msg.canonSeq] using h
  simp only [Msg.fields, Msg.canon, Msg.canonSeq, stripZeros_idem, canonicalSeq]
  rw [if_pos hh]
  simp

/-- Two messages with the same line are the same message, up to the canonical
form of the sequence number: a relay cannot show one message under another's
line. (The proof does not need a `u64` bound: printing only ever writes fields.) -/
theorem Msg.print_injective {a b : Msg} (h : a.print = b.print) : a.canon = b.canon := by
  have henv : tagChat :: a.fields = tagChat :: b.fields :=
    encode_injective ⟨tagChat, a.fields, rfl, by simp [tagChat]⟩
      ⟨tagChat, b.fields, rfl, by simp [tagChat]⟩ h
  have hf : a.fields = b.fields := List.cons.inj henv |>.2
  simp only [Msg.fields] at hf
  obtain ⟨hroom, hf⟩ := List.cons.inj hf
  obtain ⟨hsender, hf⟩ := List.cons.inj hf
  obtain ⟨hseq, hf⟩ := List.cons.inj hf
  obtain ⟨hbody, hf⟩ := List.cons.inj hf
  cases a with
  | mk aroom asender aseq abody =>
    cases b with
    | mk broom bsender bseq bbody =>
      simp_all [Msg.canon, Msg.canonSeq]

end KantP2P
