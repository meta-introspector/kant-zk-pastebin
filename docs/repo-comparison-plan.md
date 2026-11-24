# Reducing the cost of comparing repository blocks

Status: measured on the live `repos` pool, 2026-11-24. N = 22,964 blocks.

The corpus has one block per git repository (`src/bin/repo-blocks.rs`) and two
content addresses per block (`src/bin/repo-cids.rs`). The open question is how
to ask "which of these repositories resemble each other" without paying for
every pair.

## The shape of the cost

| | pairs |
|---|---|
| all pairs of 22,964 blocks | **263,661,166** |
| pairs after blocking by normalized name | 4,519 |
| pairs sharing ≥1 identical `(ref, oid12)` | 1,359 |
| pairs that are exact copies (same record address) | 12,974 |
| … of which come from one cluster of empty repositories | 12,561 |

Three things follow.

1. **Name blocking is cheap but nearly blind to copies.** Blocking on the
   normalized name yields 4,519 pairs and recovers only 355 of the 12,974 true
   duplicate pairs — 2.7%. The misses are not noise: the largest duplicate
   cluster is 159 *empty* repositories whose names have nothing in common
   (`aeron-cluster-test`, `zartbot/blog`, `shards/shard05`). Names describe the
   project; content addresses describe the content.
2. **Exact duplicates need no blocking at all.** Equal record address is a hash
   join: one dictionary pass over N addresses, no pairs enumerated, full recall.
   Blocking is the wrong tool for an equality question.
3. **Near-duplicates need one cheap shared fact.** An inverted index over
   `(ref name, oid prefix)` — "these two are both at `refs/heads/main` =
   `202553bad938`" — produces 1,359 candidate pairs in 0.1 s, of which 766 reach
   Jaccard ≥ 0.5 on their full ref signatures. That is 0.0005% of the pair
   space, at full recall for "shares any identical ref".

## The ladder

Each tier is cheaper than the one below it and filters before it runs. Tiers 1
and 2 are already implemented; 3 is the next piece.

| tier | question | cost measured | candidates out |
|---|---|---|---|
| 0 | same block bytes? | sha256 at write time, free | 0 (every block carries its own path) |
| 1 | same record address? | hash join, O(N) | 522 copies |
| 2 | same ref at the same oid? | inverted index, 0.1 s in python | 1,359 pairs |
| 3 | how similar, in numbers? | Jaccard over ref signatures: 0.0 s for 1,359 pairs | 766 pairs ≥ 0.5 |
| 4 | same repository, proven? | full ref map + pack stems + object counts, pairwise | the answer |

Verification at tier 4 is affordable *because* the candidate set is small: at
6.9 µs/pair in python the 5.9k union of tiers 2 and 3 costs 40 ms; the same
per-pair cost applied to all 263.7M pairs would take 0.5 h. In Rust with
bitmap sketches a pair comparison drops to ~10–20 ns, which would put brute
force at roughly 3 s single-threaded — brute force is affordable, but it stays
quadratic, and the corpus grows.

## What the comparison must not pretend

- **Empty repositories dominate the duplicate counts.** 12,561 of 12,974
  duplicate pairs come from repositories with `refs_count == 0`. Report them as
  a separate class ("empty"), or one cluster will outrank every real mirror.
- **Blocks are truncated by budget.** 2,778 of 22,964 hit the 4 KiB ceiling and
  carry a prefix of their refs (`truncated: true`). A record address over a
  truncated record is the address *as stored*; two mirrors truncated at
  different points will not match. Say so when reporting a negative.
- **Names still matter for a different question.** Name blocking is the right
  index for "is this project already in the pool under another host", which is
  how `atproto` appears 35 times. Keep it, but do not expect it to find copies.

## Refresh cost

Fetching the facts is the expensive step: 22,964 blocks in 48 s over 24 threads,
against a 47 s full `repo-cids` pass. Both are dominated by transfer, not
hashing. So refresh incrementally instead:

1. compare the pool's `/health` block count with `index.blocks` (the tile
   already shows this drift and calls the index fresh/drifting/stale);
2. fetch and hash only the paths absent from `index.paths`;
3. leave the clusters to be rebuilt in full — 0.1 s — while skipping the
   per-block fetch.

That keeps a hourly refresh at the cost of the new blocks rather than the pool.

## Order of work

1. tier 2: emit the ref inverted index beside the content index, capped per
   posting list (largest posting today is 7, so no cap is needed yet);
2. tier 3: score candidates by Jaccard over `(ref, oid12)` sets and by shared
   pack stems, and keep the ≥0.5 tail;
3. tier 4: verify the tail by comparing full ref maps, and print the verdict
   with the counts behind it;
4. surface the result as a section of the `shmem-repos` tile, next to the
   existing exact-copy clusters.

MinHash/LSH is not needed at this size and should wait until a single posting
list exceeds a few hundred repositories.
