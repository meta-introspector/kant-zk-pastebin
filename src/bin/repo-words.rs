//! `repo-words` — the parts of a repository's name, the synonyms those parts
//! have in WordNet, and the README it ships.
//!
//! The comparison plan (`docs/repo-comparison-plan.md`) measured why names
//! alone cannot find copies: the largest duplicate cluster is 159 *empty*
//! repositories with unrelated names. This tool builds the two name-side
//! signals that survive that lesson, and then reaches past names to content:
//!
//! * **parts** — `solana-solfunmeme` is two words, `LocalAgent1` is three,
//!   because a shared part is a far cheaper question than a shared name;
//! * **synonyms** — `docs`, `documentation`, `manual` are one concept in
//!   WordNet, and repositories that describe themselves with different words
//!   still describe the same thing;
//! * **README** — read from the working tree, hashed into an address, and
//!   (with `--write-readme-blocks`) stored as a `readme/<rel>` block so the
//!   text outlives the repository. 91% of the pool's `rel` paths no longer
//!   exist on disk; a README that stays on disk is a README that will be gone.
//!
//! ```text
//! repo-words --pool http://127.0.0.1:8155 --out /mnt/data3/kant/repo-index/words.json
//! repo-words --pool http://127.0.0.1:8155 --write-readme-blocks --out …/words.json
//! ```
//!
//! Bare repositories are counted as missing: their README lives inside the
//! pack, and reading it would mean inflating objects and resolving deltas —
//! not a job for a tool whose subject is words.

use kant_pastebin::gitpack::{self, Odb, RepoForm};
use kant_pastebin::paste_block::{get_block, put_block};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// A repository block holds at most this much, so a README block does too.
const BUDGET: usize = 4096;
/// Words kept per README: enough to block on, small enough to stay in budget.
const README_WORDS: usize = 40;
/// Where a part stops being a useful blocking key: `test`, `api`, `app`.
/// A key held by more than this many repositories proposes more pairs than it
/// removes. `--df-cap` overrides it.
const PART_DF_CAP: usize = 16;
/// Swept at the end of a run, so the cap is chosen from measurement.
const DF_SWEEP: &[usize] = &[4, 8, 16, 32, 64];
/// WordNet lemmas kept per part — the first senses only, not every sense.
const SENSES: usize = 2;

#[derive(Deserialize)]
struct BlockEntry {
    path: String,
    /// The pool's address for the block's current content: the change feed the
    /// service diffs against.
    #[serde(default)]
    cid: String,
}

#[derive(Deserialize, Default, Clone)]
struct Facts {
    #[serde(default)]
    name: String,
    #[serde(default)]
    rel: String,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    refs_count: u64,
}

/// lemma → the words of its first senses, per part of speech.
struct WordNet {
    senses: HashMap<String, Vec<Vec<String>>>,
    lemmas: usize,
}

impl WordNet {
    /// Reads the Princeton 3.0 `index.*` and `data.*` files. The formats are
    /// column-oriented and stable; the license header is the only thing that
    /// needs skipping.
    fn load(dir: &Path) -> Result<Self, String> {
        let mut offsets: HashMap<String, Vec<u64>> = HashMap::new();
        let mut by_offset: HashMap<String, Vec<String>> = HashMap::new();
        let mut lemmas = 0usize;

        for pos in ["noun", "verb", "adj", "adv"] {
            let index = std::fs::read_to_string(dir.join(format!("index.{pos}")))
                .map_err(|error| format!("{}/index.{pos}: {error}", dir.display()))?;
            for line in index.lines() {
                if line.starts_with(' ') || line.is_empty() {
                    continue;
                }
                let fields: Vec<&str> = line.split_whitespace().collect();
                // lemma pos synset_cnt p_cnt ptr_symbols… sense_cnt tagsense_cnt offsets…
                let pointers = fields.get(3).and_then(|n| n.parse::<usize>().ok());
                let Some(pointers) = pointers else { continue };
                let start = 6 + pointers;
                if fields.len() <= start {
                    continue;
                }
                let found: Vec<u64> = fields[start..]
                    .iter()
                    .take(SENSES)
                    .filter_map(|offset| offset.parse::<u64>().ok())
                    .collect();
                if !found.is_empty() {
                    lemmas += 1;
                    offsets.insert(fields[0].to_string(), found);
                }
            }

            let data = std::fs::read_to_string(dir.join(format!("data.{pos}")))
                .map_err(|error| format!("{}/data.{pos}: {error}", dir.display()))?;
            for line in data.lines() {
                if line.starts_with(' ') || line.is_empty() {
                    continue;
                }
                let fields: Vec<&str> = line.split_whitespace().collect();
                let Some(offset) = fields.first().and_then(|o| o.parse::<u64>().ok()) else {
                    continue;
                };
                // offset lex_filenum ss_type w_cnt word lex_id …
                let Some(count) = fields.get(3).and_then(|n| usize::from_str_radix(n, 16).ok())
                else {
                    continue;
                };
                let words: Vec<String> = fields[4..]
                    .chunks(2)
                    .take(count)
                    .filter_map(|pair| pair.first())
                    .map(|word| word.replace('_', "-"))
                    .collect();
                if !words.is_empty() {
                    by_offset.insert(format!("{offset}"), words);
                }
            }
        }

        let mut index: HashMap<String, Vec<Vec<String>>> = HashMap::with_capacity(lemmas);
        for (lemma, found) in offsets {
            let lists: Vec<Vec<String>> = found
                .iter()
                .filter_map(|offset| by_offset.get(&format!("{offset}")).cloned())
                .collect();
            if !lists.is_empty() {
                index.insert(lemma, lists);
            }
        }
        Ok(Self {
            senses: index,
            lemmas,
        })
    }

    /// Every word sharing a sense with `word`, minus `word` itself.
    fn synonyms(&self, word: &str) -> Vec<String> {
        let Some(lists) = self.senses.get(word) else {
            return Vec::new();
        };
        let mut out: BTreeSet<&str> = BTreeSet::new();
        for list in lists {
            for lemma in list {
                if lemma != word {
                    out.insert(lemma.as_str());
                }
            }
        }
        out.into_iter().map(str::to_string).collect()
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct RepoWords {
    /// The words the name is built from, in order.
    parts: Vec<String>,
    /// Parts plus the WordNet words for each part — what a shared-concept
    /// query matches on.
    terms: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    readme: Option<Readme>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Readme {
    /// Address of the README's exact bytes — the same file in two mirrors has
    /// one address.
    address: String,
    /// Address of the normalized text, so a CRLF checkout or a trailing space
    /// does not hide a copy.
    text: String,
    bytes: usize,
    name: String,
    /// `file` when it was a file in the worktree, `pack` when it came out of the
    /// mirror's packfile.
    source: String,
    /// Most frequent content words, for blocking when addresses differ.
    words: Vec<String>,
    /// The address the pool assigned to the `readme/<rel>` block. Path-salted,
    /// so it is the block's address, not the address of its bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    block: Option<String>,
}

#[derive(Serialize)]
struct Sandbox {
    at: u64,
    pool: String,
    blocks: usize,
    wordnet: WordNetReport,
    names: NameReport,
    blocking: Vec<BlockingVariant>,
    readmes: ReadmeReport,
    repos: BTreeMap<String, RepoWords>,
}

#[derive(Serialize)]
struct WordNetReport {
    dir: String,
    lemmas: usize,
}

#[derive(Serialize)]
struct NameReport {
    repos: usize,
    distinct_parts: usize,
    identical_name: usize,
    repos_with_synonyms: usize,
    synonym_terms: usize,
    examples: Vec<(String, Vec<String>)>,
}

#[derive(Serialize)]
struct BlockingVariant {
    kind: &'static str,
    /// Pairs sharing a blocking key, with the pair-generating keys capped.
    pairs: usize,
    /// Known copies that are not empty repositories: the case where a name
    /// could plausibly help.
    exact_hit: usize,
    exact_total: usize,
    /// Pairs at ≥ half their refs in common. A name-side signal is not
    /// expected to find these, and saying so is the point of measuring.
    near_hit: usize,
    near_total: usize,
}

#[derive(Serialize)]
struct ReadmeReport {
    /// Repositories whose directory is still on disk.
    on_disk: usize,
    bare_on_disk: usize,
    /// Repositories whose README was read, and from where.
    read: usize,
    from_file: usize,
    from_pack: usize,
    /// Paths in the pool with nothing behind them any more.
    gone: usize,
    /// On disk, but no README at the head commit.
    no_readme: usize,
    distinct_addresses: usize,
    /// Addresses shared by more than one repository, largest first.
    shared: Vec<SharedReadme>,
}

#[derive(Serialize, Deserialize)]
struct SharedReadme {
    address: String,
    count: usize,
    paths: Vec<String>,
}

// ── the service ─────────────────────────────────────────────────────────────
//
// The github sync keeps pulling repositories into `/mnt/data1/git` and writing
// their `repo/` blocks, so the index cannot be a one-off run. A filesystem scan
// is the wrong trigger here: `stat` on this mount costs ~14 ms, and 22,964
// directories is five minutes of waiting for news that the pool already has.
// The pool's own block list is the change feed — each `repo/` path carries the
// CID of its current content — so a tick diffs that list against the last one,
// refreshes only what moved, and reports its freshness in a block of its own.

/// What the service persists between ticks: the index, and the block CID each
/// entry was built from.
#[derive(Serialize, Deserialize)]
struct ServiceArtifact {
    v: u32,
    mode: String,
    at: u64,
    pool: String,
    interval: u64,
    ticks: u64,
    /// `repo/…` block path → the CID of the bytes it was built from.
    cids: BTreeMap<String, String>,
    readmes: ServiceReadmes,
    repos: BTreeMap<String, RepoWords>,
}

#[derive(Serialize, Deserialize, Default)]
struct ServiceReadmes {
    read: usize,
    from_file: usize,
    from_pack: usize,
    distinct_addresses: usize,
    shared: Vec<SharedReadme>,
}

/// Written every tick, so the tile can show that the index is alive and how far
/// behind the pool it is.
#[derive(Serialize)]
struct Heartbeat {
    v: u32,
    service: String,
    at: u64,
    interval: u64,
    ticks: u64,
    repos: usize,
    readmes: usize,
    from_pack: usize,
    refreshed_last: usize,
    refreshed_total: usize,
    failures: usize,
    seconds: f64,
}

fn service_readmes(repos: &BTreeMap<String, RepoWords>) -> ServiceReadmes {
    let mut summary = ServiceReadmes::default();
    let mut by_address: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, entry) in repos {
        let Some(readme) = entry.readme.as_ref() else {
            continue;
        };
        summary.read += 1;
        if readme.source == "pack" {
            summary.from_pack += 1;
        } else {
            summary.from_file += 1;
        }
        by_address
            .entry(readme.address.clone())
            .or_default()
            .push(rel.clone());
    }
    summary.distinct_addresses = by_address.len();
    summary.shared = by_address
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(address, paths)| SharedReadme {
            address,
            count: paths.len(),
            paths,
        })
        .collect();
    summary
        .shared
        .sort_by(|left, right| right.count.cmp(&left.count).then_with(|| left.address.cmp(&right.address)));
    summary
}

fn load_service(path: &str) -> Option<ServiceArtifact> {
    let body = std::fs::read(path).ok()?;
    let artifact: ServiceArtifact = serde_json::from_slice(&body).ok()?;
    if artifact.v != 1 {
        return None;
    }
    Some(artifact)
}

fn write_service(path: &str, artifact: &ServiceArtifact) -> Result<(), String> {
    let body = serde_json::to_vec(artifact).map_err(|error| format!("json: {error}"))?;
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    // Written beside the target and renamed, so a reader never sees half an
    // index while a tick is saving one.
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, &body).map_err(|error| format!("{}: {error}", temporary.display()))?;
    std::fs::rename(&temporary, path).map_err(|error| format!("{}: {error}", path.display()))
}

#[allow(clippy::too_many_arguments)]
fn service(
    pool: &str,
    out: &str,
    heartbeat_path: &str,
    roots: &[PathBuf],
    dictionary: &WordNet,
    interval: u64,
    once: bool,
    full: bool,
    jobs: usize,
    limit: usize,
) {
    let mut artifact = if full { None } else { load_service(out) };
    let resumed = artifact.is_some();
    let mut artifact = artifact.unwrap_or_else(|| ServiceArtifact {
        v: 1,
        mode: "service".to_string(),
        at: now(),
        pool: pool.to_string(),
        interval,
        ticks: 0,
        cids: BTreeMap::new(),
        readmes: ServiceReadmes::default(),
        repos: BTreeMap::new(),
    });
    eprintln!(
        "service: {} repositories known{}, pool {pool}, every {interval} s → {out}",
        artifact.repos.len(),
        if resumed { " (resumed)" } else { " (first pass)" }
    );
    let mut refreshed_total = 0usize;
    let mut failures_total = 0usize;
    loop {
        let started = std::time::Instant::now();
        artifact.ticks += 1;
        let mut refreshed = 0usize;
        let mut failed = 0usize;
        match list_entries(pool) {
            Err(error) => {
                failed += 1;
                eprintln!("list: {error}");
            }
            Ok(entries) => {
                let changed: Vec<BlockEntry> = entries
                    .into_iter()
                    .filter(|entry| entry.path.starts_with("repo/"))
                    .filter(|entry| artifact.cids.get(&entry.path) != Some(&entry.cid))
                    .take(limit)
                    .collect();
                let next = AtomicUsize::new(0);
                let done: Mutex<Vec<(String, String, String, RepoWords)>> = Mutex::new(Vec::new());
                let before = artifact.repos.clone();
                std::thread::scope(|scope| {
                    for _ in 0..jobs.min(changed.len().max(1)) {
                        scope.spawn(|| loop {
                            let at = next.fetch_add(1, Ordering::Relaxed);
                            if at >= changed.len() {
                                return;
                            }
                            let entry = &changed[at];
                            let facts: Facts = match get_block(pool, &entry.path)
                                .and_then(|bytes| {
                                    serde_ipld_dagcbor::from_slice(&bytes)
                                        .map_err(|error| format!("{}: {error}", entry.path))
                                }) {
                                Ok(facts) => facts,
                                Err(error) => {
                                    eprintln!("{error}");
                                    continue;
                                }
                            };
                            let (mut words, _) = words_for(&facts, dictionary);
                            if let Some(form) = roots.iter().find_map(|root| gitpack::locate(root, &facts.rel)) {
                                if let Some((name, bytes, packed)) = read_readme(&form) {
                                    let mut readme =
                                        readme_of(name, &bytes, if packed { "pack" } else { "file" });
                                    // A README that has not changed keeps the block it
                                    // was stored in; only new bytes cost a write.
                                    let previous = before.get(&facts.rel).and_then(|repo| {
                                        repo.readme.as_ref().map(|old| (old.address.clone(), old.block.clone()))
                                    });
                                    match previous {
                                        Some((address, Some(block))) if address == readme.address => {
                                            readme.block = Some(block)
                                        }
                                        _ => {
                                            let path = format!("readme/{}", facts.rel);
                                            match readme_block(&facts.rel, &readme, &bytes) {
                                                Ok(body) => match put_block(
                                                    pool,
                                                    &path,
                                                    &format!("README of {}", facts.rel),
                                                    &body,
                                                ) {
                                                    Ok(reply) => {
                                                        readme.block = Some(stored_cid(&reply))
                                                    }
                                                    Err(error) => eprintln!("{path}: {error}"),
                                                },
                                                Err(error) => eprintln!("{path}: {error}"),
                                            }
                                        }
                                    }
                                    words.readme = Some(readme);
                                }
                            }
                            done.lock().unwrap().push((
                                facts.rel.clone(),
                                entry.path.clone(),
                                entry.cid.clone(),
                                words,
                            ));
                        });
                    }
                });
                for (rel, path, cid, words) in done.into_inner().unwrap() {
                    artifact.repos.insert(rel, words);
                    artifact.cids.insert(path, cid);
                    refreshed += 1;
                    // A first pass over 20,000 mirrors is minutes of reading; the
                    // index is saved as it grows, so a restart resumes instead of
                    // starting over.
                    if refreshed % 500 == 0 {
                        artifact.readmes = service_readmes(&artifact.repos);
                        artifact.at = now();
                        if let Err(error) = write_service(out, &artifact) {
                            eprintln!("{out}: {error}");
                        }
                        eprintln!(
                            "  {refreshed} refreshed ({} known) in {:.1} s",
                            artifact.cids.len(),
                            started.elapsed().as_secs_f64()
                        );
                    }
                }
            }
        }
        artifact.readmes = service_readmes(&artifact.repos);
        artifact.at = now();
        artifact.interval = interval;
        refreshed_total += refreshed;
        failures_total += failed;
        if refreshed > 0 || artifact.ticks == 1 {
            if let Err(error) = write_service(out, &artifact) {
                eprintln!("{out}: {error}");
            }
        }
        let heartbeat = Heartbeat {
            v: 1,
            service: "repo-words".to_string(),
            at: artifact.at,
            interval,
            ticks: artifact.ticks,
            repos: artifact.repos.len(),
            readmes: artifact.readmes.read,
            from_pack: artifact.readmes.from_pack,
            refreshed_last: refreshed,
            refreshed_total,
            failures: failures_total,
            seconds: started.elapsed().as_secs_f64(),
        };
        match serde_ipld_dagcbor::to_vec(&heartbeat) {
            Ok(body) => {
                if let Err(error) =
                    put_block(pool, heartbeat_path, "repo-words service heartbeat", &body)
                {
                    eprintln!("{heartbeat_path}: {error}");
                }
            }
            Err(error) => eprintln!("heartbeat: {error}"),
        }
        eprintln!(
            "tick {}: {} of {} repositories refreshed, {} readmes ({} from packs), \
             {failed} failed in {:.1} s",
            artifact.ticks,
            refreshed,
            artifact.cids.len(),
            heartbeat.readmes,
            heartbeat.from_pack,
            started.elapsed().as_secs_f64()
        );
        if once {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(interval));
    }
}

// ---- queries -------------------------------------------------------------
//
// A project is a bag of weighted words: the name, the words the name is built
// from, the synonyms of those words, and the words of its README. Search and
// similarity are that one structure read two ways — search asks which projects
// answer a query, similarity asks which projects answer it the way one the
// caller already holds does.

const W_PART: f32 = 3.0;
const W_TERM: f32 = 1.5;
const W_README: f32 = 1.0;

struct Postings {
    df: usize,
    /// Repository index, and the strongest weight it carries the term with.
    repos: Vec<(u32, f32)>,
}

struct Features {
    index: HashMap<String, Postings>,
    rels: Vec<String>,
    /// Squared norm of each project's idf-weighted vector.
    norms: Vec<f32>,
}

/// A term carried by `df` projects out of `n` says something in proportion to
/// how few of them it is: `test` is free, `diagonalize` is not.
fn idf(n: usize, df: usize) -> f32 {
    (1.0 + n as f32 / df.max(1) as f32).ln()
}

fn tokens_of(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1)
        .map(|word| word.to_lowercase())
        .collect()
}

fn carry(raw: &mut HashMap<String, HashMap<u32, f32>>, term: &str, at: u32, weight: f32) {
    if term.len() < 2 {
        return;
    }
    // Case is not part of a word's meaning: `Galois` and `galois` are one term,
    // and a project that says both must not get two chances to match.
    let slot = raw
        .entry(term.to_lowercase())
        .or_default()
        .entry(at)
        .or_insert(0.0);
    if *slot < weight {
        *slot = weight;
    }
}

fn add_weight(vector: &mut HashMap<String, f32>, term: &str, weight: f32) {
    let slot = vector.entry(term.to_lowercase()).or_insert(0.0);
    if *slot < weight {
        *slot = weight;
    }
}

fn features(repos: &BTreeMap<String, RepoWords>) -> Features {
    let rels: Vec<String> = repos.keys().cloned().collect();
    let mut raw: HashMap<String, HashMap<u32, f32>> = HashMap::new();
    for (at, entry) in repos.values().enumerate() {
        let at = at as u32;
        for part in &entry.parts {
            carry(&mut raw, part, at, W_PART);
        }
        for term in &entry.terms {
            carry(&mut raw, term, at, W_TERM);
        }
        if let Some(readme) = &entry.readme {
            for word in &readme.words {
                carry(&mut raw, word, at, W_README);
            }
        }
    }
    let n = rels.len();
    let mut norms = vec![0f32; n];
    let mut index: HashMap<String, Postings> = HashMap::with_capacity(raw.len());
    for (term, carriers) in raw {
        let df = carriers.len();
        let scale = idf(n, df);
        let mut postings: Vec<(u32, f32)> = carriers.into_iter().collect();
        postings.sort_unstable_by_key(|(at, _)| *at);
        for (at, weight) in &postings {
            let weighted = weight * scale;
            norms[*at as usize] += weighted * weighted;
        }
        index.insert(
            term,
            Postings {
                df,
                repos: postings,
            },
        );
    }
    Features { index, rels, norms }
}

fn project_vector(entry: &RepoWords) -> HashMap<String, f32> {
    let mut vector = HashMap::new();
    for part in &entry.parts {
        add_weight(&mut vector, part, W_PART);
    }
    for term in &entry.terms {
        add_weight(&mut vector, term, W_TERM);
    }
    if let Some(readme) = &entry.readme {
        for word in &readme.words {
            add_weight(&mut vector, word, W_README);
        }
    }
    vector
}

fn search(repos: &BTreeMap<String, RepoWords>, query: &str, dictionary: &WordNet, top: usize) {
    let features = features(repos);
    let n = features.rels.len();
    let mut wanted: Vec<(String, f32)> = Vec::new();
    for token in tokens_of(query) {
        if !wanted.iter().any(|(term, _)| *term == token) {
            wanted.push((token.clone(), 1.0));
        }
        // A query is expanded with WordNet the same way a name is: "similar
        // projects" for diagonalize has to reach diagonalise too.
        for synonym in dictionary.synonyms(&token) {
            if !wanted.iter().any(|(term, _)| *term == synonym) {
                wanted.push((synonym, 0.5));
            }
        }
    }
    if wanted.is_empty() {
        fail("--search needs a word of at least two characters");
    }
    let needle = normalize_name(query);
    let mut hits: HashMap<u32, (f32, BTreeSet<String>)> = HashMap::new();
    for (term, query_weight) in &wanted {
        let Some(postings) = features.index.get(term) else {
            continue;
        };
        let scale = idf(n, postings.df) * query_weight;
        for (at, weight) in &postings.repos {
            let entry = hits.entry(*at).or_default();
            entry.0 += scale * weight;
            entry.1.insert(term.clone());
        }
    }
    if needle.len() >= 3 {
        for (at, rel) in features.rels.iter().enumerate() {
            let tail = rel.rsplit('/').next().unwrap_or(rel);
            if normalize_name(tail).contains(&needle) {
                let entry = hits.entry(at as u32).or_default();
                entry.0 += 6.0;
                entry.1.insert(format!("name:{tail}"));
            }
        }
    }
    let mut ranked: Vec<(f32, &str, BTreeSet<String>)> = hits
        .into_iter()
        .map(|(at, (score, terms))| (score, features.rels[at as usize].as_str(), terms))
        .collect();
    ranked.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.1.cmp(right.1))
    });
    println!(
        "{} of {} repositories answer \"{query}\"; top {}:",
        ranked.len(),
        n,
        ranked.len().min(top)
    );
    for (score, rel, terms) in ranked.iter().take(top) {
        let shown: Vec<&str> = terms.iter().take(6).map(String::as_str).collect();
        println!("{score:7.2}  {rel}");
        println!("         {}", shown.join(" "));
    }
}

fn similar(repos: &BTreeMap<String, RepoWords>, target: &str, top: usize) {
    let features = features(repos);
    let n = features.rels.len();
    let at = match features.rels.iter().position(|rel| rel == target) {
        Some(at) => at,
        None => {
            let matches: Vec<usize> = features
                .rels
                .iter()
                .enumerate()
                .filter(|(_, rel)| rel.ends_with(&format!("/{target}")) || rel.contains(target))
                .map(|(at, _)| at)
                .collect();
            match matches.len() {
                1 => matches[0],
                0 => fail(&format!("--similar: no repository matches {target}")),
                _ => fail(&format!(
                    "--similar: {target} matches {} repositories: {}",
                    matches.len(),
                    matches
                        .iter()
                        .take(6)
                        .map(|at| features.rels[*at].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    };
    let vector = project_vector(&repos[&features.rels[at]]);
    if vector.is_empty() {
        fail(&format!(
            "--similar: {} carries no words, terms or README — nothing to be similar to",
            features.rels[at]
        ));
    }
    let mut dots: HashMap<u32, f32> = HashMap::new();
    let mut reasons: HashMap<(u32, String), f32> = HashMap::new();
    for (term, weight) in &vector {
        let Some(postings) = features.index.get(term) else {
            continue;
        };
        let scale = idf(n, postings.df);
        for (other, other_weight) in &postings.repos {
            if *other as usize == at {
                continue;
            }
            let contribution = weight * other_weight * scale * scale;
            *dots.entry(*other).or_insert(0.0) += contribution;
            *reasons
                .entry((*other, term.clone()))
                .or_insert(0.0) += contribution;
        }
    }
    let own_norm = features.norms[at].sqrt();
    let mut ranked: Vec<(f32, &str)> = dots
        .into_iter()
        .map(|(other, dot)| {
            let other_norm = features.norms[other as usize].sqrt();
            let cosine = if own_norm > 0.0 && other_norm > 0.0 {
                dot / (own_norm * other_norm)
            } else {
                0.0
            };
            (cosine, features.rels[other as usize].as_str())
        })
        .collect();
    ranked.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.1.cmp(right.1))
    });
    println!("projects nearest {} (cosine over name parts, terms, README words):", features.rels[at]);
    for (cosine, rel) in ranked.iter().take(top) {
        let other = features.rels.iter().position(|candidate| candidate == rel).unwrap() as u32;
        let mut shared: Vec<(f32, String)> = reasons
            .iter()
            .filter(|((candidate, _), _)| *candidate == other)
            .map(|((_, term), contribution)| (*contribution, term.clone()))
            .collect();
        shared.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.1.cmp(&right.1))
        });
        let terms: Vec<String> = shared.iter().take(6).map(|(_, term)| term.clone()).collect();
        println!("{cosine:6.3}  {rel}");
        println!("         {}", terms.join(" "));
    }
}

const IMPORT_EXTENSIONS: &[&str] = &[
    "rs", "py", "js", "ts", "tsx", "jsx", "go", "java", "rb", "c", "h", "cc", "cpp", "hpp",
    "lua",
];
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "vendor",
    "target",
    "dist",
    "build",
    "__pycache__",                ".venv",
    "venv",
    "site-packages",
];
const MAX_WALK_FILES: usize = 4000;
const MAX_SOURCE_BYTES: usize = 512 * 1024;
/// The files that *declare* dependencies, as opposed to importing them. A
/// declared dependency is a promise the code may not have spent yet; it is the
/// exact set where the source is only the used subset.
const MANIFEST_NAMES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "Gemfile",
    "composer.json",
    "DESCRIPTION",
];

fn is_manifest(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    MANIFEST_NAMES.contains(&base)
        || (base.starts_with("requirements") && base.ends_with(".txt"))
}

fn walk_tree(
    db: &Odb,
    tree: &gitpack::Oid,
    prefix: &str,
    out: &mut Vec<(String, gitpack::Oid)>,
    files: &mut usize,
    depth: usize,
) {
    if depth > 12 || *files >= MAX_WALK_FILES {
        return;
    }
    let Some(entries) = db.tree(tree) else {
        return;
    };
    for (mode, name, oid) in entries {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match mode & 0o170000 {
            0o040000 => {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    walk_tree(db, &oid, &path, out, files, depth + 1);
                }
            }
            0o100000 => {
                *files += 1;
                let extension = path.rsplit('.').next().unwrap_or_default();
                if IMPORT_EXTENSIONS.contains(&extension) || is_manifest(&path) {
                    out.push((path, oid));
                }
            }
            _ => {}
        }
    }
}

fn split_quoted(line: &str) -> Option<&str> {
    for quote in ['"', '\''] {
        if let Some(start) = line.find(quote) {
            let rest = &line[start + 1..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

/// The packages a file says it uses: `(package, is_relative)`.
fn imports_of(path: &str, text: &str) -> Vec<(String, bool)> {
    let extension = path.rsplit('.').next().unwrap_or_default();
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("//") || line.starts_with('#') && extension != "c" && extension != "cpp"
            && extension != "h" && extension != "hpp"
        {
            continue;
        }
        match extension {
            "py" => {
                if let Some(rest) = line.strip_prefix("from ") {
                    let module = rest.split_whitespace().next().unwrap_or_default();
                    let relative = module.starts_with('.');
                    let root = module.trim_start_matches('.').split('.').next().unwrap_or("");
                    if !root.is_empty() {
                        out.push((root.to_string(), relative));
                    } else if relative {
                        out.push((".".to_string(), true));
                    }
                } else if let Some(rest) = line.strip_prefix("import ") {
                    for part in rest.split(',') {
                        let module = part.split_whitespace().next().unwrap_or_default();
                        if let Some(root) = module.split('.').next().filter(|root| !root.is_empty()) {
                            out.push((root.to_string(), false));
                        }
                    }
                }
            }
            "rs" => {
                let body = line
                    .strip_prefix("pub use ")
                    .or_else(|| line.strip_prefix("use "))
                    .or_else(|| line.strip_prefix("extern crate "));
                if let Some(body) = body {
                    // `use {a, b}` names no crate at all; `use foo::{bar}` names
                    // `foo`. Take the first identifier-shaped segment, not the
                    // first run of non-space characters.
                    let first = body
                        .trim_start_matches("::")
                        .split(|c: char| c == ':' || c == ';' || c == ' ')
                        .map(|segment| segment.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'))
                        .find(|segment| !segment.is_empty())
                        .unwrap_or_default();
                    let relative = matches!(first, "crate" | "self" | "super" | "std" | "core" | "alloc")
                        || line.starts_with("use crate");
                    if !first.is_empty() {
                        out.push((first.to_string(), relative));
                    }
                }
            }
            "js" | "ts" | "tsx" | "jsx" => {
                let spec = if line.contains("from ") {
                    line.split("from ").nth(1).and_then(split_quoted)
                } else if line.contains("require(") {
                    line.split("require(").nth(1).and_then(split_quoted)
                } else if let Some(rest) = line.strip_prefix("import ") {
                    split_quoted(rest)
                } else {
                    None
                };
                if let Some(spec) = spec {
                    // `@/lib` and `~/x` are path aliases into this project, not
                    // packages: only `@scope/name` names something installable.
                    let alias = (spec.starts_with('@') && !spec.contains('/'))
                        || spec.starts_with("@/")
                        || spec.starts_with("~/");
                    if spec.starts_with('.') || alias {
                        out.push((spec.to_string(), true));
                    } else {
                        let root = if spec.starts_with('@') {
                            spec.split('/').take(2).collect::<Vec<_>>().join("/")
                        } else {
                            spec.split('/').next().unwrap_or(spec).to_string()
                        };
                        out.push((root, false));
                    }
                }
            }
            "go" => {
                if let Some(spec) = split_quoted(line) {
                    if line.starts_with("import") || line.contains('"') {
                        let root = spec.split('/').take(2).collect::<Vec<_>>().join("/");
                        out.push((root, false));
                    }
                }
            }
            "java" => {
                if let Some(rest) = line.strip_prefix("import ") {
                    let rest = rest.strip_prefix("static ").unwrap_or(rest);
                    let path = rest.split(';').next().unwrap_or(rest).trim();
                    let root = path.split('.').take(2).collect::<Vec<_>>().join(".");
                    if !root.is_empty() {
                        out.push((root, false));
                    }
                }
            }
            "rb" => {
                if let Some(rest) = line
                    .strip_prefix("require ")
                    .or_else(|| line.strip_prefix("require_relative "))
                {
                    if let Some(spec) = split_quoted(rest) {
                        let relative = line.starts_with("require_relative") || spec.starts_with('.');
                        out.push((spec.to_string(), relative));
                    }
                }
            }
            "c" | "h" | "cc" | "cpp" | "hpp" => {
                if let Some(rest) = line.strip_prefix("#include") {
                    let rest = rest.trim();
                    if let Some(spec) = rest
                        .strip_prefix('<')
                        .and_then(|inner| inner.split('>').next())
                    {
                        out.push((spec.split('/').next().unwrap_or(spec).to_string(), false));
                    } else if let Some(spec) = rest
                        .strip_prefix('"')
                        .and_then(|inner| inner.split('"').next())
                    {
                        out.push((spec.to_string(), true));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The arrows out of one project: what its code imports, which of those are its
/// own modules, and which pool repositories provide the rest. This is the first
/// half of "who includes who" — the other half is running it over the corpus.
fn imports(
    roots: &[PathBuf],
    rel: &str,
    repos: Option<&BTreeMap<String, RepoWords>>,
    top: usize,
) {
    let form = roots
        .iter()
        .find_map(|root| gitpack::locate(root, rel))
        .unwrap_or_else(|| fail(&format!("--imports: no repository at {rel} under {roots:?}")));
    let (db, where_) = match &form {
        RepoForm::Worktree(dir) => (Odb::open(&dir.join(".git")), dir.clone()),
        RepoForm::Bare(dir) => (Odb::open(dir), dir.clone()),
    };
    let db = db.unwrap_or_else(|| fail(&format!("--imports: cannot open the object database of {where_:?}")));
    let Some(tree) = db.head_tree() else {
        fail(&format!("--imports: {rel} has no head commit this reader understands"));
    };
    let mut files = Vec::new();
    let mut walked = 0usize;
    walk_tree(&db, &tree, "", &mut files, &mut walked, 0);
    let mut counts: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    let mut read = 0usize;
    let mut local_modules: HashSet<String> = HashSet::new();
    for (path, _) in &files {
        // A manifest's stem is not a module: `Cargo` is not a package called
        // cargo, it is the word "cargo" written on a form.
        if is_manifest(path) {
            continue;
        }
        let stem = path.rsplit('/').next().unwrap_or(path).split('.').next().unwrap_or(path);
        local_modules.insert(stem.to_string());
        if let Some((dir, _)) = path.split_once('/') {
            local_modules.insert(dir.to_string());
        }
    }
    for (path, oid) in &files {
        let Some((kind, bytes)) = db.object(oid) else {
            continue;
        };
        if kind != 3 || bytes.len() > MAX_SOURCE_BYTES {
            continue;
        }
        read += 1;
        let text = String::from_utf8_lossy(&bytes);
        for (package, relative) in imports_of(path, &text) {
            let own = relative || local_modules.contains(&package);
            let entry = counts.entry(package).or_insert((0, own));
            entry.0 += 1;
        }
    }
    let mut ranked: Vec<(usize, String, bool)> = counts
        .into_iter()
        .map(|(package, (count, own))| (count, package, own))
        .collect();
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let external = ranked.iter().filter(|(_, _, own)| !own).count();
    println!(
        "{rel}\n{walked} files at the head commit, {read} of them source; {} import \
         statements, {external} of {} packages external",
        ranked.iter().map(|(count, _, _)| count).sum::<usize>(),
        ranked.len()
    );
    if ranked.is_empty() {
        println!("nothing in this project's code imports anything");
        return;
    }
    for (count, package, own) in ranked.iter().take(top.max(20)) {
        let arrow = if *own { "← own module" } else { "" };
        println!("{count:5}  {package:<28}{arrow}");
    }
    if let Some(repos) = repos {
        // A provider is a repository *named* like the package, not one that
        // merely has the word in its name: `json` is imported by half the
        // corpus and `json-schema-lean` is not the json library.
        println!("\nproviders in the pool:");
        let mut printed = 0;
        for (_, package, _) in ranked.iter().filter(|(_, _, own)| !own) {
            let needle = normalize_name(package.rsplit('/').next().unwrap_or(package));
            let mut providers: Vec<&str> = repos
                .iter()
                .filter(|(path, _)| {
                    let tail = path.rsplit('/').next().unwrap_or(path);
                    normalize_name(tail) == needle && path.as_str() != rel
                })
                .map(|(path, _)| path.as_str())
                .collect();
            if providers.is_empty() {
                continue;
            }
            providers.sort();
            println!(
                "  {package} → {} {}",
                providers.len(),
                providers.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            );
            printed += 1;
            if printed >= top {
                break;
            }
        }
        if printed == 0 {
            println!("  none of these packages is also a repository name in the pool");
        }
    }
}

// ── manifests: what a project declares ────────────────────────────────────

/// The strings inside quotes on a line, in order (`"a" 'b'` → `a`, `b`).
fn quoted_strings(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<char> = None;
    let mut buffer = String::new();
    for character in line.chars() {
        match current {
            Some(quote) => {
                if character == quote {
                    current = None;
                    out.push(std::mem::take(&mut buffer));
                } else {
                    buffer.push(character);
                }
            }
            None => {
                if character == '"' || character == '\'' {
                    current = Some(character);
                }
            }
        }
    }
    out
}

/// A dependency specifier reduced to the name: `numpy>=1.2` → `numpy`,
/// `requests[socks]==2` → `requests`.
fn py_name(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.starts_with('-') || spec.contains("://") || spec.starts_with('#') {
        return None;
    }
    let name = spec
        .split(|c: char| c == '[' || c == '<' || c == '>' || c == '=' || c == '!' || c == '~' || c == ';' || c == '(' || c == ' ')
        .next()
        .unwrap_or("")
        .trim();
    if name.is_empty() || name.eq_ignore_ascii_case("python") {
        return None;
    }
    Some(name.replace('_', "-").to_ascii_lowercase())
}

/// The top-level keys of one JSON object, found by name. Nested objects are
/// skipped, so `version` inside a dependency's `{ ... }` is not a package.
fn json_keys(text: &str, object_key: &str) -> Vec<String> {
    let needle = format!("\"{object_key}\"");
    let Some(found) = text.find(&needle) else {
        return Vec::new();
    };
    let rest = &text[found + needle.len()..];
    let Some(open) = rest.find('{') else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut buffer = String::new();
    let mut pending = false;
    for character in rest[open..].chars() {
        if in_string {
            if escaped {
                escaped = false;
                buffer.push(character);
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
                if depth == 1 {
                    pending = true;
                }
            } else if depth == 1 {
                buffer.push(character);
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                buffer.clear();
                pending = false;
            }
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            ':' if depth == 1 && pending => {
                out.push(std::mem::take(&mut buffer));
                pending = false;
            }
            character if !character.is_whitespace() => pending = false,
            _ => {}
        }
    }
    out
}

fn cargo_deps(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            section = header
                .split(']')
                .next()
                .unwrap_or(header)
                .trim()
                .to_lowercase();
            if let Some(name) = section.strip_prefix("dependencies.") {
                if !name.is_empty() {
                    out.push(name.to_string());
                }
            }
            continue;
        }
        if !section.contains("dependencies") {
            continue;
        }
        if let Some((key, _)) = line.split_once('=') {
            let name = key.trim().trim_matches('"').trim_matches('\'').trim();
            if !name.is_empty() && !name.contains(' ') {
                out.push(name.to_string());
            }
        }
    }
    out
}

fn pyproject_deps(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut collecting = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if collecting {
            for spec in quoted_strings(line) {
                if let Some(name) = py_name(&spec) {
                    out.push(name);
                }
            }
            collecting = !line.contains(']');
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            section = header
                .split(']')
                .next()
                .unwrap_or(header)
                .trim()
                .to_lowercase();
            continue;
        }
        let table = section == "tool.poetry.dependencies"
            || section == "tool.poetry.dev-dependencies"
            || section == "dependency-groups"
            || section.ends_with("optional-dependencies");
        if table {
            if line.contains('[') {
                for spec in quoted_strings(line) {
                    if let Some(name) = py_name(&spec) {
                        out.push(name);
                    }
                }
                collecting = !line.contains(']');
            } else if let Some((key, _)) = line.split_once('=') {
                let key = key.trim().trim_matches('"').trim_matches('\'');
                if let Some(name) = py_name(key) {
                    out.push(name);
                }
            }
            continue;
        }
        if section == "project" && line.starts_with("dependencies") && line.contains('[') {
            for spec in quoted_strings(line) {
                if let Some(name) = py_name(&spec) {
                    out.push(name);
                }
            }
            collecting = !line.contains(']');
        }
    }
    out
}

fn requirements_deps(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or("").trim();
            let line = line.split(" --").next().unwrap_or(line);
            py_name(line)
        })
        .collect()
}

fn go_deps(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("require (") {
            block = true;
            continue;
        }
        if block && line.starts_with(')') {
            block = false;
            continue;
        }
        let spec = if block {
            line
        } else if let Some(rest) = line.strip_prefix("require ") {
            rest
        } else {
            continue;
        };
        let module = spec.split_whitespace().next().unwrap_or("");
        if module.is_empty() || module.starts_with("//") {
            continue;
        }
        let name = module.split('/').take(3).collect::<Vec<_>>().join("/");
        if name.contains('.') {
            out.push(name);
        }
    }
    out
}

fn gemfile_deps(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("gem ") && !line.starts_with("gem(") {
                return None;
            }
            quoted_strings(line).into_iter().next()
        })
        .collect()
}

/// R's DESCRIPTION lists packages on indented continuation lines after the
/// field name: `Imports:` then `    pkg (>= 1.0), other`.
fn description_deps(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut collecting = false;
    for raw in text.lines() {
        if raw.starts_with(' ') || raw.starts_with('\t') {
            if collecting {
                for spec in raw.split(',') {
                    if let Some(name) = py_name(spec.split('(').next().unwrap_or(spec)) {
                        out.push(name);
                    }
                }
            }
            continue;
        }
        collecting = raw.starts_with("Imports:") || raw.starts_with("Depends:");
        if collecting {
            let rest = raw.split_once(':').map(|(_, rest)| rest).unwrap_or("");
            for spec in rest.split(',') {
                if let Some(name) = py_name(spec.split('(').next().unwrap_or(spec)) {
                    out.push(name);
                }
            }
        }
    }
    out
}

fn manifest_deps(path: &str, text: &str) -> (Vec<(String, String)>, Option<&'static str>) {
    let base = path.rsplit('/').next().unwrap_or(path);
    let (names, kind, lang) = match base {
        "Cargo.toml" => (cargo_deps(text), "rust", Some("rust")),
        "package.json" => {
            let mut names = json_keys(text, "dependencies");
            for key in ["devDependencies", "peerDependencies", "optionalDependencies"] {
                names.extend(json_keys(text, key));
            }
            // A package.json that depends on the compiler is a TypeScript
            // project; the label matters because TypeScript is deprecated
            // separately from JavaScript.
            let typed = names
                .iter()
                .any(|name| name == "typescript" || name.starts_with("typescript"));
            let lang = if typed { "typescript" } else { "javascript" };
            (names, "npm", Some(lang))
        }
        "pyproject.toml" => (pyproject_deps(text), "python", Some("python")),
        "go.mod" => (go_deps(text), "go", Some("go")),
        "Gemfile" => (gemfile_deps(text), "ruby", Some("ruby")),
        "composer.json" => {
            let mut names = json_keys(text, "require");
            names.extend(json_keys(text, "require-dev"));
            (names, "php", Some("php"))
        }
        "DESCRIPTION" => (description_deps(text), "r", Some("r")),
        _ if base.starts_with("requirements") => (requirements_deps(text), "python", Some("python")),
        _ => (Vec::new(), "", None),
    };
    (
        names
            .into_iter()
            .filter(|name| !name.is_empty())
            .map(|name| (name, kind.to_string()))
            .collect(),
        lang,
    )
}

/// TypeScript is its own label: an ecosystem can only be deprecated if it can
/// be named on its own.
fn language_of(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "rs" => "rust",
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "go" => "go",
        "java" => "java",
        "rb" => "ruby",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" => "c++",
        "lua" => "lua",
        _ => return None,
    })
}

/// What one repository declares and imports: the arrows out of it, measured at
/// its head commit. Own modules are excluded from the imported set before it is
/// recorded, so a package count is a package count.
#[derive(Serialize, Deserialize, Default, Clone)]
struct RepoDeps {
    #[serde(default)]
    lang: String,
    /// `(package, manifest kind)` pairs, deduplicated by package.
    #[serde(default)]
    declared: Vec<(String, String)>,
    /// External packages and how many import statements name them.
    #[serde(default)]
    imports: Vec<(String, u32)>,
    /// Files walked at the head commit, source files read, statements seen.
    #[serde(default)]
    files: u32,
    #[serde(default)]
    source: u32,
    #[serde(default)]
    statements: u32,
}

impl RepoDeps {
    fn external(&self) -> BTreeSet<&str> {
        self.declared
            .iter()
            .map(|(name, _)| name.as_str())
            .chain(self.imports.iter().map(|(name, _)| name.as_str()))
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
struct DepsArtifact {
    v: u32,
    at: u64,
    #[serde(default)]
    repos: BTreeMap<String, RepoDeps>,
    /// Languages whose ecosystems are being drained. Their repositories stay in
    /// the artifact and in `deps/<rel>` — the main graph leaves them out, the
    /// footnote counts them. Deprecation is a view, not a deletion, so an
    /// artifact written before this field existed still reads (serde default).
    #[serde(default = "default_deprecated")]
    deprecated: Vec<String>,
}

fn default_deprecated() -> Vec<String> {
    ["go", "python", "typescript"].iter().map(|s| s.to_string()).collect()
}

fn is_deprecated(deps: &RepoDeps, deprecated: &BTreeSet<&str>) -> bool {
    deprecated.contains(deps.lang.as_str())
}

fn load_deps(path: &str) -> Option<DepsArtifact> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_deps(path: &str, artifact: &DepsArtifact) -> Result<(), String> {
    let body = serde_json::to_vec(artifact).map_err(|error| format!("deps json: {error}"))?;
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, &body).map_err(|error| format!("{tmp}: {error}"))?;
    std::fs::rename(&tmp, path).map_err(|error| format!("{path}: {error}"))
}

fn repo_deps(form: &RepoForm) -> Option<RepoDeps> {
    let (db, _where) = match form {
        RepoForm::Worktree(dir) => (Odb::open(&dir.join(".git")), dir),
        RepoForm::Bare(dir) => (Odb::open(dir), dir),
    };
    let db = db?;
    let tree = db.head_tree()?;
    let mut files = Vec::new();
    let mut walked = 0usize;
    walk_tree(&db, &tree, "", &mut files, &mut walked, 0);

    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    // A manifest is a fallback, not the answer: a Go repository with a
    // package.json buried in a docs site is still Go, and the language label
    // decides which ecosystem a deprecation cut removes.
    let mut manifest_lang: Option<String> = None;
    for (path, oid) in &files {
        if !is_manifest(path) {
            continue;
        }
        let Some((kind, bytes)) = db.object(oid) else {
            continue;
        };
        if kind != 3 || bytes.len() > MAX_SOURCE_BYTES {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let (names, found) = manifest_deps(path, &text);
        if manifest_lang.is_none() {
            if let Some(found) = found {
                manifest_lang = Some(found.to_string());
            }
        }
        for (name, kind) in names {
            declared.entry(name).or_insert(kind);
        }
    }

    let mut local: HashSet<String> = HashSet::new();
    for (path, _) in &files {
        if is_manifest(path) {
            continue;
        }
        let stem = path.rsplit('/').next().unwrap_or(path).split('.').next().unwrap_or(path);
        local.insert(stem.to_string());
        if let Some((dir, _)) = path.split_once('/') {
            local.insert(dir.to_string());
        }
    }

    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut statements = 0u32;
    let mut source = 0u32;
    let mut extensions: BTreeMap<&str, u32> = BTreeMap::new();
    for (path, oid) in &files {
        if is_manifest(path) {
            continue;
        }
        let Some((kind, bytes)) = db.object(oid) else {
            continue;
        };
        if kind != 3 || bytes.len() > MAX_SOURCE_BYTES {
            continue;
        }
        source += 1;
        let extension = path.rsplit('.').next().unwrap_or_default();
        *extensions.entry(extension).or_insert(0) += 1;
        let text = String::from_utf8_lossy(&bytes);
        for (package, relative) in imports_of(path, &text) {
            if relative || local.contains(&package) {
                continue;
            }
            *counts.entry(package).or_insert(0) += 1;
            statements += 1;
        }
    }

    // Dominant source extension wins; the manifest is the tiebreak for a
    // repository of configuration and prose with no source of its own.
    let by_source = extensions
        .iter()
        .max_by_key(|(_, count)| **count)
        .and_then(|(name, _)| language_of(name));
    let lang = match by_source {
        Some(language) => language.to_string(),
        None => manifest_lang.unwrap_or_else(|| "unknown".to_string()),
    };

    let mut ranked: Vec<(String, u32)> = counts.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    Some(RepoDeps {
        lang,
        declared: declared.into_iter().collect(),
        imports: ranked,
        files: walked as u32,
        source,
        statements,
    })
}

/// The `deps/<rel>` block: the arrows out of one repository, named exactly as
/// manifests and source name them, trimmed to the same 4096-byte budget as
/// every other block. The totals stay in the block even when the list is cut,
/// so a capped block cannot be mistaken for a small project.
fn deps_block(rel: &str, deps: &RepoDeps) -> Vec<u8> {
    #[derive(Serialize)]
    struct Record<'a> {
        v: u32,
        rel: &'a str,
        lang: &'a str,
        declared: &'a [(String, String)],
        imports: &'a [(String, u32)],
        declared_total: usize,
        imports_total: usize,
        files: u32,
        source: u32,
        statements: u32,
    }
    let mut declared = deps.declared.len();
    let mut imports = deps.imports.len();
    loop {
        let body = Record {
            v: 1,
            rel,
            lang: &deps.lang,
            declared: &deps.declared[..declared],
            imports: &deps.imports[..imports],
            declared_total: deps.declared.len(),
            imports_total: deps.imports.len(),
            files: deps.files,
            source: deps.source,
            statements: deps.statements,
        };
        let encoded = serde_ipld_dagcbor::to_vec(&body).unwrap_or_default();
        if encoded.len() <= BUDGET || (declared == 0 && imports == 0) {
            return encoded;
        }
        if imports > declared {
            imports = imports.saturating_sub(imports / 8 + 1);
        } else {
            declared = declared.saturating_sub(declared / 8 + 1);
        }
    }
}

/// The corpus pass: locate every repository in the pool, walk its head tree,
/// read its manifests and source, and record the arrows out of it. Resumable —
/// the artifact is rewritten every few hundred repositories, and a rerun skips
/// what it already has unless `--full` says otherwise.
fn deps_batch(
    pool: &str,
    roots: &[PathBuf],
    out: &str,
    jobs: usize,
    limit: usize,
    full: bool,
    write_blocks: bool,
    deprecated: &[String],
) {
    let mut artifact = if full {
        DepsArtifact { v: 1, at: now(), repos: BTreeMap::new(), deprecated: deprecated.to_vec() }
    } else {
        load_deps(out).unwrap_or(DepsArtifact {
            v: 1,
            at: now(),
            repos: BTreeMap::new(),
            deprecated: deprecated.to_vec(),
        })
    };
    artifact.v = 1;
    artifact.deprecated = deprecated.to_vec();
    let known = artifact.repos.len();

    let entries = match list_entries(pool) {
        Ok(entries) => entries,
        Err(error) => fail(&format!("cannot list blocks: {error}")),
    };
    let existing: HashSet<String> = entries.iter().map(|entry| entry.path.clone()).collect();
    let mut pending: Vec<String> = entries
        .into_iter()
        .map(|entry| entry.path)
        .filter_map(|path| path.strip_prefix("repo/").map(|rel| rel.to_string()))
        .filter(|rel| !artifact.repos.contains_key(rel))
        .collect();
    pending.truncate(limit);
    eprintln!(
        "{} repositories in {pool}, {known} already measured, {} to read",
        artifact.repos.len() + pending.len(),
        pending.len()
    );
    if pending.is_empty() {
        write_deps(out, &artifact).unwrap_or_else(|error| fail(&error));
        return;
    }

    let started = std::time::Instant::now();
    let pending = std::sync::Arc::new(pending);
    let next = std::sync::Arc::new(AtomicUsize::new(0));
    let existing = std::sync::Arc::new(existing);
    let roots = std::sync::Arc::new(roots.to_vec());
    let pool_owned = std::sync::Arc::new(pool.to_string());
    let (sender, receiver) = std::sync::mpsc::channel::<(String, RepoDeps)>();

    let mut handles = Vec::new();
    for _ in 0..jobs.min(pending.len().max(1)) {
        let pending = pending.clone();
        let next = next.clone();
        let existing = existing.clone();
        let roots = roots.clone();
        let pool_owned = pool_owned.clone();
        let sender = sender.clone();
        handles.push(std::thread::spawn(move || loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if at >= pending.len() {
                return;
            }
            let rel = &pending[at];
            let Some(form) = roots.iter().find_map(|root| gitpack::locate(root, rel)) else {
                continue;
            };
            let Some(deps) = repo_deps(&form) else {
                continue;
            };
            if write_blocks || !existing.contains(&format!("deps/{rel}")) {
                let body = deps_block(rel, &deps);
                let _ = put_block(&pool_owned, &format!("deps/{rel}"), &format!("deps of {rel}"), &body);
            }
            if sender.send((rel.clone(), deps)).is_err() {
                return;
            }
        }));
    }
    drop(sender);

    let mut received = 0usize;
    let mut blocks = 0usize;
    for (rel, deps) in receiver {
        blocks += deps.external().len();
        artifact.repos.insert(rel, deps);
        received += 1;
        if received % 500 == 0 {
            let elapsed = started.elapsed().as_secs_f64();
            let rate = received as f64 / elapsed.max(0.001);
            let left = (pending.len() - received) as f64 / rate.max(0.001);
            eprintln!(
                "{received} of {} read in {elapsed:.0} s ({rate:.1}/s, {left:.0} s left), {} packages",
                pending.len(),
                artifact
                    .repos
                    .values()
                    .map(|deps| deps.external().len())
                    .sum::<usize>()
            );
            artifact.at = now();
            write_deps(out, &artifact).unwrap_or_else(|error| fail(&error));
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
    artifact.at = now();
    write_deps(out, &artifact).unwrap_or_else(|error| fail(&error));
    println!(
        "{} repositories measured, {blocks} package arrows, {} declared, {} imported, {} s → {out}",
        artifact.repos.len(),
        artifact.repos.values().map(|deps| deps.declared.len()).sum::<usize>(),
        artifact.repos.values().map(|deps| deps.imports.len()).sum::<usize>(),
        started.elapsed().as_secs()
    );
}

/// Who is included by the most: a ranking of packages by the number of projects
/// that name them, declared or imported. The standard library has to be learned,
/// not listed — a package that no repository in the pool provides and that most
/// of a language's projects use is the language's own runtime, so it is set
/// aside and counted separately rather than deleted.
fn consumers(artifact: &DepsArtifact, top: usize, include_deprecated: bool) {
    let deprecated: BTreeSet<&str> = artifact.deprecated.iter().map(String::as_str).collect();
    let (main, retired): (Vec<&RepoDeps>, Vec<&RepoDeps>) = artifact
        .repos
        .values()
        .partition(|deps| include_deprecated || !is_deprecated(deps, &deprecated));
    let mut declared_by: HashMap<String, usize> = HashMap::new();
    let mut imported_by: HashMap<String, usize> = HashMap::new();
    let mut users: HashMap<String, usize> = HashMap::new();
    let mut statements: HashMap<String, u64> = HashMap::new();
    let mut kinds: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for deps in &main {
        // A project that both declares and imports `serde` is still one user.
        for name in deps.external() {
            *users.entry(name.to_string()).or_insert(0) += 1;
        }
        for (name, kind) in &deps.declared {
            *declared_by.entry(name.clone()).or_insert(0) += 1;
            kinds.entry(name.clone()).or_default().insert(kind.clone());
        }
        for (name, count) in &deps.imports {
            *imported_by.entry(name.clone()).or_insert(0) += 1;
            *statements.entry(name.clone()).or_insert(0) += *count as u64;
        }
    }
    // Providers: repositories named like the package. `serde` has a provider in
    // the pool; `std` and `os` do not, whatever the vendored copies say.
    let mut provider_count: HashMap<String, usize> = HashMap::new();
    for rel in artifact.repos.keys() {
        let tail = rel.rsplit('/').next().unwrap_or(rel);
        provider_count
            .entry(normalize_name(tail))
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }
    let corpus = main.len().max(1);
    let mut ranked: Vec<(usize, String, usize, usize, u64)> = declared_by
        .keys()
        .chain(imported_by.keys())
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .map(|name| {
            let declared = declared_by.get(&name).copied().unwrap_or(0);
            let imported = imported_by.get(&name).copied().unwrap_or(0);
            let count = users.get(&name).copied().unwrap_or(0);
            let count_statements = statements.get(&name).copied().unwrap_or(0);
            (count, name, declared, imported, count_statements)
        })
        .collect();
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let providers = |name: &str| {
        let tail = normalize_name(name.rsplit('/').next().unwrap_or(name));
        provider_count.get(&tail).copied().unwrap_or(0)
    };
    let cut = if retired.is_empty() {
        String::new()
    } else {
        format!(
            " ({} in deprecated ecosystems kept out of this ranking: {})",
            retired.len(),
            artifact.deprecated.join(", ")
        )
    };
    println!(
        "{corpus} repositories{cut}, {} distinct package names; ranking by how many include them:\n",
        ranked.len()
    );
    println!("{:>6}  {:<34} {:>8} {:>8} {:>7}  {}", "repos", "package", "declared", "imported", "stmts", "declared in / provider");
    let mut shown = 0;
    let mut stdlib_candidates = 0;
    for (users, name, declared, imported, count) in &ranked {
        let provider = providers(name);
        // Two ways a name reads as language furniture: nobody declares it but
        // everybody imports it (the manifest is where a real dependency shows
        // up), or it has no provider repo and sits in a quarter of the corpus.
        // Advisory only — a name can be a real crate *and* a builtin elsewhere,
        // which is exactly why nothing is deleted on this signal.
        let rarely_declared = *imported >= 100 && *declared * 8 < *imported;
        let no_provider = provider == 0 && *users * 4 >= corpus;
        let stdlib = rarely_declared || no_provider;
        let kind = kinds
            .get(name)
            .map(|kinds| kinds.iter().cloned().collect::<Vec<_>>().join(","))
            .unwrap_or_else(|| "-".to_string());
        if stdlib {
            stdlib_candidates += 1;
            if shown < top {
                let why = if rarely_declared { "never declared" } else { "no provider" };
                println!("{users:>6}  {name:<34} {declared:>8} {imported:>8} {count:>7}  {kind} / {provider} provider(s), stdlib? ({why})");
                shown += 1;
            }
            continue;
        }
        if shown >= top {
            break;
        }
        println!("{users:>6}  {name:<34} {declared:>8} {imported:>8} {count:>7}  {kind} / {provider} provider(s)");
        shown += 1;
    }
    println!(
        "\n{stdlib_candidates} package names look like language furniture \
         (imported ≥100×, declared <12.5% of that, or no provider and used by ≥25% of the corpus); 
         candidates, not deletions"
    );
    deprecated_footnote(artifact, &retired);
}

/// Deprecation is a cut, not a delete: the repositories and their arrows stay in
/// the artifact and in `deps/<rel>`, and this prints how much was set aside so a
/// shrinking ecosystem is visible instead of invisible.
fn deprecated_footnote(artifact: &DepsArtifact, retired: &[&RepoDeps]) {
    if retired.is_empty() {
        return;
    }
    let arrows: usize = retired.iter().map(|deps| deps.external().len()).sum();
    let mut users: HashMap<&str, usize> = HashMap::new();
    for deps in retired {
        for name in deps.external() {
            *users.entry(name).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<(&str, usize)> = users.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));
    let sample: Vec<String> = ranked
        .iter()
        .take(5)
        .map(|(name, count)| format!("{name}×{count}"))
        .collect();
    println!(
        "\ndeprecated, not deleted: {} repositories in {} hold {arrows} arrows — still in \
         deps.json and deps/<rel>, out of the graph above; --include-deprecated folds them back",
        retired.len(),
        artifact.deprecated.join(", ")
    );
    if !sample.is_empty() {
        println!("      what they still include most: {}", sample.join(", "));
    }
}

/// The consumer of the most packages: out-degree rank. A metaproject has forty
/// external packages; a library has two.
fn integrators(artifact: &DepsArtifact, top: usize, include_deprecated: bool) {
    let deprecated: BTreeSet<&str> = artifact.deprecated.iter().map(String::as_str).collect();
    let (main, retired): (Vec<(&String, &RepoDeps)>, Vec<(&String, &RepoDeps)>) = artifact
        .repos
        .iter()
        .partition(|(_, deps)| include_deprecated || !is_deprecated(deps, &deprecated));
    let mut ranked: Vec<(usize, &str, &RepoDeps)> = main
        .into_iter()
        .map(|(rel, deps)| (deps.external().len(), rel.as_str(), deps))
        .filter(|(degree, _, _)| *degree > 0)
        .collect();
    ranked.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(right.1))
    });
    let cut = if retired.is_empty() {
        String::new()
    } else {
        format!(
            ", {} deprecated ({}) set aside",
            retired.len(),
            artifact.deprecated.join(", ")
        )
    };
    println!(
        "{} repositories with at least one package{cut}; ranking by distinct packages consumed:\n",
        ranked.len()
    );
    for (degree, rel, deps) in ranked.iter().take(top) {
        let sample: Vec<String> = deps
            .imports
            .iter()
            .take(6)
            .map(|(name, count)| format!("{name}×{count}"))
            .collect();
        println!(
            "{degree:>4}  {rel}  [{}] declared {} imported {} stmts {}",
            deps.lang,
            deps.declared.len(),
            deps.imports.len(),
            deps.statements
        );
        if !sample.is_empty() {
            println!("      {}", sample.join(", "));
        }
    }
    let retired: Vec<&RepoDeps> = retired.into_iter().map(|(_, deps)| deps).collect();
    deprecated_footnote(artifact, &retired);
}

fn main() {
    let mut pool = "http://127.0.0.1:8155".to_string();
    let mut out = "/mnt/data3/kant/repo-index/words.json".to_string();
    let mut wordnet = "/mnt/data3/kant/wordnet/dict".to_string();
    let mut index = "/mnt/data3/kant/repo-index/content.json".to_string();
    let mut roots = "/mnt/data1/git".to_string();
    let mut jobs = 16usize;
    let mut df_cap = PART_DF_CAP;
    let mut write_readme_blocks = false;
    let mut limit = usize::MAX;
    let mut watch = 0u64;
    let mut once = false;
    let mut full = false;
    let mut heartbeat = "service/repo-words".to_string();
    let mut out_given = false;
    let mut words_path = "/mnt/data3/kant/repo-index/words-service.json".to_string();
    let mut top = 20usize;
    let mut search_query: Option<String> = None;
    let mut similar_to: Option<String> = None;
    let mut imports_of: Option<String> = None;
    let mut deps_out = "/mnt/data3/kant/repo-index/deps.json".to_string();
    let mut run_deps = false;
    let mut write_deps_blocks = false;
    let mut show_consumers = false;
    let mut show_integrators = false;
    // Deprecated ecosystems: out of the main graph, still in the artifact.
    let mut deprecated = default_deprecated();
    let mut deprecate_given = false;
    let mut include_deprecated = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pool" => pool = args.next().unwrap_or_else(|| fail("--pool needs a url")),
            "--out" => {
                out = args.next().unwrap_or_else(|| fail("--out needs a path"));
                out_given = true;
            }
            "--watch" => {
                watch = args
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or_else(|| fail("--watch needs seconds"))
                    .max(1)
            }
            "--once" => once = true,
            "--full" => full = true,
            "--heartbeat" => {
                heartbeat = args.next().unwrap_or_else(|| fail("--heartbeat needs a path"))
            }
            "--wordnet" => wordnet = args.next().unwrap_or_else(|| fail("--wordnet needs a dir")),
            "--index" => index = args.next().unwrap_or_else(|| fail("--index needs a path")),
            "--roots" => roots = args.next().unwrap_or_else(|| fail("--roots needs paths")),
            "--limit" => {
                limit = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| fail("--limit needs a number"))
            }
            "--df-cap" => {
                df_cap = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--df-cap needs a number"))
                    .max(2)
            }
            "--jobs" => {
                jobs = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--jobs needs a number"))
                    .max(1)
            }
            "--write-readme-blocks" => write_readme_blocks = true,
            "--words" => {
                words_path = args.next().unwrap_or_else(|| fail("--words needs a path"))
            }
            "--top" => {
                top = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--top needs a number"))
                    .max(1)
            }
            "--search" => {
                search_query = Some(args.next().unwrap_or_else(|| fail("--search needs a query")))
            }
            "--similar" => {
                similar_to = Some(args.next().unwrap_or_else(|| fail("--similar needs a repository")))
            }
            "--imports" => {
                imports_of = Some(args.next().unwrap_or_else(|| fail("--imports needs a repository")))
            }
            "--deps" => run_deps = true,
            "--deps-out" => {
                deps_out = args.next().unwrap_or_else(|| fail("--deps-out needs a path"))
            }
            "--write-deps-blocks" => write_deps_blocks = true,
            "--consumers" => show_consumers = true,
            "--integrators" => show_integrators = true,
            "--deprecate" => {
                let list = args.next().unwrap_or_else(|| fail("--deprecate needs languages"));
                deprecated = list
                    .split(',')
                    .map(|lang| lang.trim().to_ascii_lowercase())
                    .filter(|lang| !lang.is_empty())
                    .collect();
                deprecate_given = true;
            }
            "--include-deprecated" => include_deprecated = true,
            "-h" | "--help" => {
                println!(
                    "repo-words — name parts, WordNet synonyms and README addresses\n\
                     \n\
                     --pool <url>\t\t shmem pool holding the repo blocks (default {pool})\n\
                     --out <file>\t\t JSON artifact to write\n\
                     --wordnet <dir>\t Princeton 3.0 dict directory\n\
                     --index <file>\t content index, for duplicate pairs (default {index})\n\
                     --roots <dirs>\t comma-separated repository roots (default {roots})\n\
                     --jobs <n>\t\t blocks in flight (default 16)\n\
                     --limit <n>\t\t stop after n blocks, for a trial run\n\
                     --df-cap <n>\t\t widest key used for blocking (default {df_cap})\n\
                     --watch <secs>\t run as a service: refresh changed blocks every secs\n\
                     --once\t\t\t one service pass, then exit\n\
                     --full\t\t\t service pass ignoring what it has already done\n\
                     --heartbeat <path>\t block the service writes its status to\n\
                     --write-readme-blocks\t store each README as a readme/<rel> block\n\
                     \n\
                     Queries, over the index the service writes:\n\
                     --words <file>\t index to query (default {words_path})\n\
                     --search <words>\t which projects answer these words\n\
                     --similar <rel>\t which projects look like this one (cosine)\n\
                     --imports <rel>\t what this project's code imports, and who provides it\n\
                     --top <n>\t\t results to show (default 20)\n\
                     \n\
                     The package graph, over the whole pool:\n\
                     --deps\t\t\t read every head tree: manifests and imports, resumable\n\
                     --deps-out <file>\t artifact to write and to read back (default {deps_out})\n\
                     --write-deps-blocks\t store each project as a deps/<rel> block\n\
                     --consumers\t\t which packages are included by the most projects\n\
                     --integrators\t\t which projects consume the most packages\n\
                     --deprecate <langs>\t ecosystems cut from the main graph, still stored\n\
                     \t\t\t (default go,python,typescript; empty string for none)\n\
                     --include-deprecated\t fold the deprecated ecosystems back in"
                );
                return;
            }
            other => fail(&format!("unknown argument: {other}")),
        }
    }

    let dictionary = match WordNet::load(Path::new(&wordnet)) {
        Ok(dictionary) => dictionary,
        Err(error) => fail(&format!("wordnet: {error}")),
    };
    eprintln!("wordnet: {} lemmas from {wordnet}", dictionary.lemmas);


    let root_list: Vec<PathBuf> = roots
        .split(',')
        .filter(|root| !root.trim().is_empty())
        .map(PathBuf::from)
        .collect();

    if let Some(query) = search_query {
        let artifact = load_service(&words_path).unwrap_or_else(|| {
            fail(&format!("--search: no index at {words_path}; run the service once first"))
        });
        search(&artifact.repos, &query, &dictionary, top);
        return;
    }
    if let Some(target) = similar_to {
        let artifact = load_service(&words_path).unwrap_or_else(|| {
            fail(&format!("--similar: no index at {words_path}; run the service once first"))
        });
        similar(&artifact.repos, &target, top);
        return;
    }
    if let Some(rel) = imports_of {
        let artifact = load_service(&words_path);
        imports(&root_list, &rel, artifact.as_ref().map(|artifact| &artifact.repos), top);
        return;
    }
    if show_consumers || show_integrators {
        let mut artifact = load_deps(&deps_out)
            .unwrap_or_else(|| fail(&format!("no package graph at {deps_out}; run --deps first")));
        // The artifact remembers what was deprecated when it was written; an
        // explicit --deprecate overrides that for this view only.
        if deprecate_given {
            artifact.deprecated = deprecated.clone();
        }
        if show_consumers {
            consumers(&artifact, top, include_deprecated);
        }
        if show_integrators {
            integrators(&artifact, top, include_deprecated);
        }
        return;
    }
    if run_deps {
        deps_batch(&pool, &root_list, &deps_out, jobs, limit, full, write_deps_blocks, &deprecated);
        return;
    }

    if once || watch > 0 {
        // A service keeps its own index: it is a snapshot of the pool, updated in
        // place, not the measured report a batch run writes.
        let out = if out_given {
            out
        } else {
            "/mnt/data3/kant/repo-index/words-service.json".to_string()
        };
        service(
            &pool,
            &out,
            &heartbeat,
            &root_list,
            &dictionary,
            watch,
            once,
            full,
            jobs,
            limit,
        );
        return;
    }

    let entries = match list_entries(&pool) {
        Ok(entries) => entries,
        Err(error) => fail(&format!("cannot list blocks: {error}")),
    };
    // What the pool already holds, by path: a README whose block is already
    // there needs no second write, and its address is the one to record.
    let existing: HashMap<String, String> = entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.cid.clone()))
        .collect();
    let mut paths: Vec<String> = entries
        .into_iter()
        .map(|entry| entry.path)
        .filter(|path| path.starts_with("repo/"))
        .collect();
    paths.truncate(limit);
    eprintln!("{} repository blocks in {pool}", paths.len());
    let started = std::time::Instant::now();

    let next = AtomicUsize::new(0);
    let failures = AtomicUsize::new(0);
    let fetched: Mutex<Vec<(String, Facts)>> = Mutex::new(Vec::with_capacity(paths.len()));

    std::thread::scope(|scope| {
        for _ in 0..jobs.min(paths.len().max(1)) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= paths.len() {
                    return;
                }
                let path = &paths[at];
                match get_block(&pool, path).and_then(|bytes| {
                    serde_ipld_dagcbor::from_slice::<Facts>(&bytes)
                        .map_err(|error| format!("{path}: {error}"))
                }) {
                    Ok(facts) => fetched.lock().unwrap().push((path.clone(), facts)),
                    Err(_) => {
                        failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    let mut facts = fetched.into_inner().unwrap();
    facts.sort_by(|left, right| left.0.cmp(&right.0));
    let blocks = facts.len();
    let fetched_at = started.elapsed();

    // ── name parts and synonyms ─────────────────────────────────────────────
    let mut repos: BTreeMap<String, RepoWords> = BTreeMap::new();
    let mut part_postings: HashMap<String, Vec<usize>> = HashMap::new();
    let mut term_postings: HashMap<String, Vec<usize>> = HashMap::new();
    let mut distinct_parts: BTreeSet<String> = BTreeSet::new();
    let mut synonym_terms = 0usize;
    let mut repos_with_synonyms = 0usize;
    let mut examples: Vec<(String, Vec<String>)> = Vec::new();
    let mut identical_name: HashSet<String> = HashSet::new();

    for (at, (_, facts)) in facts.iter().enumerate() {
        let (entry, expanded) = words_for(facts, &dictionary);
        synonym_terms += entry.terms.len().saturating_sub(entry.parts.len());
        if expanded {
            repos_with_synonyms += 1;
            if examples.len() < 12 && !entry.parts.is_empty() {
                let extra: Vec<String> = entry
                    .terms
                    .iter()
                    .filter(|term| !entry.parts.contains(term))
                    .cloned()
                    .collect();
                examples.push((entry.parts.join(" "), extra));
            }
        }
        for part in &entry.parts {
            distinct_parts.insert(part.clone());
            part_postings.entry(part.clone()).or_default().push(at);
        }
        for term in &entry.terms {
            term_postings.entry(term.clone()).or_default().push(at);
        }
        if !facts.name.is_empty() {
            identical_name.insert(normalize_name(&facts.name));
        }
        repos.insert(facts.rel.clone(), entry);
    }

    // ── READMEs ─────────────────────────────────────────────────────────────
    // Two kinds of repository keep their README in two different places: a
    // worktree as a file, a bare mirror inside a packfile. Both are read here,
    // in this process — a service that rescans every few minutes cannot start
    // a `git` per repository, and 90% of the pool is bare.
    let mut candidates: Vec<(usize, String, RepoForm)> = Vec::new();
    let mut on_disk = 0usize;
    let mut bare_on_disk = 0usize;
    for (at, (_, facts)) in facts.iter().enumerate() {
        for root in &root_list {
            let Some(form) = gitpack::locate(root, &facts.rel) else {
                continue;
            };
            on_disk += 1;
            if matches!(form, RepoForm::Bare(_)) {
                bare_on_disk += 1;
            }
            candidates.push((at, facts.rel.clone(), form));
            break;
        }
    }
    let located_at = started.elapsed();
    eprintln!(
        "{on_disk} repositories on disk ({bare_on_disk} bare), reading READMEs \
         (blocks {:.1} s, located {:.1} s)",
        fetched_at.as_secs_f64(),
        located_at.as_secs_f64()
    );

    let next = AtomicUsize::new(0);
    let read: Mutex<Vec<(String, Readme, Vec<u8>)>> = Mutex::new(Vec::new());
    let from_pack = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(candidates.len().max(1)) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= candidates.len() {
                    return;
                }
                let (_, rel, form) = &candidates[at];
                let Some((name, bytes, packed)) = read_readme(form) else {
                    continue;
                };
                if packed {
                    from_pack.fetch_add(1, Ordering::Relaxed);
                }
                let readme = readme_of(name, &bytes, if packed { "pack" } else { "file" });
                read.lock().unwrap().push((rel.clone(), readme, bytes));
            });
        }
    });
    let from_pack = from_pack.load(Ordering::Relaxed);
    eprintln!(
        "{} readmes in {:.1} s ({from_pack} from packs)",
        read.lock().map(|list| list.len()).unwrap_or(0),
        started.elapsed().as_secs_f64()
    );
    let mut readme_list = read.into_inner().unwrap();
    readme_list.sort_by(|left, right| left.0.cmp(&right.0));

    let mut address_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, readme, bytes) in &readme_list {
        address_paths
            .entry(readme.address.clone())
            .or_default()
            .push(rel.clone());
        if let Some(entry) = repos.get_mut(rel) {
            entry.readme = Some(readme.clone());
        }
        // The block for these bytes may already be in the pool from an earlier
        // run or from the service; writing it again costs 20,000 round trips for
        // no change.
        // A README whose block is already in the pool needs no second write: the
        // pool's own listing says where it is. `--write-readme-blocks` asks for
        // the write anyway, which is what a first run wants.
        let stored = existing.get(&format!("readme/{rel}")).cloned();
        let block = if write_readme_blocks || stored.is_none() {
            match readme_block(rel, readme, bytes) {
                Ok(body) => {
                    let path = format!("readme/{rel}");
                    match put_block(&pool, &path, &format!("README of {rel}"), &body) {
                        Ok(reply) => Some(stored_cid(&reply)),
                        Err(error) => {
                            eprintln!("{path}: {error}");
                            stored
                        }
                    }
                }
                Err(error) => {
                    eprintln!("readme/{rel}: {error}");
                    stored
                }
            }
        } else {
            stored
        };
        if let Some(entry) = repos.get_mut(rel) {
            if let Some(readme) = entry.readme.as_mut() {
                readme.block = block;
            }
        }
    }

    let mut shared: Vec<SharedReadme> = address_paths
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(address, paths)| SharedReadme {
            address,
            count: paths.len(),
            paths,
        })
        .collect();
    shared.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.address.cmp(&right.address))
    });

    // ── blocking: how many pairs each signal leaves to compare ──────────────
    let exact = duplicate_pairs(&index, &facts, false);
    let exact_nonempty = duplicate_pairs(&index, &facts, true);
    let near = near_pairs(&facts);
    let name_pairs = pairs_from(&facts, |facts| {
        if facts.name.is_empty() {
            Vec::new()
        } else {
            vec![normalize_name(&facts.name)]
        }
    });
    let part_pairs = pair_set(&part_postings, df_cap);
    let term_pairs = pair_set(&term_postings, df_cap);
    // A shared README is a content signal that needs no pairwise work at all:
    // the address is the answer.
    let located: HashMap<&str, usize> = facts
        .iter()
        .enumerate()
        .map(|(at, (_, facts))| (facts.rel.as_str(), at))
        .collect();
    let mut readme_pairs = HashSet::new();
    let mut by_address: HashMap<&str, Vec<usize>> = HashMap::new();
    for (rel, readme, _) in &readme_list {
        if let Some(at) = located.get(rel.as_str()) {
            by_address.entry(readme.address.as_str()).or_default().push(*at);
        }
    }
    for members in by_address.values() {
        for left in 0..members.len() {
            for right in left + 1..members.len() {
                let (a, b) = (members[left].min(members[right]), members[left].max(members[right]));
                readme_pairs.insert(((a as u64) << 32) | b as u64);
            }
        }
    }
    let blocking: Vec<BlockingVariant> = [
        ("identical name", &name_pairs),
        ("shared name part", &part_pairs),
        ("shared part or synonym", &term_pairs),
        ("identical README", &readme_pairs),
    ]
    .into_iter()
    .map(|(kind, pairs)| BlockingVariant {
        kind,
        pairs: pairs.len(),
        exact_hit: hit_count(pairs, &exact_nonempty),
        exact_total: exact_nonempty.len(),
        near_hit: hit_count(pairs, &near),
        near_total: near.len(),
    })
    .collect();
    eprintln!(
        "truth: {} copy pairs ({} with refs), {} near-duplicate pairs",
        exact.len(),
        exact_nonempty.len(),
        near.len()
    );
    for sweep in DF_SWEEP {
        let parts = pair_set(&part_postings, *sweep);
        let terms = pair_set(&term_postings, *sweep);
        eprintln!(
            "  df ≤ {sweep:<3} parts {:>8} pairs  copies {:>4}/{}  near {:>4}/{}   \
             parts+synonyms {:>8} pairs  copies {:>4}/{}  near {:>4}/{}",
            parts.len(),
            hit_count(&parts, &exact_nonempty),
            exact_nonempty.len(),
            hit_count(&parts, &near),
            near.len(),
            terms.len(),
            hit_count(&terms, &exact_nonempty),
            exact_nonempty.len(),
            hit_count(&terms, &near),
            near.len()
        );
    }

    let report = Sandbox {
        at: now(),
        pool: pool.clone(),
        blocks,
        wordnet: WordNetReport {
            dir: wordnet.clone(),
            lemmas: dictionary.lemmas,
        },
        names: NameReport {
            repos: repos.len(),
            distinct_parts: distinct_parts.len(),
            identical_name: identical_name.len(),
            repos_with_synonyms,
            synonym_terms,
            examples,
        },
        blocking,
        readmes: ReadmeReport {
            on_disk,
            bare_on_disk,
            read: readme_list.len(),
            from_file: readme_list.len() - from_pack,
            from_pack,
            gone: blocks - on_disk,
            no_readme: on_disk - readme_list.len(),
            distinct_addresses: repos
                .values()
                .filter_map(|repo| repo.readme.as_ref())
                .map(|readme| readme.address.clone())
                .collect::<BTreeSet<_>>()
                .len(),
            shared,
        },
        repos,
    };

    let body = match serde_json::to_vec(&report) {
        Ok(body) => body,
        Err(error) => fail(&format!("json: {error}")),
    };
    if let Some(parent) = Path::new(&out).parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            fail(&format!("{}: {error}", parent.display()));
        }
    }
    if let Err(error) = std::fs::write(&out, &body) {
        fail(&format!("{out}: {error}"));
    }
    let failed = failures.load(Ordering::Relaxed);
    eprintln!(
        "{} blocks, {} repos, {} pairs compared by name, {} readmes, {} shared, {} failed → {out} ({} KiB)",
        report.blocks,
        report.repos.len(),
        report.blocking[0].pairs,
        report.readmes.read,
        report.readmes.shared.len(),
        failed,
        body.len().div_ceil(1024)
    );
    for variant in &report.blocking {
        eprintln!(
            "  {:<24} {:>9} pairs  copies {:>4}/{}  near {:>4}/{}",
            variant.kind,
            variant.pairs,
            variant.exact_hit,
            variant.exact_total,
            variant.near_hit,
            variant.near_total
        );
    }
}

/// `solana-solfunmeme` → [solana, solfunmeme], `LocalAgent1` → [local, agent].
/// Digits end a word: `agent1` and `agent2` should share `agent`, not differ.
fn name_parts(name: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut previous: Option<char> = None;
    for character in name.chars() {
        let boundary = match previous {
            Some(prev) => {
                (!character.is_alphanumeric())
                    || (character.is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit()))
                    || (character.is_ascii_digit() && prev.is_alphabetic())
                    || (character.is_alphabetic() && prev.is_ascii_digit())
            }
            None => !character.is_alphanumeric(),
        };
        if boundary {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            if !character.is_alphanumeric() {
                previous = Some(character);
                continue;
            }
        }
        current.push(character.to_ascii_lowercase());
        previous = Some(character);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    let mut seen = BTreeSet::new();
    parts
        .into_iter()
        .filter(|part| part.len() >= 2 && part.chars().any(|c| c.is_alphabetic()))
        .filter(|part| seen.insert(part.clone()))
        .collect()
}

fn normalize_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn pairs_from(facts: &[(String, Facts)], keys: impl Fn(&Facts) -> Vec<String>) -> HashSet<u64> {
    let mut postings: HashMap<String, Vec<usize>> = HashMap::new();
    for (at, (_, facts)) in facts.iter().enumerate() {
        for key in keys(facts) {
            postings.entry(key).or_default().push(at);
        }
    }
    pair_set(&postings, usize::MAX)
}

/// Every pair inside a bucket, packed into one u64. Buckets above `df_cap`
/// are skipped: a word in half the corpus proposes more pairs than it removes.
fn pair_set<K>(postings: &HashMap<K, Vec<usize>>, df_cap: usize) -> HashSet<u64> {
    let mut pairs: HashSet<u64> = HashSet::new();
    for members in postings.values() {
        if members.len() < 2 || members.len() > df_cap {
            continue;
        }
        for left in 0..members.len() {
            for right in left + 1..members.len() {
                let (a, b) = (members[left].min(members[right]), members[left].max(members[right]));
                pairs.insert(((a as u64) << 32) | b as u64);
            }
        }
    }
    pairs
}

fn hit_count(pairs: &HashSet<u64>, truth: &HashSet<u64>) -> usize {
    truth.iter().filter(|pair| pairs.contains(pair)).count()
}

/// The known duplicate pairs: two blocks whose record content addresses match.
/// Empty repositories are kept — excluding them would flatter every recall
/// number this tool prints.
fn duplicate_pairs(index: &str, facts: &[(String, Facts)], nonempty_only: bool) -> HashSet<u64> {
    let at: HashMap<&str, usize> = facts
        .iter()
        .enumerate()
        .map(|(at, (path, _))| (path.as_str(), at))
        .collect();
    let Ok(body) = std::fs::read(index) else {
        eprintln!("{index}: not readable, recall is measured against nothing");
        return HashSet::new();
    };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else {
        eprintln!("{index}: not json");
        return HashSet::new();
    };
    let mut by_record: HashMap<&str, Vec<usize>> = HashMap::new();
    if let Some(records) = parsed.get("records").and_then(|value| value.as_object()) {
        for (path, address) in records {
            let Some(address) = address.as_str() else { continue };
            let Some(at) = at.get(path.as_str()) else { continue };
            if nonempty_only && facts[*at].1.refs_count == 0 {
                continue;
            }
            by_record.entry(address).or_default().push(*at);
        }
    }
    let mut pairs = HashSet::new();
    for members in by_record.values() {
        for left in 0..members.len() {
            for right in left + 1..members.len() {
                let (a, b) = (members[left].min(members[right]), members[left].max(members[right]));
                pairs.insert(((a as u64) << 32) | b as u64);
            }
        }
    }
    pairs
}

/// Pairs that share at least half their refs, found through an inverted index
/// on `(ref name, oid prefix)`. This is the content-side near-duplicate set the
/// name-side signals are measured against; it costs one pass and a few hundred
/// comparisons instead of 264 million.
fn near_pairs(facts: &[(String, Facts)]) -> HashSet<u64> {
    let signatures: Vec<HashSet<(&str, &str)>> = facts
        .iter()
        .map(|(_, facts)| {
            facts
                .refs
                .iter()
                .filter_map(|reference| {
                    let mut fields = reference.split_whitespace();
                    let name = fields.next()?;
                    let oid = fields.next()?;
                    Some((name, oid.get(..12).unwrap_or(oid)))
                })
                .collect()
        })
        .collect();
    let mut postings: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (at, signature) in signatures.iter().enumerate() {
        for key in signature {
            postings.entry(*key).or_default().push(at);
        }
    }
    let candidates = pair_set(&postings, 16);
    candidates
        .into_iter()
        .filter(|packed| {
            let (left, right) = ((*packed >> 32) as usize, (*packed & 0xffff_ffff) as usize);
            let shared = signatures[left].intersection(&signatures[right]).count();
            let union = signatures[left].len() + signatures[right].len() - shared;
            union > 0 && shared * 2 >= union
        })
        .collect()
}

/// README names worth trying, best first.
const README_NAMES: &[&str] = &[
    "README.md",
    "readme.md",
    "Readme.md",
    "README.markdown",
    "README.rst",
    "README",
    "README.txt",
    "readme.txt",
    "README.adoc",
    "README.org",
];

/// One repository's words: the parts of its name, in order, plus the WordNet
/// terms for them. The flag says whether the name gained any term at all.
fn words_for(facts: &Facts, dictionary: &WordNet) -> (RepoWords, bool) {
    let parts = name_parts(&facts.name);
    let mut terms: BTreeSet<String> = parts.iter().cloned().collect();
    let mut expanded = false;
    for part in &parts {
        for word in dictionary.synonyms(part) {
            if terms.insert(word) {
                expanded = true;
            }
        }
    }
    (
        RepoWords {
            parts,
            terms: terms.into_iter().collect(),
            readme: None,
        },
        expanded,
    )
}

fn readme_of(name: String, bytes: &[u8], source: &str) -> Readme {
    Readme {
        address: cid_v1_dag_cbor(bytes),
        text: cid_v1_dag_cbor(normalize_text(bytes).as_bytes()),
        bytes: bytes.len(),
        name,
        source: source.to_string(),
        words: top_words(bytes, README_WORDS),
        block: None,
    }
}

/// The README of a repository, whichever place it is stored in, with the name
/// it is stored under. The `bool` says whether it came out of a packfile.
///
/// A pack read is accepted only when its bytes hash to the object id the tree
/// named; `gitpack` checks that, so a mis-parsed delta becomes a miss here
/// rather than a wrong block in the pool.
fn read_readme(form: &RepoForm) -> Option<(String, Vec<u8>, bool)> {
    match form {
        RepoForm::Worktree(dir) => {
            let file = readme_file(dir)?;
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            Some((name, std::fs::read(file).ok()?, false))
        }
        RepoForm::Bare(dir) => {
            let readme = Odb::open(dir)?.readme()?;
            if !readme.verified {
                return None;
            }
            Some((readme.name, readme.bytes, true))
        }
    }
}

fn readme_file(dir: &Path) -> Option<PathBuf> {
    for name in README_NAMES {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    // `README-zh.md`, `README.es.md`, `readme.bak` — case-insensitive fallback.
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase().starts_with("readme"))
                .unwrap_or(false)
        })
        .filter(|path| path.is_file())
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// Lowercased, whitespace-collapsed text: two checkouts of one README that
/// differ in line endings or trailing spaces still hash alike.
fn normalize_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for character in text.chars().flat_map(|c| c.to_lowercase()) {
        if character.is_whitespace() {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(character);
        }
    }
    out
}

/// Frequent content words. Markdown punctuation, code fences and URLs are
/// noise here; a word has to appear at least twice and be a real word.
fn top_words(bytes: &[u8], keep: usize) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "this", "that", "with", "from", "you", "your", "are", "was", "will",
        "can", "not", "all", "any", "has", "have", "one", "use", "using", "used", "into", "out",
        "its", "our", "their", "them", "they", "than", "then", "when", "which", "also", "more",
        "most", "such", "some", "only", "other", "these", "those", "there", "here", "what", "who",
        "how", "why", "but", "get", "set", "via", "see", "may", "would", "should", "could", "make",
        "made", "just", "like", "run", "runs", "new", "now", "http", "https", "www", "com", "org",
    ];
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut word = String::new();
    let flush = |word: &mut String, counts: &mut HashMap<String, usize>| {
        if word.len() >= 4 && word.chars().all(|c| c.is_alphabetic()) && !STOP.contains(&word.as_str())
        {
            *counts.entry(std::mem::take(word)).or_default() += 1;
        } else {
            word.clear();
        }
    };
    for character in String::from_utf8_lossy(bytes).chars() {
        if character.is_alphanumeric() {
            word.push(character.to_ascii_lowercase());
        } else {
            flush(&mut word, &mut counts);
        }
    }
    flush(&mut word, &mut counts);
    let mut ranked: Vec<(String, usize)> = counts.into_iter().filter(|(_, n)| *n > 1).collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    ranked.into_iter().take(keep).map(|(word, _)| word).collect()
}

/// A README block: the text head, the words, and the addresses. Trimmed to
/// the same 4096-byte budget as every other block rather than split, because a
/// README's first page is what identifies it.
/// `put_block` answers with the pool's JSON reply. The address is the `cid`
/// field; storing the whole reply in every entry would be noise that reads like
/// an address.
fn stored_cid(reply: &str) -> String {
    #[derive(Deserialize)]
    struct Reply {
        cid: String,
    }
    serde_json::from_str::<Reply>(reply)
        .map(|reply| reply.cid)
        .unwrap_or_else(|_| reply.trim().to_string())
}

fn readme_block(rel: &str, readme: &Readme, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let text = String::from_utf8_lossy(bytes).to_string();
    let mut keep = text
        .char_indices()
        .map(|(at, _)| at)
        .take_while(|at| *at <= 2600)
        .last()
        .unwrap_or(0);
    loop {
        let body = Record {
            v: 1,
            rel,
            name: &readme.name,
            address: &readme.address,
            text: &readme.text,
            bytes: readme.bytes,
            words: &readme.words,
            truncated: keep < text.len(),
            head: &text[..keep],
        };
        let encoded = match serde_ipld_dagcbor::to_vec(&body) {
            Ok(encoded) => encoded,
            Err(error) => return Err(format!("cbor: {error}")),
        };
        if encoded.len() <= BUDGET || keep == 0 {
            return Ok(encoded);
        }
        keep -= keep / 8 + 1;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
    }
}

#[derive(Serialize)]
struct Record<'a> {
    v: u32,
    rel: &'a str,
    name: &'a str,
    address: &'a str,
    text: &'a str,
    bytes: usize,
    words: &'a [String],
    truncated: bool,
    head: &'a str,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

fn list_entries(pool: &str) -> Result<Vec<BlockEntry>, String> {
    let body = http_get(&format!(
        "{}/blocks?limit=1000000",
        pool.trim_end_matches('/')
    ))?;
    serde_json::from_slice(&body).map_err(|error| format!("blocks json: {error}"))
}

fn list_blocks(pool: &str) -> Result<Vec<String>, String> {
    Ok(list_entries(pool)?
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

fn http_get(url: &str) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    let authority = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("url must be http://…: {url}"))?;
    let (authority, path) = match authority.split_once('/') {
        Some((authority, rest)) => (authority.to_string(), format!("/{rest}")),
        None => (authority.to_string(), "/".to_string()),
    };
    let address = if authority.contains(':') {
        authority.clone()
    } else {
        format!("{authority}:80")
    };
    let mut stream =
        std::net::TcpStream::connect(&address).map_err(|error| format!("connect {address}: {error}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .map_err(|error| error.to_string())?;
    let request = format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("send to {address}: {error}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|error| format!("read from {address}: {error}"))?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "no header terminator".to_string())?;
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("{url} answered {status}"));
    }
    Ok(response[split + 4..].to_vec())
}

/// CIDv1, codec dag-cbor (0x71), sha2-256 (0x12, 32 bytes), base32 lower.
fn cid_v1_dag_cbor(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut raw = Vec::with_capacity(36);
    raw.extend_from_slice(&[0x01, 0x71, 0x12, 0x20]);
    raw.extend_from_slice(&digest);
    format!("b{}", base32_lower(&raw))
}

fn base32_lower(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in bytes {
        buffer = (buffer << 8) | (*byte as u32);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

fn fail(message: &str) -> ! {
    eprintln!("repo-words: {message}");
    std::process::exit(1)
}
