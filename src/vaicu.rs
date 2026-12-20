//! The Vaicu desk — his posts, his tasks, and the stages that connect them.
//!
//! The request was one place to run the whole loop over a correspondent's
//! record: **search** the spool for his posts, **tag** them as his, **relate**
//! them to pastes/tasks/chats/code, run the **task enricher**, **fetch** what it
//! wrote, and **build** the digest. This module is that place.
//!
//! Division of labour, because the web tier is a data server and may not shell
//! out:
//!
//!   - search, tag, relate, fetch and build are file reads and writes here:
//!     the spool index, the task dirs from `KANT_TASKS_DIR`, and `.vaicu/`
//!     under the spool for the cache and the digest;
//!   - enrich is an HTTP call to the task enricher's own console
//!     (`VAICU_ENRICHER`, default `http://127.0.0.1:8764`), which owns the
//!     `task-enricher enrich` invocation. The console instance is started with
//!     `TASKS_DIR` pointed at the Vaicu task tree so the button can only ever
//!     touch that tree.
//!
//! The coverage answer ("are all his requests processed?") is deliberately
//! scored rather than asserted: every post is ranked against every task by the
//! rare tokens they share, and a post counts as covered only when the best task
//! wins by a margin. Scores are rendered, so a wrong pairing is visible instead
//! of hidden behind a check mark.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use actix_web::{web, HttpResponse};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::Paste;

/// The word the whole desk is about. Overridable so the same page can be
/// pointed at another correspondent without a second module.
fn query() -> String {
    env::var("VAICU_QUERY")
        .ok()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "vaicu".to_string())
}

fn spool_dir() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string())
}

fn enricher_base() -> String {
    env::var("VAICU_ENRICHER")
        .ok()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8764".to_string())
}

/// Task trees, colon separated, in the order the service declares them.
fn task_roots() -> Vec<PathBuf> {
    env::var("KANT_TASKS_DIR")
        .unwrap_or_else(|_| "/home/mdupont/.dotagents/tasks".to_string())
        .split(':')
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

fn state_dir(spool: &str) -> PathBuf {
    PathBuf::from(spool).join(".vaicu")
}

// ── Small rendering helpers ────────────────────────────────────────────────

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Control bytes in old titles must not reach the page as bytes.
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn clip(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        return flat;
    }
    let mut out: String = flat.chars().take(n).collect();
    out.push('…');
    out
}

fn human(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
    }
}

/// `20261114_144935` → `2026-11-14 14:49`.
fn stamp(id: &str) -> String {
    let digits: String = id.chars().take(15).filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 13 {
        format!(
            "{}-{}-{} {}:{}",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8],
            &digits[9..11],
            &digits[11..13]
        )
    } else {
        id.to_string()
    }
}

// ── The index ──────────────────────────────────────────────────────────────

fn index_path(spool: &str) -> PathBuf {
    PathBuf::from(spool).join("index.jsonl")
}

fn vstr(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn keywords(v: &Value) -> Vec<String> {
    v.get("keywords")
        .and_then(|k| k.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|k| k.as_str())
                .map(|k| k.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// His posts, not every paste that happens to mention the name.
///
/// The description is deliberately not consulted: a pipelight step called
/// `build-vaicu-task-tile` puts the word in the description of build pastes
/// that have nothing to do with him. Identity lives in the id/filename/title
/// (his messages arrive titled `Vaicu, [date] …`) and in the explicit tag.
fn is_his(v: &Value) -> bool {
    let q = query();
    let id = vstr(v, "id").to_lowercase();
    let title = vstr(v, "title").to_lowercase();
    let filename = vstr(v, "filename").to_lowercase();
    let kws = keywords(v);

    // The desk's own output is not his correspondence. This test comes first:
    // a record paste is titled "vaicu enrich …" and would otherwise pass the
    // title check below, and a build paste picks up `vaicu` from the pipeline
    // step names in its body.
    if kws.iter().any(|k| k.to_lowercase() == "desk") {
        return false;
    }
    for prefix in ["enrich ", "desk "] {
        if title.starts_with(&format!("{q} {prefix}")) {
            return false;
        }
    }

    if id.contains(&q) || title.contains(&q) || filename.contains(&q) {
        return true;
    }
    // A bare keyword is not identity: a paste that merely mentions the name in
    // its body gets one from auto-tagging. Only an explicit author claim (set
    // by the tag stage) makes a paste his.
    vstr(v, "author").to_lowercase() == q
}

fn load_index(spool: &str) -> Vec<Value> {
    fs::read_to_string(index_path(spool))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v.get("id").and_then(|i| i.as_str()).is_some())
        .collect()
}

/// The paste body: the recorded path first, the id-derived name second.
fn body(spool: &str, entry: &Value) -> String {
    let path = vstr(entry, "uucp_path");
    if !path.is_empty() {
        if let Some(text) = crate::handlers::read_paste_content(&path) {
            return text;
        }
    }
    let id = vstr(entry, "id");
    crate::handlers::read_paste_content(&format!("{spool}/{id}.txt")).unwrap_or_default()
}

// ── Requests ───────────────────────────────────────────────────────────────

/// Lines that read as an ask. His messages are prose reports, so this looks for
/// the imperative and the "I would like" openings rather than a list format.
fn asks(body: &str) -> Vec<String> {
    const CUES: [&str; 14] = [
        "please",
        "could you",
        "can you",
        "would like",
        "would be interested",
        "let me know",
        "i need you",
        "need you to",
        "your approval",
        "your decision",
        "your assessment",
        "confirm",
        "requesting",
        "i request",
    ];
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in body.lines() {
        let line = raw.trim().trim_start_matches(['-', '*', '•']).trim();
        if line.len() < 24 || line.len() > 400 {
            continue;
        }
        let low = line.to_lowercase();
        if !CUES.iter().any(|cue| low.contains(cue)) {
            continue;
        }
        let text = clip(line, 240);
        if seen.insert(text.to_lowercase()) {
            out.push(text);
        }
        if out.len() >= 6 {
            break;
        }
    }
    out
}

// ── Tasks ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Clone, Default)]
pub struct Task {
    pub slug: String,
    pub path: String,
    pub title: String,
    pub status: String,
    pub priority: String,
    pub requester: String,
    pub repo: String,
    pub tags: Vec<String>,
    pub enrichment: bool,
    pub enrichment_bytes: u64,
    pub enrichment_at: String,
    pub files: Vec<String>,
    pub posts: Vec<String>,
}

fn field(text: &str, name: &str) -> String {
    for line in text.lines() {
        let trimmed = line.trim_start_matches(['-', '*', ' ', '#']);
        if let Some(rest) = trimmed.strip_prefix(name) {
            let rest = rest.trim_start_matches(['*', ':', ' ']).trim();
            if !rest.is_empty() {
                return rest.trim_matches('*').trim().to_string();
            }
        }
    }
    String::new()
}

fn list_field(text: &str, name: &str) -> Vec<String> {
    field(text, name)
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn mtime_stamp(path: &Path) -> String {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            let dt: chrono::DateTime<chrono::Local> = t.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        })
        .unwrap_or_default()
}

fn scan_tasks(spool: &str, posts: &[Post]) -> Vec<Task> {
    let mut out: Vec<Task> = Vec::new();
    for root in task_roots() {
        let entries = match fs::read_dir(&root) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let system = dir.join("SYSTEM.md");
            if !system.is_file() {
                continue;
            }
            let text = fs::read_to_string(&system).unwrap_or_default();
            let requester = field(&text, "Requester").to_lowercase();
            let slug = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let q = query();
            let is_mine = requester.contains(&q) || slug.to_lowercase().contains(&q);
            if !is_mine {
                continue;
            }
            let enrichment_path = dir.join("ENRICHMENT.md");
            let enrichment = enrichment_path.is_file();
            let enrichment_bytes = fs::metadata(&enrichment_path).map(|m| m.len()).unwrap_or(0);
            let files = ["SYSTEM.md", "SKILL.md", "ENRICHMENT.md"]
                .iter()
                .filter(|f| dir.join(f).is_file())
                .map(|f| f.to_string())
                .collect();
            let first = text
                .lines()
                .find(|l| l.starts_with("# "))
                .map(|l| l.trim_start_matches("# ").to_string())
                .unwrap_or_else(|| slug.clone());
            let mut task = Task {
                slug,
                path: dir.display().to_string(),
                title: first,
                status: field(&text, "Status"),
                priority: field(&text, "Priority"),
                requester: field(&text, "Requester"),
                repo: field(&text, "Repo"),
                tags: list_field(&text, "Tags"),
                enrichment,
                enrichment_bytes,
                enrichment_at: if enrichment {
                    mtime_stamp(&enrichment_path)
                } else {
                    String::new()
                },
                // Provenance: a paste id written into the task doc.
                posts: Vec::new(),
                files,
            };
            for post in posts {
                if text.contains(&post.id) {
                    task.posts.push(post.id.clone());
                }
            }
            out.push(task);
        }
    }
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    let _ = spool;
    out
}

// ── Token scoring (the coverage answer) ────────────────────────────────────

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "have", "has", "had", "were", "was",
    "are", "will", "would", "could", "should", "there", "their", "them", "they", "then", "than",
    "when", "what", "which", "where", "while", "into", "over", "after", "before", "more", "most",
    "other", "some", "such", "only", "same", "also", "been", "being", "both", "each", "about",
    "your", "yours", "you", "our", "ours", "his", "her", "its", "not", "but", "all", "any",
    "can", "may", "must", "does", "did", "done", "under", "these", "those", "just", "very",
    "much", "many", "make", "made", "like", "want", "need", "here", "now", "one", "two",
];

fn tokens(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() > 3 && !STOPWORDS.contains(w))
        .map(|w| w.to_string())
        .collect()
}

#[derive(Serialize, Clone, Default)]
pub struct Match {
    pub slug: String,
    pub score: f64,
    pub status: String,
    pub enrichment: bool,
}

fn rank(posts: &mut [Post], tasks: &[Task], bodies: &HashMap<String, String>) {
    let task_tokens: Vec<(String, HashSet<String>)> = tasks
        .iter()
        .map(|t| {
            let path = PathBuf::from(&t.path).join("SYSTEM.md");
            let text = fs::read_to_string(&path).unwrap_or_default();
            (t.slug.clone(), tokens(&format!("{} {text}", t.title)))
        })
        .collect();
    let n = task_tokens.len();
    let mut df: HashMap<&str, usize> = HashMap::new();
    for (_, set) in &task_tokens {
        for token in set {
            *df.entry(token.as_str()).or_insert(0) += 1;
        }
    }
    // A token every task carries says nothing about which task this is.
    let ceiling = ((n as f64) / 2.0).max(1.0);
    let idf = |token: &str| -> f64 {
        let df = *df.get(token).unwrap_or(&0) as f64;
        ((n as f64 + 1.0) / (df + 1.0)).ln() + 1.0
    };

    for post in posts.iter_mut() {
        let body = bodies.get(&post.id).cloned().unwrap_or_default();
        let set = tokens(&format!("{} {} {}", post.title, post.description, body));
        let mut scored: Vec<Match> = Vec::new();
        for (slug, tt) in &task_tokens {
            let score: f64 = set
                .intersection(tt)
                .filter(|t| (*df.get(t.as_str()).unwrap_or(&0) as f64) <= ceiling)
                .map(|t| idf(t))
                .sum();
            if score > 0.0 {
                let task = tasks.iter().find(|t| &t.slug == slug);
                scored.push(Match {
                    slug: slug.clone(),
                    score: (score * 10.0).round() / 10.0,
                    status: task.map(|t| t.status.clone()).unwrap_or_default(),
                    enrichment: task.map(|t| t.enrichment).unwrap_or(false),
                });
            }
        }
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        scored.truncate(2);
        post.tasks = scored;
    }
}

// ── Posts ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Clone, Default)]
pub struct Post {
    pub id: String,
    pub title: String,
    pub description: String,
    pub timestamp: String,
    pub size: u64,
    pub author: String,
    pub keywords: Vec<String>,
    pub tagged: bool,
    pub requests: Vec<String>,
    pub tasks: Vec<Match>,
    pub body_bytes: u64,
    pub url: String,
}

/// Covered only when the winner is strong *and* clearly ahead: a tie between
/// two tasks is a question for a reader, not a completed request.
fn covered(post: &Post) -> bool {
    match (post.tasks.first(), post.tasks.get(1)) {
        (Some(best), Some(second)) => best.score >= 40.0 && best.score >= second.score * 1.4,
        (Some(best), None) => best.score >= 40.0,
        _ => false,
    }
}

fn build_desk() -> Desk {
    let spool = spool_dir();
    let q = query();
    let mut entries = load_index(&spool);
    entries.sort_by(|a, b| vstr(b, "timestamp").cmp(&vstr(a, "timestamp")));

    let mut posts: Vec<Post> = Vec::new();
    let mut bodies: HashMap<String, String> = HashMap::new();
    for entry in entries.iter().filter(|e| is_his(e)) {
        let id = vstr(entry, "id");
        let text = body(&spool, entry);
        let kws = keywords(entry);
        let tagged = kws.iter().any(|k| k.to_lowercase() == q)
            && vstr(entry, "author").to_lowercase() == q;
        let requests = asks(&text);
        posts.push(Post {
            title: {
                let t = vstr(entry, "title");
                if t.trim().is_empty() || t == "untitled" {
                    id.clone()
                } else {
                    t
                }
            },
            description: vstr(entry, "description"),
            timestamp: vstr(entry, "timestamp"),
            size: entry.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
            author: vstr(entry, "author"),
            keywords: kws,
            tagged,
            requests,
            body_bytes: text.len() as u64,
            url: format!("/paste/{id}"),
            id: id.clone(),
            tasks: Vec::new(),
        });
        bodies.insert(id, text);
    }

    let tasks = scan_tasks(&spool, &posts);
    rank(&mut posts, &tasks, &bodies);

    let covered_ids: Vec<String> = posts
        .iter()
        .filter(|p| covered(p))
        .map(|p| p.id.clone())
        .collect();
    let open: Vec<Post> = posts
        .iter()
        .filter(|p| !covered(p))
        .cloned()
        .collect();

    let enriched = tasks.iter().filter(|t| t.enrichment).count();
    let counts = Counts {
        posts: posts.len(),
        tagged: posts.iter().filter(|p| p.tagged).count(),
        requests: posts.iter().map(|p| p.requests.len()).sum(),
        tasks: tasks.len(),
        enriched,
        covered: covered_ids.len(),
        open: open.len(),
    };

    let related = read_json(&state_dir(&spool).join("relate.json"));
    Desk {
        generated: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        spool,
        enricher: enricher_base(),
        query: q,
        posts,
        tasks,
        counts,
        coverage: Coverage {
            covered: covered_ids,
            open: open
                .iter()
                .map(|p| OpenPost {
                    id: p.id.clone(),
                    title: clip(&p.title, 90),
                    best: p.tasks.first().map(|m| m.slug.clone()).unwrap_or_default(),
                    score: p.tasks.first().map(|m| m.score).unwrap_or(0.0),
                })
                .collect(),
        },
        related,
    }
}

#[derive(Serialize, Default)]
pub struct Counts {
    pub posts: usize,
    pub tagged: usize,
    pub requests: usize,
    pub tasks: usize,
    pub enriched: usize,
    pub covered: usize,
    pub open: usize,
}

#[derive(Serialize, Default)]
pub struct OpenPost {
    pub id: String,
    pub title: String,
    pub best: String,
    pub score: f64,
}

#[derive(Serialize, Default)]
pub struct Coverage {
    pub covered: Vec<String>,
    pub open: Vec<OpenPost>,
}

#[derive(Serialize)]
pub struct Desk {
    pub generated: String,
    pub spool: String,
    pub enricher: String,
    pub query: String,
    pub counts: Counts,
    pub posts: Vec<Post>,
    pub tasks: Vec<Task>,
    pub coverage: Coverage,
    pub related: Value,
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)
}

// ── Stage: tag ─────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
pub struct TagBody {
    #[serde(default)]
    pub dry_run: bool,
}

/// Apply `author=<query>` and the `<query>` keyword to every post of his.
///
/// The rewrite is a value-preserving line edit: unknown fields on a row survive
/// because the row is parsed as JSON and only two keys change. The file is
/// replaced by rename, so a reader never sees a half-written index, and the
/// first run keeps a copy at `.vaicu/index.before-tag.jsonl`.
pub fn tag_posts(spool: &str, dry: bool) -> Result<Value, String> {
    let q = query();
    let path = index_path(spool);
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut tagged = 0usize;
    let mut already = 0usize;
    let mut out = String::with_capacity(text.len() + 4096);

    for line in text.lines() {
        let mut value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                out.push_str(line);
                out.push('\n');
                continue;
            }
        };
        if is_his(&value) {
            let mut kws = keywords(&value);
            let author = vstr(&value, "author");
            let has_kw = kws.iter().any(|k| k.to_lowercase() == q);
            let author_ok = author.to_lowercase() == q;
            if has_kw && author_ok {
                already += 1;
            } else {
                if !has_kw {
                    kws.push(q.clone());
                }
                // An existing different author is left alone: the post may
                // have been posted by someone else on his behalf.
                let claim_author = author.is_empty() || author_ok;
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("keywords".into(), json!(kws));
                    if claim_author {
                        obj.insert("author".into(), json!(q));
                    }
                }
                tagged += 1;
            }
        }
        out.push_str(&serde_json::to_string(&value).map_err(|e| e.to_string())?);
        out.push('\n');
    }

    if !dry {
        let state = state_dir(spool);
        fs::create_dir_all(&state).map_err(|e| format!("mkdir {}: {e}", state.display()))?;
        let backup = state.join("index.before-tag.jsonl");
        if !backup.exists() {
            fs::copy(&path, &backup).map_err(|e| format!("backup: {e}"))?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        fs::write(&tmp, out.as_bytes()).map_err(|e| format!("write tmp: {e}"))?;
        fs::rename(&tmp, &path).map_err(|e| format!("rename: {e}"))?;
        info!("vaicu: tagged {tagged} posts as {q} ({already} already tagged)");
    }

    Ok(json!({
        "query": q,
        "tagged": tagged,
        "already": already,
        "dry_run": dry,
        "index": path.display().to_string(),
    }))
}

// ── Stage: relate ──────────────────────────────────────────────────────────

/// Similar posts within his own record, plus the cross-reference graph over
/// tasks, repos, PRs, commits, CIDs and chats.
pub fn relate(spool: &str) -> Result<Value, String> {
    let q = query();
    let entries = load_index(spool);
    let his: Vec<&Value> = entries.iter().filter(|e| is_his(e)).collect();

    let mut sets: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    let mut titles: BTreeMap<String, String> = BTreeMap::new();
    for entry in &his {
        let id = vstr(entry, "id");
        let text = body(spool, entry);
        titles.insert(id.clone(), vstr(entry, "title"));
        sets.insert(
            id,
            tokens(&format!("{} {} {}", vstr(entry, "title"), vstr(entry, "description"), text)),
        );
    }

    let mut similar = serde_json::Map::new();
    for (id, set) in &sets {
        let mut scored: Vec<(f64, String)> = Vec::new();
        for (other, other_set) in &sets {
            if other == id {
                continue;
            }
            let shared = set.intersection(other_set).count() as f64;
            let union = set.union(other_set).count() as f64;
            if union > 0.0 {
                let j = shared / union;
                if j >= 0.05 {
                    scored.push(((j * 1000.0).round() / 1000.0, other.clone()));
                }
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.truncate(3);
        similar.insert(
            id.clone(),
            json!(scored
                .into_iter()
                .map(|(score, other)| json!({
                    "id": other,
                    "title": titles.get(&other).cloned().unwrap_or_default(),
                    "score": score,
                }))
                .collect::<Vec<_>>()),
        );
    }

    // The graph is the existing cross reference, filtered to his name.
    let graph = crate::xref::build(spool, &q, "", 200);
    let xref = json!({
        "counts": graph.counts,
        "tasks": graph.tasks.iter().map(|row| json!({
            "slug": row.slug,
            "status": row.status,
            "priority": row.priority,
            "posts": row.post_count,
            "prs": row.prs.len(),
            "commits": row.commits.len(),
            "cids": row.cids.len(),
            "chats": row.chats.len(),
            "repos": row.repos,
            "next": row.next,
        })).collect::<Vec<_>>(),
        "orphans": graph.orphans.len(),
    });

    let value = json!({
        "generated": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "query": q,
        "posts": his.len(),
        "similar": similar,
        "xref": xref,
    });
    let path = state_dir(spool).join("relate.json");
    write_json(&path, &value).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(value)
}

// ── Stage: enrich (HTTP to the enricher console) ────────────────────────────

#[derive(Deserialize, Default)]
pub struct EnrichBody {
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// Post the run's output as a paste, so the record is in the spool.
    #[serde(default = "default_true")]
    pub record: bool,
    /// How many tasks an "all" run may hand to the enricher. Its own cap is
    /// three per invocation, but that cap always admits the same first three
    /// alphabetically, so the desk chooses the *next unenriched* tasks itself.
    #[serde(default)]
    pub limit: Option<usize>,
}

fn default_true() -> bool {
    true
}

async fn call_enricher(base: &str, payload: Value) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .post(format!("{base}/api/enrich"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("enricher unreachable at {base}: {e}"))?;
    let status = res.status();
    let body: Value = res
        .json()
        .await
        .map_err(|e| format!("enricher answered {status} with unreadable body: {e}"))?;
    if !status.is_success() {
        return Err(format!("enricher answered {status}: {body}"));
    }
    Ok(body)
}

/// Post a text as a paste and return its id (looked up by the unique title).
async fn record(spool: &str, title: &str, content: &str) -> Option<String> {
    let paste = Paste {
        content: Some(content.to_string()),
        cid: None,
        title: Some(title.to_string()),
        description: Some(clip(content, 160)),
        keywords: Some(vec![query(), "desk".to_string()]),
        reply_to: None,
    };
    if let Err(e) = crate::handlers::create_paste_in(paste, spool).await {
        warn!("vaicu: could not record {title}: {e}");
        return None;
    }
    load_index(spool)
        .iter()
        .find(|v| vstr(v, "title") == title)
        .map(|v| vstr(v, "id"))
}

// ── Stage: fetch ───────────────────────────────────────────────────────────

// ── Stage: build ───────────────────────────────────────────────────────────

fn digest(desk: &Desk) -> String {
    let c = &desk.counts;
    let mut out = String::new();
    out.push_str(&format!(
        "# {} desk — coverage\n\nGenerated {} · query `{}` · spool `{}`\n\n",
        desk.query.to_uppercase(),
        desk.generated,
        desk.query,
        desk.spool
    ));
    out.push_str(&format!(
        "| measure | count |\n|---|---|\n| posts | {} |\n| tagged | {} |\n| asks found | {} |\n| tasks | {} |\n| tasks enriched | {} |\n| posts covered by a task | {} |\n| posts still open | {} |\n\n",
        c.posts, c.tagged, c.requests, c.tasks, c.enriched, c.covered, c.open
    ));

    out.push_str("## Open posts\n\n");
    for open in &desk.coverage.open {
        out.push_str(&format!(
            "- `{}` {} — best candidate `{}` ({:.1})\n",
            open.id,
            open.title,
            if open.best.is_empty() {
                "none"
            } else {
                open.best.as_str()
            },
            open.score
        ));
    }

    out.push_str("\n## Tasks\n\n| task | status | enriched | posts named |\n|---|---|---|---|\n");
    for task in &desk.tasks {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            task.slug,
            clip(&task.status, 60),
            if task.enrichment {
                format!("{} ({})", human(task.enrichment_bytes), task.enrichment_at)
            } else {
                "—".to_string()
            },
            task.posts.len()
        ));
    }

    out.push_str("\n## Posts\n\n");
    for post in &desk.posts {
        out.push_str(&format!(
            "- `{}` {} — asks {} · task {} ({:.1})\n",
            post.id,
            clip(&post.title, 90),
            post.requests.len(),
            post.tasks
                .first()
                .map(|m| m.slug.clone())
                .unwrap_or_else(|| "none".to_string()),
            post.tasks.first().map(|m| m.score).unwrap_or(0.0)
        ));
    }
    out
}

// ── Handlers ───────────────────────────────────────────────────────────────

/// The mutating stages change the spool index and spend the enricher's budget,
/// so they take the same identity `/paste` does: a session cookie or a bearer
/// token. Reading the desk stays public.
fn gate(
    req: &actix_web::HttpRequest,
    sessions: &crate::accounts::Sessions,
) -> Result<String, HttpResponse> {
    crate::handlers::current_agent(req, sessions).ok_or_else(|| {
        let base = env::var("BASE_PATH").unwrap_or_default();
        HttpResponse::Unauthorized().json(json!({
            "error": "login required for the desk's write stages",
            "login": format!("{base}/login"),
        }))
    })
}

pub async fn page() -> HttpResponse {
    let base = env::var("BASE_PATH").unwrap_or_default();
    match web::block(build_desk).await {
        Ok(desk) => HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .insert_header(("cache-control", "no-store"))
            .body(render(&base, &desk)),
        Err(error) => {
            warn!("vaicu desk failed: {error}");
            HttpResponse::InternalServerError()
                .content_type("text/plain; charset=utf-8")
                .body(format!("vaicu desk failed: {error}\n"))
        }
    }
}

pub async fn api() -> HttpResponse {
    match web::block(build_desk).await {
        Ok(desk) => HttpResponse::Ok().json(desk),
        Err(error) => HttpResponse::InternalServerError().json(json!({ "error": error.to_string() })),
    }
}

pub async fn tag(
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<TagBody>,
) -> HttpResponse {
    if let Err(deny) = gate(&req, sessions.get_ref()) {
        return deny;
    }
    let spool = spool_dir();
    let dry = body.dry_run;
    match web::block(move || tag_posts(&spool, dry)).await {
        Ok(Ok(value)) => HttpResponse::Ok().json(value),
        Ok(Err(error)) => HttpResponse::InternalServerError().json(json!({ "error": error })),
        Err(error) => HttpResponse::InternalServerError().json(json!({ "error": error.to_string() })),
    }
}

pub async fn relate_handler(
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> HttpResponse {
    if let Err(deny) = gate(&req, sessions.get_ref()) {
        return deny;
    }
    let spool = spool_dir();
    match web::block(move || relate(&spool)).await {
        Ok(Ok(value)) => HttpResponse::Ok().json(value),
        Ok(Err(error)) => HttpResponse::InternalServerError().json(json!({ "error": error })),
        Err(error) => HttpResponse::InternalServerError().json(json!({ "error": error.to_string() })),
    }
}

pub async fn enrich(
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<EnrichBody>,
) -> HttpResponse {
    if let Err(deny) = gate(&req, sessions.get_ref()) {
        return deny;
    }
    let base = enricher_base();
    let dry = body.dry_run;
    // The console forwards `--dir` verbatim, and a bare task name is relative
    // to *its* working directory. Resolve the slug here instead, against the
    // task dirs this desk scanned, so the button can only name a task that
    // exists and the enricher always gets an absolute path.
    let requested = body
        .dir
        .clone()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    let limit = body.limit.unwrap_or(3).clamp(1, 14);
    let targets: Vec<(String, String)> = web::block(move || {
        let spool = spool_dir();
        let tasks = scan_tasks(&spool, &[]);
        match requested {
            Some(name) => tasks
                .into_iter()
                .find(|t| t.slug == name || t.path == name)
                .map(|t| vec![(t.slug, t.path)])
                .unwrap_or_default(),
            // `all` means "the next ones still missing ENRICHMENT.md", not the
            // same three the enricher's per-run cap keeps picking.
            None => tasks
                .into_iter()
                .filter(|t| !t.enrichment)
                .take(limit)
                .map(|t| (t.slug, t.path))
                .collect(),
        }
    })
    .await
    .unwrap_or_default();

    if targets.is_empty() {
        if dry {
            // A dry run with nothing pending still answers what the tree holds.
            let payload = json!({ "dir": Value::Null, "dry_run": true });
            return match call_enricher(&base, payload).await {
                Ok(v) => HttpResponse::Ok().json(json!({ "result": v, "paste": Value::Null })),
                Err(error) => HttpResponse::BadGateway().json(json!({ "error": error })),
            };
        }
        return HttpResponse::Ok().json(json!({
            "result": json!({"ok": true, "stdout": "nothing pending — every task already has ENRICHMENT.md", "stderr": ""}),
            "paste": Value::Null,
        }));
    }

    let mut out = String::new();
    let mut err = String::new();
    let mut ok = true;
    let mut done: Vec<String> = Vec::new();
    for (slug, path) in &targets {
        let payload = json!({ "dir": path, "dry_run": dry });
        match call_enricher(&base, payload).await {
            Ok(v) => {
                out.push_str(&format!("### {slug}\n"));
                out.push_str(v.get("stdout").and_then(|s| s.as_str()).unwrap_or(""));
                out.push('\n');
                let e = v.get("stderr").and_then(|s| s.as_str()).unwrap_or("");
                if !e.trim().is_empty() {
                    err.push_str(&format!("### {slug}\n{e}\n"));
                }
                if v.get("ok").and_then(|b| b.as_bool()) == Some(false) {
                    ok = false;
                } else {
                    done.push(slug.clone());
                }
            }
            Err(error) => {
                ok = false;
                err.push_str(&format!("### {slug}\n{error}\n"));
                // The daily cap is final for this run: stop rather than spend
                // the rest of the loop on the same refusal.
                if error.contains("cap reached") {
                    break;
                }
            }
        }
    }
    let label = if targets.len() == 1 {
        Some(targets[0].0.clone())
    } else {
        None
    };
    let result = json!({
        "ok": ok,
        "invoked": format!("task-enricher enrich ×{}", targets.len()),
        "stdout": out,
        "stderr": err,
        "enriched": done,
    });

    let mut paste = Value::Null;
    if body.record && !dry {
        let spool = spool_dir();
        let title = format!(
            "{} enrich{} {}",
            query(),
            label.as_deref().map(|d| format!(" {d}")).unwrap_or_default(),
            chrono::Local::now().format("%Y%m%d_%H%M%S")
        );
        let content = format!(
            "# {} enrich\n\ninvoked: {}\n\n--- stdout ---\n{}\n\n--- stderr ---\n{}\n",
            query(),
            result.get("invoked").and_then(|v| v.as_str()).unwrap_or(""),
            result.get("stdout").and_then(|v| v.as_str()).unwrap_or(""),
            result.get("stderr").and_then(|v| v.as_str()).unwrap_or(""),
        );
        if let Some(id) = record(&spool, &title, &content).await {
            paste = json!(id);
        }
    }

    HttpResponse::Ok().json(json!({ "result": result, "paste": paste }))
}

#[derive(Deserialize, Default)]
pub struct RecordBody {
    #[serde(default = "default_true")]
    pub record: bool,
}

pub async fn fetch_handler(
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<RecordBody>,
) -> HttpResponse {
    if let Err(deny) = gate(&req, sessions.get_ref()) {
        return deny;
    }
    let spool = spool_dir();
    let record_it = body.record;
    match web::block(move || {
        // The paste write is async; block only the file work and return the
        // markdown, then record it on the runtime thread.
        let desk = build_desk();
        let mut markdown = String::new();
        let mut dossier = serde_json::Map::new();
        markdown.push_str(&format!(
            "# {} desk — task files\n\nGenerated {}. Source: `{}`.\n\n",
            desk.query.to_uppercase(),
            desk.generated,
            desk.spool
        ));
        for task in &desk.tasks {
            let mut files = serde_json::Map::new();
            for name in ["SYSTEM.md", "SKILL.md", "ENRICHMENT.md"] {
                let path = Path::new(&task.path).join(name);
                if let Ok(text) = fs::read_to_string(&path) {
                    markdown.push_str(&format!("## {}\n\n### {name}\n\n{text}\n\n", task.slug));
                    files.insert(name.to_string(), json!({ "bytes": text.len(), "text": text }));
                }
            }
            dossier.insert(task.slug.clone(), Value::Object(files));
        }
        (desk, markdown, dossier)
    })
    .await
    {
        Ok((desk, markdown, dossier)) => {
            let path = state_dir(&desk.spool).join("dossier.json");
            if let Err(e) = write_json(&path, &Value::Object(dossier)) {
                return HttpResponse::InternalServerError().json(json!({ "error": e.to_string() }));
            }
            let mut paste = Value::Null;
            if record_it {
                let title = format!(
                    "{} desk dossier {}",
                    desk.query,
                    chrono::Local::now().format("%Y%m%d_%H%M%S")
                );
                if let Some(id) = record(&desk.spool, &title, &markdown).await {
                    paste = json!(id);
                }
            }
            HttpResponse::Ok().json(json!({
                "tasks": desk.tasks.len(),
                "with_enrichment": desk.tasks.iter().filter(|t| t.enrichment).count(),
                "dossier": path.display().to_string(),
                "bytes": markdown.len(),
                "paste": paste,
            }))
        }
        Err(error) => HttpResponse::InternalServerError().json(json!({ "error": error.to_string() })),
    }
}

pub async fn build(
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<RecordBody>,
) -> HttpResponse {
    if let Err(deny) = gate(&req, sessions.get_ref()) {
        return deny;
    }
    let spool = spool_dir();
    let record_it = body.record;
    match web::block(move || {
        let desk = build_desk();
        let text = digest(&desk);
        (desk, text)
    })
    .await
    {
        Ok((desk, text)) => {
            let state = state_dir(&desk.spool);
            let path = state.join("digest.md");
            if let Err(e) = fs::create_dir_all(&state).and_then(|_| fs::write(&path, &text)) {
                return HttpResponse::InternalServerError().json(json!({ "error": e.to_string() }));
            }
            let mut paste = Value::Null;
            if record_it {
                let title = format!(
                    "{} desk coverage {}",
                    desk.query,
                    chrono::Local::now().format("%Y%m%d_%H%M%S")
                );
                if let Some(id) = record(&desk.spool, &title, &text).await {
                    paste = json!(id);
                }
            }
            HttpResponse::Ok().json(json!({
                "bytes": text.len(),
                "digest": path.display().to_string(),
                "paste": paste,
                "counts": desk.counts,
            }))
        }
        Err(error) => HttpResponse::InternalServerError().json(json!({ "error": error.to_string() })),
    }
}

// ── The page ───────────────────────────────────────────────────────────────

const CSS: &str = r#"
:root{--bg:#0b0d10;--panel:#13161c;--border:#222732;--text:#e6e9ef;--muted:#9aa3b2;--accent:#6fcf97;--warn:#f2c94c;--bad:#eb5757;--link:#6fb3cf}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--text);font:13px/1.55 ui-monospace,"SF Mono",Menlo,Consolas,monospace}
.wrap{max-width:1180px;margin:0 auto;padding:20px 22px 60px}
header{display:flex;flex-wrap:wrap;align-items:baseline;gap:12px;margin-bottom:14px}
h1{font-size:16px;margin:0;letter-spacing:.05em;text-transform:uppercase}
.sub{color:var(--muted);font-size:12px}
a{color:var(--link);text-decoration:none}a:hover{text-decoration:underline}
.chips{display:flex;flex-wrap:wrap;gap:8px;margin:10px 0 18px}
.chip{background:var(--panel);border:1px solid var(--border);border-radius:999px;padding:4px 10px;font-size:12px}
.chip b{color:var(--accent)}
.chip.warn b{color:var(--warn)}
.stage{display:grid;grid-template-columns:repeat(6,minmax(0,1fr));gap:10px;margin-bottom:16px}
@media (max-width:900px){.stage{grid-template-columns:repeat(2,minmax(0,1fr))}}
.stage .s{background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:10px}
.stage .s h2{font-size:11px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);margin:0 0 6px}
.stage .s .v{font-size:12px;color:var(--text);min-height:32px}
.stage .s .v.ok{color:var(--accent)}.stage .s .v.bad{color:var(--warn)}
button{background:#1b2029;color:var(--text);border:1px solid var(--border);border-radius:6px;padding:5px 9px;font:inherit;font-size:12px;cursor:pointer}
button:hover{border-color:var(--accent)}
button.primary{border-color:var(--accent);color:var(--accent)}
.card{background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:12px;margin-bottom:14px}
.card h2{font-size:11px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);margin:0 0 10px}
table{width:100%;border-collapse:collapse;font-size:12px}
th,td{text-align:left;padding:5px 7px;border-bottom:1px solid var(--border);vertical-align:top}
th{color:var(--muted);font-weight:normal}
td.n,th.n{text-align:right}
.tag{color:var(--muted);font-size:11px}
.tag.on{color:var(--accent)}
.score{color:var(--muted)}
.score.hi{color:var(--accent)}
.score.lo{color:var(--warn)}
#log{white-space:pre-wrap;background:#0d1014;border:1px solid var(--border);border-radius:6px;padding:10px;min-height:18px;color:var(--muted);max-height:280px;overflow:auto}
details{margin:4px 0}summary{cursor:pointer;color:var(--muted)}
code{color:#9ee6b8}
"#;

const JS: &str = r#"
const base = window.location.pathname.startsWith("/pastebin") ? "/pastebin" : "";
async function post(path, payload){
  const log = document.getElementById("log");
  log.textContent = path + " …";
  try{
    const res = await fetch(base + path, {method:"POST", headers:{"content-type":"application/json"}, body:JSON.stringify(payload||{})});
    const text = await res.text();
    log.textContent = path + " → " + res.status + "\n" + text;
    if(res.ok){ setTimeout(()=>location.reload(), 900); }
  }catch(e){ log.textContent = path + " failed: " + e.message; }
}
document.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-post]");
  if(!b) return;
  const payload = b.dataset.body ? JSON.parse(b.dataset.body) : {};
  post(b.dataset.post, payload);
});
"#;

fn bar(score: f64) -> String {
    let class = if score >= 40.0 {
        "score hi"
    } else if score > 0.0 {
        "score lo"
    } else {
        "score"
    };
    format!("<span class=\"{class}\">{score:.1}</span>")
}

fn render(base: &str, desk: &Desk) -> String {
    let c = &desk.counts;
    let mut rows = String::new();
    for post in &desk.posts {
        let tags = if post.keywords.is_empty() {
            "<span class=\"tag\">—</span>".to_string()
        } else {
            post.keywords
                .iter()
                .map(|k| {
                    let on = if k.to_lowercase() == desk.query { " on" } else { "" };
                    format!("<span class=\"tag{on}\">#{}</span>", esc(k))
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let best = match post.tasks.first() {
            Some(m) => format!(
                "{} {}",
                esc(&m.slug),
                bar(m.score)
            ),
            None => "<span class=\"score\">—</span>".to_string(),
        };
        let cov = if covered(post) {
            "<span class=\"tag on\">covered</span>"
        } else {
            "<span class=\"tag\">open</span>"
        };
        rows.push_str(&format!(
            "<tr><td>{stamp}</td><td><a href=\"{base}{url}\">{title}</a><div class=\"tag\">{desc}</div></td><td>{best}</td><td>{cov}</td><td class=\"n\">{asks}</td><td>{tags}</td></tr>",
            stamp = esc(&stamp(&post.id)),
            base = base,
            url = esc(&post.url),
            title = esc(&clip(&post.title, 96)),
            desc = esc(&clip(&post.description, 110)),
            best = best,
            cov = cov,
            asks = post.requests.len(),
            tags = tags,
        ));
    }

    let mut task_rows = String::new();
    for task in &desk.tasks {
        let enrich = if task.enrichment {
            format!(
                "<span class=\"tag on\">{} · {}</span>",
                human(task.enrichment_bytes),
                esc(&task.enrichment_at)
            )
        } else {
            "<span class=\"tag\">—</span>".to_string()
        };
        task_rows.push_str(&format!(
            "<tr><td><code>{slug}</code><div class=\"tag\">{title}</div></td><td>{status}</td><td>{enrich}</td><td class=\"n\">{posts}</td><td><button data-post=\"/api/vaicu/enrich\" data-body='{{\"dir\":\"{slug}\",\"dry_run\":false}}'>enrich</button></td></tr>",
            slug = esc(&task.slug),
            title = esc(&clip(&task.title, 90)),
            status = esc(&clip(&task.status, 70)),
            enrich = enrich,
            posts = task.posts.len(),
        ));
    }

    let mut asks_html = String::new();
    for post in &desk.posts {
        if post.requests.is_empty() {
            continue;
        }
        let items: String = post
            .requests
            .iter()
            .map(|r| format!("<li>{}</li>", esc(r)))
            .collect();
        asks_html.push_str(&format!(
            "<details><summary><a href=\"{base}{url}\">{title}</a> — {} ask(s)</summary><ul>{items}</ul></details>",
            post.requests.len(),
            base = base,
            url = esc(&post.url),
            title = esc(&clip(&post.title, 90)),
            items = items
        ));
    }
    if asks_html.is_empty() {
        asks_html.push_str("<div class=\"tag\">No ask-shaped lines found in his posts.</div>");
    }

    let related = if desk.related.is_null() {
        "<div class=\"tag\">Not computed yet — press Relate.</div>".to_string()
    } else {
        let posts = desk
            .related
            .get("posts")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let xref = desk.related.get("xref").cloned().unwrap_or(Value::Null);
        let xc = xref.get("counts").cloned().unwrap_or(Value::Null);
        let num = |k: &str| xc.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        format!(
            "<div>similar computed for <b>{posts}</b> posts · graph: <b>{tasks}</b> tasks, <b>{prs}</b> PRs, <b>{commits}</b> commits, <b>{cids}</b> CIDs, <b>{chats}</b> chats, <b>{orphans}</b> unclaimed corpus-wide · <a href=\"{base}/xref?q={q}\">open the graph</a></div>",
            posts = posts,
            tasks = num("tasks"),
            prs = num("prs"),
            commits = num("commits"),
            cids = num("cids"),
            chats = num("chats"),
            orphans = xref.get("orphans").and_then(|v| v.as_u64()).unwrap_or(0),
            base = base,
            q = urlencoding::encode(&desk.query),
        )
    };

    let mut open_list = String::new();
    for open in &desk.coverage.open {
        open_list.push_str(&format!(
            "<li><a href=\"{base}/paste/{id}\">{title}</a> — best <code>{best}</code> {score}</li>",
            base = base,
            id = esc(&open.id),
            title = esc(&open.title),
            best = if open.best.is_empty() {
                "none".to_string()
            } else {
                esc(&open.best)
            },
            score = bar(open.score),
        ));
    }
    if open_list.is_empty() {
        open_list.push_str("<li><span class=\"tag on\">Every post has a confident task.</span></li>");
    }

    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{Q} desk — posts, tasks, coverage</title><style>{css}</style></head><body><div class="wrap">
<header>
  <h1>{Q} desk</h1>
  <span class="sub">search · tag · relate · enrich · fetch · build</span>
  <span class="sub">generated {generated} · spool <code>{spool}</code> · enricher <code>{enricher}</code></span>
</header>

<div class="chips">
  <span class="chip">posts <b>{posts}</b></span>
  <span class="chip">tagged <b>{tagged}</b></span>
  <span class="chip">asks <b>{requests}</b></span>
  <span class="chip">tasks <b>{tasks}</b></span>
  <span class="chip">enriched <b>{enriched}</b></span>
  <span class="chip{cover_cls}">covered <b>{covered}</b></span>
  <span class="chip{warn_cls}">open <b>{open}</b></span>
  <a class="chip" href="{base}/browse?q={q_enc}&amp;per=50">browse</a>
  <a class="chip" href="{base}/xref?q={q_enc}">xref</a>
  <a class="chip" href="{base}/tasks?q={q_enc}">tasks</a>
  <a class="chip" href="{base}/api/vaicu">json</a>
</div>

<div class="stage">
  <div class="s"><h2>1 search</h2><div class="v ok">{posts} posts</div><span class="tag">from the live index</span></div>
  <div class="s"><h2>2 tag</h2><div class="v{tag_cls}">{tagged}/{posts} tagged</div><button class="primary" data-post="/api/vaicu/tag" data-body='{{"dry_run":false}}'>tag as {Q}</button></div>
  <div class="s"><h2>3 relate</h2><div class="v{rel_cls}">{rel_state}</div><button data-post="/api/vaicu/relate">relate</button></div>
  <div class="s"><h2>4 enrich</h2><div class="v{enr_cls}">{enriched}/{tasks} enriched</div><button data-post="/api/vaicu/enrich" data-body='{{"dry_run":false,"limit":3}}'>next 3</button> <button data-post="/api/vaicu/enrich" data-body='{{"dry_run":true}}'>dry</button></div>
  <div class="s"><h2>5 fetch</h2><div class="v">dossier of task files</div><button data-post="/api/vaicu/fetch" data-body='{{"record":true}}'>fetch</button></div>
  <div class="s"><h2>6 build</h2><div class="v">coverage digest</div><button data-post="/api/vaicu/build" data-body='{{"record":true}}'>build</button></div>
</div>

<div class="card"><h2>run log</h2><div id="log">Buttons post to the API above and reload the desk when a stage succeeds.</div></div>

<div class="card"><h2>coverage — posts still open</h2>
<p class="tag">A post counts as covered only when one task wins by 40 points of rare-token overlap and 1.4× the runner-up. The score is shown for every row, so a weak match stays visibly weak.</p>
<ul>{open_list}</ul></div>

<div class="card"><h2>tasks</h2><table>
<thead><tr><th>task</th><th>status</th><th>ENRICHMENT.md</th><th class="n">posts named</th><th></th></tr></thead>
<tbody>{task_rows}</tbody></table></div>

<div class="card"><h2>his posts — {posts}</h2><table>
<thead><tr><th>when</th><th>title</th><th>best task</th><th>state</th><th class="n">asks</th><th>tags</th></tr></thead>
<tbody>{rows}</tbody></table></div>

<div class="card"><h2>asks found</h2>{asks_html}</div>

<div class="card"><h2>related</h2>{related}</div>

<script>{js}</script></div></body></html>"#,
        Q = esc(&desk.query.to_uppercase()),
        css = CSS,
        js = JS,
        generated = esc(&desk.generated),
        spool = esc(&desk.spool),
        enricher = esc(&desk.enricher),
        posts = c.posts,
        tagged = c.tagged,
        requests = c.requests,
        tasks = c.tasks,
        enriched = c.enriched,
        covered = c.covered,
        open = c.open,
        base = base,
        q_enc = urlencoding::encode(&desk.query),
        cover_cls = if c.covered > 0 { "" } else { " warn" },
        warn_cls = if c.open > 0 { " warn" } else { "" },
        tag_cls = if c.tagged == c.posts && c.posts > 0 { " ok" } else { " bad" },
        rel_cls = if desk.related.is_null() { " bad" } else { " ok" },
        rel_state = if desk.related.is_null() { "not computed".to_string() } else { "computed".to_string() },
        enr_cls = if c.enriched == c.tasks && c.tasks > 0 { " ok" } else { " bad" },
        task_rows = task_rows,
        rows = rows,
        asks_html = asks_html,
        related = related,
        open_list = open_list,
    )
}
