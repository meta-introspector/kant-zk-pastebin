//! Spool damage scan — the U+FFFD signature of a lossy upload.
//!
//! Until 2026-11-28 `/upload` parsed multipart bodies through
//! `String::from_utf8_lossy`, so every byte that was not valid UTF-8 became the
//! three bytes of `U+FFFD` (`ef bf bd`) before the file was written. A gzip
//! member's `1f 8b` header came out as `1f ef bf bd`, and the payload was gone.
//! The upload path is fixed, but the files it already wrote are still in the
//! spool, and a fresh one would be the first sign of a regression. This module
//! measures that: it reads a prefix of each stored file and counts the
//! replacement bytes, so the count can be reported (and re-run) from the ops
//! board instead of by a shell script.
//!
//! The scan is a signature, not a verdict: a text paste may legitimately hold
//! U+FFFD, and a genuinely binary file can contain `ef bf bd` by chance. Text
//! and metadata files are skipped (they cannot be "corrupted" this way), files
//! under [`MIN_BYTES`] are skipped (too few bytes to judge), and a file is only
//! reported when both the count and the density clear their thresholds.

use serde::Serialize;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// The UTF-8 encoding of `U+FFFD REPLACEMENT CHARACTER`: what
/// `String::from_utf8_lossy` writes in place of one byte it could not decode.
pub const REPLACEMENT: [u8; 3] = [0xef, 0xbf, 0xbd];

/// How much of a file is read. A damage signature shows up early and often; the
/// whole 94 MB paste would only cost time.
const PREFIX_BYTES: usize = 512 * 1024;
/// Files below this size are not judged: a few replacement bytes in a short
/// text file are not evidence of a mangled binary.
const MIN_BYTES: u64 = 200;
/// A file is only a candidate with more than this many replacement bytes…
const MIN_HITS: usize = 20;
/// …and more than this share of them.
const MIN_DENSITY: f64 = 0.002;
/// Stop after this many bytes have been read, and say so.
const BUDGET: Duration = Duration::from_secs(20);
/// Stop after this many files, and say so. The live spool holds ~11k files.
const MAX_FILES: usize = 6000;

/// One stored file that carries the lossy-decode signature.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Damaged {
    /// Spool file name, with the extension that says what it was.
    pub name: String,
    /// Size on disk.
    pub bytes: u64,
    /// Replacement characters in the part that was read.
    pub replacement_chars: usize,
}

/// What one scan saw.
#[derive(Serialize, Debug, Clone)]
pub struct Report {
    pub scanned: usize,
    /// Biggest first: the file worth looking at is the one that lost the most.
    pub damaged: Vec<Damaged>,
    pub skipped: usize,
    /// The scan hit its time or file budget before the directory was exhausted.
    pub truncated: bool,
    pub elapsed_ms: u128,
    pub budget_ms: u64,
}

/// Extensions whose contents are text by contract. A replacement character in
/// one of these is the pasted text itself, not a mangled byte.
fn is_textish(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "json"
            | "jsonl"
            | "meta"
            | "cid"
            | "txt"
            | "md"
            | "markdown"
            | "html"
            | "htm"
            | "rs"
            | "toml"
            | "yaml"
            | "yml"
            | "css"
            | "js"
            | "ts"
            | "log"
            | "csv"
            | "svg"
            | "sh"
    )
}

/// Count non-overlapping `ef bf bd` triples.
fn count_replacements(prefix: &[u8]) -> usize {
    let mut n = 0;
    let mut at = 0;
    while at + 3 <= prefix.len() {
        if prefix[at..at + 3] == REPLACEMENT {
            n += 1;
            at += 3;
        } else {
            at += 1;
        }
    }
    n
}

/// Scan `dir` with the default budgets.
pub fn scan(dir: &Path) -> Report {
    scan_bounded(dir, BUDGET, MAX_FILES)
}

/// Scan `dir` (a spool directory, not a tree) for the lossy-decode signature.
///
/// Directories are not descended: a spool subdirectory belongs to another
/// feature (`svg2anim-results`), and its files are not uploads.
pub fn scan_bounded(dir: &Path, budget: Duration, max_files: usize) -> Report {
    let started = Instant::now();
    let mut report = Report {
        scanned: 0,
        damaged: Vec::new(),
        skipped: 0,
        truncated: false,
        elapsed_ms: 0,
        budget_ms: budget.as_millis() as u64,
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return report,
    };
    for entry in entries.flatten() {
        if report.scanned >= max_files || started.elapsed() > budget {
            report.truncated = true;
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = match entry.metadata() {
            Ok(meta) if meta.is_file() => meta,
            _ => {
                report.skipped += 1;
                continue;
            }
        };
        if is_textish(&name) || meta.len() < MIN_BYTES {
            report.skipped += 1;
            continue;
        }
        report.scanned += 1;
        let mut prefix = Vec::with_capacity(PREFIX_BYTES.min(meta.len() as usize));
        // Read only the prefix: a 94 MB upload is not worth re-reading whole to
        // find a signature that is already in its first kilobyte.
        match fs::File::open(&path).and_then(|file| {
            use std::io::Read;
            let mut taken = file.take(PREFIX_BYTES as u64);
            taken.read_to_end(&mut prefix)
        }) {
            Ok(_) => {}
            Err(_) => {
                report.skipped += 1;
                continue;
            }
        }
        let hits = count_replacements(&prefix);
        if hits > MIN_HITS && (hits as f64) / (prefix.len().max(1) as f64) > MIN_DENSITY {
            report.damaged.push(Damaged {
                name,
                bytes: meta.len(),
                replacement_chars: hits,
            });
        }
    }
    report
        .damaged
        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.name.cmp(&b.name)));
    report.elapsed_ms = started.elapsed().as_millis();
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn spool(files: &[(&str, Vec<u8>)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in files {
            let mut f = fs::File::create(dir.path().join(name)).unwrap();
            f.write_all(data).unwrap();
        }
        dir
    }

    /// A gzip member's header followed by bytes no UTF-8 decoder accepts.
    fn binary_payload() -> Vec<u8> {
        let mut v = vec![0x1f, 0x8b, 0x08, 0x00];
        for i in 0..2000u32 {
            v.push((i * 37 % 256) as u8);
        }
        v
    }

    /// What the old upload path wrote instead: each undecodable byte became
    /// `ef bf bd`, so `1f 8b 08 00` was stored as `1f ef bf bd 08 00`.
    fn mangled_payload() -> Vec<u8> {
        let mut v = vec![0x1f];
        for _ in 0..300 {
            v.extend_from_slice(&REPLACEMENT);
        }
        v.extend_from_slice(&[0x08, 0x00]);
        v
    }

    #[test]
    fn a_mangled_binary_is_flagged_and_a_clean_one_is_not() {
        let dir = spool(&[
            ("20260101_000000_widget.tar.gz", binary_payload()),
            ("20260101_000001_broken.tar.gz", mangled_payload()),
        ]);
        let report = scan_bounded(dir.path(), Duration::from_secs(5), 100);
        assert!(!report.truncated);
        let names: Vec<&str> = report.damaged.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["20260101_000001_broken.tar.gz"]);
        assert_eq!(report.damaged[0].replacement_chars, 300);
        assert_eq!(report.damaged[0].bytes, mangled_payload().len() as u64);
        // The clean gzip was read and cleared; it is not merely skipped.
        assert_eq!(report.scanned, 2);
    }

    #[test]
    fn text_and_metadata_files_are_not_judged() {
        let text = "exported: \u{fffd}\u{fffd}\u{fffd}".repeat(200).into_bytes();
        let dir = spool(&[
            ("index.jsonl", text.clone()),
            ("20260101_000000_note.txt", text.clone()),
            ("20260101_000000_note.meta", text.clone()),
            ("tiny.gif", REPLACEMENT.to_vec()),
        ]);
        let report = scan_bounded(dir.path(), Duration::from_secs(5), 100);
        assert!(report.damaged.is_empty());
        assert_eq!(report.scanned, 0);
        assert_eq!(report.skipped, 4);
    }

    #[test]
    fn a_low_density_file_is_not_flagged() {
        // One replacement character in a megabyte of ordinary binary: that is
        // a byte pattern, not a mangled upload.
        let mut v = vec![0u8; 100_000];
        v.extend_from_slice(&REPLACEMENT);
        let dir = spool(&[("20260101_000000_mostly.bin", v)]);
        let report = scan_bounded(dir.path(), Duration::from_secs(5), 100);
        assert!(report.damaged.is_empty());
    }

    #[test]
    fn the_file_budget_is_reported_not_hidden() {
        let dir = spool(&[
            ("a.tar.gz", binary_payload()),
            ("b.tar.gz", binary_payload()),
            ("c.tar.gz", binary_payload()),
        ]);
        let report = scan_bounded(dir.path(), Duration::from_secs(5), 2);
        assert!(report.truncated);
        assert_eq!(report.scanned, 2);
    }

    #[test]
    fn a_missing_directory_is_an_empty_report() {
        let report = scan_bounded(Path::new("/nonexistent/spool"), Duration::from_secs(1), 10);
        assert_eq!(report.scanned, 0);
        assert!(!report.truncated);
    }
}
