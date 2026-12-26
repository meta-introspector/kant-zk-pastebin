/-
The conformance runner: `lake exe kant-conformance <corpus>`.

See `KantP2P/Conformance.lean` for the format, and
`kant-p2p/tests/conformance.rs` for the Rust half of the same check.
-/
import KantP2P.Conformance

open KantP2P.Conformance

def main (args : List String) : IO UInt32 := do
  match args with
  | [path] =>
    let text ← IO.FS.readFile path
    for line in run text do
      IO.println line
    return 0
  | _ =>
    IO.eprintln "usage: kant-conformance <corpus.tsv>"
    return 2
