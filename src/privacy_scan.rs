//! Pre-publish privacy scan: PII and secret-shaped text.
//!
//! Publishing a post to a room on IPFS is a one-way step, so the scan runs
//! before anything is sealed or pinned. Findings name categories and counts,
//! never the matched values: the report itself must be safe to log or show.

use regex_lite::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

use crate::redact;

/// PII patterns that are narrow enough not to eat ordinary paste content
/// (CIDs, hashes, code, timestamps).
const PII_PATTERNS: &[(&str, &str)] = &[
    (
        "email",
        r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
    ),
    ("ssn", r"\b\d{3}-\d{2}-\d{4}\b"),
    (
        "phone",
        r"(?:\+\d{1,3}[\s.-]?)?(?:\(\d{3}\)|\b\d{3})[\s.-]\d{3}[\s.-]\d{4}\b|\+\d{8,15}\b",
    ),
    ("credit-card", r"\b(?:\d[ -]?){13,16}\b"),
];

/// Assignments that look like a live credential even when they do not carry a
/// known provider prefix.
const SECRET_ASSIGNMENT: &str =
    r#"(?i)\b(?:api[_-]?key|client[_-]?secret|access[_-]?token|auth[_-]?token|password|passwd|pwd|secret)\b\s*[:=]\s*["']?[A-Za-z0-9._~+/=-]{8,}"#;

fn pii_regexes() -> &'static Vec<(&'static str, Regex)> {
    static CACHE: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        PII_PATTERNS
            .iter()
            .map(|(name, pattern)| {
                (
                    *name,
                    Regex::new(pattern).expect("PII scan pattern is valid"),
                )
            })
            .collect()
    })
}

fn secret_regex() -> &'static Regex {
    static CACHE: OnceLock<Regex> = OnceLock::new();
    CACHE.get_or_init(|| Regex::new(SECRET_ASSIGNMENT).expect("secret scan pattern is valid"))
}

fn luhn_valid(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for c in digits.chars().rev() {
        let Some(mut n) = c.to_digit(10) else {
            continue;
        };
        if double {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
        double = !double;
    }
    !digits.is_empty() && sum % 10 == 0
}

fn has_credit_card(text: &str) -> bool {
    for m in secret_regex_credit().find_iter(text) {
        let digits: String = m.as_str().chars().filter(|c| c.is_ascii_digit()).collect();
        // Cards here are 13-16 digits and must pass Luhn; random numeric runs
        // in prose or ids should not raise a PII finding.
        if (13..=16).contains(&digits.len()) && luhn_valid(&digits) {
            return true;
        }
    }
    false
}

fn secret_regex_credit() -> &'static Regex {
    static CACHE: OnceLock<Regex> = OnceLock::new();
    CACHE.get_or_init(|| Regex::new(r"\b(?:\d[ -]?){13,16}\b").expect("card pattern is valid"))
}

/// The result of scanning one body of text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// PII categories found, deduplicated, in pattern order.
    pub pii: Vec<String>,
    /// Secret categories found, deduplicated, in detection order.
    pub secrets: Vec<String>,
}

impl ScanReport {
    pub fn clean(&self) -> bool {
        self.pii.is_empty() && self.secrets.is_empty()
    }

    pub fn findings(&self) -> Vec<String> {
        let mut out = self.pii.clone();
        for s in &self.secrets {
            if !out.contains(s) {
                out.push(s.clone());
            }
        }
        out
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "clean": self.clean(),
            "pii": self.pii,
            "secrets": self.secrets,
            "findings": self.findings(),
        })
    }
}

/// Scan `text` for PII and secret-shaped values. No finding carries the
/// matched bytes.
pub fn scan(text: &str) -> ScanReport {
    let mut report = ScanReport::default();

    for (name, re) in pii_regexes() {
        let hit = if *name == "credit-card" {
            has_credit_card(text)
        } else {
            re.is_match(text)
        };
        if hit {
            report.pii.push((*name).to_string());
        }
    }

    if redact::contains_secret(text) || secret_regex().is_match(text) {
        report.secrets.push("secret-shaped text".to_string());
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_has_no_findings() {
        let r = scan("a public note about bafkreie4dp63sbbil5yxyz and room tags");
        assert!(r.clean(), "{:?}", r);
        assert!(r.findings().is_empty());
    }

    #[test]
    fn finds_email_phone_and_ssn_without_echoing_them() {
        let body = "write to ada@example.org, call (415) 555-0199, ssn 123-45-6789";
        let r = scan(body);
        assert!(r.pii.contains(&"email".to_string()));
        assert!(r.pii.contains(&"phone".to_string()));
        assert!(r.pii.contains(&"ssn".to_string()));
        let shown = r.to_json().to_string();
        assert!(!shown.contains("ada@example.org"));
        assert!(!shown.contains("555-0199"));
        assert!(!shown.contains("123-45-6789"));
    }

    #[test]
    fn credit_card_requires_luhn() {
        assert!(scan("card 4111 1111 1111 1111").pii.contains(&"credit-card".to_string()));
        assert!(!scan("number 1234 5678 9012 3456").pii.contains(&"credit-card".to_string()));
    }

    #[test]
    fn finds_provider_keys_and_secret_assignments() {
        assert!(!scan("token ghp_abcdefghijklmnopqrstuvwx").clean());
        assert!(!scan("password = hunter2hunter2").clean());
        assert!(scan("password = [redacted:12345678]").clean());
    }
}
