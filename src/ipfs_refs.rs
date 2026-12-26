//! Carry IPFS references from one spool catalogue into another.
//!
//! A spool catalogue (`index.jsonl`) is enough to answer "which IPFS CIDs does
//! this pastebin know about". That is all a fresh spool on a new volume needs to
//! keep the `/ipfs` page and the CID search working: the rows keep the original
//! id, CID and metadata, while the bytes stay in the IPFS repo and the paste
//! bodies stay in the old spool as an archive.
//!
//! What is deliberately *not* done here: no new ids, no re-adding to IPFS, no
//! rewrite of titles or tags. A reference row is copied, not re-created, so the
//! CIDs keep pointing at the same blocks they always pointed at.

use crate::model::PasteIndex;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// What one import did, or would do under `dry_run`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Lines read from the source catalogue.
    pub scanned: usize,
    /// Rows written to the destination catalogue.
    pub added: usize,
    /// Rows whose id already exists in the destination (never overwritten).
    pub already_present: usize,
    /// Rows with no IPFS CID, so there is nothing to reference.
    pub without_cid: usize,
    /// Rows rejected because their id would not be a safe file name.
    pub invalid: usize,
    /// True when nothing was written.
    pub dry_run: bool,
}

/// An id becomes a file name in the spool, so it may not escape the directory
/// or carry a newline into the catalogue.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id != "."
        && id != ".."
        && !id.contains(['/', '\\', '\n', '\r', '\0'])
}

/// Ids already listed in the destination catalogue. An unreadable or partial
/// line is ignored: it can only cause a retry, never a duplicate-free guarantee
/// that matters more than writing the row.
fn existing_ids(index_file: &Path) -> HashSet<String> {
    let Ok(raw) = fs::read_to_string(index_file) else {
        return HashSet::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .map(|row| row.id)
        .collect()
}

/// Copy every IPFS-referencing row of `source_index` into `spool_dir`'s
/// catalogue. `limit` caps how many rows are added; existing ids win.
pub fn import_refs(
    source_index: &str,
    spool_dir: &str,
    limit: usize,
    dry_run: bool,
) -> std::io::Result<Report> {
    let raw = fs::read_to_string(source_index)?;
    let spool = Path::new(spool_dir);
    let index_file = spool.join("index.jsonl");
    let mut seen = existing_ids(&index_file);
    let mut report = Report {
        dry_run,
        ..Report::default()
    };
    let mut lines: Vec<String> = Vec::new();

    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        report.scanned += 1;
        let Ok(entry) = serde_json::from_str::<PasteIndex>(line) else {
            report.invalid += 1;
            continue;
        };
        let Some(cid) = entry.ipfs_cid.as_deref().map(str::trim) else {
            report.without_cid += 1;
            continue;
        };
        if cid.is_empty() {
            report.without_cid += 1;
            continue;
        }
        if !safe_id(&entry.id) {
            report.invalid += 1;
            continue;
        }
        if seen.contains(&entry.id) {
            report.already_present += 1;
            continue;
        }
        if report.added >= limit {
            break;
        }

        let row = PasteIndex {
            author: String::new(),
            client: String::new(),
            user_agent: String::new(),
            id: entry.id.clone(),
            title: entry.title,
            description: entry.description,
            keywords: entry.keywords,
            cid: entry.cid,
            witness: entry.witness,
            timestamp: entry.timestamp,
            filename: format!("{}.txt", entry.id),
            // The body is not copied, so there are no terms to reuse; the
            // catalogue row is a reference, not a searchable body.
            ngrams: Vec::new(),
            ipfs_cid: Some(cid.to_string()),
            reply_to: entry.reply_to,
            size: entry.size,
            uucp_path: spool.join(format!("{}.txt", entry.id)).to_string_lossy().to_string(),
            root: entry.root,
        };
        match serde_json::to_string(&row) {
            Ok(json) => lines.push(format!("{json}\n")),
            Err(_) => {
                report.invalid += 1;
                continue;
            }
        }
        seen.insert(entry.id);
        report.added += 1;
    }

    if !dry_run && !lines.is_empty() {
        fs::create_dir_all(spool)?;
        let mut file = OpenOptions::new().create(true).append(true).open(&index_file)?;
        file.write_all(lines.concat().as_bytes())?;
        file.sync_all()?;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    fn row(id: &str, cid: Option<&str>) -> String {
        serde_json::json!({
            "id": id,
            "title": format!("paste {id}"),
            "ipfs_cid": cid,
            "timestamp": id.split('_').next().unwrap_or(""),
            "size": 12,
        })
        .to_string()
    }

    #[test]
    fn copies_only_rows_that_reference_a_cid() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old-index.jsonl");
        let spool = dir.path().join("new-spool");
        write(
            &source,
            &format!(
                "{}\n{}\n{}\n",
                row("20260101_000001_a", Some("bafkreia")),
                row("20260101_000002_b", None),
                row("20260101_000003_c", Some("bafkreic"))
            ),
        );

        let report = import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 100, false).unwrap();
        assert_eq!(
            report,
            Report {
                scanned: 3,
                added: 2,
                already_present: 0,
                without_cid: 1,
                invalid: 0,
                dry_run: false,
            }
        );

        let written = fs::read_to_string(spool.join("index.jsonl")).unwrap();
        assert_eq!(written.lines().count(), 2);
        assert!(written.contains("bafkreia"));
        assert!(!written.contains("000002_b"));
    }

    #[test]
    fn a_second_run_adds_nothing_and_never_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old-index.jsonl");
        let spool = dir.path().join("new-spool");
        write(&source, &format!("{}\n", row("20260101_000001_a", Some("bafkreia"))));

        import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 100, false).unwrap();
        let first = fs::read_to_string(spool.join("index.jsonl")).unwrap();

        let report = import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 100, false).unwrap();
        assert_eq!(report.added, 0);
        assert_eq!(report.already_present, 1);
        assert_eq!(fs::read_to_string(spool.join("index.jsonl")).unwrap(), first);
    }

    #[test]
    fn unsafe_ids_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old-index.jsonl");
        let spool = dir.path().join("new-spool");
        write(
            &source,
            &format!(
                "{}\n{}\n",
                row("../../etc/passwd", Some("bafkreia")),
                row("", Some("bafkreib"))
            ),
        );

        let report = import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 100, false).unwrap();
        assert_eq!(report.added, 0);
        assert_eq!(report.invalid, 2);
        assert!(!spool.join("index.jsonl").exists());
    }

    #[test]
    fn dry_run_reports_without_writing_and_respects_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old-index.jsonl");
        let spool = dir.path().join("new-spool");
        let rows: Vec<String> = (0..5)
            .map(|i| row(&format!("20260101_00000{i}_x"), Some("bafkrei")))
            .collect();
        write(&source, &format!("{}\n", rows.join("\n")));

        let report = import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 3, true).unwrap();
        assert_eq!(report.added, 3);
        assert!(report.dry_run);
        assert!(!spool.join("index.jsonl").exists());
    }

    #[test]
    fn a_copied_row_keeps_the_original_cid_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old-index.jsonl");
        let spool = dir.path().join("new-spool");
        write(
            &source,
            &format!("{}\n", row("20260101_000001_a", Some("  bafkreia  "))),
        );

        import_refs(source.to_str().unwrap(), spool.to_str().unwrap(), 100, false).unwrap();
        let written = fs::read_to_string(spool.join("index.jsonl")).unwrap();
        let parsed: PasteIndex = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(parsed.id, "20260101_000001_a");
        assert_eq!(parsed.ipfs_cid.as_deref(), Some("bafkreia"));
        assert_eq!(parsed.title, "paste 20260101_000001_a");
    }
}
