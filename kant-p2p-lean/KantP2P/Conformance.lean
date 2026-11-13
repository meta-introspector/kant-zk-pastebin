/-
# One format, two implementations

`kant-p2p/src/wire.rs` and `KantP2P/Wire.lean` are the same format written twice:
once in Rust, once in Lean so that it can be proved about. Two transcriptions
drift silently unless something compares them, so this module is the comparison.

`lake env lean --run Main.lean <corpus>` reads the tab-separated corpus at
`kant-p2p/testdata/conformance.tsv` and prints one line per record:

* `msg` records are a room, a sender, a sequence number and a body, in hex; the
  output is the line the model prints for them;
* `parse` records are a line; the output is `none`, or the fields the model
  recovers, in the same shape the Rust `Msg::parse` produces.

`kant-p2p/tests/conformance.rs` runs the same corpus through `wire.rs` and
requires the two outputs to be identical, byte for byte. That is the check that
the theorems in `Wire.lean` are about the code that actually runs.
-/
import KantP2P.Wire

namespace KantP2P.Conformance

open KantP2P

def hexToBytes (s : String) : Option Bytes := hexDecode s.toList

def bytesToHex (bs : Bytes) : String := String.mk (hexEncode bs)

/-- A recovered message, in the shape both implementations report it. -/
def render (m : Msg) : String :=
  "ok\t" ++ bytesToHex m.room ++ "\t" ++ bytesToHex m.sender ++ "\t"
    ++ bytesToHex m.canonSeq ++ "\t" ++ bytesToHex m.body

/-- Print one line for one corpus record. `skip` for a malformed record, which
is a bug in the corpus rather than in either implementation. -/
def runRecord (rec : String) : String :=
  match rec.splitOn "\t" with
  | ["msg", room, sender, seqf, body] =>
    match hexToBytes room, hexToBytes sender, hexToBytes seqf, hexToBytes body with
    | some r, some s, some q, some b =>
      -- The same range the Rust side has: a `u64` sequence, or nothing.
      match canonicalSeq q with
      | none => "error"
      | some _ => String.mk (Msg.print { room := r, sender := s, seq := q, body := b })
    | _, _, _, _ => "error"
  | ["parse", text] =>
    match Msg.parse text.toList with
    | none => "none"
    | some m => render m
  | _ => "skip"

/-- The records of a corpus, in order: blank lines and `#` comments removed. -/
def records (text : String) : List String :=
  (text.splitOn "\n").filter fun l => l ≠ "" && !l.startsWith "#"

def run (text : String) : List String := (records text).map runRecord

end KantP2P.Conformance
