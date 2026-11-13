//! Full-text search over paste documents, with no filesystem, no async, no
//! actix and no database.
//!
//! This is the part of search that every deployment shares, so it depends only
//! on `serde` and `serde_json`:
//!
//! * the server runs it over the spool (`src/search.rs` supplies the documents
//!   and the content lookup);
//! * `pastebin-wasm` includes this same file with `#[path = ...]` and exposes
//!   [`search_json`], so a Cloudflare Worker or the browser can search whatever
//!   it already has locally (KV, D1/SQLite, localStorage) without a server.
//!
//! Postgres, Tantivy and any SQL store are optional accelerators layered on top
//! of the same semantics; they are never required to answer a query.

use serde::{Deserialize, Serialize};

/// The document projection search needs. Extra fields in a stored record are
/// ignored, and every field has a default so a partial record still searches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Doc {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub size: usize,
}

impl Doc {
    /// The text a metadata match runs against: title, description, keywords.
    pub fn metadata_text(&self) -> String {
        format!(
            "{} {} {}",
            self.title,
            self.description.as_deref().unwrap_or(""),
            self.keywords.join(" ")
        )
        .to_lowercase()
    }
}

/// One search hit. Field names are the public JSON shape of `/api/search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub keywords: Vec<String>,
    /// `metadata` | `content` | `doc`
    pub match_type: String,
    pub excerpt: String,
    pub url: String,
    pub timestamp: String,
    pub size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The terms as one phrase (the default, and what `mode=phrase` means).
    #[default]
    Phrase,
    /// Every term must appear.
    All,
    /// Any term may appear.
    Any,
}

impl Mode {
    pub fn parse(value: &str) -> Self {
        match value {
            "all" => Mode::All,
            "any" => Mode::Any,
            _ => Mode::Phrase,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Phrase => "phrase",
            Mode::All => "all",
            Mode::Any => "any",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    All,
    Metadata,
    Content,
}

impl Scope {
    pub fn parse(value: &str) -> Self {
        match value {
            "metadata" => Scope::Metadata,
            "content" => Scope::Content,
            _ => Scope::All,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Scope::All => "all",
            Scope::Metadata => "metadata",
            Scope::Content => "content",
        }
    }
}

/// A parsed query.
#[derive(Debug, Clone)]
pub struct Query {
    pub text: String,
    pub mode: Mode,
    pub scope: Scope,
    pub limit: usize,
}

impl Query {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            mode: Mode::Phrase,
            scope: Scope::All,
            limit: 50,
        }
    }

    pub fn terms(&self) -> Vec<String> {
        search_terms(&self.text.to_lowercase())
    }
}

/// Split a query into lowercase terms.
pub fn search_terms(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '|')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Does `haystack` (already lowercase) satisfy `terms` under `mode`?
pub fn terms_match(haystack: &str, terms: &[String], mode: Mode) -> bool {
    if terms.is_empty() {
        return false;
    }
    match mode {
        Mode::All => terms.iter().all(|term| haystack.contains(term)),
        Mode::Any => terms.iter().any(|term| haystack.contains(term)),
        Mode::Phrase => haystack.contains(&terms.join(" ")),
    }
}

/// [`terms_match`] for a paste body, lowercasing ASCII only.
///
/// Bodies are the hot path (tens of MB per query) and `str::to_lowercase`
/// allocates and walks Unicode tables for every byte. `to_ascii_lowercase` is a
/// single pass; the cost is that a non-ASCII term only matches in the case it
/// was written in.
pub fn terms_match_ascii(haystack: &str, terms: &[String], mode: Mode) -> bool {
    terms_match(&haystack.to_ascii_lowercase(), terms, mode)
}

/// A `context`-character window around the first matching term, with ellipses
/// where the window cuts the text. Falls back to the head of the content.
pub fn best_excerpt(content: &str, terms: &[String], context: usize) -> String {
    if terms.is_empty() {
        return content.chars().take(context * 2).collect();
    }
    let lower = content.to_lowercase();
    let mut best_start = None;
    let mut best_len = 0usize;
    for term in terms {
        let mut offset = 0usize;
        while let Some(rel) = lower[offset..].find(term) {
            let start = offset + rel;
            let len = term.len();
            if best_start.map_or(true, |old: usize| start < old) {
                best_start = Some(start);
                best_len = len;
            }
            offset = start + len.max(1);
        }
    }
    if let Some(start) = best_start {
        let char_start = content[..start].chars().count().saturating_sub(context);
        let char_end = char_start + content[start..start + best_len].chars().count() + context;
        let byte_start = content
            .char_indices()
            .nth(char_start)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let byte_end = content
            .char_indices()
            .nth(char_end)
            .map(|(i, _)| i)
            .unwrap_or(content.len());
        let prefix = if char_start > 0 { "…" } else { "" };
        let suffix = if byte_end < content.len() { "…" } else { "" };
        format!("{}{}{}", prefix, &content[byte_start..byte_end], suffix)
    } else {
        content.chars().take(context * 2).collect()
    }
}

/// Search `docs`, newest first, asking `content` for a paste body only when the
/// metadata did not match and the scope allows it.
///
/// `content` is a callback rather than a map so a caller can read bodies from
/// whatever store it has — spool files, SQLite, KV — without this module
/// knowing about it, and without reading every body up front.
pub fn search<F>(docs: &[Doc], mut content: F, query: &Query) -> Vec<SearchResult>
where
    F: FnMut(&str) -> Option<String>,
{
    let terms = query.terms();
    if terms.is_empty() {
        return Vec::new();
    }

    let limit = query.limit.max(1);
    let mut results = Vec::new();

    for doc in docs.iter().rev() {
        if results.len() >= limit {
            break;
        }

        let metadata_match = terms_match(&doc.metadata_text(), &terms, query.mode);
        if metadata_match && query.scope != Scope::Content {
            results.push(SearchResult {
                id: doc.id.clone(),
                title: doc.title.clone(),
                description: doc.description.clone(),
                keywords: doc.keywords.clone(),
                match_type: "metadata".to_string(),
                excerpt: String::new(),
                url: format!("/paste/{}", doc.id),
                timestamp: doc.timestamp.clone(),
                size: doc.size,
                source: Some("paste".to_string()),
                file_path: None,
            });
            continue;
        }

        if query.scope == Scope::Metadata {
            continue;
        }

        let Some(body) = content(&doc.id) else {
            continue;
        };
        if !terms_match_ascii(&body, &terms, query.mode) {
            continue;
        }
        results.push(SearchResult {
            id: doc.id.clone(),
            title: doc.title.clone(),
            description: doc.description.clone(),
            keywords: doc.keywords.clone(),
            match_type: "content".to_string(),
            excerpt: best_excerpt(&body, &terms, 80),
            url: format!("/paste/{}", doc.id),
            timestamp: doc.timestamp.clone(),
            size: if doc.size == 0 { body.len() } else { doc.size },
            source: Some("paste".to_string()),
            file_path: None,
        });
    }

    results
}

// ── wasm/browser entry point ───────────────────────────────────────────────

/// A self-contained search request: the corpus, the bodies the caller can
/// supply, and the query. This is what `pastebin-wasm` exports.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Request {
    #[serde(default, alias = "text")]
    pub q: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub docs: Vec<Doc>,
    /// Bodies by paste id. Missing ids are searched on metadata alone.
    #[serde(default)]
    pub contents: std::collections::BTreeMap<String, String>,
}

impl Request {
    pub fn to_query(&self) -> Query {
        Query {
            text: self.q.clone(),
            mode: Mode::parse(&self.mode),
            scope: Scope::parse(&self.scope),
            limit: if self.limit == 0 { 50 } else { self.limit },
        }
    }

    pub fn run(&self) -> Vec<SearchResult> {
        let contents = &self.contents;
        search(&self.docs, |id| contents.get(id).cloned(), &self.to_query())
    }
}

/// Run a [`Request`] given as JSON, returning the `/api/search` JSON shape.
///
/// Both the server and `pastebin-wasm` call this, so a query answered in the
/// browser matches the one answered by the server.
pub fn search_json(request_json: &str) -> String {
    let request: Request = match serde_json::from_str(request_json) {
        Ok(request) => request,
        Err(error) => {
            return serde_json::json!({
                "error": format!("invalid search request: {error}"),
                "results": [],
                "total": 0,
            })
            .to_string()
        }
    };
    let results = request.run();
    serde_json::json!({
        "query": request.q,
        "mode": request.to_query().mode.as_str(),
        "scope": request.to_query().scope.as_str(),
        "backend": "core",
        "total": results.len(),
        "results": results,
    })
    .to_string()
}
