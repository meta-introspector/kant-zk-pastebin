//! The spool as a queryable list of pastes.
//!
//! `index.jsonl` holds one JSON object per paste and is the spool's own
//! catalogue: id, title, description, keywords, `cid`, `ipfs_cid`, timestamp,
//! size, witness and path. 5,941 rows parse today, 5,342 of them with an IPFS
//! CID. Pasted files also keep a `.meta` sidecar, which is the fallback when
//! the catalogue is missing.
//!
//! Two things read this: the `/ipfs` page ([`load`], which additionally
//! resolves each CID against the local flatfs repo), and the search fallbacks
//! in `src/search.rs` ([`rows`]), which answer `/api/cid-search` and
//! `/api/search/ipfs` when Postgres is not configured.

use crate::ipfs;
use serde::Deserialize;
use std::fs;
use std::path::Path;

/// One spool paste, independent of whether it has an IPFS CID.
#[derive(Debug, Clone, Default)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub description: String,
    pub keywords: Vec<String>,
    /// Spool-internal `bafk...` content hash (not an IPFS CID).
    pub cid: String,
    pub witness: String,
    pub ipfs_cid: String,
    pub timestamp: String,
    pub size: u64,
    pub uucp_path: String,
}

/// A row of `index.jsonl`. Unknown fields are ignored; a missing or non-string
/// field falls back to the default so one malformed line cannot fail a page.
#[derive(Deserialize)]
struct IndexRow {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    witness: Option<String>,
    #[serde(default)]
    ipfs_cid: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    uucp_path: Option<String>,
}

impl IndexRow {
    fn into_row(self) -> Option<Row> {
        if self.id.trim().is_empty() {
            return None;
        }
        Some(Row {
            title: self.title,
            description: self.description.unwrap_or_default(),
            keywords: self.keywords,
            cid: self.cid.unwrap_or_default(),
            witness: self.witness.unwrap_or_default(),
            ipfs_cid: self.ipfs_cid.unwrap_or_default().trim().to_string(),
            timestamp: self.timestamp.unwrap_or_default(),
            size: self.size.unwrap_or(0),
            uucp_path: self.uucp_path.unwrap_or_default(),
            id: self.id,
        })
    }
}

/// Read the spool's `index.jsonl`. Returns `None` when the file is absent, so
/// the caller can fall back to sidecar metadata. `usize` is how many lines
/// parsed as index rows, whether or not they were usable.
fn from_jsonl(dir: &Path) -> Option<(Vec<Row>, usize)> {
    let raw = fs::read_to_string(dir.join("index.jsonl")).ok()?;
    let mut rows = Vec::new();
    let mut parsed = 0;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(row) = serde_json::from_str::<IndexRow>(line) else {
            continue;
        };
        parsed += 1;
        rows.extend(row.into_row());
    }
    Some((rows, parsed))
}

/// Fallback: read the header of each `<file>.meta` sidecar.
fn from_meta(dir: &Path) -> (Vec<Row>, usize) {
    let mut rows = Vec::new();
    let mut parsed = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return (rows, parsed);
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_suffix(".meta") else {
            continue;
        };
        let Ok(meta) = fs::read_to_string(entry.path()) else {
            continue;
        };
        parsed += 1;
        let mut row = Row {
            id: id.to_string(),
            timestamp: id.split('_').next().unwrap_or_default().to_string(),
            ..Row::default()
        };
        for line in meta.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "Title" => row.title = value.to_string(),
                "Description" => row.description = value.to_string(),
                "IPFS" => row.ipfs_cid = value.to_string(),
                "CID" => row.cid = value.to_string(),
                "Witness" => row.witness = value.to_string(),
                "Size" => row.size = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        rows.push(row);
    }
    (rows, parsed)
}

/// Every spool paste, newest first, with duplicate ids collapsed.
///
/// Returns the rows and where they came from (`index.jsonl` or `spool
/// metadata`) plus how many source records were read.
pub fn rows_with_source(dir: &str) -> (Vec<Row>, &'static str, usize) {
    let path = Path::new(dir);
    let (mut rows, scanned, source) = match from_jsonl(path) {
        Some((rows, scanned)) => (rows, scanned, "index.jsonl"),
        None => {
            let (rows, scanned) = from_meta(path);
            (rows, scanned, "spool metadata")
        }
    };

    // Ids are timestamp-prefixed, so a descending id sort is newest-first and
    // stable against a catalogue with no timestamps.
    rows.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then(b.id.cmp(&a.id)));
    rows.dedup_by(|a, b| a.id == b.id);
    (rows, source, scanned)
}

/// Every spool paste, newest first.
pub fn rows(dir: &str) -> Vec<Row> {
    rows_with_source(dir).0
}

/// One spool paste that has an IPFS CID.
#[derive(Debug, Clone)]
pub struct IpfsPost {
    /// Spool paste id (also the `/paste/{id}` and `/raw/{id}` key).
    pub id: String,
    pub title: String,
    pub ipfs_cid: String,
    /// Spool-internal `bafk...` content hash (not an IPFS CID).
    pub cid: String,
    pub timestamp: String,
    /// Spool-reported size in bytes.
    pub size: u64,
    /// The flatfs block for `ipfs_cid` exists in the local repo.
    pub available: bool,
    /// Size of the local block, only filled for the page's own rows.
    pub block_bytes: Option<u64>,
}

/// Result of one index query.
#[derive(Debug, Default)]
pub struct IpfsIndex {
    pub posts: Vec<IpfsPost>,
    /// Posts matching the query, before `limit`.
    pub matched: usize,
    /// Matching posts whose block resolves locally.
    pub available: usize,
    /// Rows read from the source, before filtering.
    pub scanned: usize,
    /// Where the rows came from: `index.jsonl` or `spool metadata`.
    pub source: &'static str,
    /// Matches skipped before `posts`, so a client can page through them.
    pub offset: usize,
}

/// Build the `/ipfs` page for `spool_dir`.
///
/// `query` matches case-insensitively against id, title and CID; an empty query
/// matches everything. Availability is a `stat` per row, so it is computed for
/// every match; `block_bytes` (a read-free `metadata` call) only for the rows
/// actually rendered.
pub fn load(spool_dir: &str, query: &str, limit: usize) -> IpfsIndex {
    load_page(spool_dir, query, 0, limit)
}

/// [`load`] with paging: skip `offset` matches, then return at most `limit`.
/// `matched` still counts every match, so a caller can walk the whole list.
pub fn load_page(spool_dir: &str, query: &str, offset: usize, limit: usize) -> IpfsIndex {
    let (rows, source, scanned) = rows_with_source(spool_dir);

    let needle = query.trim().to_lowercase();
    let mut posts: Vec<IpfsPost> = rows
        .into_iter()
        .filter(|row| !row.ipfs_cid.is_empty())
        .map(|row| IpfsPost {
            title: if row.title.trim().is_empty() {
                row.description.trim().chars().take(80).collect()
            } else {
                row.title
            },
            id: row.id,
            ipfs_cid: row.ipfs_cid,
            cid: row.cid,
            timestamp: row.timestamp,
            size: row.size,
            available: false,
            block_bytes: None,
        })
        .filter(|post| {
            needle.is_empty()
                || post.id.to_lowercase().contains(&needle)
                || post.title.to_lowercase().contains(&needle)
                || post.ipfs_cid.to_lowercase().contains(&needle)
        })
        .collect();

    for post in &mut posts {
        post.available = ipfs::block_path(&post.ipfs_cid)
            .map(|p| p.exists())
            .unwrap_or(false);
    }

    let matched = posts.len();
    let available = posts.iter().filter(|p| p.available).count();

    // Page before the per-row `block_bytes` stat, so a page costs its own size
    // rather than the whole match set.
    let offset = offset.min(posts.len());
    let page: Vec<IpfsPost> = posts.into_iter().skip(offset).take(limit).collect();
    let mut posts = page;
    for post in &mut posts {
        post.block_bytes = ipfs::block_path(&post.ipfs_cid)
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len());
    }

    IpfsIndex {
        posts,
        matched,
        available,
        scanned,
        source,
        offset,
    }
}
