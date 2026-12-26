//! The server's search dispatcher: one query, several optional backends.
//!
//! Postgres is an accelerator here, never a requirement. The spool backend
//! answers from `index.jsonl` plus the paste bodies it points at, needs no
//! daemon, no database and no index build, and is the default. The other two
//! are opt-in through `SEARCH_BACKEND`:
//!
//! | `SEARCH_BACKEND`      | backend  | notes                                    |
//! |-----------------------|----------|------------------------------------------|
//! | unset, `spool`, other | spool    | always available                         |
//! | `tantivy`             | tantivy  | rebuilt in the background at startup     |
//! | `postgres`            | postgres | needs a reachable database               |
//!
//! A backend that is asked for but cannot answer falls back to the spool and
//! reports why in the response, instead of returning a 500.
//!
//! The matching rules themselves live in `src/search_core.rs`, which has no
//! server dependencies and is compiled into `pastebin-wasm` as well.

use crate::db;
use crate::handlers::read_index_entries;
use crate::ipfs_index;
use crate::model::PasteIndex;
use crate::search_core::{self, Doc, Query, SearchResult};
use crate::tantivy_search;
use deadpool_postgres::Pool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Spool,
    Tantivy,
    Postgres,
}

impl Backend {
    /// The backend named by `SEARCH_BACKEND`; anything unrecognised is the
    /// spool, because a typo must not take search down.
    pub fn from_env() -> Self {
        match std::env::var("SEARCH_BACKEND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "tantivy" => Backend::Tantivy,
            "postgres" | "postgresql" | "pg" => Backend::Postgres,
            _ => Backend::Spool,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Backend::Spool => "spool",
            Backend::Tantivy => "tantivy",
            Backend::Postgres => "postgres",
        }
    }
}

/// Search's view of a paste index entry.
pub fn docs_from_entries(entries: &[PasteIndex]) -> Vec<Doc> {
    entries
        .iter()
        .map(|entry| Doc {
            id: entry.id.clone(),
            title: entry.title.clone(),
            description: entry.description.clone(),
            keywords: entry.keywords.clone(),
            timestamp: entry.timestamp.clone(),
            size: entry.size,
        })
        .collect()
}

/// Read at most `max_bytes` of a paste body.
///
/// Content search walks the whole catalogue when nothing matches, and some
/// pastes are megabytes: reading a bounded prefix keeps the worst case to a
/// predictable amount of I/O. A truncated prefix can only cause a miss for a
/// term that appears past the cut, which the response reports.
fn read_body_prefix(path: &str, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Bounds for the spool body scan (`SEARCH_MAX_BODY_SCAN`, `SEARCH_MAX_BODY_BYTES`).
fn body_scan_limits() -> (usize, usize) {
    let read = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    // Worst case for a query that matches nothing: 1000 bodies x 16 KiB.
    // Reading every body unbounded took 76 s cold over 5,965 pastes; this is
    // ~1.5 s cold and ~0.1 s warm, and `truncated` says when it stopped short.
    // `SEARCH_BACKEND=tantivy` is the option that removes the bound.
    let bodies = read("SEARCH_MAX_BODY_SCAN", 1_000).clamp(1, 100_000);
    let bytes = read("SEARCH_MAX_BODY_BYTES", 16 * 1024).clamp(0, 64 * 1024 * 1024);
    (bodies, bytes)
}

/// Answer `query` from the spool: `index.jsonl` for metadata, a bounded prefix
/// of the file each row names for content.
pub struct SpoolOutcome {
    pub results: Vec<SearchResult>,
    /// Bodies read before the hit or the budget ran out.
    pub bodies_scanned: usize,
    /// The scan hit its budget, so some pastes were not searched by content.
    pub truncated: bool,
}

pub fn search_spool(spool_dir: &str, query: &Query) -> SpoolOutcome {
    let (budget, max_bytes) = body_scan_limits();
    search_spool_with_limits(spool_dir, query, budget, max_bytes)
}

/// [`search_spool`] with explicit limits, so the budget is testable without
/// mutating process environment.
pub fn search_spool_with_limits(
    spool_dir: &str,
    query: &Query,
    budget: usize,
    max_bytes: usize,
) -> SpoolOutcome {
    let entries = read_index_entries(spool_dir);
    let paths: std::collections::HashMap<&str, &str> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry.uucp_path.as_str()))
        .collect();
    let docs = docs_from_entries(&entries);

    let mut bodies_scanned = 0usize;
    let mut truncated = false;
    let results = search_core::search(
        &docs,
        |id| {
            if bodies_scanned >= budget {
                truncated = true;
                return None;
            }
            bodies_scanned += 1;
            paths
                .get(id)
                .and_then(|path| read_body_prefix(path, max_bytes))
        },
        query,
    );

    SpoolOutcome {
        results,
        bodies_scanned,
        truncated,
    }
}

/// What a search call returned, and whether the requested backend was used.
pub struct Outcome {
    pub results: Vec<SearchResult>,
    pub backend: &'static str,
    /// Set when the requested backend could not answer and the spool did.
    pub fallback: Option<String>,
    /// Bodies the spool backend read (0 for a real index).
    pub bodies_scanned: usize,
    /// The spool body scan stopped at its budget.
    pub truncated: bool,
}

impl Outcome {
    fn spool(spool_dir: &str, query: &Query, fallback: Option<String>) -> Self {
        let outcome = search_spool(spool_dir, query);
        Self {
            results: outcome.results,
            backend: Backend::Spool.as_str(),
            fallback,
            bodies_scanned: outcome.bodies_scanned,
            truncated: outcome.truncated,
        }
    }
}

/// Run `query` on the configured backend, degrading to the spool.
pub async fn run(spool_dir: &str, query: &Query, pool: &Pool) -> Outcome {
    match Backend::from_env() {
        Backend::Spool => Outcome::spool(spool_dir, query, None),
        Backend::Tantivy => match tantivy_search::search_entries(&query.text, query.limit, &[]) {
            Ok(results) => Outcome {
                results,
                backend: Backend::Tantivy.as_str(),
                fallback: None,
                bodies_scanned: 0,
                truncated: false,
            },
            Err(error) => Outcome::spool(spool_dir, query, Some(format!("tantivy: {error}"))),
        },
        Backend::Postgres => {
            // `search_postgres` swallows a failed connection and returns an
            // empty list, so the connection is checked here where the reason
            // is still available.
            if let Err(error) = pool.get().await {
                return Outcome::spool(spool_dir, query, Some(format!("postgres: {error}")));
            }
            Outcome {
                results: db::search_postgres(pool, &query.text, query.limit).await,
                backend: Backend::Postgres.as_str(),
                fallback: None,
                bodies_scanned: 0,
                truncated: false,
            }
        }
    }
}

fn row_json(row: &ipfs_index::Row) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "title": row.title,
        "description": row.description,
        "cid": row.cid,
        "cid_v1": "",
        "witness": row.witness,
        "ipfs_cid": row.ipfs_cid,
        "timestamp": row.timestamp,
        "size": row.size,
        "uucp_path": row.uucp_path,
    })
}

/// Spool answer for `/api/cid-search?q=`: substring match on the spool content
/// hash, the IPFS CID, the paste id, the title or the description.
pub fn cid_search_spool(spool_dir: &str, needle: &str, limit: usize) -> Vec<serde_json::Value> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    ipfs_index::rows(spool_dir)
        .iter()
        .filter(|row| {
            row.cid.to_lowercase().contains(&needle)
                || row.ipfs_cid.to_lowercase().contains(&needle)
                || row.id.to_lowercase().contains(&needle)
                || row.title.to_lowercase().contains(&needle)
                || row.description.to_lowercase().contains(&needle)
        })
        .take(limit)
        .map(row_json)
        .collect()
}

/// Spool answer for `/api/search/ipfs?name=&cid=`: pastes whose title or
/// description matches `name`, optionally narrowed to an exact IPFS CID.
/// With an empty `name`, any paste carrying a CID matches.
pub fn ipfs_name_search_spool(
    spool_dir: &str,
    name: &str,
    cid: &str,
    limit: usize,
) -> Vec<serde_json::Value> {
    let name = name.trim().to_lowercase();
    ipfs_index::rows(spool_dir)
        .iter()
        .filter(|row| !row.ipfs_cid.is_empty())
        .filter(|row| cid.trim().is_empty() || row.ipfs_cid == cid.trim())
        .filter(|row| {
            name.is_empty()
                || row.title.to_lowercase().contains(&name)
                || row.description.to_lowercase().contains(&name)
                || row.id.to_lowercase().contains(&name)
        })
        .take(limit)
        .map(row_json)
        .collect()
}
