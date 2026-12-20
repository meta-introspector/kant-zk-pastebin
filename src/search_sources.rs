//! The sources beside the spool: documents, chat logs and git files.
//!
//! Every answer is bounded by a budget from [`crate::search_config`]. A query
//! that runs out of budget reports `truncated` rather than reading until the
//! page times out, and the bound is one the GUI can raise.

use crate::search_config::Budgets;
use crate::search_core::{best_excerpt, search_terms, terms_match, Mode, Scope, SearchResult};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

/// Extensions whose content is worth reading for a query.
pub const TEXT_EXTS: &[&str] = &[
    "md", "txt", "org", "rst", "sh", "py", "rs", "js", "jsx", "ts", "tsx", "go", "java", "c", "h",
    "cpp", "hpp", "cc", "nix", "toml", "yaml", "yml", "json", "jsonl", "html", "css", "xml", "rb",
    "lean", "zig", "nim", "edn", "lisp", "el", "sql", "csv", "log", "ini", "cfg", "conf", "mk",
    "makefile", "dockerfile", "gitignore", "lock", "service", "patch", "diff",
];

/// Directories no search descends into: build output and vendored trees would
/// answer every query and drown the answer that matters.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".direnv",
    "dist",
    ".cache",
    "build",
    ".tox",
    ".stack-work",
    "elm-stuff",
    "result",
    ".next",
    ".svn",
    ".hg",
];

/// Bytes one file may contribute: a chat capture or a generated file is read
/// to this much and no further.
const PER_FILE: usize = 512 * 1024;
/// Characters either side of the hit in an excerpt.
const EXCERPT: usize = 160;
/// How long a listed file list is trusted before it is walked again.
const LIST_TTL: Duration = Duration::from_secs(300);

fn skip_entry(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0
        && entry.file_type().is_dir()
        && SKIP_DIRS.contains(&entry.file_name().to_str().unwrap_or(""))
}

fn is_text(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => TEXT_EXTS.contains(&ext.to_ascii_lowercase().as_str()),
        None => matches!(
            path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),
            "makefile" | "dockerfile" | "gitignore" | "license" | "readme"
        ),
    }
}

fn mtime_of(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn timestamp_of(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y%m%d_%H%M%S")
        .to_string()
}

/// Read at most `max` bytes of a file — the head of a small file, and the
/// **tail** of a large one, because a log is appended to and its newest lines
/// are what a reader is looking for.
fn read_window(path: &Path, max: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len() as usize;
    let (start, take) = if len <= max {
        (0, len)
    } else {
        (len - max, max)
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start as u64)).ok()?;
    }
    let mut buffer = vec![0u8; take];
    let read = file.read(&mut buffer).ok()?;
    buffer.truncate(read);
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// The text a chat file is searched as.
///
/// A `log.jsonl` or a `chat-messages.json` is a tree of message objects, so
/// the strings are pulled out of it and the JSON punctuation between them does
/// not sit inside a phrase match. A file that is not parseable — a capture cut
/// mid-line, a plain text log — is searched as it stands.
fn chat_text(path: &Path, max: usize) -> Option<String> {
    let raw = read_window(path, max)?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext != "json" && ext != "jsonl" {
        return Some(raw);
    }
    let mut out = String::new();
    if ext == "jsonl" {
        for line in raw.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                strings_of(&value, &mut out);
            }
        }
    } else if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        strings_of(&value, &mut out);
    }
    if out.trim().is_empty() {
        return Some(raw);
    }
    Some(out)
}

fn strings_of(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| strings_of(item, out)),
        Value::Object(fields) => fields.values().for_each(|field| strings_of(field, out)),
        _ => {}
    }
}

/// One root's worth of a search, and whether a budget stopped it early.
pub struct Answer {
    pub results: Vec<SearchResult>,
    pub truncated: bool,
}

/// GET /api/search's document half: files under the configured roots, by name
/// first and then by content, bounded by the doc budgets.
///
/// `scope` means here what it means for a paste: `Metadata` reads names only,
/// `Content` reads file bodies only, `All` reads both.
pub fn docs(
    roots: &[String],
    query: &str,
    mode: Mode,
    scope: Scope,
    limit: usize,
    budgets: &Budgets,
) -> Answer {
    let terms = search_terms(query);
    if terms.is_empty() || roots.is_empty() {
        return Answer { results: Vec::new(), truncated: false };
    }
    let mut results = Vec::new();
    let mut files_seen = 0usize;
    let mut bytes_read = 0usize;
    let mut truncated = false;

    'roots: for root in roots {
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|entry| !skip_entry(entry))
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            files_seen += 1;
            if files_seen > budgets.doc_max_files {
                truncated = true;
                break 'roots;
            }
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
            let name_hit =
                scope != Scope::Content && terms.iter().any(|term| name.contains(term));

            let mut excerpt = String::new();
            let mut hit = name_hit;
            if !hit
                && scope != Scope::Metadata
                && is_text(path)
                && bytes_read < budgets.doc_max_bytes
            {
                if let Some(content) = read_window(path, 256 * 1024) {
                    bytes_read += content.len();
                    if terms_match(&content.to_ascii_lowercase(), &terms, mode) {
                        hit = true;
                        excerpt = best_excerpt(&content, &terms, EXCERPT);
                    }
                }
            }
            if bytes_read >= budgets.doc_max_bytes {
                truncated = true;
            }
            if !hit {
                continue;
            }

            let size = entry.metadata().map(|m| m.len() as usize).unwrap_or(0);
            let shown = path
                .strip_prefix(root)
                .map(|rel| rel.display().to_string())
                .unwrap_or_else(|_| name.clone());
            results.push(SearchResult {
                id: format!("doc:{}", path.display()),
                title: shown,
                description: Some(format!("document in {root}")),
                keywords: Vec::new(),
                match_type: "doc".to_string(),
                excerpt,
                url: format!(
                    "/api/search-doc?path={}",
                    urlencoding::encode(&path.display().to_string())
                ),
                timestamp: mtime_of(path).map(timestamp_of).unwrap_or_default(),
                size,
                source: Some("doc".to_string()),
                file_path: Some(path.display().to_string()),
            });
            if results.len() >= limit {
                return Answer { results, truncated };
            }
        }
    }
    Answer { results, truncated }
}

/// A file a chat walk has listed: enough to order the reads that follow.
#[derive(Clone)]
struct Listed {
    path: PathBuf,
    mtime: SystemTime,
    size: u64,
}

/// The chat files on this host, listed once and reused for a few minutes.
///
/// The roots are 11 GB of captures: walking them per query would be the cost
/// of the query, so the list is cached and re-walked when it is stale or when
/// the configured roots have changed.
struct FileList {
    roots: Vec<String>,
    built_at: Instant,
    files: Vec<Listed>,
    /// The walk hit `max_files`: the list is short of what is on disk.
    truncated: bool,
}

static CHAT_LIST: Mutex<Option<FileList>> = Mutex::new(None);

fn chat_files(roots: &[String], max_files: usize) -> (Vec<Listed>, bool) {
    let mut guard = CHAT_LIST.lock().unwrap();
    let fresh = guard.as_ref().is_some_and(|list| {
        list.roots == roots && list.built_at.elapsed() < LIST_TTL
    });
    if !fresh {
        let mut files = Vec::new();
        let mut stopped = false;
        'roots: for root in roots {
            for entry in WalkDir::new(root)
                .max_depth(8)
                .into_iter()
                .filter_entry(|entry| !skip_entry(entry))
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if files.len() >= max_files {
                    stopped = true;
                    break 'roots;
                }
                let path = entry.path().to_path_buf();
                let (mtime, size) = match entry.metadata() {
                    Ok(meta) => (
                        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        meta.len(),
                    ),
                    Err(_) => continue,
                };
                files.push(Listed { path, mtime, size });
            }
        }
        *guard = Some(FileList {
            roots: roots.to_vec(),
            built_at: Instant::now(),
            files,
            truncated: stopped,
        });
    }
    let list = guard.as_ref().expect("the list was just filled");
    let truncated = list.truncated;
    // Newest first: a chat is append-only, so the last file is the live one.
    let mut files = list.files.clone();
    files.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
    (files, truncated)
}

/// The chat half: session logs and captures, newest file first, content read
/// within the budget. `scope` means here what it means for a paste.
pub fn chats(
    roots: &[String],
    query: &str,
    mode: Mode,
    scope: Scope,
    limit: usize,
    budgets: &Budgets,
) -> Answer {
    let terms = search_terms(query);
    if terms.is_empty() || roots.is_empty() {
        return Answer { results: Vec::new(), truncated: false };
    }
    let (files, mut truncated) = chat_files(roots, budgets.chat_max_files);
    let mut results = Vec::new();
    let mut reads = 0usize;
    let mut bytes = 0usize;

    for file in &files {
        if results.len() >= limit {
            truncated = true;
            break;
        }
        let name = file
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let dir = file
            .path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let name_hit = scope != Scope::Content
            && terms.iter().any(|term| name.contains(term) || dir.contains(term));

        let mut excerpt = String::new();
        let mut hit = name_hit;
        if scope != Scope::Metadata
            && reads < budgets.chat_max_read
            && bytes < budgets.chat_max_bytes
        {
            reads += 1;
            if let Some(text) = chat_text(&file.path, PER_FILE) {
                bytes += text.len();
                if terms_match(&text.to_ascii_lowercase(), &terms, mode) {
                    hit = true;
                    excerpt = best_excerpt(&text, &terms, EXCERPT);
                }
            }
        } else if scope != Scope::Metadata {
            truncated = true;
        }
        if !hit {
            continue;
        }

        let root = roots
            .iter()
            .find(|root| file.path.starts_with(root))
            .cloned()
            .unwrap_or_default();
        let shown = file
            .path
            .strip_prefix(&root)
            .map(|rel| rel.display().to_string())
            .unwrap_or_else(|_| name.clone());
        results.push(SearchResult {
            id: format!("chat:{}", file.path.display()),
            title: shown,
            description: Some(format!("chat log in {root}")),
            keywords: Vec::new(),
            match_type: "chat".to_string(),
            excerpt,
            url: format!(
                "/api/search-doc?path={}",
                urlencoding::encode(&file.path.display().to_string())
            ),
            timestamp: timestamp_of(file.mtime),
            size: file.size as usize,
            source: Some("chat".to_string()),
            file_path: Some(file.path.display().to_string()),
        });
    }

    Answer { results, truncated }
}

/// One indexed file as every other source answers it: one row, a link to
/// `/git-view`, and `source: git` so a reader can tell it apart.
fn as_result(entry: &crate::git_mount::GitFileEntry, excerpt: String) -> SearchResult {
    let timestamp = chrono::DateTime::<chrono::Utc>::from(
        SystemTime::UNIX_EPOCH + Duration::from_secs(entry.mtime),
    )
    .format("%Y%m%d_%H%M%S")
    .to_string();
    SearchResult {
        id: format!("git:{}:{}", entry.mount_id, entry.rel_path),
        title: format!("{}/{}", entry.mount_id, entry.rel_path),
        description: Some(entry.repo_root.clone()),
        keywords: Vec::new(),
        match_type: "git".to_string(),
        excerpt,
        url: format!("/git-view/{}/{}", entry.mount_id, entry.rel_path),
        timestamp,
        size: entry.size as usize,
        source: Some("git".to_string()),
        file_path: Some(entry.path.clone()),
    }
}

/// The git half: the same index `/git-search` reads, in the shape the other
/// sources answer in, so one result list can hold all four.
///
/// Returns the results, whether a budget stopped the content scan, and how
/// many files the index holds — the number that says whether a miss means
/// "not in this repository" or "not indexed yet".
pub fn git(
    query: &str,
    mode: Mode,
    scope: Scope,
    limit: usize,
    budgets: &Budgets,
) -> (Vec<SearchResult>, bool, usize) {
    let cache = crate::git_mount::get_cache();
    let indexed = cache.files.len();
    let mut results = Vec::new();
    let mut skip = HashSet::new();

    if scope != Scope::Content {
        for entry in cache.search_names_indexed(query, limit) {
            skip.insert(format!("{}:{}", entry.mount_id, entry.rel_path));
            results.push(as_result(entry, String::new()));
        }
    }

    let mut truncated = false;
    if scope != Scope::Metadata && results.len() < limit {
        let (hits, cut) = cache.search_content_bounded(
            query,
            limit - results.len(),
            mode,
            budgets.git_content_files,
            budgets.git_content_bytes,
            &skip,
        );
        truncated = cut;
        for (entry, excerpt) in hits {
            results.push(as_result(entry, excerpt));
        }
    }
    (results, truncated, indexed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn a_document_is_found_by_content_and_by_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "notes.md", "the Fricke genus is zero here");
        write(dir.path(), "other.md", "nothing to see");
        let root = dir.path().display().to_string();

        let by_content = docs(&[root.clone()], "fricke genus", Mode::Phrase, Scope::All, 10, &Budgets::default());
        assert_eq!(by_content.results.len(), 1);
        assert!(by_content.results[0].excerpt.contains("Fricke"));
        assert_eq!(by_content.results[0].source.as_deref(), Some("doc"));

        let by_name = docs(&[root], "OTHER", Mode::Any, Scope::All, 10, &Budgets::default());
        assert_eq!(by_name.results.len(), 1);
        assert!(by_name.results[0].title.contains("other.md"));
    }

    #[test]
    fn a_doc_budget_stops_the_walk_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..5 {
            write(dir.path(), &format!("f{n}.md"), "nothing");
        }
        let root = dir.path().display().to_string();
        let mut budgets = Budgets::default();
        budgets.doc_max_files = 2;
        let answer = docs(&[root], "nothing", Mode::Phrase, Scope::All, 50, &budgets);
        assert!(answer.truncated);
        assert!(answer.results.len() <= 2);
    }

    #[test]
    fn a_jsonl_log_is_searched_as_messages_not_as_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "session.jsonl",
            r#"{"role":"user","content":"please fix the build"}
{"role":"assistant","content":"done"}"#,
        );
        // The phrase crosses the line boundary: pulling the strings out is what
        // makes it findable at all.
        let text = chat_text(&path, PER_FILE).unwrap();
        assert!(text.contains("please fix the build"));
        assert!(!text.contains(r#""role""#));
    }

    #[test]
    fn a_chat_root_that_does_not_match_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "hello");
        let root = dir.path().display().to_string();
        let answer = chats(&[root], "nothing here", Mode::Phrase, Scope::All, 10, &Budgets::default());
        assert!(answer.results.is_empty());
    }
}
