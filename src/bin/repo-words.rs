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

#[derive(Serialize, Clone)]
struct RepoWords {
    /// The words the name is built from, in order.
    parts: Vec<String>,
    /// Parts plus the WordNet words for each part — what a shared-concept
    /// query matches on.
    terms: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    readme: Option<Readme>,
}

#[derive(Serialize, Clone)]
struct Readme {
    /// Address of the README's exact bytes — the same file in two mirrors has
    /// one address.
    address: String,
    /// Address of the normalized text, so a CRLF checkout or a trailing space
    /// does not hide a copy.
    text: String,
    bytes: usize,
    name: String,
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
    on_disk: usize,
    read: usize,
    bare_or_gone: usize,
    distinct_addresses: usize,
    /// Addresses shared by more than one repository, largest first.
    shared: Vec<SharedReadme>,
}

#[derive(Serialize)]
struct SharedReadme {
    address: String,
    count: usize,
    paths: Vec<String>,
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

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pool" => pool = args.next().unwrap_or_else(|| fail("--pool needs a url")),
            "--out" => out = args.next().unwrap_or_else(|| fail("--out needs a path")),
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
                     --write-readme-blocks\t store each README as a readme/<rel> block"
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

    let mut paths = match list_blocks(&pool) {
        Ok(paths) => paths,
        Err(error) => fail(&format!("cannot list blocks: {error}")),
    };
    paths.retain(|path| path.starts_with("repo/"));
    paths.truncate(limit);
    eprintln!("{} repository blocks in {pool}", paths.len());

    let root_list: Vec<PathBuf> = roots
        .split(',')
        .filter(|root| !root.trim().is_empty())
        .map(PathBuf::from)
        .collect();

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
        let parts = name_parts(&facts.name);
        let mut terms: BTreeSet<String> = parts.iter().cloned().collect();
        let mut expanded = false;
        for part in &parts {
            for word in dictionary.synonyms(part) {
                if terms.insert(word.clone()) {
                    synonym_terms += 1;
                    expanded = true;
                }
            }
        }
        if expanded {
            repos_with_synonyms += 1;
            if examples.len() < 12 && !parts.is_empty() {
                let extra: Vec<String> = terms
                    .iter()
                    .filter(|term| !parts.contains(term))
                    .cloned()
                    .collect();
                examples.push((parts.join(" "), extra));
            }
        }
        for part in &parts {
            distinct_parts.insert(part.clone());
            part_postings.entry(part.clone()).or_default().push(at);
        }
        for term in &terms {
            term_postings.entry(term.clone()).or_default().push(at);
        }
        if !facts.name.is_empty() {
            identical_name.insert(normalize_name(&facts.name));
        }
        repos.insert(
            facts.rel.clone(),
            RepoWords {
                parts,
                terms: terms.into_iter().collect(),
                readme: None,
            },
        );
    }

    // ── READMEs ─────────────────────────────────────────────────────────────
    let candidates: Vec<(usize, String, PathBuf)> = facts
        .iter()
        .enumerate()
        .filter_map(|(at, (_, facts))| {
            let rel = &facts.rel;
            for root in &root_list {
                let dir = root.join(rel);
                if !dir.is_dir() {
                    continue;
                }
                // A bare repository has HEAD but no .git; its README is inside
                // the pack, which this tool deliberately does not open.
                if dir.join("HEAD").is_file() && !dir.join(".git").exists() {
                    continue;
                }
                return readme_file(&dir).map(|file| (at, rel.clone(), file));
            }
            None
        })
        .collect();
    let on_disk = facts
        .iter()
        .filter(|(_, facts)| root_list.iter().any(|root| root.join(&facts.rel).is_dir()))
        .count();
    eprintln!(
        "{} repositories on disk, {} with a readable README",
        on_disk,
        candidates.len()
    );

    let next = AtomicUsize::new(0);
    let read: Mutex<Vec<(String, Readme, Vec<u8>)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(candidates.len().max(1)) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= candidates.len() {
                    return;
                }
                let (_, rel, file) = &candidates[at];
                let Ok(bytes) = std::fs::read(file) else { return };
                let readme = Readme {
                    address: cid_v1_dag_cbor(&bytes),
                    text: cid_v1_dag_cbor(normalize_text(&bytes).as_bytes()),
                    bytes: bytes.len(),
                    name: file
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    words: top_words(&bytes, README_WORDS),
                    block: None,
                };
                read.lock().unwrap().push((rel.clone(), readme, bytes));
            });
        }
    });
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
        if write_readme_blocks {
            match readme_block(rel, readme, bytes) {
                Ok(body) => {
                    let path = format!("readme/{rel}");
                    match put_block(
                        &pool,
                        &path,
                        &format!("README of {rel}"),
                        &body,
                    ) {
                        Ok(cid) => {
                            if let Some(entry) = repos.get_mut(rel) {
                                if let Some(readme) = entry.readme.as_mut() {
                                    readme.block = Some(cid);
                                }
                            }
                        }
                        Err(error) => eprintln!("{path}: {error}"),
                    }
                }
                Err(error) => eprintln!("readme/{rel}: {error}"),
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
            read: readme_list.len(),
            bare_or_gone: blocks - candidates.len(),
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

fn list_blocks(pool: &str) -> Result<Vec<String>, String> {
    let body = http_get(&format!(
        "{}/blocks?limit=1000000",
        pool.trim_end_matches('/')
    ))?;
    let entries: Vec<BlockEntry> =
        serde_json::from_slice(&body).map_err(|error| format!("blocks json: {error}"))?;
    Ok(entries.into_iter().map(|entry| entry.path).collect())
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
