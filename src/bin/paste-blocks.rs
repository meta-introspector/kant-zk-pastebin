//! `paste-blocks` — copy an existing spool of pastes into the shmem pool.
//!
//! New pastes land in the pool as they are created (`handlers::create_paste_in`
//! → `paste_block::store`). This is for the pastes that already existed: it
//! walks a spool, rebuilds the same DAG-CBOR record, and PUTs it under
//! `pastebin/<cid>`, so `GET /block/pastebin/<cid>` answers for old pa  stes too.
//!
//! ## Why the body is verified, not assumed
//!
//! A spool file is `--- <id> ---`, a `Key: value` header, a blank line, then the
//! body — but what follows is a *rendering* of the paste, not the bytes the
//! reader typed: CIDs in the body were turned into links before storage, newer
//! records put a sheaf header before the body and an RDFa section after it, and
//! none of that is marked off. Writing a guess under a content address would
//! poison the store, so every candidate is checked against the `Witness:` line
//! (hex sha256 of the original body): a record that verifies is stored with the
//! exact `body`, and one that does not is stored with `body` empty and the file
//! as written in `spool`, so no reader has to trust an unreproducible hash.
//!
//! Idempotent: the pool derives its CID from path + content and re-putting the
//! same block updates the index entry instead of duplicating it, so re-running
//! over the same spool is safe.
//!
//! ```text
//! paste-blocks --spool /mnt/data3/pastebin-spool-v2 --dry-run
//! paste-blocks --spool /mnt/data3/pastebin-spool-v2
//! ```

use kant_pastebin::cid_collection::parse_header;
use kant_pastebin::paste_block::{self, PasteBlock};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

fn main() {
    let mut spool = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let mut limit = usize::MAX;
    let mut dry_run = false;
    let mut verbose = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--spool" => spool = args.next().unwrap_or(spool),
            "--limit" => {
                limit = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(usize::MAX)
            }
            "--pool" => {
                // paste_block reads the pool from the environment; a flag here
                // keeps the caller from having to export it for one run.
                if let Some(url) = args.next() {
                    std::env::set_var("PASTE_BLOCK_POOL", url);
                }
            }
            "--dry-run" => dry_run = true,
            "--verbose" => verbose = true,
            "--help" | "-h" => {
                println!("usage: paste-blocks [--spool DIR] [--limit N] [--pool URL] [--dry-run] [--verbose]");
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let dir = PathBuf::from(&spool);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("cannot read spool {}: {e}", dir.display());
            std::process::exit(1);
        }
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "txt").unwrap_or(false))
        .collect();
    files.sort();

    println!(
        "{} pastes in {}{}",
        files.len(),
        dir.display(),
        if dry_run { " (dry run)" } else { "" }
    );

    let (mut stored, mut exact, mut rendering, mut skipped, mut failed) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for (n, file) in files.iter().take(limit).enumerate() {
        let stem = file
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bytes = match fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) => {
                failed += 1;
                eprintln!("{stem}: read failed: {e}");
                continue;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let header = parse_header(&text);
        let witness = header.witness.trim().to_string();
        let cid = header.cid.trim().to_string();
        if cid.is_empty() {
            skipped += 1;
            if verbose {
                println!("{stem}: no CID in header");
            }
            continue;
        }
        let verified = verified_body(&text, header.body_offset, &witness);
        if verified.is_none() && verbose {
            println!("{stem}: body does not reproduce {}, storing the spool rendering", short(&witness));
        }
        let record = PasteBlock {
            v: 1,
            id: stem.clone(),
            cid,
            witness,
            ipfs: header.ipfs.trim().to_string(),
            dasl: header_value(&text, "DASL"),
            title: header.title.clone(),
            description: header.description.clone(),
            keywords: header.keywords.clone(),
            created: created_from(&stem),
            body: verified.clone().unwrap_or_default(),
            spool: if verified.is_some() { String::new() } else { text.to_string() },
        };
        if verified.is_some() { exact += 1 } else { rendering += 1 };
        if dry_run {
            if verbose {
                println!("{}: would store {} bytes", stem, record.body.len());
            }
            stored += 1;
            continue;
        }
        match paste_block::store(&record) {
            Ok(_) => stored += 1,
            Err(e) => {
                failed += 1;
                eprintln!("{stem}: {e}");
            }
        }
        if (n + 1) % 250 == 0 {
            println!(
                "  {}/{} stored={stored} (exact={exact} rendering={rendering}) skipped={skipped} failed={failed}",
                n + 1,
                files.len().min(limit)
            );
        }
    }

    println!("stored={stored} (exact={exact} rendering={rendering}) skipped={skipped} failed={failed}");
}

/// The body as the spool stored it, if and only if it hashes to `witness`.
///
/// Candidates are the region after the header, then that region minus a trailing
/// `\n\n`-separated section, one section at a time: the trailers older records
/// append (RDFa, a split unit) always start on a blank line.
fn verified_body(text: &str, offset: usize, witness: &str) -> Option<String> {
    if witness.is_empty() || offset > text.len() {
        return None;
    }
    let rest = &text[offset..];
    let mut end = rest.len();
    loop {
        let candidate = &rest[..end];
        if sha256_hex(candidate.as_bytes()) == witness {
            return Some(candidate.to_string());
        }
        match rest[..end].rfind("\n\n") {
            Some(cut) if cut > 0 => end = cut,
            _ => return None,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// `Title: …` and friends are parsed by `parse_header`; `DASL:` predates it and
/// is still read straight off the header lines.
fn header_value(text: &str, key: &str) -> String {
    for line in text.lines().take(12) {
        if let Some(rest) = line.strip_prefix(&format!("{key}: ")) {
            return rest.trim().to_string();
        }
    }
    String::new()
}

/// The spool stem starts with `YYYYMMDD_HHMMSS`; carry it as the created time.
fn created_from(stem: &str) -> String {
    let head: String = stem.chars().take(15).collect();
    if head.len() == 15 && head.chars().nth(8) == Some('_') {
        head
    } else {
        String::new()
    }
}

fn short(value: &str) -> String {
    value.chars().take(12).collect()
}
