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
| 2 | same README bytes? | hash join over `readme/<rel>` blocks | 181 pairs, 4 copies |
| 3 | same ref at the same oid? | inverted index, 0.1 s in python | 1,359 pairs |
| 4 | how similar, in numbers? | Jaccard over ref signatures: 0.0 s for 1,359 pairs | 766 pairs ≥ 0.5 |
| 5 | same repository, proven? | full ref map + pack stems + object counts, pairwise | the answer |

The measurements below add three tiers to the original plan — README (tier 2),
name parts and WordNet synonyms (measured, and *rejected* as a block, see the
next section).

Verification at tier 4 is affordable *because* the candidate set is small: at
6.9 µs/pair in python the 5.9k union of tiers 2 and 3 costs 40 ms; the same
per-pair cost applied to all 263.7M pairs would take 0.5 h. In Rust with
bitmap sketches a pair comparison drops to ~10–20 ns, which would put brute
force at roughly 3 s single-threaded — brute force is affordable, but it stays
quadratic, and the corpus grows.

## Names: parts, then WordNet — measured and demoted

`repo-words` splits every name into parts (`solana-solfunmeme` → 2,
`LocalAgent1` → 2, `atomspace-org` → 2), 14,871 distinct parts over 22,964
names, and expands each part into its WordNet synonyms: 155,287 lemmas loaded,
12,435 repositories (54%) gained at least one synonym, 56,050 synonym terms in
total. Then it measures what that buys, blocking on *any* shared key, with keys
held by more than `df` repositories skipped:

| blocking key | df ≤ | pairs | copies found | near-dups found |
|---|---|---|---|---|
| identical name | — | **4,519** | **354/413** | **650/766** |
| shared name part | 4 | 7,221 | 196/413 | 343/766 |
| shared name part | 16 | 46,533 | 344/413 | 599/766 |
| shared name part | 64 | 176,864 | 401/413 | 706/766 |
| shared part **or synonym** | 16 | 57,304 | 342/413 | 594/766 |
| shared README bytes | — | 181 | 4/413 | 9/766 |

Read down the parts column: to find even 401 of 413 copies, token blocking
proposes 176,864 pairs — 39× what identical name costs for *worse* recall, at
0.2% precision against name's 7.8%. Any shared token is not evidence of a
shared project: one common word is enough, and `test`/`api`/`docs` are in half
the corpus.

WordNet makes it strictly worse: +23% pairs (46,533 → 57,304) and two *fewer*
copies, because a synonym joins two posting lists into one wider bucket that
may exceed the cap, and because names are proper nouns and identifiers while
WordNet knows English. The expansion it produced for `build tools` is
`build-up, construct, make, progress, work-up`; for `bun` it is `roll`; for
`kiro arch` it is `arch(a), condescending, patronizing`. Where it does work it
is right (`alife bbs` → `bulletin-board`, `electronic-bulletin-board`), but
those are exactly the rare, low-df names that need no help.

So parts and synonyms are not a blocking key. They are a **query expansion**
layer: a `terms` list per repository in `words.json`, to be scored *inside* a
candidate set that names or refs already produced, and to expand a human's
search words when they type `documentation` and the repository says `manual`.
Scoring by part overlap is where they earn their place; proposing pairs is not.

## README: the one content signal that survives a dead repository

Of 22,964 repository blocks, **2,144 still exist on disk** and only **926** have
a README this tool can read: 1,072 survivors are bare mirrors whose README is
inside the pack, and 10,748 paths are gone entirely. That ratio is the argument
for tier 2 — a README left on disk is a README that will be gone, while a block
in the pool outlives the clone.

`repo-words --write-readme-blocks` now writes `readme/<rel>` for every README
it reads: 926 blocks, each within the same 4,096-byte budget, carrying the
address of the exact bytes, the address of the normalized text (so CRLF or a
trailing space cannot hide a copy), the byte count, the forty most frequent
content words, and the text head — 2,584 characters for the largest README in
the pool (155,741 bytes), marked `truncated: true`.

926 READMEs have 869 distinct addresses; 26 addresses are shared. The shared
ones say something the name index cannot:

- 12 repositories share one scaffolding README (`bakobiibizo`); 11 share a
  `solana.solfunmeme` README; 7 are `twilwa` templates — same author, same
  template, *different* repositories, which is why a shared README finds only
  4 of 413 true copies and must never be read as proof of a copy;
- 3 are `monoio` — `bytedance/monoio`, `DorianNiemiecSVRJS/monoio`,
  `meta-introspector/monoio` — a real fork chain, found by hashing rather than
  by comparing anything.

That is the honest split: **identical README is evidence of shared authorship,
not of a shared repository.** It is cheap enough to keep as its own signal, and
it is the only signal here that still works after the repository is deleted.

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
- **A shared README is not a copy.** 12 template repositories share one README
  and 11 share another; neither set is a duplicate. Only 4 of the 181
  README-sharing pairs are exact copies.
- **Only 4% of the pool has a README at all.** Any README-based verdict is a
  verdict about 926 repositories, not 22,964; the other 22,038 must be reported
  as "no README readable", never as "no match".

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

1. tier 3: emit the ref inverted index beside the content index, capped per
   posting list (largest posting today is 7, so no cap is needed yet);
2. tier 4: score candidates by Jaccard over `(ref, oid12)` sets and by shared
   pack stems, and keep the ≥0.5 tail;
3. tier 5: verify the tail by comparing full ref maps, and print the verdict
   with the counts behind it;
4. score part and synonym overlap *inside* that candidate set — the one use of
   `words.json` that the measurements support;
5. read the 1,072 bare repositories' READMEs out of their packs (zlib plus
   delta resolution, or a `git cat-file --batch` pass) and backfill
   `readme/<rel>` — this doubles README coverage without touching a single
   comparison;
6. surface the result as a section of the `shmem-repos` tile, next to the
   existing exact-copy clusters.

MinHash/LSH is not needed at this size and should wait until a single posting
list exceeds a few hundred repositories. WordNet can wait forever: the
measurements above say it belongs in a search box, not in a blocking index.

## Running it

```text
# WordNet 3.0, once (34 MB unpacked; parser reads index.* and data.*)
curl -sL https://wordnetcode.princeton.edu/3.0/WNdb-3.0.tar.gz | tar xz -C /mnt/data3/kant/wordnet

repo-words --pool http://127.0.0.1:8155 \
           --out /mnt/data3/kant/repo-index/words.json \
           --write-readme-blocks

# 22,964 blocks in 48 s → 3.1 MB artifact, 926 readme blocks
```
