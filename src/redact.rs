//! Mask key-shaped strings so a paste can never carry a live secret.
//!
//! Two call sites, one function: `create_paste_in` scrubs the body before the
//! spool file, index entry, CID and IPFS block are derived from it (so a new
//! paste cannot store a secret), and the read handlers scrub again on the way
//! out (so the ~9.5k pastes written before this existed stop displaying them).
//!
//! The mask carries a fingerprint — `[redacted:1a2b3c4d]`, the first 8 hex of
//! sha256 over the value — so an operator can still match a redacted paste
//! against a registry entry without the value ever being printed.
//!
//! Deliberately narrow: only shapes that are unambiguous secrets. A generic
//! "long random-looking string" rule would eat CIDs, sha256 witnesses and
//! base64 payloads, which is most of what this pastebin is for.

use regex_lite::Regex;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// Prefix/suffix markers for a private-key PEM block.
const PEM_BEGIN: &str = "PRIVATE KEY-----";
const PEM_END: &str = "-----END";

/// Patterns matched whole; the first whitespace inside a match, if any, is kept
/// verbatim (so `Bearer <token>` keeps its scheme) and only the rest is masked.
const PATTERNS: &[&str] = &[
    r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{20,}=*",
    r"sk-[A-Za-z0-9_-]{20,}",
    r"ghp_[A-Za-z0-9]{20,}",
    r"github_pat_[A-Za-z0-9_]{20,}",
    r"glpat-[A-Za-z0-9_-]{20,}",
    r"xpl_[A-Za-z0-9_-]{20,}",
    r"AKIA[0-9A-Z]{16}",
];

fn compiled(pattern: &'static str) -> &'static Regex {
    // One compiled pattern per index in PATTERNS.
    static CACHE: OnceLock<Vec<Regex>> = OnceLock::new();
    let all = CACHE.get_or_init(|| {
        PATTERNS
            .iter()
            .map(|p| Regex::new(p).expect("secret pattern is valid"))
            .collect()
    });
    let idx = PATTERNS
        .iter()
        .position(|p| std::ptr::eq(*p, pattern))
        .expect("pattern comes from PATTERNS");
    &all[idx]
}

/// `[redacted:<fp8>]` for a value. Idempotent: an already-masked value is left
/// alone, so scrubbing twice cannot nest markers.
fn mask(secret: &str) -> String {
    let secret = secret.trim();
    if secret.starts_with("[redacted:") {
        return secret.to_string();
    }
    let digest = Sha256::digest(secret.as_bytes());
    format!("[redacted:{}]", hex::encode(&digest[..4]))
}

/// Replace whole PEM private-key bodies (header through footer) with one mask.
fn scrub_pem(text: &str) -> String {
    if !text.contains(PEM_BEGIN) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(begin_idx) = rest.find("-----BEGIN") {
        let after_begin = &rest[begin_idx..];
        let Some(header_end_rel) = after_begin.find("-----\n").or_else(|| after_begin.find("-----\r\n")) else {
            break;
        };
        let header_end = begin_idx + header_end_rel + 5;
        let Some(end_rel) = rest[header_end..].find(PEM_END) else {
            break;
        };
        let end = header_end + end_rel + PEM_END.len();
        // Footer is `-----END ... PRIVATE KEY-----`; mask the whole block.
        // Stop at the end of the footer line, keeping its newline in `rest` so
        // the surrounding text keeps its shape.
        let block_end = rest[end..]
            .find('\n')
            .map(|n| end + n)
            .unwrap_or(rest.len());
        out.push_str(&rest[..begin_idx]);
        out.push_str("[redacted:private-key]");
        rest = &rest[block_end..];
    }
    out.push_str(rest);
    out
}

/// Mask every secret-shaped run in `text`. Returns the text unchanged (no
/// allocation of a new body beyond the returned String) when nothing matches.
pub fn scrub(text: &str) -> String {
    let mut current = scrub_pem(text);
    for pattern in PATTERNS {
        let re = compiled(pattern);
        if !re.is_match(&current) {
            continue;
        }
        let mut out = String::with_capacity(current.len());
        let mut last = 0usize;
        for m in re.find_iter(&current) {
            out.push_str(&current[last..m.start()]);
            let hit = m.as_str();
            match hit.find(char::is_whitespace) {
                Some(ws) => {
                    out.push_str(&hit[..ws + 1]);
                    out.push_str(&mask(&hit[ws + 1..]));
                }
                None => out.push_str(&mask(hit)),
            }
            last = m.end();
        }
        out.push_str(&current[last..]);
        current = out;
    }
    current
}

/// True when `scrub` would change `text` — used by tests and by callers that
/// want to record that a paste was redacted.
pub fn contains_secret(text: &str) -> bool {
    scrub(text) != text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_a_bearer_but_keeps_the_scheme() {
        let s = scrub("curl -H 'Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345' x");
        assert!(s.contains("Authorization: Bearer [redacted:"), "{s}");
        assert!(!s.contains("abcdefghijklmnopqrstuvwxyz012345"));
    }

    #[test]
    fn masks_known_prefixes_and_is_stable() {
        for raw in [
            "sk-abcdefghijklmnopqrstuvwxyz0",
            "xpl_0123456789abcdef0123456789abcdef01234567",
            "ghp_abcdefghijklmnopqrstuvwx",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            let once = scrub(raw);
            assert!(once.contains("[redacted:"), "{raw} -> {once}");
            assert_eq!(scrub(&once), once, "second pass must be a no-op");
        }
    }

    #[test]
    fn leaves_cids_witnesses_and_prose_alone() {
        let text = "cid bafkreie4dp63sbbil5yxyz example and bbbb \
                    sha 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert_eq!(scrub(text), text);
        assert!(!contains_secret(text));
    }

    #[test]
    fn masks_whole_pem_block() {
        let text = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\nBBBB\n-----END OPENSSH PRIVATE KEY-----\nafter";
        let out = scrub(text);
        assert_eq!(out, "before\n[redacted:private-key]\nafter");
    }
}
