//! `repo-cids` — give every repository block its content address, and find the
//! ones that resemble each other.
//!
//! `repo-blocks` writes each repository under a *path* (`repo/<host>/<org>/<name>`),
//! and the pool derives its own CID from path + content, so the pool's answer
//! addresses a location, not the bytes. This tool reads every block back,
//! hashes it, and computes the thing the path cannot: the **content address**,
//! CIDv1 of DAG-CBOR, so the same record stored under two paths gets one
//! address.
//!
//! Two addresses come out of one block, because they answer different things:
//! the address of the **bytes** (the whole record, path included) says whether
//! two blocks are identical, and since every block carries its own path they
//! never are; the address of the **record** (head oid + refs, location removed)
//! says whether two repositories are the same repository, which is the question
//! a mirror farm actually poses.
//!
//! With that, similarity becomes measurable rather than guessed:
//!
//! * **same record** — the same head oid and refs under different paths: a
//!   mirror, a vendored copy, a tree walked twice.
//! * **same HEAD** — the same commit oid. Different clones of one history,
//!   which is what a mirror farm is made of.
//! * **same pack** — the same `.pack` stem, so the same object database.
//! * **same name** — the same repository name under different hosts, which is
//!   how one project ends up in six places.
//!
//! The output is one JSON document (the tile reads it instead of re-reading
//! 23k blocks on every page view) plus a summary on stdout.
//!
//! ```text
//! repo-cids --pool http://127.0.0.1:8155 --out /mnt/data3/shmem/repo-index/content.json
//! ```

use kant_pastebin::paste_block::get_block;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Deserialize)]
struct BlockEntry {
    path: String,
}

#[derive(Deserialize, Default, Clone)]
struct Facts {
    #[serde(default)]
    name: String,
    #[serde(default)]
    head_oid: String,
    #[serde(default)]
    pack_list: Vec<String>,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    refs_count: u64,
}

/// The part of a record that describes the repository rather than the place it
/// was found. Hashing this is what makes two mirrors of one repository compare
/// equal: the full block cannot, because it carries `rel`/`host`/`group`.
#[derive(Serialize)]
struct RecordContent {
    head_oid: String,
    refs: Vec<String>,
}

#[derive(Serialize)]
struct Group {
    kind: &'static str,
    key: String,
    count: usize,
    paths: Vec<String>,
}

#[derive(Serialize)]
struct Report {
    pool: String,
    at: u64,
    blocks: usize,
    /// Distinct addresses over the whole block bytes — a location-free hash is
    /// impossible here, since the block carries its own path.
    unique_content: usize,
    /// Distinct addresses over the record's content (head oid + refs).
    unique_records: usize,
    /// Byte-identical blocks, plus same-content-address, same-HEAD, same-pack
    /// and same-name clusters — all capped by `--groups`.
    duplicates: Vec<Group>,
    same_record: Vec<Group>,
    same_head: Vec<Group>,
    same_pack: Vec<Group>,
    same_name: Vec<Group>,
    /// path → content address of the block as stored, for the whole pool.
    paths: BTreeMap<String, String>,
    /// path → content address of the record without its location.
    records: BTreeMap<String, String>,
}

fn main() {
    let mut pool = "http://127.0.0.1:8155".to_string();
    let mut out = "/mnt/data3/kant/repo-index/content.json".to_string();
    let mut jobs = 16usize;
    let mut groups = 40usize;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pool" => pool = args.next().unwrap_or_else(|| fail("--pool needs a url")),
            "--out" => out = args.next().unwrap_or_else(|| fail("--out needs a path")),
            "--jobs" => {
                jobs = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--jobs needs a number"))
                    .max(1)
            }
            "--groups" => {
                groups = args
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("--groups needs a number"))
                    .max(1)
            }
            "-h" | "--help" => {
                println!(
                    "repo-cids — assign content addresses to repository blocks and cluster them\n\
                     \n\
                     --pool <url>	 the shmem pool to read (default {pool})\n\
                     --out <file>	 where to write the JSON report\n\
                     --jobs <n>	 blocks in flight (default 16)\n\
                     --groups <n>	 how many clusters to keep per kind (default 40)"
                );
                return;
            }
            other => fail(&format!("unknown argument: {other}")),
        }
    }

    let paths = match list_blocks(&pool) {
        Ok(paths) => paths,
        Err(error) => fail(&format!("cannot list blocks: {error}")),
    };
    eprintln!("{} blocks in {pool}", paths.len());

    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let started = std::time::Instant::now();
    let next = AtomicUsize::new(0);
    let read = AtomicUsize::new(0);
    let failures = AtomicUsize::new(0);
    let found: Mutex<Vec<(String, String, Facts)>> = Mutex::new(Vec::with_capacity(paths.len()));
    let mut failed_paths: Mutex<Vec<String>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..jobs.min(paths.len().max(1)) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= paths.len() {
                    return;
                }
                let path = &paths[index];
                match get_block(&pool, path) {
                    Ok(bytes) => {
                        let cid = cid_v1_dag_cbor(&bytes);
                        let facts = serde_ipld_dagcbor::from_slice::<Facts>(&bytes)
                            .unwrap_or_default();
                        found.lock().unwrap().push((path.clone(), cid, facts));
                        read.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        failures.fetch_add(1, Ordering::Relaxed);
                        failed_paths
                            .lock()
                            .unwrap()
                            .push(format!("{path}: {error}"));
                    }
                }
            });
        }
    });

    let found = found.into_inner().unwrap();
    let mut by_cid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut by_record: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut records: BTreeMap<String, String> = BTreeMap::new();
    let mut by_head: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut by_pack: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut map: BTreeMap<String, String> = BTreeMap::new();

    for (path, cid, facts) in &found {
        map.insert(path.clone(), cid.clone());
        by_cid.entry(cid.clone()).or_default().push(path.clone());

        let content = match serde_ipld_dagcbor::to_vec(&RecordContent {
            head_oid: facts.head_oid.clone(),
            refs: facts.refs.clone(),
        }) {
            Ok(bytes) => cid_v1_dag_cbor(&bytes),
            Err(_) => String::new(),
        };
        if !content.is_empty() {
            records.insert(path.clone(), content.clone());
            by_record.entry(content).or_default().push(path.clone());
        }
        if !facts.head_oid.is_empty() {
            by_head
                .entry(facts.head_oid.clone())
                .or_default()
                .push(path.clone());
        }
        if let Some(stem) = facts
            .pack_list
            .first()
            .and_then(|pack| pack.split(' ').next())
            .filter(|stem| !stem.is_empty())
        {
            by_pack
                .entry(stem.to_string())
                .or_default()
                .push(path.clone());
        }
        if !facts.name.is_empty() {
            by_name
                .entry(facts.name.clone())
                .or_default()
                .push(path.clone());
        }
    }

    let report = Report {
        pool: pool.clone(),
        at,
        blocks: found.len(),
        unique_content: by_cid.len(),
        unique_records: by_record.len(),
        duplicates: clusters("identical", by_cid, groups),
        same_record: clusters("same-record", by_record, groups),
        same_head: clusters("same-head", by_head, groups),
        same_pack: clusters("same-pack", by_pack, groups),
        same_name: clusters("same-name", by_name, groups),
        paths: map,
        records,
    };

    if let Some(parent) = std::path::Path::new(&out).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(&report)
        .map_err(|error| error.to_string())
        .and_then(|text| std::fs::write(&out, text).map_err(|error| error.to_string()))
    {
        Ok(()) => eprintln!("wrote {out}"),
        Err(error) => fail(&format!("cannot write {out}: {error}")),
    }

    println!(
        "blocks={} unique_blocks={} unique_records={} shared_records={} same_head={} \
         same_pack={} same_name={} failed={} in {:.1}s",
        report.blocks,
        report.unique_content,
        report.unique_records,
        report.blocks.saturating_sub(report.unique_records),
        report.same_head.iter().map(|group| group.count - 1).sum::<usize>(),
        report.same_pack.iter().map(|group| group.count - 1).sum::<usize>(),
        report.same_name.iter().map(|group| group.count - 1).sum::<usize>(),
        failures.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64(),
    );
    for group in report.same_record.iter().take(3) {
        println!(
            "  {}× {} — {}",
            group.count,
            short(&group.key),
            group.paths.join(", ")
        );
    }
    for failure in failed_paths.get_mut().unwrap().iter().take(3) {
        eprintln!("  {failure}");
    }
}

/// The largest clusters of one kind, capped, singletons dropped — a cluster of
/// one is not a similarity, it is just a repository.
fn clusters(kind: &'static str, groups: BTreeMap<String, Vec<String>>, cap: usize) -> Vec<Group> {
    let mut all: Vec<Group> = groups
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(key, paths)| Group {
            kind,
            count: paths.len(),
            paths: paths.into_iter().take(6).collect(),
            key,
        })
        .collect();
    all.sort_by(|left, right| right.count.cmp(&left.count).then(left.key.cmp(&right.key)));
    all.truncate(cap);
    all
}

fn short(cid: &str) -> String {
    if cid.len() > 20 {
        format!("{}…", &cid[..20])
    } else {
        cid.to_string()
    }
}

fn fail(message: &str) -> ! {
    eprintln!("repo-cids: {message}");
    std::process::exit(2)
}

/// `GET <pool>/blocks?limit=…` — every path the store knows.
///
/// The route caps at 1000 entries by default, which is exactly the kind of
/// silent truncation that makes an audit report a third of the pool as if it
/// were all of it, so ask explicitly for more than any pool here holds.
fn list_blocks(pool: &str) -> Result<Vec<String>, String> {
    let body = http_get(&format!(
        "{}/blocks?limit=1000000",
        pool.trim_end_matches('/')
    ))?;
    let entries: Vec<BlockEntry> =
        serde_json::from_slice(&body).map_err(|error| format!("blocks json: {error}"))?;
    Ok(entries.into_iter().map(|entry| entry.path).collect())
}

/// A hand-rolled GET, for the same reason `paste_block` hand-rolls its PUT:
/// `reqwest`'s blocking client is not a feature of this crate.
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
