/-
# The room mailbox, proved

This is the Lean model of `kant-p2p/src/room.rs`, which is a port of
`Kant.Relay.Server` (the JS `Server` class and `server/relay.mjs`): one
append-only log per room, read with a cursor.

The relay stores lines it never parses. That is not laziness, it is the trust
model: a line certifies itself (`KantP2P.Wire.Msg.parse` recomputes the
witness), so a server that could parse would be a server whose opinion mattered.
Here that is a theorem about `post`: the mailbox appends the line it was given,
unchanged.

Proved here:

* `post_prefix` — posting only appends; nothing already in the room moves;
* `fetch_at_cursor` — a poll from the cursor you were last given returns exactly
  the new lines, no gaps and no repeats;
* `poll_steps` — polling in two steps returns the same lines as polling once;
* `window_complete` / `window_truncated` — a bounded window either serves the
  full tail (`truncated = false`) or says `truncated = true`; it never silently
  loses lines while claiming to be complete.

The `truncated` flag is the whole reason a lossy ring is safe rather than
silently wrong, so it gets a theorem rather than a comment.
-/
import KantP2P.Wire

namespace KantP2P

/-- A room line: text, opaque to the mailbox. -/
abbrev Line := List Char

/-- An unbounded mailbox, oldest first. The cursor is its length. -/
abbrev Mailbox := List Line

def post (m : Mailbox) (l : Line) : Mailbox := m ++ [l]

def cursor (m : Mailbox) : Nat := m.length

/-- Everything from `since` onwards. -/
def fetch (m : Mailbox) (since : Nat) : List Line := m.drop since

theorem cursor_post (m : Mailbox) (l : Line) : cursor (post m l) = cursor m + 1 := by
  simp [post, cursor]

theorem post_prefix (m : Mailbox) (l : Line) : m <+: post m l :=
  List.prefix_append ..

/-- The line just posted is the one a reader at the old cursor receives. -/
theorem fetch_at_cursor (m : Mailbox) (l : Line) : fetch (post m l) (cursor m) = [l] := by
  simp [fetch, post, cursor]

theorem fetch_append_of_le (m : Mailbox) {a b : Nat} (h : a ≤ b) :
    fetch m a = (fetch m a).take (b - a) ++ fetch m b := by
  unfold fetch
  calc List.drop a m
      = List.take (b - a) (List.drop a m) ++ List.drop (b - a) (List.drop a m) :=
        (List.take_append_drop _ _).symm
    _ = List.take (b - a) (List.drop a m) ++ List.drop (a + (b - a)) m := by
        rw [List.drop_drop]
    _ = List.take (b - a) (List.drop a m) ++ List.drop b m := by
        rw [Nat.add_sub_of_le h]

/-- Polling in two steps returns exactly what polling once returns: the first
poll's lines followed by the second's, with nothing missed or repeated. -/
theorem poll_steps (m : Mailbox) {a b : Nat} (h : a ≤ b) :
    fetch m a = (fetch m a).take (b - a) ++ fetch m b :=
  fetch_append_of_le m h

/-! ## The bounded window -/

/-- What remains after keeping the newest `keep` lines. -/
def window (m : Mailbox) (keep : Nat) : Mailbox := m.drop (m.length - keep)

/-- How many lines the window has already forgotten. -/
def dropped (m : Mailbox) (keep : Nat) : Nat := m.length - keep

/-- A fetch that reports loss instead of hiding it. -/
def fetchWindow (m : Mailbox) (keep : Nat) (since : Nat) : List Line × Bool :=
  if since < dropped m keep then (window m keep, true)
  else ((window m keep).drop (since - dropped m keep), false)

theorem window_complete (m : Mailbox) {keep since : Nat} (h : dropped m keep ≤ since) :
    (fetchWindow m keep since).2 = false ∧ (fetchWindow m keep since).1 = fetch m since := by
  have hnot : ¬ since < dropped m keep := Nat.not_lt.mpr h
  refine ⟨by simp [fetchWindow, hnot], ?_⟩
  simp only [fetchWindow, if_neg hnot]
  unfold window fetch dropped
  rw [List.drop_drop, Nat.add_sub_of_le (show List.length m - keep ≤ since from h)]

theorem window_truncated (m : Mailbox) {keep since : Nat} (h : since < dropped m keep) :
    (fetchWindow m keep since).2 = true := by
  simp [fetchWindow, h]

end KantP2P
