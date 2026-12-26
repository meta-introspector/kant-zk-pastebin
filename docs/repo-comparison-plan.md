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
| 2 | same README bytes? | hash join over `readme/<rel>` blocks | 2,415 pairs, 344 copies, 480 near |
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
| shared README bytes | — | 2,415 | 344/413 | 480/766 |

Read down the parts column: to find even 401 of 413 copies, token blocking
proposes 176,864 pairs — 39× what identical name costs for *worse* recall, at
0.2% precision against name's 7.8%. Any shared token is not evidence of a
shared project: one common word is enough, and `test`/`api`/`docs` are in half
the corpus.

README bytes, now that they are read out of the bare mirrors, are the strongest
of the three cheap signals: 2,415 pairs for 344 of 413 copies — 14.2% precision,
twice the name index's, at half its size.

And they compose. The three candidate sets together:

| ladder | pairs | copies found | near-dups found |
|---|---|---|---|
| identical name | 4,519 | 354/413 | 650/766 |
| ref postings (df ≤ 16) | 1,359 | **413/413** | **766/766** |
| identical README | 2,415 | 344/413 | 480/766 |
| **union of the three** | **6,526** | **413/413** | **766/766** |

6,526 pairs out of 264 million, and **no copy and no near-duplicate is missed
by any of the three**. The ref ladder alone is enough — it is exact by
construction — which is the useful part: the other two are what remains legible
when the refs are not, or when the repository is not. Name equality reaches 650
of the 766 near-duplicates for 4,519 pairs; README bytes reach 480 for 2,415.
Neither is redundant with the refs, and neither is a copy detector on its own.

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

The first version of this tool read only worktrees and found **926** READMEs in
22,964 repositories. That number was an artefact of where it looked: **21,050 of
the 22,114 repositories still on disk are bare mirrors**, and a bare mirror keeps
its README inside a packfile. `src/gitpack.rs` now reads them in-process — loose
objects, pack index v2, both delta encodings, no `git` subprocess — and checks
every object it returns against the id its tree named (`sha1("blob <len>\0" +
bytes)`), so a mis-parsed delta is a miss instead of a wrong block.

With that, **21,250 of 22,964 repositories have a README**: 20,325 out of packs,
925 from worktree files, in 797 s cold and 540 s warm with 64 workers. Every one
of those 20,325 packed blobs hashed to the oid its tree named, so they are the
objects git would hand back, not a plausible approximation. The remaining 1,714
are repositories with no README at the head commit or paths that are gone.
21,250 READMEs have 20,416 distinct addresses; **653 addresses are shared**, 69
of them by more than two repositories, covering 2,415 pairs.

`--write-readme-blocks` stores each as `readme/<rel>`, within the same
4,096-byte budget — the address of the exact bytes, the address of the
normalized text (so CRLF or a trailing space cannot hide a copy), the byte
count, the forty most frequent content words, and the text head (2,584
characters, `truncated: true` when the README is longer; the largest here is
155,741 bytes). A README left on disk is a README that will be gone, while a
block in the pool outlives the clone — and 91% of the pool's paths already went
that way once.

The shared addresses say something the name index cannot:

- 51 repositories share one scaffolding README (`Module-Registrar`,
  `itseasyjustsignup`, `Desktop-RTX3070` …) — one template, many projects;
- 14 share a `bakobiibizo` README, 11 a `solana.solfunmeme` one, 8 an LLVM-ish
  one (`llvm-project-bolt`, `hush-llvm`, `Giselle`), 7 the `twilwa` template:
  same author or same generator, *different* repositories — 2,071 of the 2,415
  README pairs are this, which is why a shared README must never be read as
  proof of a copy on its own;
- 3 are `monoio` — `bytedance/monoio`, `DorianNiemiecSVRJS/monoio`,
  `meta-introspector/monoio` — a real fork chain, found by hashing rather than
  by comparing anything.

That is the honest split: **identical README is evidence of shared authorship,
not of a shared repository** — 344 of its 2,415 pairs are exact copies and the
other 2,071 are one template used many times. Both facts are useful, and only
one of them is a duplicate. It is the only signal here that still works after
the repository is deleted.

## The service

The tool had one job as a batch: describe the corpus. It now has a second — keep
that description true while the github sync pulls — and that changes the design,
because a filesystem scan is the wrong trigger on this machine: `stat` costs
about 14 ms here, so 22,000 directories is minutes of waiting for news the pool
already has.

**The pool's block list is the change feed.** Every `repo/…` entry in
`GET /blocks` carries the CID of its current content, so a tick is:

1. list the pool — 0.1 s for 38,000 blocks;
2. diff `repo/…` path → CID against the previous tick;
3. for each new or changed repository: read its block, rebuild its words, read
   its README (worktree file or bare packfile), store `readme/<rel>` — only if
   the address is new; an unchanged README keeps the block it already has, so a
   repository that merely gained a branch costs no write;
4. save the index (`words-service.json`, written to a temporary and renamed) and
   stamp `service/repo-words`.

A quiet tick is one listing, one heartbeat, and no reads.

Measured: a full pass over 22,964 repositories takes **797 s** with 64 workers
and writes **21,250** `readme/<rel>` blocks; 0 failures. The index entry for each
repository is the same record the batch emits (`parts`, `terms`, `readme` with
both addresses, words, and the block address), so the two artifacts are
interchangeable for a reader.

The heartbeat is the freshness signal, at the same URL shape as any block:

```text
curl -s localhost:8155/block/service/repo-words
  at, ticks, interval, repos, readmes, from_pack,
  refreshed_last, refreshed_total, failures, seconds
```

`repo-words.service` in this repository's root runs it:

```text
cp repo-words.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now repo-words
```

Until that is installed it can run as a transient unit:

```text
systemd-run --user --unit=repo-words --collect --property=Restart=always \
  --property=WorkingDirectory=/mnt/data3/projects_real/pastebin \
  target/release/repo-words --watch 300 --jobs 64 \
  --roots /mnt/data1/git,/mnt/data3/git \
  --out /mnt/data3/kant/repo-index/words-service.json \
  --heartbeat service/repo-words
```

The service does not write `repo/` blocks — `repo-blocks` owns those. It follows
them: a repository the sync adds appears in the index within one interval (300
s by default), and a wasted tick costs nothing.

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
- **A shared README is not a copy.** 52 template repositories share one README
  and 14 share another; neither set is a duplicate. Only 344 of the 2,415
  README-sharing pairs are exact copies — say "same template" for the rest.
- **Not every repository has a README.** Any README-based verdict is a verdict
  about 21,250 repositories, not 22,964; the other 1,714 must be reported as "no
  README at the head commit", never as "no match".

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

## Queries: search, similarity, and the arrows out of a project

The index answers three questions now, all off `words-service.json`, all under a
second:

```text
repo-words --search diagonalize              # which projects answer these words
repo-words --similar github.com/.../diagonalize   # which projects look like this one
repo-words --imports github.com/.../diagonalize   # what its code imports, and who provides it
```

**Search** expands the query through WordNet the way `terms` expands a name, then
scores each project by the sum of `idf × weight` over the terms it carries, with
a name-substring bonus. Weights are the reason a project carries a word: a name
part 3, a synonym 1.5, a README word 1. `idf` is what keeps `test` from meaning
anything: a term in 10,000 of 22,964 projects contributes a twentieth of what a
term in 12 does. Measured: `--search diagonalize` answers *2* of 22,964 in 0.49 s
— `meta-introspector/…/diagonalize` at 41.6, `mdupont/tiles` at 9.4, the second
through a README word.

**Similarity** is a cosine over the same weighted, idf-scaled vectors, computed
only along the postings the target actually has, and it prints the terms that
carried each neighbour. This is where the index shows its edge honestly: the
diagonalize project has no README and a one-word name, so its whole vector is
`diagonalize` and `diagonalise`, and it has exactly one neighbour (0.208,
`mdupont/tiles`). A similarity that can only read names cannot answer "what else
diagonalizes".

**Imports** reads the head tree out of the object database — same reader, no git
subprocess — walks it skipping `node_modules`/`vendor`/`target`/`__pycache__`,
and extracts import statements per language (Python and Rust `use`, JS/TS
`from`/`require`, Go, Java, Ruby, C/C++ `#include`). It separates a project's own
modules from what it imports by checking each package against the file and
directory names in the same tree, then matches external package names against
repository names in the pool. Measured on diagonalize: 55 files, 26 source, 184
import statements, 19 of 43 packages external, its own `tasks`/`plan`/`jobs`/
`blueprint` correctly held out. On `mdupont/tiles`: 21 files at head, none of them
source — the honest answer is that a repository of nginx configs imports nothing.

## The import graph: who includes whom

The arrows are the semantics. A repository's name says what someone called it; a
README says what someone claimed; `import` says what the code cannot run
without, and that is a fact about the program, not the marketing.

- **Nodes are packages, not repositories.** Two hundred repositories can provide
  `serde`; the edge `mycrate → serde` is one arrow regardless. A repository is a
  position in that graph — its outgoing set is what it consumes, its incoming
  count is who depends on it.
- **"Consumer of the most packages"** is out-degree, and it is a kind of
  identity. A project with 40 external packages is a metaproject: a tile server,
  an orchestrator, a harness. A project with two is a library. Ranked corpus-
  wide, out-degree becomes a tool for finding the *integrators*, and in-degree
  finds the *substrate*.
- **The edge lands in a function, not a file.** A file that imports `numpy` and
  never calls it has no edge. The honest unit is the function: its coordinates
  are the packages it actually calls. Write the function's import set as its
  factorization — packages as primes — and two functions are similar when their
  factorizations overlap. That is the Galois-field reading the design wants: a
  field element is a function, its irreducible factors are its roots, similar
  functions share roots, and functions that share *no* root live in different
extensions even when they sit in the same repository. Names and READMEs are
  approximate; the root set is exact, which is why it should score, not block.
- **Deprecation is a cut, not a deletion.** An ecosystem on its way out (today:
  Go, Python, TypeScript) leaves the *main* graph but not the artifact. The
  repositories, their arrows and their `deps/<rel>` blocks stay; the leaderboards
  rank what remains and print how much was set aside, with its arrow count and
  what it still includes most. `--include-deprecated` folds everything back, and
  `--deprecate <langs>` (or an empty list) moves the line without re-reading a
  single blob. Nothing here deletes an edge, and no query depends on the cut
  being permanent.
- **Standard library has to be learned, not listed.** Python's `os` and Rust's
  `std` are imported by most of the corpus and provided by none of it; a curated
  list rots. The measurable rule, as implemented: a name imported ≥100 times and
  declared in under an eighth of those projects is furniture (a manifest is where
  a real dependency shows up), or a name that no repository provides and that sits
  in a quarter of the corpus. Either way the edge stays in the graph and carries a
  `stdlib?` marker — the rule ranks, it does not delete.

What that needs, in order:

1. **Manifests before source.** `Cargo.toml`, `requirements.txt`, `pyproject.toml`,
   `package.json`, `go.mod` at the head commit name the declared dependency set
   exactly, including the ones the code has not imported yet. Parse those first;
   they are small, stable, and they classify the language for free.
2. **A `deps/<rel>` block per project.** Out-edges as `(package, count, kind)`
   and the function table as `(function, packages)`, kept under the 4 KiB budget
   by capping functions per project and packages per function. Two blocks now
   describe one repository — the words block for prose, this one for structure —
   and the pool can already tell when either changes, because a block's CID is
   its content.
3. **The corpus pass.** Reading every head tree and every source blob is the
   expensive step (2,000 files per project is not typical but it happens). Run it
   behind the same watch loop, oldest-first, and let the service keep both
   artifacts current.
4. **A repository's language is what its source says.** The dominant source
   extension decides, and a manifest is only the fallback for a repository with
   no source of its own: a Go project with a `package.json` in a docs site is
   still Go, and TypeScript (`ts`/`tsx`, or a `package.json` that depends on the
   compiler) is labelled apart from JavaScript because the deprecation cut has to
   be able to name it.
5. **Then the questions get answers.** Which projects diagonalize: those whose
   functions share roots with diagonalize's functions, not those whose names
   contain the word. Who includes whom: the in-degree of `serde`, `ipld`, `nix`,
   `actix`. Who is the consumer of the most packages: out-degree rank, with
   stdlib excluded by the measured rule above.
6. **Score, do not block.** The roots are exact where they exist, so the import
   graph is the right *candidate generator* as well — but the measurements here
   say the cheap ladders already cover every copy (6,526 pairs, 413/413 copies),
   so the import layer should be spent on similarity, not on finding duplicates
   the refs already found.

### Measured: manifests and imports across the pool

Steps 1–3 above are done for the cheap half of the edge: manifests are parsed and
source imports are counted per repository, written to `deps.json` and mirrored
into `deps/<rel>` blocks. The function table is still the open half.

| measured | value |
| --- | --- |
| repositories read | 22,768 of 22,964 |
| package arrows | 3,710,097 |
| declared (manifest) | 492,486 |
| imported (source) | 3,381,042 |
| distinct package names | 2,179,901 |
| wall time, 64 jobs | 6,139 s (3.7 repos/s) |

The pass is resumable (`deps.json` is rewritten every 500 repositories via
tmp-and-rename) and a rerun without `--full` only reads what moved, so the
number to maintain is the incremental one, not the 6,139 s.

In-degree — who is included by the most projects (`--consumers --top 30`):

| repos | package | declared | imported | statements |
| ---: | --- | ---: | ---: | ---: |
| 7,189 | `os` | 8 | 7,188 | 161,620 |
| 6,364 | `sys` | 0 | 6,364 | 152,450 |
| 5,206 | `json` | 147 | 5,139 | 124,544 |
| 4,769 | `time` | 331 | 4,622 | 87,627 |
| 4,757 | `re` | 0 | 4,757 | 60,994 |
| 3,964 | `tempfile` | 1,244 | 3,666 | 35,363 |
| 3,680 | `pathlib` | 6 | 3,680 | 116,010 |
| 3,622 | `argparse` | 36 | 3,622 | 50,039 |
| 3,099 | `serde` | 3,074 | 2,584 | 89,364 |
| 3,035 | `collections` | 8 | 3,029 | 49,868 |
| 2,835 | `serde_json` | 2,822 | 1,747 | 35,472 |
| 2,606 | `typescript` | 2,598 | 122 | 1,614 |

The split between the two columns is the useful part. `os`, `sys`, `re`,
`collections`, `pathlib`, `__future__` are imported by thousands and declared by
none — that is what language furniture looks like from the outside, and it is
why the rule is measured: 20 names cleared it (imported ≥100 and declared
<12.5% of that, or no provider and used by ≥25% of the corpus) and are printed
with a `stdlib?` marker that never deletes an edge. `serde` and `typescript` sit
at the other end: declared by almost every user and imported by fewer, because a
manifest outlives the code that used it. `tempfile` (1,244 declared, 3,666
imported) is the boundary case that shows the threshold is doing work rather
than just finding the obvious ones.

Out-degree — the integrators, the projects that consume the most distinct
packages (`--integrators --top 20`):

| packages | project | lang | declared | imported | statements |
| ---: | --- | --- | ---: | ---: | ---: |
| 36,873 | `github.com/projectcalico/calico` | go | 394 | 36,537 | 99,951 |
| 34,694 | `github.com/oracle/terraform-provider-oci` | go | 64 | 34,631 | 201,778 |
| 31,884 | `github.com/rossoctl/cortex` | go | 146 | 31,749 | 72,222 |
| 26,718 | `github.com/ethereum-optimism/optimism` | go | 270 | 26,452 | 61,794 |
| 26,629 | `github.com/lox/tailscale` | javascript | 439 | 26,227 | 62,618 |
| 26,475 | `github.com/vllm-project/semantic-router` | javascript | 228 | 26,306 | 68,536 |
| 26,277 | `github.com/influxdata/telegraf` | go | 523 | 25,769 | 94,505 |
| 25,921 | `github.com/go-gitea/gitea` | go | 370 | 25,590 | 68,751 |
| 25,641 | `github.com/hashicorp/terraform` | go | 233 | 25,419 | 101,448 |
| 24,812 | `github.com/onflow/flow-go` | go | 359 | 24,466 | 70,417 |

High out-degree is the signature the design predicted: these are metaprojects —
providers, orchestrators, harnesses — not libraries. The counts are inflated by
Go's fully-qualified import paths (`github.com/projectcalico×6,624` and
`github.com/onsi×1,221` are one path each in the source, split at the second
slash), so compare within a language, not across.

What the numbers do not support yet, stated plainly:

- **No function column.** These are file-level arrows. The edge really lands in
  a function that calls the package, and that table is not built; until it is,
  `statements` is a proxy for how much code a project carries, not evidence that
  any particular function uses a package.
- **Names are one flat namespace.** `os` is Python's module, a Ruby `require`, and
  a Node builtin, and the corpus merges all three. The `declared in` column shows
  which manifests used a name, not which language the import came from.
- **Go and Java-style paths lose their tail.** Prefixes like `github.com/onsi` are
  counted as packages, so Go out-degree over-counts and Go in-degree under-counts
  relative to crates and npm names.
- **Still unparsed.** Java/.NET manifests (no in-tree manifest convention in the
  pool), plus README-fenced code sampled as prose.

## Order of work

1. tier 3: emit the ref inverted index beside the content index, capped per
   posting list (largest posting today is 7, so no cap is needed yet);
2. tier 4: score candidates by Jaccard over `(ref, oid12)` sets and by shared
   pack stems, and keep the ≥0.5 tail;
3. tier 5: verify the tail by comparing full ref maps, and print the verdict
   with the counts behind it;
4. score part and synonym overlap *inside* that candidate set — the one use of
   `words.json` that the measurements support;
5. surface the result as a section of the `shmem-repos` tile, next to the
   existing exact-copy clusters, reading `words-service.json` and the
   `service/repo-words` heartbeat for freshness;
6. ~~the import layer: manifests, `deps/<rel>` blocks, the corpus pass~~ — done
   for file-level arrows (measured above); next is the function table, where an
   edge is a function calling a package rather than a file importing it.

Done: the bare-mirror backfill (21,250 READMEs, tier 2), the service that keeps
it current, and the query layer (`--search`, `--similar`, `--imports`).

MinHash/LSH is not needed at this size and should wait until a single posting
list exceeds a few hundred repositories. WordNet can wait forever: the
measurements above say it belongs in a search box, not in a blocking index.

## Running it

```text
# WordNet 3.0, once (34 MB unpacked; parser reads index.* and data.*)
curl -sL https://wordnetcode.princeton.edu/3.0/WNdb-3.0.tar.gz | tar xz -C /mnt/data3/kant/wordnet

repo-words --pool http://127.0.0.1:8155 \
           --out /mnt/data3/kant/repo-index/words.json \
           --jobs 64

# 22,964 blocks, 21,250 readmes, 540 s warm → words.json (14.7 MB)

# the service (see below); first pass is the backfill, later ticks are diffs
repo-words --watch 300 --jobs 64 \
           --out /mnt/data3/kant/repo-index/words-service.json \
           --heartbeat service/repo-words

# queries, off the service's own index
repo-words --search diagonalize --top 10
repo-words --similar github.com/meta-introspector/ipld-car-ipc-shmem-linux-tasks/diagonalize
repo-words --imports github.com/meta-introspector/ipld-car-ipc-shmem-linux-tasks/diagonalize

# the package graph: the full pass writes deps.json, and the blocks mirror it
repo-words --deps --jobs 64 --roots /mnt/data1/git,/mnt/data3/git \
           --deps-out /mnt/data3/kant/repo-index/deps.json --write-deps-blocks

repo-words --consumers --top 30     # in-degree: who is included the most
repo-words --integrators --top 20   # out-degree: who consumes the most
```

Bare mirrors are not all named `X.git`: `…/ipld-car-ipc-shmem-linux-tasks/diagonalize`
is a bare repository with no suffix at all, which is why `gitpack::locate` decides
by `objects/` and `HEAD` rather than by the directory's name.
