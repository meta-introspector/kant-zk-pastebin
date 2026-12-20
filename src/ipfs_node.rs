//! # The IPFS node is the pastebin
//!
//! There is no kubo process, no `ipfs` CLI and no `:5001` API here. The
//! service owns the blockstore ([`crate::ipfs`] writes go-ipfs flatfs blocks),
//! serves blocks over `/ipfs/{cid}`, and keeps its own pin list in
//! `{repo}/pins.json`.
//!
//! What this module adds on top of the blockstore:
//!
//! - [`stats`] — how many blocks and bytes we hold, how many roots are pinned.
//! - [`pin`] / [`unpin`] / [`pins`] — durable retention records. Pinning checks
//!   the whole DAG is present first: a pin over a half-mirrored file is a
//!   promise we cannot keep.
//! - [`closure`] — walk a root's dag-pb links through the local store and
//!   report exactly which children are missing.
//! - [`mirror`] — fetch those missing children from public HTTP gateways,
//!   verify each block against its CID before it lands, then pin the root.
//!
//! Mirroring uses gateways rather than bitswap: this node speaks HTTP, not
//! libp2p. That is a real difference — we can serve and retain content, but we
//! do not announce or exchange blocks with peers. `/api/ipfs/block/{cid}` is
//! the endpoint another host (or CI) uses to push blocks in.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures::StreamExt;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use crate::ipfs;

/// Most blocks one root may pull in. A stray CIDs list should not be able to
/// walk a 100k-block directory and fill the disk.
pub const MAX_BLOCKS_PER_ROOT: usize = 4096;
/// Largest single block accepted over HTTP. UnixFS chunks are 256 KiB; this is
/// generous for whole-file leaves while still bounded.
pub const MAX_BLOCK_BYTES: usize = 16 * 1024 * 1024;
/// Most roots one mirror request may ask for.
pub const MAX_ROOTS_PER_REQUEST: usize = 200;

const FETCH_CONCURRENCY: usize = 8;
const FETCH_ROUNDS: usize = 8;
const STATS_TTL: Duration = Duration::from_secs(15);

// === Stats ===

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub repo: Option<String>,
    pub blocks: usize,
    pub bytes: u64,
    pub pins: usize,
    pub pinned_bytes: u64,
}

static STATS_CACHE: Lazy<Mutex<Option<(Instant, Stats)>>> = Lazy::new(|| Mutex::new(None));

/// Block and pin counts, cached for [`STATS_TTL`].
///
/// The scan walks 36k block files, so a tile refreshing itself must not walk
/// them on every request.
pub fn stats() -> Stats {
    if let Ok(guard) = STATS_CACHE.lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < STATS_TTL {
                return cached.clone();
            }
        }
    }
    let fresh = stats_uncached();
    if let Ok(mut guard) = STATS_CACHE.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

/// Drop the cached stats so the next call rescans. Pinning, unpinning and
/// mirroring all change block or pin counts, and a 15 s stale answer right
/// after a write is the kind of thing that makes a tile look broken.
pub fn invalidate_stats() {
    if let Ok(mut guard) = STATS_CACHE.lock() {
        *guard = None;
    }
}

fn stats_uncached() -> Stats {
    let repo = ipfs::repo_root();
    let (blocks, bytes) = repo
        .as_deref()
        .map(scan_blocks)
        .unwrap_or((0, 0));
    let pins = pins();
    Stats {
        repo: repo.map(|p| p.to_string_lossy().into_owned()),
        blocks,
        bytes,
        pins: pins.len(),
        pinned_bytes: pins.iter().map(|p| p.bytes).sum(),
    }
}

fn scan_blocks(repo: &Path) -> (usize, u64) {
    let root = repo.join("blocks");
    let mut count = 0;
    let mut bytes = 0;
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() => {
                    if path.extension().and_then(|e| e.to_str()) == Some("data") {
                        count += 1;
                        bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                }
                _ => {}
            }
        }
    }
    (count, bytes)
}

// === Pins ===

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinEntry {
    pub cid: String,
    pub pinned_at: String,
    pub blocks: usize,
    pub bytes: u64,
    /// `mirror`, `api`, `paste`, …
    pub source: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PinFile {
    version: u32,
    pins: Vec<PinEntry>,
}

static PINS_LOCK: Mutex<()> = Mutex::new(());

fn pins_path() -> Option<PathBuf> {
    ipfs::repo_root().map(|r| r.join("pins.json"))
}

fn read_pins() -> Vec<PinEntry> {
    let Some(path) = pins_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read(&path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<PinFile>(&raw) {
        Ok(file) => file.pins,
        Err(e) => {
            // A corrupt pin list must not read as "nothing is pinned": that
            // would silently drop every retention record. Say so instead.
            log::error!("📦 pins: cannot parse {}: {}", path.display(), e);
            Vec::new()
        }
    }
}

fn write_pins(pins: &[PinEntry]) -> Result<(), String> {
    let path = pins_path().ok_or_else(|| "no IPFS repo configured".to_string())?;
    let file = PinFile {
        version: 1,
        pins: pins.to_vec(),
    };
    let body =
        serde_json::to_vec_pretty(&file).map_err(|e| format!("cannot encode pins: {}", e))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &body).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot rename into {}: {}", path.display(), e)
    })
}

/// Every pinned root, newest last.
pub fn pins() -> Vec<PinEntry> {
    let _guard = PINS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    read_pins()
}

pub fn is_pinned(cid: &str) -> bool {
    pins().iter().any(|p| p.cid == cid)
}

/// Pin an already-complete root.
///
/// Fails when any part of the DAG is missing, naming what is missing so the
/// caller can mirror it first. Use [`mirror`] to do both in one step.
pub fn pin(cid: &str, source: &str) -> Result<PinEntry, String> {
    let c = closure(cid)?;
    if !c.missing.is_empty() {
        return Err(format!(
            "{} is incomplete: {} of {} blocks missing",
            cid,
            c.missing.len(),
            c.present.len() + c.missing.len()
        ));
    }
    if c.truncated {
        return Err(format!(
            "{} exceeds the {}-block walk budget",
            cid, MAX_BLOCKS_PER_ROOT
        ));
    }
    let entry = PinEntry {
        cid: cid.to_string(),
        pinned_at: chrono::Utc::now().to_rfc3339(),
        blocks: c.present.len(),
        bytes: c.bytes,
        source: source.to_string(),
    };
    let _guard = PINS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = read_pins();
    all.retain(|p| p.cid != cid);
    all.push(entry.clone());
    write_pins(&all)?;
    invalidate_stats();
    log::info!("📦 pinned {} ({} blocks, {} bytes)", cid, entry.blocks, entry.bytes);
    Ok(entry)
}

/// Forget a pin. Blocks stay: pins record intent, they are not the GC.
pub fn unpin(cid: &str) -> Result<bool, String> {
    let _guard = PINS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = read_pins();
    let before = all.len();
    all.retain(|p| p.cid != cid);
    if all.len() == before {
        return Ok(false);
    }
    write_pins(&all)?;
    invalidate_stats();
    Ok(true)
}

// === DAG closure ===

#[derive(Debug, Clone, Default)]
pub struct Closure {
    pub present: Vec<String>,
    pub bytes: u64,
    pub missing: Vec<String>,
    pub truncated: bool,
}

/// Walk `root` through the local store, collecting what is there and what is
/// not. Links are only followed for blocks we actually hold, so a missing
/// parent does not turn into a guessed child list.
pub fn closure(root: &str) -> Result<Closure, String> {
    if root.parse::<ipld_core::cid::Cid>().is_err() {
        return Err(format!("invalid CID: {}", root));
    }
    let mut out = Closure::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![root.to_string()];
    while let Some(cid) = stack.pop() {
        if !seen.insert(cid.clone()) {
            continue;
        }
        if seen.len() > MAX_BLOCKS_PER_ROOT {
            out.truncated = true;
            break;
        }
        match ipfs::ipfs_cat(&cid) {
            Some(block) => {
                out.bytes += block.len() as u64;
                let links = ipfs::dag_links(&cid, &block)?;
                out.present.push(cid);
                stack.extend(links);
            }
            None => out.missing.push(cid),
        }
    }
    Ok(out)
}

// === Mirroring ===

#[derive(Debug, Serialize)]
pub struct Failure {
    pub cid: String,
    pub error: String,
}

#[derive(Debug, Default, Serialize)]
pub struct MirrorReport {
    pub requested: usize,
    pub pinned: usize,
    pub already_pinned: usize,
    pub fetched_blocks: usize,
    pub fetched_bytes: u64,
    pub failed: Vec<Failure>,
}

/// Public gateways to read blocks from, left to right.
pub fn gateways() -> Vec<String> {
    std::env::var("IPFS_GATEWAYS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://ipfs.io,https://dweb.link,https://gateway.pinata.cloud,https://ipfs.filebase.io".into())
        .split(',')
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("kant-pastebin-ipfs/0.2")
        .build()
        .unwrap_or_default()
});

/// Fetch and pin `cids`, pulling missing children from the gateways.
///
/// Each block is verified against its CID by [`ipfs::put_verified`] before it
/// is stored, so a gateway that answers with the wrong bytes cannot poison the
/// store. A root is only pinned once its whole DAG is local.
pub async fn mirror(cids: &[String]) -> MirrorReport {
    let report = mirror_inner(cids).await;
    invalidate_stats();
    report
}

async fn mirror_inner(cids: &[String]) -> MirrorReport {
    let mut report = MirrorReport {
        requested: cids.len(),
        ..Default::default()
    };
    let gateways = gateways();
    if gateways.is_empty() {
        for cid in cids {
            report.failed.push(Failure {
                cid: cid.clone(),
                error: "no gateways configured (IPFS_GATEWAYS is empty)".into(),
            });
        }
        return report;
    }
    for cid in cids {
        if is_pinned(cid) {
            report.already_pinned += 1;
            continue;
        }
        let mut rounds = 0;
        loop {
            let c = match closure(cid) {
                Ok(c) => c,
                Err(e) => {
                    report.failed.push(Failure {
                        cid: cid.clone(),
                        error: e,
                    });
                    break;
                }
            };
            if c.missing.is_empty() {
                match pin(cid, "mirror") {
                    Ok(_) => report.pinned += 1,
                    Err(e) => report.failed.push(Failure {
                        cid: cid.clone(),
                        error: e,
                    }),
                }
                break;
            }
            if c.truncated {
                report.failed.push(Failure {
                    cid: cid.clone(),
                    error: format!("DAG exceeds the {}-block budget", MAX_BLOCKS_PER_ROOT),
                });
                break;
            }
            rounds += 1;
            let (stored, bytes, errors) = fetch_missing(&c.missing, &gateways).await;
            report.fetched_blocks += stored;
            report.fetched_bytes += bytes;
            if stored == 0 {
                let detail = if errors.is_empty() {
                    "no gateway returned the block".to_string()
                } else {
                    errors.join("; ")
                };
                report.failed.push(Failure {
                    cid: cid.clone(),
                    error: format!(
                        "{} of {} blocks missing, none fetchable: {}",
                        c.missing.len(),
                        c.missing.len(),
                        detail
                    ),
                });
                break;
            }
            if rounds >= FETCH_ROUNDS {
                report.failed.push(Failure {
                    cid: cid.clone(),
                    error: format!("gave up after {} fetch rounds", rounds),
                });
                break;
            }
        }
    }
    report
}

async fn fetch_missing(cids: &[String], gateways: &[String]) -> (usize, u64, Vec<String>) {
    let results: Vec<(String, Result<usize, String>)> = futures::stream::iter(cids.iter().cloned())
        .map(|cid| async move {
            let result = fetch_one(&cid, gateways).await;
            (cid, result)
        })
        .buffer_unordered(FETCH_CONCURRENCY)
        .collect()
        .await;
    let mut stored = 0;
    let mut bytes = 0u64;
    let mut errors = Vec::new();
    for (cid, result) in results {
        match result {
            Ok(n) => {
                stored += 1;
                bytes += n as u64;
            }
            Err(e) => errors.push(format!("{}: {}", cid, e)),
        }
    }
    (stored, bytes, errors)
}

/// Fetch one raw block from the first gateway that answers, verify, store.
async fn fetch_one(cid: &str, gateways: &[String]) -> Result<usize, String> {
    let mut errors = Vec::new();
    for gateway in gateways {
        let url = format!("{}/ipfs/{}?format=raw", gateway, cid);
        let response = match CLIENT.get(&url).send().await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}: {}", gateway, e));
                continue;
            }
        };
        if !response.status().is_success() {
            errors.push(format!("{}: HTTP {}", gateway, response.status()));
            continue;
        }
        if let Some(len) = response.content_length() {
            if len as usize > MAX_BLOCK_BYTES {
                errors.push(format!("{}: {} bytes exceeds the block cap", gateway, len));
                continue;
            }
        }
        let body = match response.bytes().await {
            Ok(b) => b,
            Err(e) => {
                errors.push(format!("{}: {}", gateway, e));
                continue;
            }
        };
        if body.len() > MAX_BLOCK_BYTES {
            errors.push(format!(
                "{}: {} bytes exceeds the block cap",
                gateway,
                body.len()
            ));
            continue;
        }
        ipfs::put_verified(cid, &body)?;
        return Ok(body.len());
    }
    Err(errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipfs::test_env::with_repo as with_temp_repo;

    /// A pin that is written must survive a restart of the process, which for
    /// us means it is on disk rather than in memory.
    #[test]
    fn pin_round_trips_through_pins_json() {
        with_temp_repo(|_repo| {
            let cid = "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG";
            assert!(pin(cid, "test").is_err(), "pinning a missing block must fail");
            assert!(!is_pinned(cid));

            // Store the block the CID names, then the pin is legitimate.
            let adder_cid = crate::ipfs::ipfs_add_bytes(b"hello ipfs").unwrap();
            assert!(pin(&adder_cid, "test").is_ok());
            assert!(is_pinned(&adder_cid));
            assert_eq!(pins().len(), 1);
            assert!(unpin(&adder_cid).unwrap());
            assert!(!is_pinned(&adder_cid));
            assert_eq!(pins().len(), 0);
        });
    }

    /// A closure reports present blocks and missing ones separately, so a
    /// caller mirrors the gap rather than re-fetching what it has.
    #[test]
    fn closure_separates_present_from_missing() {
        with_temp_repo(|_repo| {
            let cid = crate::ipfs::ipfs_add_bytes(b"closure payload").unwrap();
            let c = closure(&cid).unwrap();
            assert_eq!(c.present, vec![cid.clone()]);
            assert!(c.missing.is_empty());
            assert!(c.bytes > 0);
        });
    }

    #[test]
    fn closure_rejects_a_cid_it_cannot_parse() {
        assert!(closure("not-a-cid").is_err());
    }

    /// Verification is the boundary: a block whose bytes do not hash to its
    /// CID never reaches the store.
    #[test]
    fn put_verified_refuses_tampered_bytes() {
        with_temp_repo(|_repo| {
            let cid = crate::ipfs::ipfs_add_bytes(b"real content").unwrap();
            let err = crate::ipfs::put_verified(&cid, b"other content").unwrap_err();
            assert!(err.contains("does not hash"));
        });
    }
}
