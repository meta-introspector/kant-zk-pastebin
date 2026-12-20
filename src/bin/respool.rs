//! Rewrite a pastebin spool into a clean one.
//!
//! Old spools carry a `<cid>.cid` sidecar per paste to remember which content a
//! record holds, and many of those CIDs were fabricated (`bafk<hex>` strings
//! that decode to nothing). This tool reads a spool, answers each record's CID
//! honestly, and writes a new spool where the record's own filename carries it:
//!
//! * A text record's CID is the CID of its content block, exactly as
//!   `create_paste` computes it. The stored `Witness:` line is sha256 of that
//!   content, so the body this tool extracts is *proved* correct — a candidate
//!   body is accepted only when its sha256 equals the witness. The digest is
//!   then re-derived from the accepted bytes rather than trusted from the
//!   header.
//! * Any other file's CID is the CID of the file's own bytes, as uploads are
//!   addressed.
//! * When no candidate body matches the witness (records whose stored body was
//!   link-rewritten after the witness was taken), the record is still migrated
//!   but addressed by its bytes, and reported as such.
//!
//! The new filename is `<ts>_<slug>_<cid token><ext>`: the timestamp the record
//! already had, a slug capped at [`tagging::MAX_SLUG_BYTES`], and the token
//! `ipfs::cid_token` derives from the CID. `.cid` sidecars are dropped; `.meta`
//! and `.dasl` sidecars follow their record under its new name.
//!
//! The old spool is never modified. Nothing is written unless `--apply` is
//! given, and then only into an empty directory.

use kant_pastebin::ipfs;
use kant_pastebin::model::PasteIndex;
use kant_pastebin::tagging;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

struct Options {
    from: PathBuf,
    to: PathBuf,
    apply: bool,
    /// Rebuild `--to/index.jsonl` from the records already in `--to`, leaving
    /// the records alone. Used to correct index metadata without copying the
    /// corpus again.
    index_only: bool,
}

/// Where a record's CID came from, so the report can be honest about it.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Rule {
    /// Body proved by the `Witness:` line: the CID addresses the content block,
    /// which is what the writing process put into IPFS under that address.
    WitnessedBody,
    /// Header present but the stored `Witness:` matches no slice of the record
    /// (the body was link-rewritten after the witness was taken). The CID is
    /// computed from the body as this tool reconstructs it, and no IPFS block
    /// is claimed for it.
    ReconstructedBody,
    /// No header to read: the CID addresses this record's own bytes, as uploads
    /// are addressed. The bytes are written back unchanged, so it stays true.
    FileBytes,
}

impl Rule {
    fn label(self) -> &'static str {
        match self {
            Rule::WitnessedBody => "witness",
            Rule::ReconstructedBody => "reconstructed",
            Rule::FileBytes => "bytes",
        }
    }
}

/// The `Key: value` lines a record keeps above its content.
struct Header {
    lines: Vec<String>,
    /// Byte offset of the blank line that ends the header.
    body_start: usize,
}

impl Header {
    fn parse(bytes: &[u8]) -> Option<Header> {
        let split = find(bytes, b"\n\n")?;
        let head = std::str::from_utf8(&bytes[..split]).ok()?;
        if !head.starts_with("--- ") {
            return None;
        }
        Some(Header {
            lines: head.lines().map(str::to_string).collect(),
            body_start: split + 2,
        })
    }

    fn get(&self, key: &str) -> Option<&str> {
        let prefix = format!("{}: ", key);
        self.lines
            .iter()
            .find_map(|line| line.strip_prefix(&prefix))
            .map(str::trim)
    }

    fn set(&mut self, key: &str, value: &str) {
        let prefix = format!("{}: ", key);
        let line = format!("{}{}", prefix, value);
        match self.lines.iter_mut().find(|l| l.starts_with(&prefix)) {
            Some(slot) => *slot = line,
            None => self.lines.push(line),
        }
    }

    fn remove(&mut self, key: &str) {
        let prefix = format!("{}: ", key);
        self.lines.retain(|line| !line.starts_with(&prefix));
    }

    fn rename(&mut self, id: &str) {
        if let Some(first) = self.lines.first_mut() {
            *first = format!("--- {} ---", id);
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The content a record holds, proved against its `Witness:` line.
///
/// The stored record is `header \n\n content \n\n rdfa`, but the trailing block
/// and the header shape vary across the eras the spool was written in, so every
/// plausible split is tried and only a sha256 match is accepted.
fn proved_body<'a>(bytes: &'a [u8], header: &Header, witness: &str) -> Option<&'a [u8]> {
    let rest = &bytes[header.body_start..];
    let mut candidates: Vec<&[u8]> = Vec::new();
    if let Some((head, _)) = rsplit(rest, b"\n\n") {
        candidates.push(head);
    }
    candidates.push(rest);
    if let Some((_, tail)) = split_once(rest, b"\n\n") {
        candidates.push(tail);
    }
    let trimmed = trim_end_ascii(rest);
    if trimmed.len() != rest.len() {
        candidates.push(trimmed);
    }
    candidates
        .into_iter()
        .find(|candidate| hex::encode(Sha256::digest(candidate)) == witness)
}

/// The body a record holds, as the writer lays it out: header, blank line,
/// content, blank line, rdfa. Only used when no witness can vouch for it, so
/// the trailing block is taken to be rdfa only when it looks like it.
fn probable_body<'a>(bytes: &'a [u8], header: &Header) -> &'a [u8] {
    let rest = &bytes[header.body_start..];
    if let Some((head, tail)) = rsplit(rest, b"\n\n") {
        let looks_like_rdfa = tail.starts_with(b"<") || find(tail, b"&lt;").is_some();
        if looks_like_rdfa {
            return head;
        }
    }
    trim_end_ascii(rest)
}

fn split_once<'a>(bytes: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = find(bytes, needle)?;
    Some((&bytes[..at], &bytes[at + needle.len()..]))
}

fn rsplit<'a>(bytes: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = bytes
        .windows(needle.len())
        .rposition(|window| window == needle)?;
    Some((&bytes[..at], &bytes[at + needle.len()..]))
}

fn trim_end_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, head)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = head;
        } else {
            break;
        }
    }
    bytes
}

/// `20260308_013920_some_slug_extra` → (`20260308_013920`, `some_slug_extra`).
fn split_timestamp(stem: &str) -> Option<(&str, &str)> {
    let bytes = stem.as_bytes();
    if bytes.len() < 16 || bytes[8] != b'_' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if !digits(0..8) || !digits(9..15) {
        return None;
    }
    Some((&stem[..15], &stem[16..]))
}

/// Timestamp for a record that has none in its name, taken from its mtime.
fn timestamp_from_mtime(path: &Path) -> String {
    let when = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let secs = when
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .format("%Y%m%d_%H%M%S")
        .to_string()
}

/// `x.tar.gz` → (`x`, `.tar.gz`); `x.txt` → (`x`, `.txt`).
fn split_ext(name: &str) -> (&str, &str) {
    match name.find('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    }
}

fn main() {
    let mut options = Options {
        from: PathBuf::from(
            std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data3/pastebin-spool".into()),
        ),
        to: PathBuf::new(),
        apply: false,
        index_only: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--from" => options.from = PathBuf::from(args.next().unwrap_or_else(|| usage())),
            "--to" => options.to = PathBuf::from(args.next().unwrap_or_else(|| usage())),
            "--apply" => options.apply = true,
            "--index-only" => options.index_only = true,
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown argument: {}", other);
                usage();
            }
        }
    }
    if options.to.as_os_str().is_empty() {
        usage();
    }
    if let Err(e) = run(&options) {
        eprintln!("respool: {}", e);
        std::process::exit(1);
    }
}

fn usage() -> ! {
    eprintln!("usage: respool --to DIR [--from DIR] [--apply] [--index-only]");
    eprintln!();
    eprintln!("  --from   spool to read (default: $UUCP_SPOOL)");
    eprintln!("  --to     empty directory to write the rewritten spool into");
    eprintln!("  --apply  write the files; without it only the plan is printed");
    eprintln!("  --index-only  rewrite --to/index.jsonl from the records in --to");
    std::process::exit(2)
}

fn is_sidecar(name: &str) -> bool {
    name.ends_with(".cid") || name.ends_with(".meta") || name.ends_with(".dasl")
}

/// Editor debris, not a paste: emacs autosaves (`#name#`), backups (`name~`),
/// and lock files (`.#name`). The real record sits beside them.
fn is_temporary(name: &str) -> bool {
    name.ends_with('#') || name.ends_with('~') || name.starts_with(".#")
}

fn run(options: &Options) -> Result<(), String> {
    if options.index_only {
        return rebuild_index(&options.to);
    }
    let names = read_names(&options.from)?;
    let temporaries: Vec<String> = names
        .iter()
        .filter(|name| is_temporary(name))
        .cloned()
        .collect();
    let records: Vec<String> = names
        .iter()
        .filter(|name| !is_sidecar(name) && !is_temporary(name) && *name != "index.jsonl")
        .cloned()
        .collect();

    if options.apply {
        if options.to.exists() {
            let occupied = fs::read_dir(&options.to)
                .map_err(|e| format!("cannot read {}: {}", options.to.display(), e))?
                .next()
                .is_some();
            if occupied {
                return Err(format!(
                    "{} is not empty; refusing to mix a rewrite into it",
                    options.to.display()
                ));
            }
        }
        fs::create_dir_all(&options.to)
            .map_err(|e| format!("cannot create {}: {}", options.to.display(), e))?;
    }

    let mut written = 0usize;
    let mut by_rule = std::collections::BTreeMap::<&'static str, usize>::new();
    let mut unproved: Vec<String> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    let mut sidecars = 0usize;
    let mut orphans: Vec<String> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut index = String::new();
    let mut longest = (0usize, String::new());

    for old_name in &records {
        let path = options.from.join(old_name);
        let bytes = fs::read(&path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;

        let (old_stem, ext) = split_ext(old_name);
        let mut header = Header::parse(&bytes);
        let witness = header.as_ref().and_then(|h| h.get("Witness"));
        let body = match (header.as_ref(), witness) {
            (Some(header), Some(witness)) => proved_body(&bytes, header, witness),
            _ => None,
        };
        // A text record's CID addresses its body, never the record file: the
        // header is metadata about the paste, and rewriting it must not move
        // the CID. Where the witness could not vouch for the body, the body is
        // taken at the layout the writer uses (content, blank line, rdfa).
        let (rule, digest) = match body {
            Some(body) => (Rule::WitnessedBody, Sha256::digest(body)),
            None => match header.as_ref() {
                Some(header) => (
                    Rule::ReconstructedBody,
                    Sha256::digest(probable_body(&bytes, header)),
                ),
                None => (Rule::FileBytes, Sha256::digest(&bytes)),
            },
        };
        let digest_hex = hex::encode(digest);
        let cid = ipfs::cid_from_digest(&digest);
        let token = ipfs::cid_token(&cid)
            .ok_or_else(|| format!("{}: no CID token for its own CID {}", old_name, cid))?;

        let (ts, rest) = match split_timestamp(old_stem) {
            Some((ts, rest)) => (ts.to_string(), rest),
            None => (timestamp_from_mtime(&path), old_stem),
        };
        let mut slug = tagging::bounded_slug(&tagging::slugify(rest));
        if slug.is_empty() {
            slug = "paste".to_string();
        }
        // Two records can share a timestamp and content but differ in extension;
        // ids name exactly one record, so disambiguate before the token.
        let mut id = format!("{}_{}_{}", ts, slug, token);
        let mut attempt = 1;
        while !used_ids.insert(id.clone()) {
            attempt += 1;
            id = format!("{}_{}_{}_{}", ts, slug, attempt, token);
        }
        let new_name = format!("{}{}", id, ext);

        if !taken.insert(new_name.clone()) {
            duplicates.push(format!("{} (already written as {})", old_name, new_name));
            continue;
        }

        // Header bookkeeping: the record must not keep claiming a CID it does
        // not hold, nor an IPFS address that was invented. The body is written
        // back untouched, so a proved witness stays true.
        let mut new_bytes = bytes.clone();
        if let Some(header) = header.as_mut() {
            header.rename(&id);
            header.set("CID", &cid);
            // The witness is a digest claim, so it must agree with the CID the
            // filename carries; the body it digests is written back untouched.
            header.set("Witness", &digest_hex);
            if rule == Rule::WitnessedBody {
                header.set("IPFS", &cid);
            } else {
                header.remove("IPFS");
            }
            let mut rebuilt = header.lines.join("\n").into_bytes();
            rebuilt.extend_from_slice(b"\n\n");
            rebuilt.extend_from_slice(&bytes[header.body_start..]);
            new_bytes = rebuilt;
        }

        let size = body.map_or(bytes.len(), |body| body.len());
        let index_entry = PasteIndex {
        author: String::new(),
        client: String::new(),
        user_agent: String::new(),
            id: id.clone(),
            title: header
                .as_ref()
                .and_then(|h| h.get("Title"))
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    fallback_title(
                        match &header {
                            Some(header) => &bytes[header.body_start..],
                            None => &bytes,
                        },
                        rest,
                    )
                }),
            description: header
                .as_ref()
                .and_then(|h| h.get("Description"))
                .map(str::to_string)
                .filter(|d| !d.is_empty()),
            keywords: header
                .as_ref()
                .and_then(|h| h.get("Keywords"))
                .map(|k| {
                    k.split(',')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            cid: cid.clone(),
            witness: digest_hex,
            timestamp: ts.clone(),
            filename: new_name.clone(),
            ngrams: body
                .and_then(|body| std::str::from_utf8(body).ok())
                .map(|body| tagging::extract_ngrams(body, 3, 10))
                .unwrap_or_default(),
            ipfs_cid: match rule {
                Rule::WitnessedBody => Some(cid.clone()),
                Rule::ReconstructedBody | Rule::FileBytes => None,
            },
            reply_to: header
                .as_ref()
                .and_then(|h| h.get("Reply-To"))
                .map(str::to_string)
                .filter(|r| !r.is_empty()),
            size,
            uucp_path: options.to.join(&new_name).display().to_string(),
            root: None,
        };
        index.push_str(
            &serde_json::to_string(&index_entry)
                .map_err(|e| format!("cannot serialize index entry: {}", e))?,
        );
        index.push('\n');

        if rule == Rule::ReconstructedBody {
            unproved.push(format!("{} → {}", old_name, new_name));
        }
        *by_rule.entry(rule.label()).or_default() += 1;
        if new_name.len() > longest.0 {
            longest = (new_name.len(), new_name.clone());
        }

        // Sidecars are carried to the new name; `.cid` is the thing being
        // removed, and is dropped everywhere.
        for (suffix, rewrite) in [(".meta", true), (".dasl", true)] {
            let old_sidecar = format!("{}{}", old_name, suffix);
            if !names.contains(&old_sidecar) {
                continue;
            }
            let sidecar_path = options.from.join(&old_sidecar);
            let source = fs::read(&sidecar_path)
                .map_err(|e| format!("cannot read {}: {}", sidecar_path.display(), e))?;
            let rewritten = if suffix == ".dasl" {
                rewrite_dasl(&source, old_name, &new_name, old_stem, &id)
            } else if rewrite {
                rewrite_meta(&source, &id, &cid, rule == Rule::WitnessedBody)
            } else {
                source.clone()
            };
            if options.apply {
                let target = options.to.join(format!("{}{}", new_name, suffix));
                fs::write(&target, &rewritten)
                    .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
            }
            sidecars += 1;
        }

        if options.apply {
            let target = options.to.join(&new_name);
            fs::write(&target, &new_bytes)
                .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
        }
        written += 1;
        if written % 2000 == 0 {
            eprintln!("  {} records…", written);
        }
    }

    // Sidecars whose record is not in this spool cannot be renamed.
    let record_set: HashSet<&str> = records.iter().map(String::as_str).collect();
    for name in &names {
        for suffix in [".meta", ".dasl"] {
            if let Some(base) = name.strip_suffix(suffix) {
                if !record_set.contains(base) {
                    orphans.push(name.clone());
                }
            }
        }
    }

    let dropped_cid = names.iter().filter(|name| name.ends_with(".cid")).count();
    println!("from:  {}", options.from.display());
    println!("to:    {}", options.to.display());
    println!(
        "mode:  {}",
        if options.apply { "applied" } else { "dry run (--apply to write)" }
    );
    println!("records:        {}", written);
    println!(
        "  cid from witness (content block): {}",
        by_rule.get("witness").copied().unwrap_or(0)
    );
    println!(
        "  cid from reconstructed body:     {}",
        by_rule.get("reconstructed").copied().unwrap_or(0)
    );
    println!(
        "  cid from file bytes:             {}",
        by_rule.get("bytes").copied().unwrap_or(0)
    );
    println!("temporary files skipped: {}", temporaries.len());
    println!("sidecars moved: {}", sidecars);
    println!("cid sidecars dropped: {}", dropped_cid);
    println!("duplicate records skipped: {}", duplicates.len());
    println!("sidecars without a record: {}", orphans.len());
    println!("bodies the witness could not vouch for: {}", unproved.len());
    println!("longest new filename: {} bytes", longest.0);
    for line in temporaries.iter().take(10) {
        println!("  temp {}", line);
    }
    for line in duplicates.iter().take(10) {
        println!("  dup  {}", line);
    }
    for line in orphans.iter().take(10) {
        println!("  orphan {:?}", line);
    }
    for line in unproved.iter().take(10) {
        println!("  unproved {}", line);
    }

    if options.apply {
        let index_path = options.to.join("index.jsonl");
        fs::write(&index_path, &index)
            .map_err(|e| format!("cannot write {}: {}", index_path.display(), e))?;
        println!("index: {}", index_path.display());
    } else {
        println!("index: {} lines (not written)", index.lines().count());
    }
    Ok(())
}

/// Rebuild `dir/index.jsonl` from the records in `dir`.
///
/// Every field comes from the record itself: the header `--apply` wrote carries
/// the CID and the witness, and a record without a header is addressed by its
/// own bytes. The old index is not consulted.
fn rebuild_index(dir: &Path) -> Result<(), String> {
    let names = read_names(dir)?;
    let mut index = String::new();
    let mut entries = 0usize;
    let mut untitled = 0usize;

    for name in names
        .iter()
        .filter(|name| !is_sidecar(name) && *name != "index.jsonl")
    {
        let path = dir.join(name);
        let bytes = fs::read(&path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
        let (stem, _ext) = split_ext(name);
        let (ts, rest) = match split_timestamp(stem) {
            Some((ts, rest)) => (ts.to_string(), rest),
            None => (timestamp_from_mtime(&path), stem),
        };
        let header = Header::parse(&bytes);
        let content = match &header {
            Some(header) => &bytes[header.body_start..],
            None => &bytes[..],
        };

        // The CID and witness a record states about itself; a headerless record
        // states nothing, so its own bytes answer.
        let (cid, digest_hex) = match &header {
            Some(header) => match (header.get("CID"), header.get("Witness")) {
                (Some(cid), Some(witness)) => (cid.to_string(), witness.to_string()),
                _ => (ipfs::cid_from_digest(&Sha256::digest(&bytes)), hex::encode(Sha256::digest(&bytes))),
            },
            None => (ipfs::cid_from_digest(&Sha256::digest(&bytes)), hex::encode(Sha256::digest(&bytes))),
        };
        let title = header
            .as_ref()
            .and_then(|header| header.get("Title"))
            .filter(|title| !title.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fallback_title(content, rest));
        if title.trim().is_empty() {
            untitled += 1;
        }

        let entry = PasteIndex {
        author: String::new(),
        client: String::new(),
        user_agent: String::new(),
            id: stem.to_string(),
            title,
            description: header
                .as_ref()
                .and_then(|header| header.get("Description"))
                .map(str::to_string)
                .filter(|d| !d.is_empty()),
            keywords: header
                .as_ref()
                .and_then(|header| header.get("Keywords"))
                .map(|keywords| {
                    keywords
                        .split(',')
                        .map(str::trim)
                        .filter(|keyword| !keyword.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            cid,
            witness: digest_hex,
            timestamp: ts,
            filename: name.clone(),
            ngrams: std::str::from_utf8(content)
                .map(|body| tagging::extract_ngrams(body, 3, 10))
                .unwrap_or_default(),
            ipfs_cid: header
                .as_ref()
                .and_then(|header| header.get("IPFS"))
                .map(str::to_string)
                .filter(|cid| !cid.is_empty()),
            reply_to: header
                .as_ref()
                .and_then(|header| header.get("Reply-To"))
                .map(str::to_string)
                .filter(|reply| !reply.is_empty()),
            size: content.len(),
            uucp_path: path.display().to_string(),
            root: None,
        };
        index.push_str(
            &serde_json::to_string(&entry)
                .map_err(|e| format!("cannot serialize index entry: {}", e))?,
        );
        index.push('\n');
        entries += 1;
    }

    let index_path = dir.join("index.jsonl");
    fs::write(&index_path, &index)
        .map_err(|e| format!("cannot write {}: {}", index_path.display(), e))?;
    println!(
        "rebuilt {} with {} entries ({} without a title)",
        index_path.display(),
        entries,
        untitled
    );
    Ok(())
}

/// A record without a `Title:` line still needs a title in the index: the first
/// meaningful line of content is a better name for it than its old slug, which
/// for these records is usually just a timestamp.
fn fallback_title(content: &[u8], old_rest: &str) -> String {
    let head = String::from_utf8_lossy(&content[..content.len().min(2048)]);
    if !head.contains('\u{FFFD}') {
        for line in head.lines() {
            let line = line.trim().trim_start_matches('#').trim();
            if line.is_empty()
                || line.starts_with("--- ")
                || line.starts_with("Title: ")
                || line.starts_with("CID: ")
            {
                continue;
            }
            let title: String = line.chars().take(80).collect();
            let title = title.trim_end();
            if !title.is_empty() {
                return title.to_string();
            }
        }
    }
    let from_name = old_rest.replace(['_', '-'], " ");
    let from_name = from_name.trim();
    if from_name.is_empty() {
        "untitled".to_string()
    } else {
        from_name.to_string()
    }
}

/// A `.dasl` sidecar is CBOR with the record's name and id inside it. Rewrite
/// those strings; if the file is not the CBOR we expect, carry the bytes as-is
/// rather than dropping metadata this tool does not understand.
fn rewrite_dasl(source: &[u8], old_name: &str, new_name: &str, old_stem: &str, id: &str) -> Vec<u8> {
    let value: Result<ciborium::value::Value, _> = ciborium::de::from_reader(source);
    let Ok(mut value) = value else {
        return source.to_vec();
    };
    rewrite_cbor_strings(&mut value, old_name, new_name, old_stem, id);
    let mut out = Vec::with_capacity(source.len());
    if ciborium::ser::into_writer(&value, &mut out).is_err() {
        return source.to_vec();
    }
    out
}

fn rewrite_cbor_strings(
    value: &mut ciborium::value::Value,
    old_name: &str,
    new_name: &str,
    old_stem: &str,
    id: &str,
) {
    use ciborium::value::Value;
    match value {
        Value::Text(text) => {
            if text == old_name {
                *text = new_name.to_string();
            } else if text == old_stem {
                *text = id.to_string();
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_cbor_strings(item, old_name, new_name, old_stem, id);
            }
        }
        Value::Map(entries) => {
            for (key, item) in entries {
                rewrite_cbor_strings(key, old_name, new_name, old_stem, id);
                rewrite_cbor_strings(item, old_name, new_name, old_stem, id);
            }
        }
        Value::Tag(_, inner) => rewrite_cbor_strings(inner, old_name, new_name, old_stem, id),
        _ => {}
    }
}

/// A `.meta` sidecar is a text record for a non-text file: same header, no
/// body. Point it at the record it describes.
fn rewrite_meta(source: &[u8], id: &str, cid: &str, has_block: bool) -> Vec<u8> {
    let Some(mut header) = Header::parse(source) else {
        return source.to_vec();
    };
    header.rename(id);
    header.set("CID", cid);
    if has_block {
        header.set("IPFS", cid);
    } else {
        header.remove("IPFS");
    }
    let mut rebuilt = header.lines.join("\n").into_bytes();
    rebuilt.extend_from_slice(&source[header.body_start..]);
    rebuilt
}

fn read_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {}", dir.display(), e))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    Ok(names)
}
