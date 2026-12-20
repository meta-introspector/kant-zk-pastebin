//! CID references between pastes.
//!
//! A paste already carries its own IPFS CID in its header (`IPFS: Qm...`) and
//! may mention CIDs of other pastes in its body. This module turns that into
//! something queryable:
//!
//! - [`index_spool`] reads every `<id>.txt` in a spool, takes the header fields
//!   (`Title`, `Keywords`, `CID`, `Witness`, `IPFS`, `Reply-To`) and appends one
//!   `index.jsonl` row per paste. This is what makes an imported spool visible
//!   to `/browse`, `/ipfs` and the CID search without re-hashing file bodies.
//! - [`resolve`] answers "which pastes does this paste reference": it reads one
//!   paste, extracts the CIDs in its body, and maps each CID back to the paste
//!   that owns it (the CID token in a stored filename first, then a legacy
//!   `<cid>.cid` alias, then the catalogue's `ipfs_cid`).
//!   That is what makes a paste that lists many CIDs act as a collection.
//! - [`fetch_to_pastes`] pulls CIDs that have no paste yet through the
//!   in-process rust IPFS node ([`crate::ipfs_node::mirror`] for the blocks
//!   this node is missing) and stores each as a new paste.
//! - [`scan`] resolves every paste at once, [`write_scan`] keeps the rows, and
//!   [`render_scan_page`] is `/cids`: the last scan's counts, every reference
//!   and the CIDs still unowned, served from that file without re-scanning.
//!
//! A collection is not a new on-disk format: it is an ordinary paste whose body
//! lists CIDs, one per line, so `curl`, the CLI, the API and the web page all
//! read the same bytes.

use crate::ipfs;
use crate::ipfs_node;
use crate::model::{Paste, PasteIndex};
use ipld_core::cid::Cid;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// How much of a paste is read to parse its header. Headers are a handful of
/// lines; reading 16 KiB keeps a 100 MB paste from being loaded to index it.
const HEADER_SCAN_BYTES: usize = 16 * 1024;

// === Header ===

/// The `Key: value` block at the top of a stored paste.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    pub title: String,
    pub description: String,
    pub keywords: Vec<String>,
    /// Spool-internal content hash (`bafk<hex>`), not an IPFS CID.
    pub cid: String,
    pub witness: String,
    /// The CID this paste's content was added under, if it was added at all.
    pub ipfs: String,
    pub reply_to: String,
    /// Byte offset of the body, just past the blank line that ends the header.
    pub body_offset: usize,
}

/// Parse the header a stored paste begins with:
///
/// ```text
/// --- 20260308_020046_mosnter-walk ---
/// Title: mosnter walk
/// Keywords: bott,d4,github
/// CID: bafk71d49c7b89faf7eff6ed4bd2699f21b8
/// Witness: 71d4...
/// IPFS: QmSucadkTj8bb5wzzQg1eTRvv7ohfV5p8naceh8rGaKsNf
///
/// body...
/// ```
///
/// A file without the `--- id ---` banner is returned with an empty header and
/// `body_offset = 0`, so the caller treats the whole file as body rather than
/// mistaking a leading `Title:` line in prose for metadata.
pub fn parse_header(text: &str) -> Header {
    let mut header = Header::default();
    let mut offset = 0usize;
    let mut seen_banner = false;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if !seen_banner {
            if trimmed.starts_with("--- ") && trimmed.ends_with(" ---") {
                seen_banner = true;
                offset += line.len();
                continue;
            }
            return header;
        }
        if trimmed.trim().is_empty() {
            offset += line.len();
            header.body_offset = offset;
            return header;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let value = value.trim();
            match key.trim() {
                "Title" => header.title = value.to_string(),
                "Description" => header.description = value.to_string(),
                "Keywords" => {
                    header.keywords = value
                        .split(',')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(str::to_string)
                        .collect()
                }
                "CID" => header.cid = value.to_string(),
                "Witness" => header.witness = value.to_string(),
                "IPFS" => header.ipfs = value.to_string(),
                "Reply-To" => header.reply_to = value.to_string(),
                _ => {}
            }
        }
        offset += line.len();
    }
    // No blank line before EOF: everything after the banner was header.
    header.body_offset = offset;
    header
}

// === CIDs ===

/// True when `s` is a syntactically valid IPFS CID (v0 or v1).
///
/// The spool's own `CID:` value is `bafk` followed by 32 hex characters, which
/// is *not* a CID; parsing keeps it out of references.
pub fn is_cid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.parse::<Cid>().is_ok()
}

/// Every distinct CID in `text`, in first-seen order.
///
/// The text is split on whitespace, quotes, brackets, commas and slashes, so
/// both a bare CID and one inside `/ipfs/<cid>` or a gateway URL are found.
/// Each candidate is parsed as a CID, so hex digests and prose that merely
/// looks base32 are dropped.
pub fn cids_in(text: &str) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut found = Vec::new();
    for raw in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                    | '/' | '\\' | '|' | '*'
            )
    }) {
        let token = raw.trim_matches(['.', ':', '!', '?', '#', '@']);
        if token.len() < 32 {
            continue;
        }
        if !(token.starts_with("Qm") || token.starts_with("ba") || token.starts_with('z')) {
            continue;
        }
        if !seen.insert(token) {
            continue;
        }
        if is_cid(token) {
            found.push(token.to_string());
        }
    }
    found
}

// === Spool index ===

/// What one `index` run did.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct IndexReport {
    /// `.txt` files seen in the spool root.
    pub scanned: usize,
    /// Rows appended to `index.jsonl`.
    pub added: usize,
    /// Pastes that already had a catalogue row (never rewritten).
    pub already_indexed: usize,
    /// Added rows whose paste has no IPFS CID in its header.
    pub without_ipfs: usize,
    /// True when nothing was written.
    pub dry_run: bool,
}

fn existing_ids(index_file: &Path) -> HashSet<String> {
    fs::read_to_string(index_file)
        .map(|raw| {
            raw.lines()
                .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
                .map(|row| row.id)
                .collect()
        })
        .unwrap_or_default()
}

/// `20260308_020046_some-title` -> `20260308_020046`.
fn timestamp_of(id: &str) -> String {
    let bytes = id.as_bytes();
    if bytes.len() >= 15
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'_'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
    {
        id[..15].to_string()
    } else {
        String::new()
    }
}

/// Read at most [`HEADER_SCAN_BYTES`] of a paste and parse its header.
fn read_header(path: &Path) -> Option<Header> {
    let file = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; HEADER_SCAN_BYTES];
    let mut file = file;
    let n = file.read(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    Some(parse_header(&text))
}

/// Index every paste in `spool_dir` into its `index.jsonl` catalogue.
///
/// Only rows that are missing are appended; an id already present is counted
/// and left alone, so a re-run is a cheap no-op and a hand-edited row survives.
/// Header fields are used verbatim (the file is the record); `size` is the
/// stored file's size and `ngrams` come from the title and keywords, matching
/// what `handlers::write_index_entry` writes for a new paste.
pub fn index_spool(spool_dir: &str, dry_run: bool) -> std::io::Result<IndexReport> {
    let dir = Path::new(spool_dir);
    let index_file = dir.join("index.jsonl");
    let mut seen = existing_ids(&index_file);
    let mut report = IndexReport {
        dry_run,
        ..IndexReport::default()
    };
    let mut lines: Vec<String> = Vec::new();

    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".txt"))
        .collect();
    names.sort();

    for name in names {
        report.scanned += 1;
        let Some(id) = name.strip_suffix(".txt") else {
            continue;
        };
        if !safe_id(id) || seen.contains(id) {
            report.already_indexed += 1;
            continue;
        }
        let path = dir.join(&name);
        let Some(header) = read_header(&path) else {
            continue;
        };
        let size = fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
        let ipfs_cid = Some(header.ipfs.clone())
            .filter(|cid| is_cid(cid))
            .map(|cid| cid.to_string());
        if ipfs_cid.is_none() {
            report.without_ipfs += 1;
        }

        let row = PasteIndex {
            author: String::new(),
            client: String::new(),
            user_agent: String::new(),
            id: id.to_string(),
            title: if header.title.trim().is_empty() {
                id.to_string()
            } else {
                header.title.clone()
            },
            description: Some(header.description.clone()).filter(|d| !d.trim().is_empty()),
            ngrams: crate::tagging::extract_ngrams(
                &format!("{} {}", header.title, header.keywords.join(" ")),
                3,
                10,
            ),
            keywords: header.keywords.clone(),
            cid: header.cid.clone(),
            witness: header.witness.clone(),
            timestamp: timestamp_of(id),
            filename: name.clone(),
            ipfs_cid,
            reply_to: Some(header.reply_to.clone()).filter(|r| !r.trim().is_empty()),
            size,
            uucp_path: path.to_string_lossy().to_string(),
            root: None,
        };
        match serde_json::to_string(&row) {
            Ok(json) => lines.push(format!("{json}\n")),
            Err(_) => continue,
        }
        seen.insert(id.to_string());
        report.added += 1;
    }

    if !dry_run && !lines.is_empty() {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&index_file)?;
        file.write_all(lines.concat().as_bytes())?;
        file.sync_all()?;
    }

    Ok(report)
}

// === Resolution ===

/// One CID a paste mentions, and the paste it resolves to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ref {
    pub cid: String,
    /// Paste that owns this block, when the spool has one.
    pub paste_id: Option<String>,
    pub title: Option<String>,
    /// The block is in this node's flatfs store.
    pub available: bool,
}

/// A paste and the pastes it references.
#[derive(Debug, Clone, Serialize)]
pub struct Resolution {
    pub paste_id: String,
    /// The paste's own `IPFS:` header CID, if it has a valid one.
    pub ipfs_cid: Option<String>,
    pub refs: Vec<Ref>,
    /// How many of `refs` resolve to a paste in this spool.
    pub linked: usize,
    /// How many of `refs` have their block in the local store.
    pub available: usize,
}

/// A paste id becomes a file name and a URL segment; refuse anything that
/// would escape the spool.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 251
        && !id.starts_with('.')
        && !id.contains(['/', '\\', '\n', '\r', '\0'])
}

/// Read the spool catalogue. Unparsable lines are skipped: one damaged row
/// must not hide the rest.
pub fn load_entries(spool_dir: &str) -> Vec<PasteIndex> {
    fs::read_to_string(Path::new(spool_dir).join("index.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect()
}

/// The paste that owns `cid`, if the spool has one.
///
/// The stored filename carries the CID's token, so the name is the authority for
/// content this spool addressed itself; a legacy `<cid>.cid` sidecar covers
/// older records and fetched CIDs, and the catalogue's `ipfs_cid` covers the
/// rest.
fn linked_paste(
    dir: &Path,
    by_cid: &HashMap<&str, &PasteIndex>,
    cid: &str,
) -> Option<(String, Option<String>)> {
    if let Some(id) = crate::ipfs::paste_id_for_cid(dir, cid) {
        return Some((id, None));
    }
    if let Ok(target) = fs::read_to_string(dir.join(format!("{cid}.cid"))) {
        let id = target.trim();
        if safe_id(id) && dir.join(format!("{id}.txt")).is_file() {
            return Some((id.to_string(), None));
        }
    }
    by_cid
        .get(cid)
        .map(|row| (row.id.clone(), Some(row.title.clone())))
}

fn title_of(entries: &[PasteIndex], id: &str) -> Option<String> {
    entries
        .iter()
        .find(|row| row.id == id)
        .map(|row| row.title.clone())
}

/// Resolve `needle` (a paste id or a CID) against `entries`, asking
/// `available` whether a block is local.
///
/// This is split from [`resolve`] so the web page can reuse the catalogue it
/// already loaded, and so tests can decide availability themselves.
pub fn resolve_with_entries<F>(
    spool_dir: &str,
    entries: &[PasteIndex],
    needle: &str,
    available: F,
) -> Option<Resolution>
where
    F: Fn(&str) -> bool,
{
    let needle = needle.trim();
    if needle.is_empty() || !safe_id(needle) {
        return None;
    }
    let dir = Path::new(spool_dir);

    // A paste id, the CID token in a stored filename, a legacy `<cid>.cid`
    // alias, or a catalogue CID all name a paste.
    let paste_id = if dir.join(format!("{needle}.txt")).is_file() {
        needle.to_string()
    } else if let Some(id) = crate::ipfs::paste_id_for_cid(dir, needle) {
        id
    } else if let Some(target) = fs::read_to_string(dir.join(format!("{needle}.cid")))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| safe_id(s) && dir.join(format!("{s}.txt")).is_file())
    {
        target
    } else {
        entries
            .iter()
            .find(|row| row.ipfs_cid.as_deref() == Some(needle))
            .map(|row| row.id.clone())?
    };

    let raw = fs::read(dir.join(format!("{paste_id}.txt"))).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let header = parse_header(&text);
    let own = Some(header.ipfs.clone()).filter(|cid| is_cid(cid));
    let body = text.get(header.body_offset..).unwrap_or("");

    let by_cid: HashMap<&str, &PasteIndex> = entries
        .iter()
        .filter_map(|row| row.ipfs_cid.as_deref().map(|cid| (cid, row)))
        .collect();

    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    for cid in cids_in(body) {
        if Some(&cid) == own.as_ref() || !seen.insert(cid.clone()) {
            continue;
        }
        let linked = linked_paste(dir, &by_cid, &cid);
        // An alias that points back at this paste is a self-link, not a
        // reference: drop it instead of listing the page it is already on.
        if linked.as_ref().map(|(id, _)| id == &paste_id).unwrap_or(false) {
            continue;
        }
        let title = linked
            .as_ref()
            .and_then(|(id, title)| title.clone().or_else(|| title_of(entries, id)));
        refs.push(Ref {
            available: available(&cid),
            cid,
            paste_id: linked.map(|(id, _)| id),
            title,
        });
    }

    let linked = refs.iter().filter(|r| r.paste_id.is_some()).count();
    let available = refs.iter().filter(|r| r.available).count();

    Some(Resolution {
        paste_id,
        ipfs_cid: own,
        refs,
        linked,
        available,
    })
}

/// [`resolve_with_entries`] with the catalogue read from disk and availability
/// answered by this node's block store.
pub fn resolve(spool_dir: &str, needle: &str) -> Option<Resolution> {
    let entries = load_entries(spool_dir);
    resolve_with_entries(spool_dir, &entries, needle, ipfs::has_block)
}

// === Batch scan ===

/// One paste's references, as found by a spool-wide scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannedPaste {
    pub paste_id: String,
    pub refs: Vec<Ref>,
}

/// Aggregate result of resolving every paste in a spool in one pass.
///
/// `linked` and `available` count distinct CIDs, so a CID named by ten pastes
/// is only asked for once; `mentions` counts every occurrence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanReport {
    pub pastes: usize,
    pub pastes_with_refs: usize,
    /// Distinct (paste, CID) references.
    pub refs: usize,
    pub unique_cids: usize,
    /// Distinct CIDs a paste in this spool owns.
    pub linked: usize,
    /// Distinct CIDs whose block is in the local store.
    pub available: usize,
    /// Referenced CIDs that no paste owns, in first-mention order.
    #[serde(default)]
    pub unlinked: Vec<String>,
    pub unreadable: usize,
}

/// Resolve every paste body in the spool against one loaded catalogue.
///
/// This is [`resolve_with_entries`] batch-wise: the catalogue map, the alias
/// lookups and the availability probe are each built once, which is what makes
/// scanning thousands of pastes cheap enough to run on demand.
pub fn scan_with<F>(
    spool_dir: &str,
    entries: &[PasteIndex],
    available: F,
) -> (Vec<ScannedPaste>, ScanReport)
where
    F: Fn(&str) -> bool,
{
    let dir = Path::new(spool_dir);
    let by_cid: HashMap<&str, &PasteIndex> = entries
        .iter()
        .filter_map(|row| row.ipfs_cid.as_deref().map(|cid| (cid, row)))
        .collect();
    let titles: HashMap<&str, &str> = entries
        .iter()
        .map(|row| (row.id.as_str(), row.title.as_str()))
        .collect();

    let mut links: HashMap<String, Option<(String, Option<String>)>> = HashMap::new();
    let mut availability: HashMap<String, bool> = HashMap::new();
    let mut rows = Vec::new();
    let mut report = ScanReport::default();
    // A catalogue can hold more than one row per paste (an import can append
    // ids that already had a row); each paste is scanned once.
    let mut scanned: HashSet<&str> = HashSet::new();

    for row in entries {
        if !scanned.insert(row.id.as_str()) {
            continue;
        }
        let Ok(raw) = fs::read(dir.join(format!("{}.txt", row.id))) else {
            report.unreadable += 1;
            continue;
        };
        report.pastes += 1;
        let text = String::from_utf8_lossy(&raw);
        let header = parse_header(&text);
        let own = Some(header.ipfs.clone()).filter(|cid| is_cid(cid));
        let body = text.get(header.body_offset..).unwrap_or("");

        let mut seen = HashSet::new();
        let mut refs = Vec::new();
        for cid in cids_in(body) {
            if Some(&cid) == own.as_ref() || !seen.insert(cid.clone()) {
                continue;
            }
            let linked = links
                .entry(cid.clone())
                .or_insert_with(|| linked_paste(dir, &by_cid, &cid))
                .clone();
            // An alias back to this paste is a self-link, not a reference.
            if linked
                .as_ref()
                .map(|(id, _)| id == &row.id)
                .unwrap_or(false)
            {
                continue;
            }
            let local = *availability
                .entry(cid.clone())
                .or_insert_with(|| available(&cid));
            let title = linked.as_ref().and_then(|(id, title)| {
                title
                    .clone()
                    .or_else(|| titles.get(id.as_str()).map(|t| t.to_string()))
            });
            refs.push(Ref {
                available: local,
                cid,
                paste_id: linked.map(|(id, _)| id),
                title,
            });
        }

        if !refs.is_empty() {
            report.pastes_with_refs += 1;
        }
        report.refs += refs.len();
        rows.push(ScannedPaste {
            paste_id: row.id.clone(),
            refs,
        });
    }

    let mut unique = HashSet::new();
    for row in &rows {
        for reference in &row.refs {
            if unique.insert(reference.cid.as_str()) {
                report.unique_cids += 1;
                match links.get(&reference.cid) {
                    Some(Some(_)) => report.linked += 1,
                    _ => report.unlinked.push(reference.cid.clone()),
                }
                if availability.get(&reference.cid).copied().unwrap_or(false) {
                    report.available += 1;
                }
            }
        }
    }

    (rows, report)
}

/// [`scan_with`] with catalogue already loaded and availability answered by
/// this node's block store.
pub fn scan(spool_dir: &str, entries: &[PasteIndex]) -> (Vec<ScannedPaste>, ScanReport) {
    scan_with(spool_dir, entries, ipfs::has_block)
}

/// Recount a [`ScanReport`] from scan rows alone.
///
/// The rows carry every aggregate the report has (linked, local, unlinked),
/// so a rows file written by an older build — or by a `--out` outside the
/// spool — can still back `/cids` without re-reading paste bodies.
pub fn report_from_rows(rows: &[ScannedPaste]) -> ScanReport {
    let mut report = ScanReport {
        pastes: rows.len(),
        ..Default::default()
    };
    let mut seen: HashSet<&str> = HashSet::new();
    for row in rows {
        if !row.refs.is_empty() {
            report.pastes_with_refs += 1;
        }
        report.refs += row.refs.len();
        for reference in &row.refs {
            if !seen.insert(reference.cid.as_str()) {
                continue;
            }
            report.unique_cids += 1;
            match reference.paste_id {
                Some(_) => report.linked += 1,
                None => report.unlinked.push(reference.cid.clone()),
            }
            if reference.available {
                report.available += 1;
            }
        }
    }
    report
}

/// Where `cids scan` leaves its rows: what `/cids` reads back.
pub fn scan_store_path(spool_dir: &str) -> PathBuf {
    Path::new(spool_dir).join("cid-scan.jsonl")
}

/// The small companion of the rows file: aggregates, timestamp, paths.
pub fn scan_summary_path(spool_dir: &str) -> PathBuf {
    Path::new(spool_dir).join("cid-scan-summary.json")
}

/// What one scan run recorded, without the rows themselves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanRecord {
    pub generated: String,
    pub spool: String,
    pub rows_path: String,
    pub report: ScanReport,
}

/// A [`ScanRecord`] plus the rows it points at — what the page and API serve.
#[derive(Debug, Clone, Serialize)]
pub struct ScanSnapshot {
    pub record: ScanRecord,
    pub rows: Vec<ScannedPaste>,
}

/// Write a scan's rows (default: `<spool>/cid-scan.jsonl`) and its summary.
///
/// The summary is what lets `/cids` show the unreadable count and the run
/// timestamp, which the rows alone cannot express.
pub fn write_scan(
    spool_dir: &str,
    out: Option<&Path>,
    rows: &[ScannedPaste],
    report: &ScanReport,
) -> Result<ScanRecord, String> {
    let rows_path = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| scan_store_path(spool_dir));
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row).map_err(|e| e.to_string())?);
        text.push('\n');
    }
    fs::write(&rows_path, text).map_err(|e| format!("write {}: {e}", rows_path.display()))?;

    let record = ScanRecord {
        generated: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        spool: spool_dir.to_string(),
        rows_path: rows_path.to_string_lossy().into_owned(),
        report: report.clone(),
    };
    let summary_path = scan_summary_path(spool_dir);
    let summary = serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?;
    fs::write(&summary_path, format!("{summary}\n"))
        .map_err(|e| format!("write {}: {e}", summary_path.display()))?;
    Ok(record)
}

fn read_scan_rows(path: &Path) -> Option<Vec<ScannedPaste>> {
    let text = fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    )
}

/// The last scan for this spool, or `None` when none has run.
///
/// A rows file without its summary (an older run, or one written elsewhere) is
/// still served: the aggregates are recounted from the rows and the timestamp
/// comes from the file's mtime.
pub fn load_scan(spool_dir: &str) -> Option<ScanSnapshot> {
    let record = match fs::read_to_string(scan_summary_path(spool_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<ScanRecord>(&text).ok())
    {
        Some(record) => record,
        None => {
            let rows_path = scan_store_path(spool_dir);
            let meta = fs::metadata(&rows_path).ok()?;
            let rows = read_scan_rows(&rows_path)?;
            let generated = meta
                .modified()
                .ok()
                .map(|time| {
                    chrono::DateTime::<chrono::Utc>::from(time)
                        .format("%Y-%m-%dT%H:%M:%SZ")
                        .to_string()
                })
                .unwrap_or_default();
            ScanRecord {
                generated,
                spool: spool_dir.to_string(),
                rows_path: rows_path.to_string_lossy().into_owned(),
                report: report_from_rows(&rows),
            }
        }
    };
    let rows = read_scan_rows(Path::new(&record.rows_path)).unwrap_or_default();
    Some(ScanSnapshot { record, rows })
}

/// HTML block for a paste page: the pastes this paste references.
///
/// Every value is escaped; links point at `/paste/{id}` (a stored paste) or
/// `/ipfs/{cid}` (the stored block) and nothing else.
pub fn render_refs(resolution: &Resolution, base_path: &str) -> String {
    if resolution.refs.is_empty() {
        return String::new();
    }
    let rows: String = resolution
        .refs
        .iter()
        .map(|r| {
            let title = r
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("(untitled)");
            let target = match &r.paste_id {
                Some(id) => format!(
                    r#"<a href="{bp}/paste/{id}">{title}</a>"#,
                    bp = crate::view::html_escape(base_path),
                    id = crate::view::html_escape(id),
                    title = crate::view::html_escape(title)
                ),
                None => format!(
                    r#"<span class="missing">no paste yet</span> <a href="/ipfs/{cid}">block</a>"#,
                    cid = crate::view::html_escape(&r.cid)
                ),
            };
            let badge = if r.available {
                r#"<span class="ok">✓ local</span>"#
            } else {
                r#"<span class="miss">✗ missing</span>"#
            };
            format!(
                r#"<tr><td class="cid"><a href="/ipfs/{cid}" title="{full}">{short}…</a></td><td>{target}</td><td>{badge}</td></tr>"#,
                cid = crate::view::html_escape(&r.cid),
                full = crate::view::html_escape(&r.cid),
                short = crate::view::html_escape(&r.cid.chars().take(16).collect::<String>()),
                target = target,
                badge = badge
            )
        })
        .collect();

    format!(
        r#"<style>
.cid-refs{{margin:15px 0;border:1px solid #0f0;background:#101010}}
.cid-refs table{{width:100%;border-collapse:collapse;font-size:12px}}
.cid-refs td{{padding:4px 8px;border-bottom:1px solid #123}}
.cid-refs .cid a{{color:#0ff}}
.cid-refs .ok{{color:#0f0}}
.cid-refs .miss{{color:#f55}}
</style>
<div class="cid-refs">
<h3>🔗 Referenced pastes ({count} CIDs, {linked} linked, {available} local)</h3>
<table>{rows}</table>
</div>"#,
        count = resolution.refs.len(),
        linked = resolution.linked,
        available = resolution.available,
        rows = rows
    )
}

/// `/cids` — the last spool-wide scan: aggregates, every reference resolved,
/// and the CIDs no paste owns yet.
///
/// The categories a scan can be narrowed to.
///
/// Each variant matches one clickable count on the summary strip. `unreadable`
/// is not here: the rows file holds references, and a paste that cannot be read
/// contributes none, so that count has no rows to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFilter {
    All,
    Linked,
    Local,
    Unlinked,
}

impl ScanFilter {
    /// An unknown or absent `?f=` means the whole scan.
    pub fn parse(value: &str) -> ScanFilter {
        match value.trim().to_lowercase().as_str() {
            "linked" => ScanFilter::Linked,
            "local" | "available" => ScanFilter::Local,
            "unlinked" => ScanFilter::Unlinked,
            _ => ScanFilter::All,
        }
    }

    /// The `?f=` value, empty for the default view.
    pub fn key(self) -> &'static str {
        match self {
            ScanFilter::All => "",
            ScanFilter::Linked => "linked",
            ScanFilter::Local => "local",
            ScanFilter::Unlinked => "unlinked",
        }
    }

    /// What the heading calls this view.
    pub fn label(self) -> &'static str {
        match self {
            ScanFilter::All => "",
            ScanFilter::Linked => "linked only",
            ScanFilter::Local => "block local only",
            ScanFilter::Unlinked => "unlinked only",
        }
    }

    fn matches(self, reference: &Ref) -> bool {
        match self {
            ScanFilter::All => true,
            ScanFilter::Linked => reference.paste_id.is_some(),
            ScanFilter::Local => reference.available,
            ScanFilter::Unlinked => reference.paste_id.is_none(),
        }
    }

    fn empty_message(self) -> &'static str {
        match self {
            ScanFilter::All => "No reference matched that filter.",
            ScanFilter::Linked => "No reference resolves to a paste.",
            ScanFilter::Local => "No referenced CID has its block in the local store.",
            ScanFilter::Unlinked => "Every referenced CID resolves to a paste.",
        }
    }
}

/// One count on the summary strip. The categories that map to a row condition
/// link to the filtered view; the rest are plain, because there is no list of
/// pastes behind them in a scan.
fn stat_box(
    count: usize,
    label: &str,
    link: Option<ScanFilter>,
    active: ScanFilter,
    bp: &str,
    query: &str,
    warn: bool,
) -> String {
    let number = if warn {
        format!(r#"<b class="warn">{count}</b>"#)
    } else {
        format!("<b>{count}</b>")
    };
    let inner = format!("{number}<span>{label}</span>");
    match link {
        Some(filter) => {
            let mut href = format!("{bp}/cids");
            let mut sep = '?';
            if !filter.key().is_empty() {
                href.push_str(&format!("{sep}f={}", filter.key()));
                sep = '&';
            }
            if !query.trim().is_empty() {
                href.push_str(&format!("{sep}q={}", urlencoding::encode(query.trim())));
            }
            let class = if filter == active { "active" } else { "" };
            format!(r#"<a class="{class}" href="{href}">{inner}</a>"#)
        }
        None => format!("<div>{inner}</div>"),
    }
}

/// The page never scans: it renders the rows and summary that `cids scan`
/// wrote, so opening it on an 8k-paste spool is a file read, not 70 seconds of
/// paste bodies and block probes.
pub fn render_scan_page(
    spool_dir: &str,
    snapshot: Option<&ScanSnapshot>,
    base_path: &str,
    query: &str,
    filter: ScanFilter,
) -> String {
    let bp = crate::view::html_escape(base_path);
    let needle = query.trim().to_lowercase();
    let empty: &[ScannedPaste] = &[];
    let (record, rows) = match snapshot {
        Some(snapshot) => (Some(&snapshot.record), snapshot.rows.as_slice()),
        None => (None, empty),
    };

    // One table row per (paste, CID) pair, filtered the same way `/ipfs`
    // filters: a substring of the paste id, the CID or the target's title.
    let mut body = String::new();
    let mut shown = 0usize;
    let mut shown_linked = 0usize;
    let mut shown_local = 0usize;
    // The summary counts distinct CIDs, the table counts mentions, so a CID
    // named by ten pastes is ten rows and one CID. Both numbers are shown, or
    // `100 unlinked` would appear to disagree with 174 rows.
    let mut shown_cids: HashSet<&str> = HashSet::new();
    for row in rows {
        for reference in &row.refs {
            if !filter.matches(reference) {
                continue;
            }
            let title = reference.title.as_deref().unwrap_or("").trim();
            if !needle.is_empty() {
                let hit = row.paste_id.to_lowercase().contains(&needle)
                    || reference.cid.to_lowercase().contains(&needle)
                    || reference
                        .paste_id
                        .as_deref()
                        .map(|id| id.to_lowercase().contains(&needle))
                        .unwrap_or(false)
                    || title.to_lowercase().contains(&needle);
                if !hit {
                    continue;
                }
            }
            shown += 1;
            shown_cids.insert(reference.cid.as_str());
            if reference.paste_id.is_some() {
                shown_linked += 1;
            }
            if reference.available {
                shown_local += 1;
            }
            let target = match &reference.paste_id {
                Some(id) => format!(
                    r#"<a href="{bp}/paste/{id}">{title}</a>"#,
                    bp = bp,
                    id = crate::view::html_escape(id),
                    title = crate::view::html_escape(if title.is_empty() { id } else { title })
                ),
                None => r#"<span class="miss">no paste yet</span>"#.to_string(),
            };
            let badge = if reference.available {
                r#"<span class="ok">✓ local</span>"#
            } else {
                r#"<span class="miss">✗ missing</span>"#
            };
            body.push_str(&format!(
                r#"<tr>
<td><a href="{bp}/paste/{pid}">{pid}</a></td>
<td class="cid"><a href="/ipfs/{cid}" title="{cid}">{short}…</a></td>
<td>{target}</td>
<td>{badge}</td>
</tr>"#,
                bp = bp,
                pid = crate::view::html_escape(&row.paste_id),
                cid = crate::view::html_escape(&reference.cid),
                short = crate::view::html_escape(
                    &reference.cid.chars().take(16).collect::<String>()
                ),
                target = target,
                badge = badge
            ));
        }
    }
    if body.is_empty() {
        let message = if record.is_some() {
            if !needle.is_empty() {
                "No reference matched that filter."
            } else if filter == ScanFilter::All {
                "No paste in this spool references another CID."
            } else {
                filter.empty_message()
            }
        } else {
            "No scan has run for this spool yet."
        };
        body.push_str(&format!(
            r#"<tr><td colspan="4" class="empty">{message}</td></tr>"#
        ));
    }

    let (summary, stats, unlinked_section) = match record {
        Some(record) => {
            let report = &record.report;
            // Only drawn when there are any: a rows file without a summary
            // cannot know this count, so a hard 0 would be a false claim.
            let unreadable_stat = if report.unreadable > 0 {
                stat_box(report.unreadable, "unreadable rows", None, filter, &bp, query, true)
            } else {
                String::new()
            };
            let stats = format!(
                r#"<div class="stats">{pastes}{with_refs}{refs}{unique}{linked}{available}{unlinked}{unreadable_stat}</div>"#,
                pastes = stat_box(report.pastes, "pastes scanned", None, filter, &bp, query, false),
                with_refs = stat_box(
                    report.pastes_with_refs,
                    "pastes with CIDs",
                    None,
                    filter,
                    &bp,
                    query,
                    false
                ),
                refs = stat_box(report.refs, "references", Some(ScanFilter::All), filter, &bp, query, false),
                unique = stat_box(report.unique_cids, "unique CIDs", None, filter, &bp, query, false),
                linked = stat_box(
                    report.linked,
                    "linked to a paste",
                    Some(ScanFilter::Linked),
                    filter,
                    &bp,
                    query,
                    false
                ),
                available = stat_box(
                    report.available,
                    "block local",
                    Some(ScanFilter::Local),
                    filter,
                    &bp,
                    query,
                    false
                ),
                unlinked = stat_box(
                    report.unlinked.len(),
                    "unlinked",
                    Some(ScanFilter::Unlinked),
                    filter,
                    &bp,
                    query,
                    true
                ),
                unreadable_stat = unreadable_stat,
            );
            // The same 100 CIDs are listed at the bottom, so the list is only
            // drawn where it belongs: the unfiltered view and the unlinked one.
            let unlinked_section = if matches!(filter, ScanFilter::All | ScanFilter::Unlinked) {
                let list: String = report
                    .unlinked
                    .iter()
                    .filter(|cid| needle.is_empty() || cid.to_lowercase().contains(&needle))
                    .map(|cid| {
                        format!(
                            r#"<li><a href="/ipfs/{cid}">{cid}</a></li>"#,
                            cid = crate::view::html_escape(cid)
                        )
                    })
                    .collect();
                let list = if list.is_empty() {
                    if needle.is_empty() {
                        r#"<div class="empty">Every referenced CID resolves to a paste.</div>"#.to_string()
                    } else {
                        r#"<div class="empty">No unlinked CID matched that filter.</div>"#.to_string()
                    }
                } else {
                    format!(r#"<ul class="cids">{list}</ul>"#)
                };
                format!(
                    r#"<h2>Unlinked CIDs <span class="muted">(no paste owns these)</span></h2>
{list}"#
                )
            } else {
                String::new()
            };
            let summary = format!(
                r#"Scan of <code>{spool}</code> generated {generated}. These are the counts from that run, not a live scan."#,
                spool = crate::view::html_escape(&record.spool),
                generated = crate::view::html_escape(&record.generated),
            );
            (summary, stats, unlinked_section)
        }
        None => {
            let summary = format!(
                r#"No scan has run for <code>{spool}</code> yet. Run <code>kant-pastebin cids scan --spool {spool}</code> to write <code>{rows_path}</code>, then reload this page."#,
                spool = crate::view::html_escape(spool_dir),
                rows_path = crate::view::html_escape(
                    &scan_store_path(spool_dir).to_string_lossy()
                ),
            );
            (summary, String::new(), String::new())
        }
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>CID references - kant-pastebin</title>
<style>
body {{ background:#000;color:#0f0;font-family:monospace;padding:20px; }}
a {{ color:#0ff;text-decoration:none; }}
h1 {{ font-size:20px;margin-bottom:5px; }}
h2 {{ font-size:15px;color:#0ff;margin:22px 0 8px; }}
.summary {{ color:#888;margin-bottom:12px; }}
.muted {{ color:#888;font-weight:normal; }}
.stats {{ display:flex;flex-wrap:wrap;gap:10px;margin:12px 0; }}
.stats div, .stats a {{ border:1px solid #0f0;padding:8px 12px;min-width:110px;display:block;color:inherit; }}
.stats a:hover {{ border-color:#0ff; }}
.stats a.active {{ border-color:#ff0;background:#111; }}
.stats a.active b {{ color:#ff0; }}
.stats b {{ display:block;font-size:18px; }}
.stats span {{ color:#888;font-size:11px; }}
.stats b.warn {{ color:#f55; }}
.chip {{ color:#ff0; }}
form {{ margin:10px 0 14px; }}
input {{ background:#111;color:#0f0;border:1px solid #0f0;padding:6px;width:320px; }}
input[type=hidden] {{ display:none; }}
button {{ background:#0f0;color:#000;border:none;padding:6px 12px;cursor:pointer; }}
table {{ border-collapse:collapse;width:100%;font-size:13px; }}
th, td {{ border-bottom:1px solid #333;padding:6px 8px;text-align:left;vertical-align:top; }}
th {{ color:#0ff; }}
.cid {{ font-size:12px; }}
.ok {{ color:#0f0; }} .miss {{ color:#f55; }}
.empty {{ color:#888; }}
.cids li {{ margin:2px 0;font-size:12px; }}
code {{ color:#ff0; }}
.foot {{ color:#888;margin-top:24px;font-size:12px; }}
</style>
</head>
<body>
<div><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/ipfs">🧩 IPFS index</a></div>
<h1>🔗 CID references</h1>
<div class="summary">{summary}</div>
{stats}
<form method="get" action="{bp}/cids">
  <input type="hidden" name="f" value="{filter_key}">
  <input type="search" name="q" value="{query}" placeholder="filter by paste id, CID or title">
  <button type="submit">Filter</button>
  <a href="{bp}/cids">Clear</a>
</form>
<h2>References <span class="muted">({shown} shown · {shown_unique} distinct CIDs · {shown_linked} linked · {shown_local} local)</span>{filter_note}</h2>
<table>
<thead><tr><th>Paste</th><th>Referenced CID</th><th>Resolves to</th><th>Block</th></tr></thead>
<tbody>
{body}
</tbody>
</table>
{unlinked_section}
<div class="foot">Rows: <code>{rows_path}</code> · refresh with <code>kant-pastebin cids scan</code></div>
</body>
</html>"#,
        bp = bp,
        summary = summary,
        stats = stats,
        query = crate::view::html_escape(query),
        shown = shown,
        shown_unique = shown_cids.len(),
        shown_linked = shown_linked,
        shown_local = shown_local,
        body = body,
        filter_key = filter.key(),
        filter_note = if filter == ScanFilter::All {
            String::new()
        } else {
            format!(
                r#" · <span class="chip">{}</span> <a href="{}/cids">show all</a>"#,
                filter.label(),
                bp
            )
        },
        unlinked_section = unlinked_section,
        rows_path = crate::view::html_escape(
            &record
                .map(|r| r.rows_path.clone())
                .unwrap_or_else(|| scan_store_path(spool_dir).to_string_lossy().into_owned())
        ),
    )
}

// === Collections ===

/// One paste that references many CIDs.
#[derive(Debug, Clone, Serialize)]
pub struct CollectionCreated {
    pub id: String,
    pub url: String,
    pub ipfs_cid: Option<String>,
    pub cids: usize,
}

/// Body of a collection paste: a short preamble, then one CID per line.
///
/// The CIDs are the whole record, so `cids_in` on this body recovers exactly
/// what was stored — no separate format, no escaping rules.
pub fn collection_text(cids: &[String], title: &str, generated: &str) -> String {
    let mut text = format!(
        "CID collection: {title}\nGenerated: {generated}\nPaste refs: {}\n\n",
        cids.len()
    );
    for cid in cids {
        text.push_str(cid);
        text.push('\n');
    }
    text
}

/// Validate and dedupe CIDs, preserving input order.
pub fn unique_cids<I: IntoIterator<Item = String>>(cids: I) -> (Vec<String>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for cid in cids {
        let cid = cid.trim().to_string();
        if cid.is_empty() {
            continue;
        }
        if !is_cid(&cid) {
            invalid.push(cid);
            continue;
        }
        if seen.insert(cid.clone()) {
            valid.push(cid);
        }
    }
    (valid, invalid)
}

/// Store one paste whose body lists `cids`.
///
/// Creation goes through the same path as `POST /paste`
/// ([`crate::handlers::create_paste_inner`]), so the paste gets the standard
/// header, index row, CID alias and IPFS add.
pub async fn create_collection(
    spool_dir: &str,
    cids: Vec<String>,
    title: Option<String>,
    description: Option<String>,
) -> Result<CollectionCreated, String> {
    let (cids, invalid) = unique_cids(cids);
    if !invalid.is_empty() {
        return Err(format!(
            "not valid CIDs: {}",
            invalid.into_iter().take(5).collect::<Vec<_>>().join(", ")
        ));
    }
    if cids.is_empty() {
        return Err("no CIDs to collect".to_string());
    }
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("CID collection ({} refs)", cids.len()));
    let generated = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let content = collection_text(&cids, &title, &generated);
    let description = description
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| format!("{} IPFS CIDs, resolvable as pastes", cids.len()));

    let response = crate::handlers::create_paste_in(Paste {
        content: Some(content),
        cid: None,
        title: Some(title),
        description: Some(description),
        keywords: Some(vec!["cid-collection".to_string()]),
        reply_to: None,
    }, spool_dir)
    .await
    .map_err(|e| format!("create paste: {e}"))?;

    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .map_err(|e| format!("read response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("parse response: {e}"))?;
    let id = json
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("paste not stored: {}", String::from_utf8_lossy(&body)))?;

    Ok(CollectionCreated {
        id: id.to_string(),
        url: json
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        ipfs_cid: json
            .get("ipfs_cid")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        cids: cids.len(),
    })
}

// === Fetch ===

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    pub cid: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedPaste {
    pub cid: String,
    pub paste_id: String,
    pub url: String,
    pub bytes: u64,
    /// The paste already existed (same content), so nothing new was stored.
    pub reused: bool,
}

/// What one `fetch` run did.
#[derive(Debug, Default, Serialize)]
pub struct FetchReport {
    /// CIDs considered.
    pub requested: usize,
    /// Already resolvable to a paste in the spool; not fetched.
    pub already_linked: usize,
    /// Block was already in the local store (no gateway contact).
    pub already_local: usize,
    /// Blocks pulled from a gateway by [`ipfs_node::mirror`].
    pub fetched: usize,
    /// Missing locally and not fetched because the run was offline.
    pub not_local: usize,
    /// CIDs turned into a new paste.
    pub created: usize,
    /// CIDs whose content was already a paste.
    pub reused: usize,
    pub failed: Vec<Failure>,
    pub pastes: Vec<FetchedPaste>,
    /// Candidates counted but nothing written.
    pub dry_run: bool,
}

/// Publish `<cid>.cid -> paste_id` for a fetched CID, never overwriting an
/// alias that is already there.
///
/// This is the one place a sidecar is still written: the paste created for a
/// fetched CID wraps the block in a header (so its own filename carries the CID
/// of the wrapper, not of the block), and a filename cannot claim a CID the
/// file does not hold. Every other CID lookup goes through the token in the
/// stored filename and needs no file beside it.
fn claim_cid_alias(dir: &Path, cid: &str, paste_id: &str) {
    use std::io::Write;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(format!("{cid}.cid")))
    {
        Ok(mut file) => {
            let _ = file.write_all(paste_id.as_bytes());
        }
        // An existing alias wins; a dangling one is left for a later pass.
        Err(_) => {}
    }
}

/// CIDs named in paste bodies that have no paste of their own, newest first.
///
/// These are the references a spool knows about but cannot resolve yet: the
/// paste that names the CID exists, the paste the CID points at does not. That
/// is exactly the set [`fetch_to_pastes`] should turn into pastes. Header
/// CIDs are excluded — each one already belongs to the paste it is stored in.
pub fn inline_cids(spool_dir: &str, entries: &[PasteIndex]) -> Vec<String> {
    let dir = Path::new(spool_dir);
    let by_cid: HashMap<&str, &PasteIndex> = entries
        .iter()
        .filter_map(|row| row.ipfs_cid.as_deref().map(|cid| (cid, row)))
        .collect();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for row in entries.iter().rev() {
        let Ok(raw) = fs::read(dir.join(format!("{}.txt", row.id))) else {
            continue;
        };
        let text = String::from_utf8_lossy(&raw);
        let header = parse_header(&text);
        let own = Some(header.ipfs.clone()).filter(|cid| is_cid(cid));
        let body = text.get(header.body_offset..).unwrap_or("");
        for cid in cids_in(body) {
            if Some(&cid) == own.as_ref() || !seen.insert(cid.clone()) {
                continue;
            }
            if linked_paste(dir, &by_cid, &cid).is_none() {
                found.push(cid);
            }
        }
    }
    found
}

/// Fetch CIDs through the in-process IPFS node and store each as a paste.
///
/// A CID that already resolves to a paste is skipped: its content is already
/// addressable, so a second paste would only duplicate it. Everything else is
/// read from the local block store, or — when the block is missing — pulled
/// from the configured gateways by [`ipfs_node::mirror`], which verifies each
/// block against its CID before storing it.
pub async fn fetch_to_pastes(
    spool_dir: &str,
    requested: Option<Vec<String>>,
    limit: usize,
    dry_run: bool,
    local_only: bool,
) -> FetchReport {
    let entries = load_entries(spool_dir);
    let dir = Path::new(spool_dir);
    let by_cid: HashMap<&str, &PasteIndex> = entries
        .iter()
        .filter_map(|row| row.ipfs_cid.as_deref().map(|cid| (cid, row)))
        .collect();

    let cids = match requested {
        Some(list) => {
            let (valid, _) = unique_cids(list);
            valid
        }
        None => inline_cids(spool_dir, &entries),
    };

    let mut report = FetchReport {
        requested: cids.len(),
        dry_run,
        ..FetchReport::default()
    };
    // `limit` bounds pastes created, not CIDs examined, so a dry run over a big
    // catalogue still reports what the real run would do.
    let mut candidates = 0usize;

    for cid in cids {
        if candidates >= limit {
            break;
        }
        if linked_paste(dir, &by_cid, &cid).is_some() {
            report.already_linked += 1;
            continue;
        }
        candidates += 1;
        if dry_run {
            continue;
        }

        let was_local = ipfs::has_block(&cid);
        if !was_local && local_only {
            report.not_local += 1;
            continue;
        }
        if !was_local {
            let mirror = ipfs_node::mirror(&[cid.clone()]).await;
            if !ipfs::has_block(&cid) {
                let error = mirror
                    .failed
                    .first()
                    .map(|f| f.error.clone())
                    .unwrap_or_else(|| "block not in local store".to_string());
                report.failed.push(Failure { cid, error });
                continue;
            }
            report.fetched += 1;
        } else {
            report.already_local += 1;
        }

        let Some(bytes) = ipfs::ipfs_cat(&cid) else {
            report.failed.push(Failure {
                cid,
                error: "stored block could not be read".to_string(),
            });
            continue;
        };
        let short: String = cid.chars().take(16).collect();
        let content = format!(
            "Source-CID: {cid}\nBytes: {len}\n\n{body}",
            cid = cid,
            len = bytes.len(),
            body = String::from_utf8_lossy(&bytes)
        );
        let paste = Paste {
            content: Some(content),
            cid: None,
            title: Some(format!("IPFS {short}")),
            description: Some(format!("Content fetched from IPFS CID {cid}")),
            keywords: Some(vec!["ipfs-fetched".to_string(), format!("cid-{short}")]),
            reply_to: None,
        };
        let response = match crate::handlers::create_paste_in(paste, spool_dir).await {
            Ok(response) => response,
            Err(e) => {
                report.failed.push(Failure {
                    cid,
                    error: format!("create paste: {e}"),
                });
                continue;
            }
        };
        let body = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap_or_default();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let Some(paste_id) = json.get("id").and_then(|v| v.as_str()) else {
            report.failed.push(Failure {
                cid,
                error: format!("paste not stored: {}", String::from_utf8_lossy(&body)),
            });
            continue;
        };
        // Point the source CID at its paste. Without this alias a paste that
        // names the CID has nothing to resolve to: the new paste is addressed by
        // the CID of its own content, not by the CID it was fetched from.
        claim_cid_alias(dir, &cid, paste_id);

        // create_paste_inner answers with `ipfs_cid: null` when the content
        // already was a paste; that is a reuse, not a new record.
        let reused = json.get("ipfs_cid").map(|v| v.is_null()).unwrap_or(false);
        if reused {
            report.reused += 1;
        } else {
            report.created += 1;
        }
        report.pastes.push(FetchedPaste {
            cid,
            paste_id: paste_id.to_string(),
            url: json
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            bytes: bytes.len() as u64,
            reused,
        });
    }

    report
}

/// Spool path for a CLI invocation: `--spool`, else `$UUCP_SPOOL`.
pub fn spool_from(args: Option<&str>) -> Result<PathBuf, String> {
    if let Some(spool) = args.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(spool));
    }
    std::env::var("UUCP_SPOOL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "no spool: pass --spool or set UUCP_SPOOL".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real CIDv0 and CIDv1, so parsing exercises the same code as production.
    const CID0: &str = "QmSucadkTj8bb5wzzQg1eTRvv7ohfV5p8naceh8rGaKsNf";
    const CID1: &str = "bafkreia74hrmdyqkpux5fysnk6tovetuhu2btr63ec7lh3xwc4jmri7fqe";

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn paste(id: &str, ipfs: &str, body: &str) -> String {
        format!(
            "--- {id} ---\nTitle: {id}\nKeywords: alpha,beta\nCID: bafk71d49c7b89faf7eff6ed4bd2699f21b8\nWitness: 71d4\nIPFS: {ipfs}\nReply-To: \n\n{body}\n"
        )
    }

    #[test]
    fn parses_the_spool_header() {
        let header = parse_header(&paste("20260101_000000_x", CID0, "body"));
        assert_eq!(header.title, "20260101_000000_x");
        assert_eq!(header.keywords, vec!["alpha", "beta"]);
        assert_eq!(header.ipfs, CID0);
        assert_eq!(header.reply_to, "");
        let stored = paste("20260101_000000_x", CID0, "body");
        assert_eq!(stored[header.body_offset..].trim(), "body");
    }

    #[test]
    fn a_file_without_a_banner_is_all_body() {
        let header = parse_header("Title: not metadata\njust text\n");
        assert_eq!(header.title, "");
        assert_eq!(header.body_offset, 0);
    }

    #[test]
    fn finds_only_real_cids() {
        let text = format!(
            "see /ipfs/{CID0} and {CID1}, plus bafk71d49c7b89faf7eff6ed4bd2699f21b8 and notacid",
        );
        assert_eq!(cids_in(&text), vec![CID0, CID1]);
    }

    #[test]
    fn the_spools_own_bafk_hash_is_not_a_cid() {
        assert!(!is_cid("bafk71d49c7b89faf7eff6ed4bd2699f21b8"));
        assert!(is_cid(CID0));
        assert!(is_cid(CID1));
    }

    #[test]
    fn index_writes_one_row_per_paste_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("20260101_000000_a.txt"), &paste("20260101_000000_a", CID0, "one"));
        write(&dir.path().join("20260101_000001_b.txt"), &paste("20260101_000001_b", "", "two"));
        write(&dir.path().join("not-a-paste.cid"), "20260101_000000_a");

        let report = index_spool(dir.path().to_str().unwrap(), false).unwrap();
        assert_eq!(
            report,
            IndexReport {
                scanned: 2,
                added: 2,
                already_indexed: 0,
                without_ipfs: 1,
                dry_run: false,
            }
        );
        let rows = load_entries(dir.path().to_str().unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ipfs_cid.as_deref(), Some(CID0));
        assert_eq!(rows[0].timestamp, "20260101_000000");
        assert!(rows[1].ipfs_cid.is_none());

        let second = index_spool(dir.path().to_str().unwrap(), false).unwrap();
        assert_eq!(second.added, 0);
        assert_eq!(second.already_indexed, 2);
        assert_eq!(load_entries(dir.path().to_str().unwrap()).len(), 2);
    }

    #[test]
    fn index_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("20260101_000000_a.txt"), &paste("20260101_000000_a", CID0, "one"));
        let report = index_spool(dir.path().to_str().unwrap(), true).unwrap();
        assert_eq!(report.added, 1);
        assert!(!dir.path().join("index.jsonl").exists());
    }

    #[test]
    fn resolves_a_collection_to_the_pastes_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        // Two child pastes, one owning CID0 through the catalogue.
        write(&spool.join("20260101_000000_child.txt"), &paste("20260101_000000_child", CID0, "child"));
        write(&spool.join("20260101_000001_grandchild.txt"), &paste("20260101_000001_grandchild", CID1, "gc"));
        let collection = format!(
            "--- 20260102_000000_collection ---\nTitle: collection\nIPFS: \n\nCID collection: test\n\n{CID0}\n{CID1}\n"
        );
        write(&spool.join("20260102_000000_collection.txt"), &collection);
        index_spool(spool.to_str().unwrap(), false).unwrap();

        let resolution = resolve_with_entries(spool.to_str().unwrap(), &load_entries(spool.to_str().unwrap()), "20260102_000000_collection", |_| false).unwrap();
        assert_eq!(resolution.paste_id, "20260102_000000_collection");
        assert_eq!(resolution.refs.len(), 2);
        assert_eq!(resolution.linked, 2);
        assert_eq!(resolution.refs[0].paste_id.as_deref(), Some("20260101_000000_child"));
        assert_eq!(resolution.refs[0].title.as_deref(), Some("20260101_000000_child"));
        assert!(!resolution.refs[0].available);

        // The same resolution is reachable by CID, through the catalogue.
        let by_cid = resolve_with_entries(spool.to_str().unwrap(), &load_entries(spool.to_str().unwrap()), CID0, |_| true).unwrap();
        assert_eq!(by_cid.paste_id, "20260101_000000_child");
        assert!(by_cid.refs.is_empty());
    }

    #[test]
    fn a_cid_alias_links_a_fetched_paste() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        write(&spool.join("20260101_000000_child.txt"), &paste("20260101_000000_child", "", "child"));
        write(&spool.join(format!("{CID1}.cid")), "20260101_000000_child");
        write(
            &spool.join("20260102_000000_c.txt"),
            &format!("--- 20260102_000000_c ---\nTitle: c\nIPFS: \n\n{CID1}\n"),
        );

        // No catalogue row for the child: only the alias can link it.
        let resolution = resolve_with_entries(
            spool.to_str().unwrap(),
            &[],
            "20260102_000000_c",
            |_| false,
        )
        .unwrap();
        assert_eq!(resolution.refs.len(), 1);
        assert_eq!(
            resolution.refs[0].paste_id.as_deref(),
            Some("20260101_000000_child")
        );
    }

    #[test]
    fn an_alias_back_to_the_paste_is_not_a_reference() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        write(
            &spool.join("20260101_000000_self.txt"),
            &format!("--- 20260101_000000_self ---\nTitle: self\nIPFS: \n\n{CID0}\n"),
        );
        write(&spool.join(format!("{CID0}.cid")), "20260101_000000_self");
        let resolution = resolve(spool.to_str().unwrap(), "20260101_000000_self").unwrap();
        assert!(resolution.refs.is_empty());
    }

    #[test]
    fn a_pastes_own_cid_is_not_a_reference() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!("content naming itself {CID0}");
        write(&dir.path().join("20260101_000000_self.txt"), &paste("20260101_000000_self", CID0, &body));
        let resolution = resolve(dir.path().to_str().unwrap(), "20260101_000000_self").unwrap();
        assert!(resolution.refs.is_empty());
    }

    #[test]
    fn collection_text_round_trips_through_cids_in() {
        let cids = vec![CID0.to_string(), CID1.to_string()];
        let text = collection_text(&cids, "two", "now");
        assert_eq!(cids_in(&text), cids);
    }

    #[test]
    fn collection_rejects_invalid_cids() {
        let (_valid, invalid) = unique_cids(vec![CID0.to_string(), "bafk1234".to_string(), CID0.to_string()]);
        assert_eq!(invalid, vec!["bafk1234"]);
        let (valid, _) = unique_cids(vec![CID0.to_string(), CID0.to_string()]);
        assert_eq!(valid, vec![CID0]);
    }

    #[test]
    fn inline_cids_are_the_body_refs_without_a_paste() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        // The child owns CID0; the parent names CID0 (linked) and CID1 (not).
        write(&spool.join("20260101_000000_child.txt"), &paste("20260101_000000_child", CID0, "child"));
        write(
            &spool.join("20260102_000000_parent.txt"),
            &format!(
                "--- 20260102_000000_parent ---\nTitle: parent\nIPFS: \n\nrefs {CID0} and {CID1}\n"
            ),
        );
        index_spool(spool.to_str().unwrap(), false).unwrap();
        let entries = load_entries(spool.to_str().unwrap());
        assert_eq!(inline_cids(spool.to_str().unwrap(), &entries), vec![CID1]);
    }

    #[test]
    fn a_batch_scan_counts_mentions_and_unique_cids_once() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        write(&spool.join("20260101_000000_child.txt"), &paste("20260101_000000_child", CID0, "child"));
        write(
            &spool.join("20260102_000000_parent.txt"),
            &format!(
                "--- 20260102_000000_parent ---\nTitle: parent\nIPFS: \n\n{CID0} then {CID0} then {CID1}\n"
            ),
        );
        index_spool(spool.to_str().unwrap(), false).unwrap();
        let entries = load_entries(spool.to_str().unwrap());

        let (rows, report) = scan_with(spool.to_str().unwrap(), &entries, |_| true);
        assert_eq!(report.pastes, 2);
        assert_eq!(report.pastes_with_refs, 1);
        assert_eq!(report.refs, 2, "a repeated CID is one reference");
        assert_eq!(report.unique_cids, 2);
        assert_eq!(report.linked, 1, "only CID0 has a paste");
        assert_eq!(report.available, 2);
        assert_eq!(report.unlinked, vec![CID1]);
        assert_eq!(rows[1].refs[0].paste_id.as_deref(), Some("20260101_000000_child"));
        assert_eq!(rows[1].refs[0].title.as_deref(), Some("20260101_000000_child"));
    }

    /// A two-paste spool: `child` owns CID0, `parent` references CID0 and CID1.
    fn scanned_spool() -> (tempfile::TempDir, Vec<ScannedPaste>, ScanReport) {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path();
        write(&spool.join("20260101_000000_child.txt"), &paste("20260101_000000_child", CID0, "child"));
        write(
            &spool.join("20260102_000000_parent.txt"),
            &format!(
                "--- 20260102_000000_parent ---\nTitle: parent\nIPFS: \n\n{CID0} and {CID1}\n"
            ),
        );
        index_spool(spool.to_str().unwrap(), false).unwrap();
        let entries = load_entries(spool.to_str().unwrap());
        let (rows, report) = scan_with(spool.to_str().unwrap(), &entries, |cid| cid == CID0);
        (dir, rows, report)
    }

    #[test]
    fn a_written_scan_reads_back_with_the_same_counts() {
        let (dir, rows, report) = scanned_spool();
        let spool = dir.path().to_str().unwrap();
        let record = write_scan(spool, None, &rows, &report).unwrap();
        assert!(record.generated.ends_with('Z'), "a UTC timestamp is recorded");
        assert_eq!(record.rows_path, scan_store_path(spool).to_string_lossy());

        let snapshot = load_scan(spool).expect("the scan is served back");
        assert_eq!(snapshot.rows.len(), rows.len());
        assert_eq!(snapshot.record.report.pastes, 2);
        assert_eq!(snapshot.record.report.unique_cids, 2);
        assert_eq!(snapshot.record.report.linked, 1);
        assert_eq!(snapshot.record.report.available, 1, "only CID0 was probed local");
        assert_eq!(snapshot.record.report.unlinked, vec![CID1.to_string()]);

        // Recounting rows must agree with the report the scan itself built.
        let recounted = report_from_rows(&rows);
        assert_eq!(recounted.refs, report.refs);
        assert_eq!(recounted.unique_cids, report.unique_cids);
        assert_eq!(recounted.linked, report.linked);
        assert_eq!(recounted.available, report.available);
        assert_eq!(recounted.unlinked, report.unlinked);
    }

    #[test]
    fn a_rows_file_without_a_summary_is_recounted() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().to_str().unwrap();
        assert!(load_scan(spool).is_none(), "an empty spool has no scan");

        let rows = vec![ScannedPaste {
            paste_id: "20260101_000000_only".into(),
            refs: vec![Ref {
                cid: CID1.into(),
                paste_id: None,
                title: None,
                available: true,
            }],
        }];
        let text: String = rows
            .iter()
            .map(|row| format!("{}\n", serde_json::to_string(row).unwrap()))
            .collect();
        std::fs::write(scan_store_path(spool), text).unwrap();

        let snapshot = load_scan(spool).expect("rows alone are enough");
        assert_eq!(snapshot.record.report.pastes, 1);
        assert_eq!(snapshot.record.report.refs, 1);
        assert_eq!(snapshot.record.report.unlinked, vec![CID1.to_string()]);
        assert!(!snapshot.record.generated.is_empty(), "mtime stands in for the run time");
    }

    #[test]
    fn the_scan_page_lists_references_unlinked_cids_and_empty_states() {
        let (dir, rows, report) = scanned_spool();
        let spool = dir.path().to_str().unwrap();
        write_scan(spool, None, &rows, &report).unwrap();
        let snapshot = load_scan(spool).unwrap();

        let html = render_scan_page(spool, Some(&snapshot), "", "", ScanFilter::All);
        assert!(html.contains("pastes scanned"));
        assert!(html.contains("/paste/20260101_000000_child"), "linked target");
        assert!(html.contains("no paste yet"), "CID1 has no paste");
        assert!(html.contains(CID1), "unlinked CID is listed");
        assert!(html.contains("1 linked") && html.contains("1 local"));
        assert!(html.contains("2 shown"), "both references are in the table");

        let filtered = render_scan_page(spool, Some(&snapshot), "", "no-such-cid", ScanFilter::All);
        assert!(filtered.contains("No reference matched that filter."));
        assert!(filtered.contains("No unlinked CID matched that filter."),
            "a filter that empties the unlinked list says so");

        let missing = render_scan_page(spool, None, "", "", ScanFilter::All);
        assert!(missing.contains("No scan has run for"));
        assert!(missing.contains("cids scan"), "the page says how to make one");
    }

    #[test]
    fn the_summary_counts_link_to_the_category_they_count() {
        let (dir, rows, report) = scanned_spool();
        let spool = dir.path().to_str().unwrap();
        write_scan(spool, None, &rows, &report).unwrap();
        let snapshot = load_scan(spool).unwrap();

        // Behind a prefix the links must carry it, like every other page.
        let html = render_scan_page(spool, Some(&snapshot), "/pastebin", "", ScanFilter::All);
        assert!(html.contains(r#"href="/pastebin/cids?f=unlinked"#), "unlinked count is a link");
        assert!(html.contains(r#"href="/pastebin/cids?f=linked"#));
        assert!(html.contains(r#"href="/pastebin/cids?f=local"#));
        assert!(html.contains(r#"href="/pastebin/cids"#), "references clears the category");

        // A search term survives picking a category.
        let searched = render_scan_page(spool, Some(&snapshot), "/pastebin", "bafy", ScanFilter::Linked);
        assert!(searched.contains(r#"href="/pastebin/cids?f=local&q=bafy"#), "{searched}");
        assert!(searched.contains(r#"name="f" value="linked"#), "a search stays in its category");
    }

    #[test]
    fn a_category_shows_only_its_own_rows() {
        let (dir, rows, report) = scanned_spool();
        let spool = dir.path().to_str().unwrap();
        write_scan(spool, None, &rows, &report).unwrap();
        let snapshot = load_scan(spool).unwrap();

        let unlinked = render_scan_page(spool, Some(&snapshot), "", "", ScanFilter::Unlinked);
        assert!(unlinked.contains("1 shown · 1 distinct CIDs · 0 linked"),
            "only CID1 is unlinked: {unlinked}");
        assert!(unlinked.contains(CID1));
        assert!(!unlinked.contains("✓ local"), "CID1 is not local");
        assert!(unlinked.contains("unlinked only"), "the view says what is hidden");

        let linked = render_scan_page(spool, Some(&snapshot), "", "", ScanFilter::Linked);
        assert!(linked.contains("1 shown · 1 distinct CIDs · 1 linked"));
        assert!(!linked.contains("no paste yet"), "CID1 is filtered out");
        assert!(!linked.contains("Unlinked CIDs"), "the unlinked list is not shown");

        let local = render_scan_page(spool, Some(&snapshot), "", "", ScanFilter::Local);
        assert!(local.contains("1 shown · 1 distinct CIDs · 1 linked · 1 local"));
        assert!(!local.contains("no paste yet"));
    }
}
