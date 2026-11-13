/-
# Proofs about the merged Rust p2p node

* `KantP2P/Wire.lean` — the envelope, the digest, the chat line;
* `KantP2P/Room.lean` — the append-only mailbox and its cursor;
* `KantP2P/Sync.lean` — the block store, insertion and feed merge;
* `KantP2P/Block.lean` — the protocol ids and leanp2p's Cid as the block key.
-/
import KantP2P.Wire
import KantP2P.Room
import KantP2P.Sync
import KantP2P.Block
