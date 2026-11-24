//! `repo-blocks` — one 4096-byte DAG-CBOR block per git repository.
//!
//! A repository's shape is mostly small facts: where it came from, what HEAD
//! points at, how many refs and objects and packs it has, which branches exist,
//! what the working tree looks like. Those facts are a few hundred bytes each,
//! and a 4 KiB block has room for far more of them than a fixed schema would
//! use — so the record is built to *fill* the budget rather than to satisfy a
//! struct: refs go in until the encoding stops fitting, and the block says so
//! when it had to stop.
//!
//! Two decisions worth knowing:
//!
//! * **No `git` subprocess.** Everything here is read out of the repository's
//!   own files: `HEAD`, `packed-refs`, `refs/`, `config`, `description`, the
//!   `logs/HEAD` tail, the pack index fanout tables, and the working tree
//!   listing. A walk over tens of thousands of repositories cannot afford a
//!   process per repository, and none of these facts needs one.
//! * **The object count comes from the `.idx` fanout**, not from counting
//!   objects: the last entry of the index's 256-entry fanout table is the
//!   object count, which is four bytes of a file that may be gigabytes.
//!
//! ```text
//! repo-blocks --root /mnt/data1/git --root /mnt/data3/some/repos --dry-run --limit 50
//! repo-blocks --root /mnt/data1/git --pool http://127.0.0.1:8155
//! ```
//!
//! Idempotent: the pool derives its CID from path + content, so re-running
//! updates the same blocks instead of duplicating them.

use kant_pastebin::paste_block::put_block;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// The block budget. Not "about 4 KiB" — the record is encoded, measured, and
/// trimmed until it fits inside this, so every block in the pool is one IPLD
/// node that a 4096-byte reader can hold whole.
const BUDGET: usize = 4096;

/// How far down a root we look for repositories. `/mnt/data1/git` nests
/// `host/group/subgroup/repo`, which is 4; the rest is headroom.
const MAX_DEPTH: usize = 8;

/// A guard against a pathological `packed-refs`; no mirror here is close.
const MAX_REFS: usize = 50_000;

#[derive(Serialize, Clone)]
struct RepoBlock {
    v: u32,
    /// Repository name with any `.git` suffix removed.
    name: String,
    /// Path relative to the root it was found under.
    rel: String,
    /// First path segment when it looks like a host (`github.com`), else empty.
    host: String,
    /// The segments between host and name, joined with `/`.
    group: String,
    /// `bare` or `worktree`.
    kind: String,
    /// `HEAD` as written: `ref: refs/heads/main` or a raw oid.
    head: String,
    /// What HEAD resolves to, when it resolves.
    head_oid: String,
    /// `description` when it is not git's placeholder.
    desc: String,
    /// `name url` for each configured remote.
    remotes: Vec<String>,
    refs_count: u64,
    branches: u64,
    tags: u64,
    /// `refs/heads/… oid[:12]`, then tags, then everything else, until the
    /// budget runs out.
    refs: Vec<String>,
    packs: u64,
    pack_bytes: u64,
    /// Objects in the pack indexes (sum of each index's fanout total).
    packed_objects: u64,
    /// `pack-<hash> <bytes> <objects>` per pack, when there is room for detail.
    pack_list: Vec<String>,
    /// Ref counts per namespace: `heads 16`, `remotes 30`, `tags 4`.
    namespaces: Vec<String>,
    /// The last reflog line's message (who did what, last).
    reflog_tail: String,
    /// Loose object directories present (`00`–`ff`), a cheap upper-bound hint.
    loose_dirs: u64,
    /// Pack + index bytes on disk.
    size_bytes: u64,
    /// mtime of `HEAD`, in Unix seconds.
    head_mtime: u64,
    /// Last reflog entry's timestamp, when there is a reflog.
    last_reflog: u64,
    /// Top-level entries of the working tree (directories end in `/`).
    files: Vec<String>,
    /// Extension histogram of those entries, `rs 123` style.
    ext: Vec<String>,
    /// True when refs (or, in the worst case, files) were dropped to fit.
    truncated: bool,
}

fn main() {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut pool = "http://127.0.0.1:8155".to_string();
    let mut limit = usize::MAX;
    let mut jobs = 8usize;
    let mut dry_run = false;
    let mut verbose = false;
    let mut show = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => match args.next() {
                Some(value) => roots.push(PathBuf::from(value)),
                None => fail("--root needs a path"),
            },
            "--pool" => match args.next() {
                Some(value) => pool = value,
                None => fail("--pool needs a url"),
            },
            "--limit" => {
                limit = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--limit needs a number"))
            }
            "--jobs" => {
                jobs = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--jobs needs a number"))
                    .max(1)
            }
            "--dry-run" => dry_run = true,
            "--verbose" => verbose = true,
            "--show" => show = true,
            "-h" | "--help" => {
                usage();
                return;
            }
            other => fail(&format!("unknown argument: {other}")),
        }
    }

    if roots.is_empty() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        roots.push(PathBuf::from(home).join("git"));
    }

    let mut repos: Vec<(PathBuf, PathBuf)> = Vec::new();
    for root in &roots {
        if !root.is_dir() {
            eprintln!("skipping {}: not a directory", root.display());
            continue;
        }
        let found = collect_root(root, jobs);
        eprintln!("{}: {} repositories", root.display(), found.len());
        repos.extend(found.into_iter().map(|repo| (root.clone(), repo)));
    }
    repos.truncate(limit);
    if repos.is_empty() {
        eprintln!("no repositories found");
        return;
    }

    let started = std::time::Instant::now();
    let next = AtomicUsize::new(0);
    let stored = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let truncated = AtomicUsize::new(0);
    let sizes: Mutex<Vec<usize>> = Mutex::new(Vec::with_capacity(repos.len()));
    let mut failures: Mutex<Vec<String>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..jobs.min(repos.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= repos.len() {
                    return;
                }
                let (root, path) = &repos[index];
                let Some((block, bytes)) = build(root, path) else {
                    if verbose {
                        eprintln!("skip {}: not a repository layout", path.display());
                    }
                    continue;
                };
                if block.truncated {
                    truncated.fetch_add(1, Ordering::Relaxed);
                }
                sizes.lock().unwrap().push(bytes.len());
                if dry_run {
                    if show {
                        match serde_ipld_dagcbor::from_slice::<serde_json::Value>(&bytes) {
                            Ok(value) => println!("{value:#}"),
                            Err(error) => eprintln!("{}: decode: {error}", block.rel),
                        }
                    }
                    if verbose {
                        eprintln!(
                            "{}: {} bytes ({} refs{})",
                            block.rel,
                            bytes.len(),
                            block.refs.len(),
                            if block.truncated { ", truncated" } else { "" }
                        );
                    }
                    stored.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let block_path = pool_path(&block);
                let description = format!(
                    "{} git repo · {} · {} refs",
                    block.kind, block.head, block.refs_count
                );
                match put_block(&pool, &block_path, &description, &bytes) {
                    Ok(cid) => {
                        if verbose {
                            eprintln!("{}: {} bytes → {cid}", block_path, bytes.len());
                        }
                        stored.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        failures.lock().unwrap().push(format!("{block_path}: {error}"));
                    }
                }
            });
        }
    });

    let mut sizes = sizes.into_inner().unwrap();
    sizes.sort_unstable();
    let total: usize = sizes.iter().sum();
    let (min, median, max) = if sizes.is_empty() {
        (0, 0, 0)
    } else {
        (sizes[0], sizes[sizes.len() / 2], sizes[sizes.len() - 1])
    };
    let full = sizes.iter().filter(|size| **size >= BUDGET - 64).count();
    println!(
        "repos={} stored={} bytes={} (min={min} median={median} max={max}, \
         full={full} truncated={} failed={}) in {:.1}s",
        repos.len(),
        stored.load(Ordering::Relaxed),
        total,
        truncated.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64(),
    );
    for failure in failures.get_mut().unwrap().iter().take(5) {
        eprintln!("  {failure}");
    }
}

fn usage() {
    eprintln!(
        "repo-blocks — one {BUDGET}-byte DAG-CBOR block per git repository\n\
         \n\
         --root <dir>	 a directory to walk for repositories (repeatable; default $HOME/git)\n\
         --pool <url>	 the shmem pool to write to (default http://127.0.0.1:8155)\n\
         --limit <n>	 stop after n repositories\n\
         --jobs <n>	 repositories in flight (default 8)\n\
         --dry-run	 encode and measure, write nothing\n\
         --show		 print each block as JSON (with --dry-run)\n\
         --verbose	 one line per repository"
    );
}

fn fail(message: &str) -> ! {
    eprintln!("repo-blocks: {message}");
    std::process::exit(2)
}

/// Repository paths under `root`, walked `jobs` ways at once.
///
/// A single walk is directory-entry bound: tens of thousands of `readdir` calls
/// that overlap nothing. Splitting the root's own children across threads keeps
/// each thread on its own subtree, so one deep mirror (an Android tree) cannot
/// serialize the rest.
fn collect_root(root: &Path, jobs: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect(root, MAX_DEPTH, &mut found);
    if !found.is_empty() {
        // The root is itself a repository (or a directory of them at depth 0).
        return found;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return found;
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            && !name.starts_with('.')
        {
            children.push(entry.path());
        }
    }
    children.sort();
    let jobs = jobs.max(1).min(children.len().max(1));
    eprintln!(
        "{}: walking {} subdirectories with {jobs} thread(s)",
        root.display(),
        children.len()
    );

    let per = children.len().div_ceil(jobs);
    let mut chunks: Vec<Vec<PathBuf>> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in children.chunks(per.max(1)) {
            let chunk = chunk.to_vec();
            handles.push(scope.spawn(|| {
                let mut local = Vec::new();
                for child in chunk {
                    collect(&child, MAX_DEPTH - 1, &mut local);
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(local) = handle.join() {
                chunks.push(local);
            }
        }
    });
    for local in chunks {
        found.extend(local);
    }
    found.sort();
    found
}

/// Repository paths under `root`, not descending into a repository once found.
fn collect(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            children.push(entry.path());
        }
        names.push(name);
    }

    let has_head = names.iter().any(|name| name == "HEAD");
    let has_objects = names.iter().any(|name| name == "objects");
    let has_dot_git = names.iter().any(|name| name == ".git");
    if (has_head && has_objects) || has_dot_git {
        // A repository, and its own contents are not more repositories.
        out.push(root.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    for child in children {
        let name = child.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        collect(&child, depth - 1, out);
        if out.len() % 2000 == 0 && !out.is_empty() {
            eprintln!("  … {} repositories found", out.len());
        }
    }
}

/// Where the repository's own git files live: the directory itself for a bare
/// repository, `/.git` for a working tree.
fn git_dir(repo: &Path) -> Option<PathBuf> {
    if repo.join("HEAD").is_file() && repo.join("objects").is_dir() {
        return Some(repo.to_path_buf());
    }
    let dot_git = repo.join(".git");
    if dot_git.join("HEAD").is_file() {
        return Some(dot_git);
    }
    None
}

fn build(root: &Path, repo: &Path) -> Option<(RepoBlock, Vec<u8>)> {
    let git = git_dir(repo)?;
    let bare = git == repo;

    let head = fs::read_to_string(git.join("HEAD"))
        .map(|text| text.trim().to_string())
        .unwrap_or_default();
    let mut refs = read_refs(&git);

    let head_oid = if let Some(reference) = head.strip_prefix("ref: ") {
        refs.iter()
            .find(|(name, _)| name == reference.trim())
            .map(|(_, oid)| oid.clone())
            .unwrap_or_default()
    } else if head.len() == 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        head.clone()
    } else {
        String::new()
    };

    let (branches, tags) = (
        refs.iter().filter(|(name, _)| name.starts_with("refs/heads/")).count() as u64,
        refs.iter().filter(|(name, _)| name.starts_with("refs/tags/")).count() as u64,
    );
    let refs_count = refs.len() as u64;

    // Prefer branches over tags over odd refs, and short names over long ones
    // when the budget has to cut: a name that names something beats a name that
    // names a note about something.
    refs.sort_by_key(|(name, _)| {
        let rank = if name.starts_with("refs/heads/") {
            0
        } else if name.starts_with("refs/tags/") {
            1
        } else {
            2
        };
        (rank, name.len(), name.clone())
    });
    let all_refs: Vec<String> = refs
        .into_iter()
        .map(|(name, oid)| {
            let short = if oid.len() > 12 { &oid[..12] } else { &oid[..] };
            format!("{name} {short}")
        })
        .collect();

    let pack_list = pack_stats(&git);
    let packs = pack_list.len() as u64;
    let pack_bytes = pack_list.iter().map(|pack| pack.1).sum();
    let packed_objects = pack_list.iter().map(|pack| pack.2).sum();
    let loose_dirs = count_loose_dirs(&git);
    let remotes = read_remotes(&git);
    let desc = read_description(&git);
    let head_mtime = mtime(&git.join("HEAD"));
    let (last_reflog, reflog_tail) = last_reflog_entry(&git);
    let mut namespace_counts: BTreeMap<String, u64> = BTreeMap::new();
    for reference in &all_refs {
        let name = reference.split(' ').next().unwrap_or(reference);
        let rest = name.strip_prefix("refs/").unwrap_or(name);
        let namespace = rest.split('/').next().unwrap_or(rest).to_string();
        *namespace_counts.entry(namespace).or_insert(0) += 1;
    }
    let mut namespaces: Vec<(String, u64)> = namespace_counts.into_iter().collect();
    namespaces.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    let namespaces = namespaces
        .into_iter()
        .map(|(namespace, count)| format!("{namespace} {count}"))
        .collect();
    let (files, ext) = if bare {
        (Vec::new(), Vec::new())
    } else {
        inventory(repo)
    };

    let (host, group, name, rel) = split_path(root, repo);

    let mut block = RepoBlock {
        v: 1,
        name,
        rel,
        host,
        group,
        kind: if bare { "bare" } else { "worktree" }.to_string(),
        head,
        head_oid,
        desc,
        remotes,
        refs_count,
        branches,
        tags,
        refs: all_refs,
        packs,
        pack_bytes,
        packed_objects,
        pack_list: pack_list
            .iter()
            .take(8)
            .map(|(name, bytes, objects)| format!("{name} {bytes} {objects}"))
            .collect(),
        namespaces,
        reflog_tail,
        loose_dirs,
        size_bytes: pack_bytes,
        head_mtime,
        last_reflog,
        files,
        ext,
        truncated: false,
    };

    let bytes = fit(&mut block)?;
    if bytes.len() > BUDGET {
        return None;
    }
    Some((block, bytes))
}

/// Encode, and drop the least valuable content until it fits.
///
/// Refs are the only field that can genuinely overflow, so they go first and
/// the largest fitting prefix is found by bisection; if even zero refs does not
/// fit (a pathological path), the secondary detail goes too. The result is a
/// dense record, not a truncated one: whatever survives is whole.
fn fit(block: &mut RepoBlock) -> Option<Vec<u8>> {
    let encode = |block: &RepoBlock| serde_ipld_dagcbor::to_vec(block).ok();

    let mut bytes = encode(block)?;
    if bytes.len() <= BUDGET {
        return Some(bytes);
    }
    block.truncated = true;

    let all = block.refs.len();
    let (mut low, mut high) = (0usize, all);
    let mut best = encode(block)?;
    best.truncate(0);
    while low < high {
        let middle = (low + high + 1) / 2;
        let mut probe = block.clone();
        probe.refs.truncate(middle);
        match encode(&probe) {
            Some(candidate) if candidate.len() <= BUDGET => {
                low = middle;
                best = candidate;
            }
            Some(_) => high = middle - 1,
            None => return None,
        }
    }
    block.refs.truncate(low);

    if best.len() <= BUDGET {
        return Some(best);
    }

    // Still too large with no refs: drop the secondary fields, then shorten the
    // text fields themselves. Nothing left but identity is still a valid block.
    for stage in 1..=4 {
        match stage {
            1 => {
                block.files.clear();
                block.ext.clear();
            }
            2 => block.desc.clear(),
            3 => block.remotes.truncate(2),
            _ => {
                block.rel = block.rel.chars().take(200).collect();
                block.group = block.group.chars().take(120).collect();
            }
        }
        bytes = encode(block)?;
        if bytes.len() <= BUDGET {
            return Some(bytes);
        }
    }
    encode(block)
}

/// (host, group, name, rel) from a repository's path below the root it was
/// found under: `github.com/meta-introspector/kant.git` is
/// (`github.com`, `meta-introspector`, `kant`, `github.com/meta-introspector/kant`).
fn split_path(root: &Path, repo: &Path) -> (String, String, String, String) {
    let rel = repo.strip_prefix(root).unwrap_or(repo);
    let parts: Vec<String> = rel
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        // The root was the repository itself: its own last segment still names it.
        let last = repo
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let name = last.strip_suffix(".git").unwrap_or(&last).to_string();
        return (String::new(), String::new(), name.clone(), name);
    }
    let last = parts.last().cloned().unwrap_or_default();
    let name = last.strip_suffix(".git").unwrap_or(&last).to_string();
    // A host segment is the one that carries dots and is not the name itself.
    let host = parts
        .first()
        .filter(|first| parts.len() > 1 && first.contains('.'))
        .cloned()
        .unwrap_or_default();
    let start = if host.is_empty() { 0 } else { 1 };
    let end = parts.len() - 1;
    let group = if end > start {
        parts[start..end].join("/")
    } else {
        String::new()
    };
    let rel = parts.join("/");
    let rel = rel.strip_suffix(".git").unwrap_or(&rel).to_string();
    (host, group, name, rel)
}

fn pool_path(block: &RepoBlock) -> String {
    let clean: String = block
        .rel
        .chars()
        .map(|ch| if ch.is_whitespace() { '_' } else { ch })
        .collect();
    format!("repo/{clean}")
}

fn read_refs(git: &Path) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    if let Ok(text) = fs::read_to_string(git.join("packed-refs")) {
        for line in text.lines() {
            if line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((oid, name)) = line.split_once(' ') {
                if name.starts_with("refs/") {
                    refs.push((name.to_string(), oid.to_string()));
                }
                if refs.len() >= MAX_REFS {
                    return refs;
                }
            }
        }
    }
    loose_refs(&git.join("refs"), "refs", 0, &mut refs);
    refs
}

fn loose_refs(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, String)>) {
    if depth > 6 || out.len() >= MAX_REFS {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".lock") {
            continue;
        }
        let full = format!("{prefix}/{name}");
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => loose_refs(&entry.path(), &full, depth + 1, out),
            Ok(kind) if kind.is_file() => {
                if let Ok(text) = fs::read_to_string(entry.path()) {
                    let value = text.trim();
                    if value.len() >= 40 && value.bytes().take(40).all(|byte| byte.is_ascii_hexdigit())
                    {
                        out.push((full, value[..40].to_string()));
                    }
                }
            }
            _ => {}
        }
    }
}

/// (pack name, pack + index bytes, objects) for each pack.
fn pack_stats(git: &Path) -> Vec<(String, u64, u64)> {
    let dir = git.join("objects/pack");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut packs: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if let Some(stem) = name.strip_suffix(".pack") {
            packs.entry(stem.to_string()).or_insert((0, 0)).0 += size;
        } else if let Some(stem) = name.strip_suffix(".idx") {
            let objects = idx_objects(&entry.path()).unwrap_or(0);
            let slot = packs.entry(stem.to_string()).or_insert((0, 0));
            slot.0 += size;
            slot.1 = objects;
        }
    }
    packs
        .into_iter()
        .map(|(stem, (bytes, objects))| (stem, bytes, objects))
        .collect()
}

/// Object count from a pack index: the last of the 256 fanout entries, which is
/// the total. Reads 1032 bytes and stops — an index can be far larger than the
/// block we are filling.
fn idx_objects(path: &Path) -> Option<u64> {
    let file = fs::File::open(path).ok()?;
    let mut head = Vec::with_capacity(1032);
    file.take(1032).read_to_end(&mut head).ok()?;
    let fanout = if head.len() >= 8 && head[..4] == [0xff, 0x74, 0x4f, 0x63] {
        8 // v2: magic + version, then the fanout
    } else {
        0 // v1: the fanout opens the file
    };
    let at = fanout + 255 * 4;
    if head.len() < at + 4 {
        return None;
    }
    Some(u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]) as u64)
}

/// How many two-hex-digit object directories exist, without counting objects.
fn count_loose_dirs(git: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(git.join("objects")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .count() as u64
}

fn read_remotes(git: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(git.join("config")) else {
        return Vec::new();
    };
    let mut remotes = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            current = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .strip_prefix("remote ")
                .map(|name| name.trim_matches('"').to_string())
                .unwrap_or_default();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "url" && !current.is_empty() && remotes.len() < 9 {
                remotes.push(format!("{current} {}", value.trim()));
            }
        }
    }
    remotes
}

fn read_description(git: &Path) -> String {
    let Ok(text) = fs::read_to_string(git.join("description")) else {
        return String::new();
    };
    let text = text.trim();
    if text.starts_with("Unnamed repository") {
        return String::new();
    }
    text.chars().take(300).collect()
}

fn mtime(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Timestamp and message of the last reflog entry, read from the tail of
/// `logs/HEAD` — the cheapest "what happened last here" a repository carries.
fn last_reflog_entry(git: &Path) -> (u64, String) {
    let path = git.join("logs/HEAD");
    let Ok(mut file) = fs::File::open(&path) else {
        return (0, String::new());
    };
    let Ok(length) = file.metadata().map(|meta| meta.len()) else {
        return (0, String::new());
    };
    if file
        .seek(SeekFrom::Start(length.saturating_sub(4096)))
        .is_err()
    {
        return (0, String::new());
    }
    let mut tail = String::new();
    let _ = file.take(4096).read_to_string(&mut tail);
    let Some(last) = tail.lines().last() else {
        return (0, String::new());
    };
    // `<old> <new> <name> <<email>> <timestamp> <tz>\t<message>`
    let (fields, message) = match last.split_once('\t') {
        Some((fields, message)) => (fields, message.trim().to_string()),
        None => (last, String::new()),
    };
    let timestamp = fields
        .rsplit(' ')
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    (timestamp, message.chars().take(120).collect())
}

/// Top-level entries of a working tree, and the extension histogram over them.
fn inventory(repo: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(entries) = fs::read_dir(repo) else {
        return (Vec::new(), Vec::new());
    };
    let mut names: Vec<String> = Vec::new();
    let mut ext: BTreeMap<String, u64> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" {
            continue;
        }
        if let Some((_, suffix)) = name.rsplit_once('.') {
            if !suffix.is_empty() && suffix.len() <= 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                *ext.entry(suffix.to_ascii_lowercase()).or_insert(0) += 1;
            }
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        names.push(if is_dir { format!("{name}/") } else { name });
        if names.len() >= 64 {
            break;
        }
    }
    names.sort();
    let mut ext: Vec<(String, u64)> = ext.into_iter().collect();
    ext.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    let ext = ext
        .into_iter()
        .take(12)
        .map(|(name, count)| format!("{name} {count}"))
        .collect();
    (names, ext)
}
