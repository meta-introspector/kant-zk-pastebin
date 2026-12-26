//! OmniSearch for the pastebin tile host.
//!
//! The contract is deliberately small:
//!
//! 1. Every tile/website may implement the standard search API:
//!    `GET /tile/<name>/api/search?q=<query>` returning
//!    `{"results":[{"title","preview","url","score",...}]}` (the existing
//!    ZOS search protocol).
//! 2. If that API is absent or does not answer JSON results, the default
//!    fallback renders the mount's HTML pages (root plus same-mount links), strips
//!    the markup and searches that text.
//! 3. A query planner commits to a costed plan before execution. The plan is
//!    content-addressed (sha256 commitment), persisted under
//!    `KANT_OMNISEARCH_PLAN_DIR`, and every result names the step and plan it
//!    came from.
//! 4. When enabled, the planner also executes a SPARQL step against
//!    `KANT_SPARQL_URL` (default `http://127.0.0.1:8088/api/sparql`) and adds
//!    its bindings as results under the same committed plan.
//!
//! Routes:
//!   GET /api/omnisearch?q=...&source=a,b&limit=50&per_source=5&pages=3
//!   GET /api/omnisearch/plan/{plan_id}
//!   GET /omnisearch
//!   GET /tile/omnisearch

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use actix_web::{web, HttpRequest, HttpResponse};
use futures::stream::{self, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::tile_host::TileHost;
use crate::tile_mount::{self, MountTable, Provider, TileRequest, TileResponse};

const PROTOCOL: &str = "kant-omnisearch/1";
const PLAN_PROTOCOL: &str = "kant-omnisearch-plan/1";
const PLAN_DIR_DEFAULT: &str = "/mnt/data3/kant/omnisearch-plans";
const SPARQL_DEFAULT: &str = "http://127.0.0.1:8088/api/sparql";
const SELF_DEFAULT: &str = "http://127.0.0.1:8090";

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_string(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn query_usize(query: &BTreeMap<String, String>, key: &str, default: usize) -> usize {
    query
        .get(key)
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn query_bool(query: &BTreeMap<String, String>, key: &str, default: bool) -> bool {
    match query.get(key).map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if matches!(value.as_str(), "0" | "false" | "no" | "off" | "none") => false,
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "on") => true,
        Some(_) => true,
        None => default,
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (index, ch) in value.chars().enumerate() {
        if index >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

fn plan_dir() -> PathBuf {
    PathBuf::from(env_string("KANT_OMNISEARCH_PLAN_DIR", PLAN_DIR_DEFAULT))
}

fn sparql_url() -> String {
    env_string("KANT_SPARQL_URL", SPARQL_DEFAULT)
}

fn self_base() -> String {
    env_string("KANT_OMNISEARCH_SELF", SELF_DEFAULT)
        .trim_end_matches('/')
        .to_string()
}

fn provider_base_cost(provider: &Provider) -> usize {
    match provider {
        Provider::Builtin { .. } => 1,
        Provider::Static { .. } => 1,
        Provider::Cdylib { .. } => 2,
        Provider::Http { .. } => 2,
        Provider::Exec { .. } => 3,
    }
}

fn provider_kind(provider: &Provider) -> &'static str {
    provider.kind()
}

fn sparql_query_for(query: &str) -> String {
    let needle = query
        .to_ascii_lowercase()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "SELECT ?s ?path ?description ?cid ?size WHERE {{ \
         ?s <http://dasl.org/letta/memory#path> ?path . \
         ?s <http://dasl.org/letta/memory#description> ?description . \
         OPTIONAL {{ ?s <http://dasl.org/letta/memory#cid> ?cid }} \
         OPTIONAL {{ ?s <http://dasl.org/letta/memory#size> ?size }} \
         FILTER(CONTAINS(LCASE(STR(?description)), \"{needle}\") || CONTAINS(LCASE(STR(?path)), \"{needle}\")) \
         }} LIMIT 10"
    )
}

// ---------------------------------------------------------------------------
// HTML fallback: render a mount, read its pages, strip markup, search the text
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Page {
    path: String,
    title: String,
    text: String,
}

fn strip_blocks(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut at = 0usize;
    while let Some(rel) = lower[at..].find(&open) {
        let start = at + rel;
        out.push_str(&input[at..start]);
        match lower[start..].find(&close) {
            Some(end_rel) => at = start + end_rel + close.len(),
            None => {
                at = input.len();
                break;
            }
        }
    }
    if at < input.len() {
        out.push_str(&input[at..]);
    }
    out
}

fn decode_basic_entities(value: &str) -> String {
    value
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = lower[start..].find('>')? + start + 1;
    let end_rel = lower[after_open..].find("</title>")?;
    let title = decode_basic_entities(html[after_open..after_open + end_rel].trim());
    (!title.is_empty()).then_some(title)
}

fn html_text(html: &str) -> String {
    let without_script = strip_blocks(html, "script");
    let without_style = strip_blocks(&without_script, "style");
    let without_noscript = strip_blocks(&without_style, "noscript");
    let mut text = String::with_capacity(without_noscript.len());
    let mut in_tag = false;
    for ch in without_noscript.chars() {
        match ch {
            '<' => {
                in_tag = true;
                text.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    let decoded = decode_basic_entities(&text);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_links(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut links = Vec::new();
    let mut at = 0usize;
    while let Some(rel) = lower[at..].find("href") {
        let start = at + rel + 4;
        let bytes = html.as_bytes();
        let mut i = start;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            at = start;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        let (value, next) = if quote == b'"' || quote == b'\'' {
            let start_value = i + 1;
            let mut end = start_value;
            while end < bytes.len() && bytes[end] != quote {
                end += 1;
            }
            (
                html[start_value..end.min(html.len())].to_string(),
                (end + 1).min(html.len()),
            )
        } else {
            let start_value = i;
            let mut end = start_value;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            (
                html[start_value..end.min(html.len())].to_string(),
                end.min(html.len()),
            )
        };
        links.push(decode_basic_entities(&value));
        at = next.max(start);
    }
    links
}

fn looks_like_asset(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = tail.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "wasm" | "css" | "js"
            | "mjs" | "map" | "woff" | "woff2" | "ttf" | "otf" | "pdf" | "zip" | "gz"
            | "tar" | "mp4" | "webm" | "mp3" | "wav" | "bin" | "so"
    )
}

fn normalize_link(mount: &str, current_path: &str, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.starts_with("javascript:")
        || href.starts_with("mailto:")
        || href.starts_with("data:")
    {
        return None;
    }
    let href = href.split('#').next().unwrap_or(href);
    let href = href.split('?').next().unwrap_or(href);
    let prefix = format!("/tile/{mount}/");
    let tail = if let Some(rest) = href.strip_prefix(&prefix) {
        rest.to_string()
    } else if href.starts_with('/') {
        return None;
    } else if href.starts_with("http://") || href.starts_with("https://") {
        return None;
    } else {
        let base = current_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        if base.is_empty() {
            href.to_string()
        } else {
            format!("{base}/{href}")
        }
    };
    let mut parts = Vec::new();
    for part in tail.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let tail = parts.join("/");
    if tail.is_empty() || looks_like_asset(&tail) || !tile_mount::valid_tail(&tail) {
        return None;
    }
    Some(tail)
}

async fn fetch_builtin(route: &str) -> Result<TileResponse, String> {
    let url = format!("{}{}", self_base(), route);
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let response = client
        .get(&url)
        .timeout(Duration::from_millis(env_u64("KANT_OMNISEARCH_BUILTIN_TIMEOUT_MS", 1500)))
        .send()
        .await
        .map_err(|error| format!("self {url}: {error}"))?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("text/html; charset=utf-8")
        .to_string();
    let body = response
        .text()
        .await
        .map_err(|error| format!("self {url} body: {error}"))?;
    Ok(TileResponse {
        status,
        content_type,
        headers: BTreeMap::new(),
        body,
        body_base64: None,
    })
}

async fn fetch_page(
    table: &MountTable,
    name: &str,
    path: &str,
) -> Result<TileResponse, String> {
    let mount = table.find(name).ok_or_else(|| format!("no mount '{name}'"))?;
    if mount.error.is_some() {
        return Err(mount.error.clone().unwrap_or_default());
    }
    let request = TileRequest::new(name, "GET", path, BTreeMap::new(), None);
    let timeout = Duration::from_millis(env_u64("KANT_OMNISEARCH_FETCH_TIMEOUT_MS", 1800));
    let answer = match &mount.doc.provider {
        Provider::Builtin { route } => {
            let route = if path.is_empty() {
                route.clone()
            } else {
                format!("{}/{}", route.trim_end_matches('/'), path)
            };
            tokio::time::timeout(timeout, fetch_builtin(&route))
                .await
                .map_err(|_| format!("builtin {route}: timed out"))?
        }
        _ => tokio::time::timeout(timeout, table.call(mount, request))
            .await
            .map_err(|_| format!("{name}/{path}: timed out after {} ms", timeout.as_millis()))?,
    }?;
    if answer.status != 200 {
        return Err(format!("{name}/{path}: HTTP {}", answer.status));
    }
    if answer.body_base64.is_some() {
        return Err(format!("{name}/{path}: binary body"));
    }
    Ok(answer)
}

fn search_text_in_pages(
    mount: &str,
    fallback_title: &str,
    pages: &[Page],
    query: &str,
) -> Vec<Value> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for page in pages {
        let lower = page.text.to_ascii_lowercase();
        let mut hits = 0usize;
        let mut first = None;
        for term in &terms {
            let count = lower.matches(term).count();
            if count > 0 {
                hits += count;
                if first.is_none() {
                    first = lower.find(term);
                }
            }
        }
        if hits == 0 {
            continue;
        }
        let excerpt = first
            .map(|at| {
                let start = page.text[..at.min(page.text.len())]
                    .char_indices()
                    .rev()
                    .nth(40)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let end = (at + 220).min(page.text.len());
                let start = if page.text.is_char_boundary(start) { start } else { 0 };
                let end = if page.text.is_char_boundary(end) { end } else { page.text.len() };
                format!("…{}…", page.text[start..end].trim())
            })
            .unwrap_or_else(|| truncate(&page.text, 180));
        let title = if page.title.is_empty() {
            format!("{} / {}", fallback_title, if page.path.is_empty() { "root" } else { &page.path })
        } else {
            page.title.clone()
        };
        let url = if page.path.is_empty() {
            format!("/tile/{mount}")
        } else {
            format!("/tile/{mount}/{}", page.path)
        };
        results.push(json!({
            "title": title,
            "preview": excerpt,
            "url": url,
            "score": hits as f64 / (terms.len() as f64),
            "source": mount,
            "mode": "html",
            "path": page.path,
            "hits": hits,
        }));
    }
    results
}

async fn html_fallback(
    table: &MountTable,
    name: &str,
    fallback_title: &str,
    query: &str,
    max_pages: usize,
    per_source: usize,
) -> (Vec<Value>, Vec<String>, usize) {
    let mut errors = Vec::new();
    let mut pages = Vec::new();
    let root = match fetch_page(table, name, "").await {
        Ok(response) => response,
        Err(error) => return (Vec::new(), vec![error], 0),
    };
    let is_html = root.content_type.to_ascii_lowercase().contains("html");
    let root_text = if is_html {
        html_text(&root.body)
    } else {
        html_text(&root.body)
    };
    let root_title = html_title(&root.body).unwrap_or_else(|| fallback_title.to_string());
    pages.push(Page {
        path: String::new(),
        title: root_title,
        text: root_text,
    });

    let mut queue = Vec::new();
    if is_html {
        let mut seen = BTreeSet::new();
        for href in extract_links(&root.body) {
            if let Some(tail) = normalize_link(name, "", &href) {
                if seen.insert(tail.clone()) {
                    queue.push(tail);
                }
            }
        }
    }
    let wanted = max_pages.saturating_sub(1);
    for tail in queue.into_iter().take(wanted) {
        match fetch_page(table, name, &tail).await {
            Ok(response) => {
                if !response.content_type.to_ascii_lowercase().contains("html") {
                    continue;
                }
                let title = html_title(&response.body).unwrap_or_else(|| format!("{name}/{tail}"));
                pages.push(Page {
                    path: tail,
                    title,
                    text: html_text(&response.body),
                });
            }
            Err(error) => errors.push(error),
        }
    }
    let pages_fetched = pages.len();
    let mut results = search_text_in_pages(name, fallback_title, &pages, query);
    results.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(per_source);
    for (index, result) in results.iter_mut().enumerate() {
        result["rank"] = json!(index + 1);
    }
    (results, errors, pages_fetched)
}

// ---------------------------------------------------------------------------
// Standard search API probe
// ---------------------------------------------------------------------------

fn normalize_api_results(
    mount: &str,
    fallback_title: &str,
    value: &Value,
    query: &str,
    per_source: usize,
) -> Option<Vec<Value>> {
    let raw = if let Some(results) = value.get("results").and_then(|v| v.as_array()) {
        results
    } else if let Some(results) = value.as_array() {
        results
    } else {
        return None;
    };
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let mut out = Vec::new();
    for item in raw {
        if let Some(object) = item.as_object() {
            let title = object
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or(fallback_title)
                .to_string();
            let preview = object
                .get("preview")
                .or_else(|| object.get("excerpt"))
                .or_else(|| object.get("description"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let raw_url = object.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let url = if raw_url.is_empty() {
                format!("/tile/{mount}")
            } else if raw_url.starts_with('/') || raw_url.starts_with("http://") || raw_url.starts_with("https://") {
                raw_url.to_string()
            } else {
                format!("/tile/{mount}/{raw_url}")
            };
            let mut score = object.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if score == 0.0 && !terms.is_empty() {
                let haystack = format!("{title} {preview}").to_ascii_lowercase();
                score = terms.iter().filter(|term| haystack.contains(term.as_str())).count() as f64
                    / terms.len() as f64;
            }
            let mut result = item.clone();
            if let Some(map) = result.as_object_mut() {
                map.insert("title".to_string(), json!(title));
                map.insert("preview".to_string(), json!(preview));
                map.insert("url".to_string(), json!(url));
                map.insert("score".to_string(), json!(score));
                map.insert("source".to_string(), json!(mount));
                map.insert("mode".to_string(), json!("api"));
            }
            out.push(result);
        } else if let Some(text) = item.as_str() {
            let lower = text.to_ascii_lowercase();
            if terms.iter().any(|term| lower.contains(term.as_str())) {
                out.push(json!({
                    "title": format!("{fallback_title}: {text}"),
                    "preview": truncate(text, 180),
                    "url": format!("/tile/{mount}"),
                    "score": 1.0,
                    "source": mount,
                    "mode": "api",
                }));
            }
        }
    }
    out.truncate(per_source);
    for (index, result) in out.iter_mut().enumerate() {
        result["rank"] = json!(index + 1);
    }
    Some(out)
}

struct SourceOutcome {
    name: String,
    mode: &'static str,
    results: Vec<Value>,
    errors: Vec<String>,
    pages_fetched: usize,
    api_status: Option<u16>,
    api_implemented: bool,
    ms: u64,
}

async fn search_source(
    table: std::sync::Arc<MountTable>,
    name: String,
    query: String,
    max_pages: usize,
    per_source: usize,
) -> SourceOutcome {
    let started = Instant::now();
    let fallback_title = table
        .find(&name)
        .map(|mount| {
            if mount.doc.title.trim().is_empty() {
                mount.doc.name.clone()
            } else {
                mount.doc.title.clone()
            }
        })
        .unwrap_or_else(|| name.clone());
    let mount = match table.find(&name) {
        Some(mount) => mount,
        None => {
            return SourceOutcome {
                name,
                mode: "missing",
                results: Vec::new(),
                errors: vec!["no such mount".to_string()],
                pages_fetched: 0,
                api_status: None,
                api_implemented: false,
                ms: started.elapsed().as_millis() as u64,
            }
        }
    };
    let mut api_status = None;
    let mut api_implemented = false;
    if !matches!(mount.doc.provider, Provider::Builtin { .. }) {
        let mut qmap = BTreeMap::new();
        qmap.insert("q".to_string(), query.clone());
        let request = TileRequest::new(&name, "GET", "api/search", qmap, None);
        let timeout = Duration::from_millis(env_u64("KANT_OMNISEARCH_API_TIMEOUT_MS", 1500));
        let answer = tokio::time::timeout(timeout, table.call(mount, request)).await;
        if let Ok(Ok(response)) = answer {
            api_status = Some(response.status);
            if response.status == 200 {
                if let Ok(value) = serde_json::from_str::<Value>(&response.body) {
                    if let Some(results) =
                        normalize_api_results(&name, &fallback_title, &value, &query, per_source)
                    {
                        api_implemented = true;
                        return SourceOutcome {
                            name,
                            mode: "api",
                            results,
                            errors: Vec::new(),
                            pages_fetched: 0,
                            api_status,
                            api_implemented,
                            ms: started.elapsed().as_millis() as u64,
                        };
                    }
                }
            }
        }
    }
    let (results, errors, pages_fetched) =
        html_fallback(&table, &name, &fallback_title, &query, max_pages, per_source).await;
    let mode = if results.is_empty() { "html" } else { "html" };
    SourceOutcome {
        name,
        mode,
        results,
        errors,
        pages_fetched,
        api_status,
        api_implemented,
        ms: started.elapsed().as_millis() as u64,
    }
}

// ---------------------------------------------------------------------------
// SPARQL execution
// ---------------------------------------------------------------------------

async fn search_sparql(query: &str) -> (Vec<Value>, Option<String>, u64) {
    let started = Instant::now();
    let endpoint = sparql_url();
    let sparql = sparql_query_for(query);
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let timeout = Duration::from_millis(env_u64("KANT_OMNISEARCH_SPARQL_TIMEOUT_MS", 4000));
    let response = match client
        .post(&endpoint)
        .json(&json!({"query": sparql}))
        .timeout(timeout)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("sparql {endpoint}: {error}")),
                started.elapsed().as_millis() as u64,
            )
        }
    };
    let status = response.status();
    let text = match response.text().await {
        Ok(text) => text,
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("sparql body: {error}")),
                started.elapsed().as_millis() as u64,
            )
        }
    };
    if !status.is_success() {
        return (
            Vec::new(),
            Some(format!("sparql HTTP {status}: {}", truncate(&text, 200))),
            started.elapsed().as_millis() as u64,
        );
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("sparql JSON: {error}")),
                started.elapsed().as_millis() as u64,
            )
        }
    };
    if value.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return (
            Vec::new(),
            Some(
                value
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("sparql returned success=false")
                    .to_string(),
            ),
            started.elapsed().as_millis() as u64,
        );
    }
    let variables: Vec<String> = value
        .get("variables")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let rows = value
        .get("rows")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut results = Vec::new();
    for row in rows {
        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(array) = row.as_array() {
            for (index, value) in array.iter().enumerate() {
                if let Some(name) = variables.get(index) {
                    fields.insert(name.clone(), value.clone());
                }
            }
        } else if let Some(object) = row.as_object() {
            for (name, value) in object {
                fields.insert(name.clone(), value.clone());
            }
        }
        let field = |name: &str| -> String {
            fields
                .get(name)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string()
        };
        let path = field("path");
        let description = field("description");
        let cid = field("cid");
        let size = fields.get("size").and_then(|value| value.as_u64()).unwrap_or(0);
        let subject = field("s");
        if path.is_empty() && description.is_empty() {
            continue;
        }
        let title = if path.is_empty() {
            truncate(&description, 90)
        } else {
            format!("sparql: {path}")
        };
        results.push(json!({
            "title": title,
            "preview": truncate(&description, 240),
            "url": "",
            "score": 1.0,
            "source": "sparql",
            "mode": "sparql",
            "subject": subject,
            "path": path,
            "cid": cid,
            "size": size,
            "endpoint": endpoint,
        }));
    }
    results.truncate(10);
    for (index, result) in results.iter_mut().enumerate() {
        result["rank"] = json!(index + 1);
    }
    (results, None, started.elapsed().as_millis() as u64)
}

// ---------------------------------------------------------------------------
// Plan commitment and persistence
// ---------------------------------------------------------------------------

fn commit_plan(plan: Value) -> (Value, String) {
    let bytes = serde_json::to_vec(&plan).unwrap_or_default();
    let commitment = sha256_hex(&bytes);
    let plan_id = format!("omni-{}", &commitment[..16]);
    let dir = plan_dir();
    let file = dir.join(format!("{plan_id}.json"));
    let mut committed = plan;
    if let Some(object) = committed.as_object_mut() {
        object.insert("plan_id".to_string(), json!(plan_id));
        object.insert("commitment".to_string(), json!(format!("sha256:{commitment}")));
        object.insert("committed_to".to_string(), json!(file.display().to_string()));
    }
    let body = serde_json::to_string_pretty(&committed).unwrap_or_default();
    let written = std::fs::create_dir_all(&dir)
        .and_then(|_| {
            let tmp = dir.join(format!("{plan_id}.json.tmp-{}", std::process::id()));
            std::fs::write(&tmp, &body)?;
            std::fs::rename(&tmp, &file)
        })
        .is_ok();
    if let Some(object) = committed.as_object_mut() {
        object.insert("commitment_file_written".to_string(), json!(written));
    }
    (committed, commitment)
}

fn plan_response(plan: &Value) -> HttpResponse {
    HttpResponse::Ok().json(plan.clone())
}

// ---------------------------------------------------------------------------
// HTTP handlers
// ---------------------------------------------------------------------------

/// GET /api/omnisearch?q=...
pub async fn api(
    query: web::Query<BTreeMap<String, String>>,
    host: web::Data<TileHost>,
) -> HttpResponse {
    let q = query.get("q").map(|value| value.trim().to_string()).unwrap_or_default();
    if q.is_empty() {
        return HttpResponse::BadRequest().json(json!({
            "ok": false,
            "error": "missing query parameter: q",
            "usage": "/api/omnisearch?q=<query>&source=<optional,mount,names>&limit=50",
            "protocol": PROTOCOL,
        }));
    }
    let limit = query_usize(&query, "limit", 50).clamp(1, 200);
    let per_source = query_usize(
        &query,
        "per_source",
        env_usize("KANT_OMNISEARCH_PER_SOURCE", 3),
    )
    .clamp(1, 20);
    let max_pages = query_usize(
        &query,
        "pages",
        env_usize("KANT_OMNISEARCH_HTML_PAGES", 3),
    )
    .clamp(1, 12);
    let concurrency = env_usize("KANT_OMNISEARCH_CONCURRENCY", 24).clamp(1, 64);
    let include_sparql = query_bool(&query, "sparql", true);
    let plan_only = query_bool(&query, "plan_only", false);
    let requested: Option<BTreeSet<String>> = query
        .get("source")
        .or_else(|| query.get("sources"))
        .map(|raw| {
            raw.split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect()
        });

    let table = host.get();
    let mut names: Vec<String> = table
        .mounts
        .iter()
        .filter(|mount| mount.error.is_none())
        .filter(|mount| mount.doc.name != "omnisearch")
        .filter(|mount| match &requested {
            Some(set) => set.contains(&mount.doc.name),
            None => true,
        })
        .map(|mount| mount.doc.name.clone())
        .collect();
    names.sort();

    let mut steps = Vec::new();
    let mut total_cost = 0usize;
    for name in &names {
        let Some(mount) = table.find(name) else { continue };
        let base = provider_base_cost(&mount.doc.provider);
        let probe_cost = base;
        let fallback_cost = base + max_pages;
        total_cost += probe_cost + fallback_cost;
        steps.push(json!({
            "id": format!("api:{name}"),
            "kind": "source",
            "source": name,
            "method": "search_api",
            "path": "api/search",
            "provider": provider_kind(&mount.doc.provider),
            "estimated_cost": probe_cost,
            "fallback_step": format!("html:{name}"),
            "status": "planned",
        }));
        steps.push(json!({
            "id": format!("html:{name}"),
            "kind": "source",
            "source": name,
            "method": "html_pages",
            "max_pages": max_pages,
            "provider": provider_kind(&mount.doc.provider),
            "estimated_cost": fallback_cost,
            "conditional_on": format!("api:{name}"),
            "status": "planned",
        }));
    }
    let sparql_step_index = if include_sparql {
        let sparql_query = sparql_query_for(&q);
        total_cost += 2;
        steps.push(json!({
            "id": "sparql:letta",
            "kind": "sparql",
            "method": "select",
            "endpoint": sparql_url(),
            "query": sparql_query,
            "estimated_cost": 2,
            "status": "planned",
        }));
        Some(steps.len() - 1)
    } else {
        None
    };

    let plan = json!({
        "protocol": PLAN_PROTOCOL,
        "planner": "kant-pastebin omnisearch query planner",
        "query": q,
        "options": {
            "limit": limit,
            "per_source": per_source,
            "max_pages": max_pages,
            "include_sparql": include_sparql,
            "source_filter": requested,
            "concurrency": concurrency,
        },
        "cursor": "0",
        "sources": names,
        "steps": steps,
        "total_estimated_cost": total_cost,
        "cost_unit": "query-step",
        "executed": false,
    });
    let (mut committed, commitment) = commit_plan(plan);
    let plan_id = committed
        .get("plan_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if plan_only {
        return HttpResponse::Ok().json(json!({
            "ok": true,
            "protocol": PROTOCOL,
            "query": q,
            "plan": committed,
            "commitment": commitment,
        }));
    }

    let started = Instant::now();
    let source_runs = stream::iter(names.clone().into_iter().map(|name| {
        let table = std::sync::Arc::clone(&table);
        let q = q.clone();
        async move { search_source(table, name, q, max_pages, per_source).await }
    }))
    .buffer_unordered(concurrency)
    .collect::<Vec<_>>()
    .await;

    let mut by_name: BTreeMap<String, SourceOutcome> = BTreeMap::new();
    for outcome in source_runs {
        by_name.insert(outcome.name.clone(), outcome);
    }

    // Update the committed plan with the observed execution, without changing
    // its commitment (the commitment is over the pre-execution plan).
    let mut source_results: Vec<Value> = Vec::new();
    let mut sources_api = 0usize;
    let mut sources_html = 0usize;
    let mut source_errors = Vec::new();
    for outcome in by_name.values() {
        if outcome.mode == "api" {
            sources_api += 1;
        } else {
            sources_html += 1;
        }
        for error in &outcome.errors {
            source_errors.push(error.clone());
        }
        let step_id = format!("{}:{}", if outcome.mode == "api" { "api" } else { "html" }, outcome.name);
        for result in &outcome.results {
            let mut result = result.clone();
            if let Some(object) = result.as_object_mut() {
                object.insert(
                    "cost_plan".to_string(),
                    json!({
                        "plan_id": plan_id,
                        "commitment": format!("sha256:{commitment}"),
                        "step_id": step_id,
                        "estimated_cost": if outcome.mode == "api" {
                            table.find(&outcome.name).map(|m| provider_base_cost(&m.doc.provider)).unwrap_or(1)
                        } else {
                            table.find(&outcome.name).map(|m| provider_base_cost(&m.doc.provider)).unwrap_or(1) + max_pages
                        },
                        "actual_ms": outcome.ms,
                        "pages_fetched": outcome.pages_fetched,
                        "executed": true,
                    }),
                );
            }
            source_results.push(result);
        }
    }
    source_results.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a["source"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["source"].as_str().unwrap_or(""))
            })
    });

    let mut sparql_results = Vec::new();
    let mut sparql_error = None;
    let mut sparql_ms = 0u64;
    if include_sparql {
        let (results, error, ms) = search_sparql(&q).await;
        sparql_results = results;
        sparql_error = error;
        sparql_ms = ms;
        for result in &mut sparql_results {
            if let Some(object) = result.as_object_mut() {
                object.insert(
                    "cost_plan".to_string(),
                    json!({
                        "plan_id": plan_id,
                        "commitment": format!("sha256:{commitment}"),
                        "step_id": "sparql:letta",
                        "estimated_cost": 2,
                        "actual_ms": sparql_ms,
                        "executed": true,
                    }),
                );
            }
        }
    }

    // Reflect the execution in the returned plan. The hash above stays the
    // commitment to the pre-execution plan.
    if let Some(steps) = committed.get_mut("steps").and_then(|v| v.as_array_mut()) {
        for step in steps.iter_mut() {
            let id = step.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if let Some(outcome) = by_name.values().find(|outcome| {
                id == format!("api:{}", outcome.name) || id == format!("html:{}", outcome.name)
            }) {
                let (status, ms) = if outcome.mode == "api" {
                    if id.starts_with("api:") {
                        ("executed", outcome.ms)
                    } else {
                        ("not_needed", 0)
                    }
                } else if id.starts_with("api:") {
                    ("fallback", 0)
                } else {
                    ("executed", outcome.ms)
                };
                if let Some(object) = step.as_object_mut() {
                    object.insert("status".to_string(), json!(status));
                    object.insert("actual_ms".to_string(), json!(ms));
                    object.insert("mode".to_string(), json!(outcome.mode));
                    object.insert("api_status".to_string(), json!(outcome.api_status));
                    object.insert("api_implemented".to_string(), json!(outcome.api_implemented));
                    object.insert("pages_fetched".to_string(), json!(outcome.pages_fetched));
                    object.insert("error_count".to_string(), json!(outcome.errors.len()));
                }
            }
        }
        if let Some(index) = sparql_step_index {
            if let Some(step) = steps.get_mut(index).and_then(|value| value.as_object_mut()) {
                step.insert(
                    "status".to_string(),
                    json!(if sparql_error.is_some() { "failed" } else { "executed" }),
                );
                step.insert("actual_ms".to_string(), json!(sparql_ms));
                step.insert("result_count".to_string(), json!(sparql_results.len()));
                step.insert("error".to_string(), json!(sparql_error));
            }
        }
    }
    if let Some(object) = committed.as_object_mut() {
        object.insert("executed".to_string(), json!(true));
        object.insert("actual_ms".to_string(), json!(started.elapsed().as_millis() as u64));
        object.insert("sources_api".to_string(), json!(sources_api));
        object.insert("sources_html".to_string(), json!(sources_html));
        object.insert("source_errors".to_string(), json!(source_errors));
    }

    let mut results = source_results;
    results.extend(sparql_results);
    let total_before_limit = results.len();
    results.truncate(limit);

    HttpResponse::Ok().json(json!({
        "ok": true,
        "protocol": PROTOCOL,
        "query": q,
        "total": results.len(),
        "total_before_limit": total_before_limit,
        "limit": limit,
        "per_source": per_source,
        "sources_total": names.len(),
        "sources_api": sources_api,
        "sources_html_fallback": sources_html,
        "sparql": {
            "enabled": include_sparql,
            "endpoint": sparql_url(),
            "error": sparql_error,
            "ms": sparql_ms,
        },
        "plan": committed,
        "commitment": commitment,
        "results": results,
    }))
}

/// GET /api/omnisearch/plan/{plan_id} — read a committed plan back.
pub async fn plan(path: web::Path<String>) -> HttpResponse {
    let id = path.into_inner();
    if id.is_empty()
        || id.len() > 96
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return HttpResponse::BadRequest().json(json!({"ok": false, "error": "invalid plan id"}));
    }
    let file = plan_dir().join(format!("{id}.json"));
    match std::fs::read_to_string(&file) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(plan) => HttpResponse::Ok().json(plan),
            Err(error) => HttpResponse::InternalServerError()
                .json(json!({"ok": false, "error": format!("stored plan: {error}")})),
        },
        Err(error) => HttpResponse::NotFound().json(json!({
            "ok": false,
            "error": format!("no committed plan '{id}': {error}"),
            "dir": plan_dir().display().to_string(),
        })),
    }
}

fn page_html(base_path: &str) -> String {
    let bp = base_path.trim_end_matches('/');
    format!(
        r##"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>OmniSearch — tiles, websites, SPARQL</title>
<style>
:root{{--bg:#0b0f14;--panel:#131a22;--border:#253241;--text:#d7e0ea;--muted:#8b9aab;--accent:#58a6ff;--good:#3fb950;--warn:#d29922}}
*{{box-sizing:border-box}}
body{{margin:0;background:var(--bg);color:var(--text);font-family:ui-monospace,SFMono-Regular,Menlo,monospace}}
main{{max-width:1080px;margin:0 auto;padding:20px}}
h1{{margin:0 0 4px;font-size:1.25rem}}
.sub{{color:var(--muted);font-size:.8rem;margin-bottom:16px}}
form{{display:flex;gap:8px;flex-wrap:wrap;background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:12px;margin-bottom:16px}}
input[type=search],input[type=text]{{flex:1 1 280px;min-width:200px;background:#0d131a;color:var(--text);border:1px solid var(--border);border-radius:5px;padding:8px;font:inherit}}
button{{background:var(--accent);color:#06101c;border:0;border-radius:5px;padding:8px 16px;font:inherit;font-weight:700;cursor:pointer}}
button:disabled{{opacity:.5}}
.meta{{color:var(--muted);font-size:.78rem;margin:8px 0}}
.plan{{background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:10px 12px;margin-bottom:14px;font-size:.78rem;overflow:auto}}
.plan code{{color:var(--accent);word-break:break-all}}
details summary{{cursor:pointer;color:var(--accent)}}
.card{{background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:10px 12px;margin:8px 0}}
.card h3{{margin:0 0 5px;font-size:.9rem}}
.card h3 a{{color:var(--accent);text-decoration:none}}
.card p{{margin:4px 0;color:var(--muted);font-size:.8rem;line-height:1.35}}
.tags{{display:flex;gap:6px;flex-wrap:wrap;margin-top:6px}}
.tag{{font-size:.7rem;border:1px solid var(--border);border-radius:999px;padding:2px 7px;color:var(--muted)}}
.tag.api{{color:var(--good);border-color:#1f5c32}}
.tag.html{{color:var(--warn);border-color:#6c5218}}
.tag.sparql{{color:#b392f0;border-color:#5b3d8a}}
.err{{color:#f85149;font-size:.78rem;white-space:pre-wrap}}
</style></head>
<body><main>
<h1>🔎 OmniSearch</h1>
<div class="sub">Queries each tile/website's <code>/api/search</code> when implemented; otherwise renders and searches its HTML pages. Every result carries the committed cost plan it was executed under. The planner also runs a SPARQL step against <code>127.0.0.1:8088</code>.</div>
<form id="f">
  <input id="q" type="search" placeholder="search every tile and website…" autofocus>
  <input id="source" type="text" placeholder="optional source filter (comma-separated mount names)">
  <button id="go" type="submit">Search</button>
</form>
<div class="meta" id="status">ready</div>
<div id="plan"></div>
<div id="errors" class="err"></div>
<div id="results"></div>
<script>
const bp = {bp:?};
const f = document.getElementById('f');
const go = document.getElementById('go');
const out = document.getElementById('results');
const planEl = document.getElementById('plan');
const statusEl = document.getElementById('status');
const errorsEl = document.getElementById('errors');
function esc(v){{return String(v ?? '').replace(/[&<>"']/g, c => ({{'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}}[c]));}}
function renderPlan(p){{
  if(!p){{planEl.innerHTML='';return;}}
  const steps = (p.steps||[]).map(s => `<tr><td>${{esc(s.id)}}</td><td>${{esc(s.kind)}}</td><td>${{esc(s.status)}}</td><td>${{esc(s.estimated_cost)}}</td><td>${{esc(s.actual_ms ?? '')}}</td></tr>`).join('');
  planEl.innerHTML = `<div class="plan">
    <div>committed plan <strong>${{esc(p.plan_id)}}</strong> · commitment <code>${{esc(p.commitment)}}</code> · cost <strong>${{esc(p.total_estimated_cost)}}</strong> · sources ${{esc(p.sources?.length ?? 0)}} · executed ${{esc(p.executed)}}</div>
    <details><summary>steps (${{p.steps?.length ?? 0}})</summary>
      <table style="width:100%;border-collapse:collapse;margin-top:6px"><thead><tr><th align="left">step</th><th align="left">kind</th><th align="left">status</th><th align="left">est</th><th align="left">ms</th></tr></thead><tbody>${{steps}}</tbody></table>
    </details>
    <div><a style="color:var(--accent)" href="${{bp}}/api/omnisearch/plan/${{encodeURIComponent(p.plan_id)}}">GET committed plan JSON</a></div>
  </div>`;
}}
f.onsubmit = async (ev) => {{
  ev.preventDefault();
  const q = document.getElementById('q').value.trim();
  if(!q) return;
  go.disabled = true;
  statusEl.textContent = 'planning and executing…';
  errorsEl.textContent = '';
  out.innerHTML = '';
  try {{
    const source = document.getElementById('source').value.trim();
    let url = bp + '/api/omnisearch?q=' + encodeURIComponent(q);
    if(source) url += '&source=' + encodeURIComponent(source);
    const res = await fetch(url);
    const data = await res.json();
    if(!res.ok || !data.ok) throw new Error(data.error || ('HTTP ' + res.status));
    statusEl.textContent = `${{data.total}} results · ${{data.sources_api}} api · ${{data.sources_html_fallback}} html fallback · ${{data.sources_total}} sources · ${{data.plan?.actual_ms ?? 0}} ms · SPARQL ${{data.sparql?.error ? 'failed' : 'ok'}}`;
    renderPlan(data.plan);
    if(data.plan?.source_errors?.length) errorsEl.textContent = data.plan.source_errors.slice(0,8).join('\\n');
    out.innerHTML = data.results.map(r => {{
      const mode = esc(r.mode || '');
      const cp = r.cost_plan || {{}};
      const href = r.url ? (r.url.startsWith('/') ? bp + r.url : r.url) : '';
      const title = href ? `<a href="${{esc(href)}}">${{esc(r.title)}}</a>` : esc(r.title);
      return `<div class="card"><h3>${{title}}</h3><p>${{esc(r.preview || '')}}</p><div class="tags"><span class="tag">${{esc(r.source)}}</span><span class="tag ${{mode}}">${{mode}}</span><span class="tag">plan ${{esc(cp.plan_id)}}</span><span class="tag">cost ${{esc(cp.estimated_cost)}}</span><span class="tag">${{esc(cp.actual_ms)}} ms</span></div></div>`;
    }}).join('');
  }} catch (e) {{
    statusEl.textContent = 'error'; errorsEl.textContent = String(e);
  }} finally {{ go.disabled = false; }}
}};
</script>
</main></body></html>"##,
        bp = serde_json::to_string(bp).unwrap_or_else(|_| "\"\"".to_string())
    )
}

/// GET /omnisearch and GET /tile/omnisearch
pub async fn page(_req: HttpRequest) -> HttpResponse {
    let base = tile_mount::base_path();
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(page_html(&base))
}
