//! Task Attachments Tile — the posts filed against a task.
//!
//! `/tasks` follows a task from its doc out to git, captures and approvals.
//! This tile answers the other half of that question: which pastes were written
//! for the task. Two sources, joined textually, nothing guessed:
//!
//!   `~/dotagents/tasks/<slug>`  the task docs — the same tree `/tasks` reads
//!                               (`KANT_TASKS_DIR` decides it)
//!   `<spool>/index.jsonl`       one line per post, plus the record it names
//!
//! A post attaches to a task when its text — the index title, the headers and
//! the first [`MENTION_WINDOW`] bytes of the body — names the task:
//!
//!   * `tasks/<slug>`, the task's own directory: the post points at the task;
//!   * a dated slug (`2026-10-03-federated-relay-spec`) appearing on its own: a
//!     name with a date in it is specific enough to stand alone.
//!
//! An undated slug is not. `install` and `result` are ordinary words that match
//! a thousand unrelated pastes, so they only attach in the `tasks/<slug>` form.
//! Every row carries the rule that attached it, so a reader can discount the
//! weak ones instead of taking a list as authority.
//!
//! The walk is cached in `<spool>/.priority/task-posts.json`, beside the
//! priority scan, and refreshed on a background thread once the spool index or
//! the task tree moves: a request reads the cache rather than 11k records. A
//! cold cache scans once, inline. Attachments added through
//! `POST /tile/task-attachments/add` are written to
//! `<spool>/.priority/task-attachments.json`, so they survive a restart — the
//! old in-memory vector could not.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// A task attachment linking a paste/CID to a task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskAttachment {
    pub task_id: String,
    pub paste_id: Option<String>,
    pub cid: Option<String>,
    pub ipfs_cid: Option<String>,
    pub title: String,
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub created_at: String,
}

/// How much of a record is searched for a task name. Agent prompts name their
/// task in the first screenful; a 900 KB log dump does not need walking.
const MENTION_WINDOW: u64 = 16 * 1024;

/// Posts shown per task card. The rest are counted, not hidden.
const POSTS_SHOWN: usize = 8;

/// Posts kept per task in the cache, newest first.
const POSTS_KEPT: usize = 100;

const CACHE: &str = "task-posts.json";
const MANUAL: &str = "task-attachments.json";

/// The shortest slug worth matching on its own. Below this a name is a word.
const MIN_SLUG: usize = 6;

// ── what the tile shows ─────────────────────────────────────────────────────

/// One post attached to a task.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub cid: Option<String>,
    /// The rule that attached this post, in the page's own words.
    pub reason: String,
}

/// A task with the posts that name it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskPosts {
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priority: String,
    pub posts: Vec<Post>,
}

/// The cached walk: every task that at least one post names.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Scan {
    pub scanned_at: String,
    pub spool: String,
    pub tasks_dir: String,
    /// Records the walk looked at and found readable.
    pub records: usize,
    /// Task docs in the tree, attached or not.
    pub tasks: usize,
    pub posts: usize,
    pub matched: Vec<TaskPosts>,
}

// ── where things live ───────────────────────────────────────────────────────

fn spool_dir() -> String {
    crate::surface::spool_dir()
}

fn state_dir() -> PathBuf {
    crate::priority::state_dir(&spool_dir())
}

fn cache_path() -> PathBuf {
    state_dir().join(CACHE)
}

fn manual_path() -> PathBuf {
    state_dir().join(MANUAL)
}

fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

// ── matching ────────────────────────────────────────────────────────────────

/// A task directory name, with the two forms pre-built: they are made once per
/// walk, not once per record per task.
struct Slug {
    name: String,
    /// `tasks/<name>` — how a post points at a task's own directory.
    dir_form: String,
    /// `true` for `2026-10-03-something`: a name specific enough to stand alone.
    dated: bool,
}

impl Slug {
    fn new(name: &str) -> Option<Self> {
        let cleaned = name.trim();
        if cleaned.len() < MIN_SLUG || cleaned.starts_with('_') {
            return None;
        }
        let bytes = cleaned.as_bytes();
        let dated = bytes.len() > 11
            && bytes[..4].iter().all(u8::is_ascii_digit)
            && bytes[4] == b'-'
            && bytes[..10].iter().enumerate().all(|(index, b)| {
                if index == 4 || index == 7 {
                    *b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            })
            && bytes[10] == b'-';
        Some(Slug {
            name: cleaned.to_string(),
            dir_form: format!("tasks/{cleaned}"),
            dated,
        })
    }

    /// Why this post belongs to this task, if it does.
    fn reason(&self, text: &str) -> Option<&'static str> {
        if mentions(text, &self.dir_form) {
            return Some("names tasks/<slug>");
        }
        if self.dated && mentions(text, &self.name) {
            return Some("mentions a dated slug");
        }
        None
    }
}

/// A word-shaped name, not the prefix of a longer one.
///
/// `tasks/svc-ipld-car-shmem` is a prefix of `tasks/svc-ipld-car-shmem-twitterstorm`,
/// and `2026-10-03-relay` of `2026-10-03-relay-wasm`: without this check one post
/// is filed under several tasks, and a task that nobody wrote about looks busy.
fn mentions(text: &str, needle: &str) -> bool {
    fn word(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
    }
    let bytes = text.as_bytes();
    let mut from = 0usize;
    while let Some(at) = text[from..].find(needle) {
        let start = from + at;
        let end = start + needle.len();
        let before = start == 0 || !word(bytes[start - 1]);
        let after = end == bytes.len() || !word(bytes[end]);
        if before && after {
            return true;
        }
        from = start + 1;
        if from >= text.len() {
            break;
        }
    }
    false
}

// ── the walk ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct IndexLine {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    cid: Option<String>,
}

fn window(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MENTION_WINDOW).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Walk the spool once and join every record to the tasks it names.
pub fn scan() -> Scan {
    let spool = spool_dir();
    let mut tasks: Vec<crate::surface::Task> = Vec::new();
    for root in crate::surface::tasks_dirs() {
        for task in crate::surface::scan_tasks(&root) {
            // The same slug in two trees is one task; the first tree wins.
            if tasks.iter().any(|seen| seen.slug == task.slug) {
                continue;
            }
            tasks.push(task);
        }
    }
    let slugs: Vec<Slug> = tasks
        .iter()
        .filter_map(|task| Slug::new(&task.slug))
        .collect();

    let mut matched: Vec<Vec<Post>> = vec![Vec::new(); slugs.len()];
    let mut records = 0usize;
    let mut posts = 0usize;

    let index = Path::new(&spool).join("index.jsonl");
    let text = fs::read_to_string(&index).unwrap_or_default();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<IndexLine>(line) else {
            continue;
        };
        if entry.id.is_empty() {
            continue;
        }
        let filename = entry
            .filename
            .clone()
            .unwrap_or_else(|| format!("{}.txt", entry.id));
        let Some(content) = window(&Path::new(&spool).join(&filename)) else {
            continue;
        };
        records += 1;
        let title = entry.title.clone().unwrap_or_default();
        // The title is often the only place a task is named: a paste whose body
        // is a diff keeps its prompt in the header.
        let haystack = if title.is_empty() {
            content.clone()
        } else {
            format!("{title}\n{content}")
        };
        for (index, slug) in slugs.iter().enumerate() {
            let Some(reason) = slug.reason(&haystack) else {
                continue;
            };
            if matched[index].len() >= POSTS_KEPT {
                continue;
            }
            posts += 1;
            matched[index].push(Post {
                id: entry.id.clone(),
                title: title.clone(),
                cid: entry.cid.clone(),
                reason: reason.to_string(),
            });
        }
    }

    let mut attached: Vec<TaskPosts> = Vec::new();
    for (index, slug) in slugs.iter().enumerate() {
        let mut posts = std::mem::take(&mut matched[index]);
        if posts.is_empty() {
            continue;
        }
        posts.sort_by(|a, b| b.id.cmp(&a.id));
        posts.truncate(POSTS_KEPT);
        let task = tasks.iter().find(|task| task.slug == slug.name);
        attached.push(TaskPosts {
            slug: slug.name.clone(),
            title: task.map(|t| t.title.clone()).unwrap_or_default(),
            status: task.map(|t| t.status.clone()).unwrap_or_default(),
            priority: task.map(|t| t.priority.clone()).unwrap_or_default(),
            posts,
        });
    }
    attached.sort_by(|a, b| {
        b.posts
            .len()
            .cmp(&a.posts.len())
            .then_with(|| a.slug.cmp(&b.slug))
    });

    Scan {
        scanned_at: chrono::Utc::now().to_rfc3339(),
        spool,
        tasks_dir: tasks_dir_list(),
        records,
        tasks: tasks.len(),
        posts,
        matched: attached,
    }
}

// ── the cache ───────────────────────────────────────────────────────────────

struct Cached {
    scan: Scan,
    built: Instant,
}

static CACHE_MEM: Lazy<Mutex<Option<Cached>>> = Lazy::new(|| Mutex::new(None));
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// How long a served scan is trusted before another background walk may start.
/// Without this, a state directory the service cannot write would have every
/// request start a walk that never lands.
const RECHECK: Duration = Duration::from_secs(60);

fn newer_than(source: &Path, stamp: std::time::SystemTime) -> bool {
    fs::metadata(source)
        .and_then(|meta| meta.modified())
        .map(|time| time > stamp)
        .unwrap_or(false)
}

/// The task trees the scan read, as one string: part of the cache's identity,
/// because a new tree in `KANT_TASKS_DIR` does not touch the old trees' mtimes.
fn tasks_dir_list() -> String {
    crate::surface::tasks_dirs()
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether either source moved since the cache file was written, or the set of
/// task trees changed under it.
fn stale(path: &Path, scan: &Scan) -> bool {
    if scan.tasks_dir != tasks_dir_list() {
        return true;
    }
    let Ok(stamp) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    newer_than(&Path::new(&spool_dir()).join("index.jsonl"), stamp)
        || crate::surface::tasks_dirs()
            .iter()
            .any(|root| newer_than(root, stamp))
}

fn store(scan: Scan) -> Scan {
    let path = cache_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string(&scan) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
    scan
}

fn load(path: &Path) -> Option<Cached> {
    let text = fs::read_to_string(path).ok()?;
    let scan: Scan = serde_json::from_str(&text).ok()?;
    Some(Cached {
        scan,
        built: Instant::now(),
    })
}

/// The scan to serve: from memory, from disk, or built once and cached.
fn view() -> Scan {
    let path = cache_path();
    let mut slot = CACHE_MEM.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = load(&path);
    }
    let Some(cached) = slot.as_ref() else {
        let scan = store(scan());
        *slot = Some(Cached {
            scan: scan.clone(),
            built: Instant::now(),
        });
        return scan;
    };

    // The spool grows whenever anyone pastes, so a background refresh is the
    // normal case; the page shows the last walk and says when it was taken.
    if cached.built.elapsed() >= RECHECK
        && !REFRESHING.swap(true, Ordering::SeqCst)
    {
        let due = stale(&path, &cached.scan);
        if due {
            std::thread::spawn(move || {
                let fresh = store(scan());
                if let Ok(mut slot) = CACHE_MEM.lock() {
                    *slot = Some(Cached {
                        scan: fresh,
                        built: Instant::now(),
                    });
                }
                REFRESHING.store(false, Ordering::SeqCst);
            });
        } else {
            REFRESHING.store(false, Ordering::SeqCst);
        }
    }

    cached.scan.clone()
}

/// The walk the tile serves, from the same cache: a second reader (the
/// cross-reference view) gets the cached scan rather than a second walk of the
/// spool. It can lag a paste by one request, which is the tile's contract.
pub fn cache() -> Scan {
    view()
}

// ── attachments added by hand ───────────────────────────────────────────────

static MANUAL_MEM: Lazy<Mutex<Option<Vec<TaskAttachment>>>> = Lazy::new(|| Mutex::new(None));

fn manual() -> Vec<TaskAttachment> {
    let mut slot = MANUAL_MEM.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let loaded = fs::read_to_string(manual_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<TaskAttachment>>(&text).ok())
            .unwrap_or_default();
        *slot = Some(loaded);
    }
    slot.clone().unwrap_or_default()
}

fn persist_manual(list: &[TaskAttachment]) {
    let path = manual_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Add a task attachment and keep it.
pub async fn add_attachment(att: TaskAttachment) {
    let mut list = manual();
    list.retain(|seen| seen.task_id != att.task_id || seen.paste_id != att.paste_id);
    list.push(att);
    persist_manual(&list);
    let mut slot = MANUAL_MEM.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(list);
}

/// Attachments for one task, hand-filed ones included.
pub async fn get_task_attachments(task_id: &str) -> Vec<TaskAttachment> {
    manual()
        .into_iter()
        .filter(|att| att.task_id == task_id)
        .collect()
}

/// Every hand-filed attachment.
pub async fn get_all_attachments() -> Vec<TaskAttachment> {
    manual()
}

/// Hand-filed attachments naming a CID.
pub async fn find_by_cid(cid: &str) -> Vec<TaskAttachment> {
    manual()
        .into_iter()
        .filter(|att| att.cid.as_deref() == Some(cid) || att.ipfs_cid.as_deref() == Some(cid))
        .collect()
}

// ── rendering ───────────────────────────────────────────────────────────────

fn escape(text: &str) -> String {
    crate::priority::html_escape(text)
}

/// The status badge, only when the task doc said something.
fn badge(label: &str, value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    format!(
        "<span class=\"chip\">{} {}</span>",
        escape(label),
        escape(value)
    )
}

fn post_row(base: &str, post: &Post) -> String {
    let title = if post.title.trim().is_empty() {
        post.id.clone()
    } else {
        post.title.clone()
    };
    let cid = post
        .cid
        .as_deref()
        .map(|cid| {
            let short: String = cid.chars().take(18).collect();
            format!("<span class=\"cid\">{}</span>", escape(&short))
        })
        .unwrap_or_default();
    format!(
        "<li><a href=\"{base}/paste/{id}\">{title}</a> \
         <span class=\"reason\">{reason}</span>{cid}</li>",
        base = base,
        id = escape(&post.id),
        title = escape(&title),
        reason = escape(&post.reason),
        cid = if cid.is_empty() {
            String::new()
        } else {
            format!(" {cid}")
        },
    )
}

/// Render the task attachments tile as HTML.
pub fn render_tile() -> String {
    let scan = view();
    let manual = manual();
    let base = base_path();
    let with_posts = scan.matched.len();
    let without = scan.tasks.saturating_sub(with_posts);

    let cards: String = scan
        .matched
        .iter()
        .map(|task| {
            let shown: String = task
                .posts
                .iter()
                .take(POSTS_SHOWN)
                .map(|post| post_row(&base, post))
                .collect::<Vec<_>>()
                .join("");
            let more = task.posts.len().saturating_sub(POSTS_SHOWN);
            let more = if more == 0 {
                String::new()
            } else {
                format!("<li class=\"more\">+{more} more</li>")
            };
            let title = if task.title.trim().is_empty() {
                task.slug.clone()
            } else {
                task.title.clone()
            };
            format!(
                "<div class=\"card\">\
                   <h3><a href=\"{base}/tasks\">{title}</a></h3>\
                   <div class=\"slug\">{slug}</div>\
                   <div class=\"chips\">{prio}{status}</div>\
                   <ul class=\"posts\">{shown}{more}</ul>\
                 </div>",
                base = base,
                title = escape(&title),
                slug = escape(&task.slug),
                prio = badge("P", &task.priority),
                status = badge("·", &task.status),
                shown = shown,
                more = more,
            )
        })
        .collect();

    let filed: String = if manual.is_empty() {
        String::new()
    } else {
        let rows: String = manual
            .iter()
            .map(|att| {
                let paste = att
                    .paste_id
                    .as_deref()
                    .map(|id| {
                        format!(
                            "<li><a href=\"{base}/paste/{id}\">{title}</a> \
                             <span class=\"reason\">filed by hand</span></li>",
                            base = base,
                            id = escape(id),
                            title = escape(&att.title),
                        )
                    })
                    .unwrap_or_else(|| {
                        format!("<li>{} <span class=\"reason\">filed by hand</span></li>", escape(&att.title))
                    });
                format!(
                    "<div class=\"card\"><h3>{}</h3><div class=\"slug\">{}</div><ul class=\"posts\">{}</ul></div>",
                    escape(&att.task_id),
                    escape(att.cid.as_deref().unwrap_or("")),
                    paste
                )
            })
            .collect();
        format!("<h2>Filed by hand ({})</h2><div class=\"grid\">{rows}</div>", manual.len())
    };

    let body = if cards.is_empty() {
        format!(
            "<div class=\"empty\">No post names a task yet. \
             {} task docs in <code>{}</code>, {} posts in the spool.</div>",
            scan.tasks,
            escape(&scan.tasks_dir),
            scan.records
        )
    } else {
        format!("<div class=\"grid\">{cards}</div>")
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Task Attachments</title>
<style>
  body {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; margin: 0; padding: 20px; background: #0a0a0a; color: #0f0; }}
  h1, h2 {{ color: #0ff; border-bottom: 1px solid #0ff; padding-bottom: 8px; }}
  h2 {{ margin-top: 32px; }}
  .nav a, a {{ color: #0ff; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fill, minmax(360px, 1fr)); gap: 14px; }}
  .card {{ background: #111; border: 1px solid #063; border-radius: 6px; padding: 12px; }}
  .card h3 {{ margin: 0 0 4px 0; font-size: 1em; }}
  .slug {{ color: #5a5; font-size: .85em; word-break: break-all; }}
  .chips {{ margin: 6px 0; }}
  .chip {{ display: inline-block; padding: 1px 7px; margin-right: 4px; background: #032; border: 1px solid #0a5; border-radius: 10px; font-size: .75em; }}
  ul.posts {{ list-style: none; margin: 8px 0 0 0; padding: 0; }}
  ul.posts li {{ padding: 3px 0; border-top: 1px dotted #123; font-size: .9em; }}
  .reason {{ color: #6a6; font-size: .8em; }}
  .cid {{ color: #4a4; font-size: .75em; }}
  .more {{ color: #5a5; }}
  .empty {{ text-align: center; color: #6a6; padding: 40px; }}
  .head {{ color: #5a5; font-size: .85em; margin: 6px 0 18px 0; }}
</style>
</head>
<body>
  <h1>📋 Task Attachments</h1>
  <div class="head">
    {with_posts} of {tasks} tasks have posts · {posts} attachments · {without} tasks with none<br>
    walked {scanned} · {records} records in <a href="{base}/browse">the spool</a> ·
    tasks from {tasks_dir}
  </div>
  {body}
  {filed}
</body>
</html>"#,
        with_posts = with_posts,
        tasks = scan.tasks,
        posts = scan.posts,
        without = without,
        scanned = escape(&scan.scanned_at),
        records = scan.records,
        base = base,
        tasks_dir = escape(&scan.tasks_dir),
        body = body,
        filed = filed,
    )
}

/// Render JSON for API.
pub fn attachments_json() -> Value {
    let scan = view();
    let manual = manual();
    json!({
        "tile": "task-attachments",
        "scanned_at": scan.scanned_at,
        "spool": scan.spool,
        "tasks_dir": scan.tasks_dir,
        "counts": {
            "tasks": scan.tasks,
            "with_posts": scan.matched.len(),
            "posts": scan.posts,
            "records": scan.records,
            "manual": manual.len(),
        },
        "tasks": scan.matched,
        "manual": manual,
    })
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dated_slugs_stand_alone_and_undated_ones_need_the_directory() {
        let dated = Slug::new("2026-10-03-federated-relay-spec").unwrap();
        assert_eq!(
            dated.reason("see tasks/2026-10-03-federated-relay-spec/SYSTEM.md"),
            Some("names tasks/<slug>")
        );
        assert_eq!(
            dated.reason("working on 2026-10-03-federated-relay-spec today"),
            Some("mentions a dated slug")
        );
        assert_eq!(dated.reason("nothing to do with it"), None);

        let plain = Slug::new("install").unwrap();
        assert_eq!(plain.reason("run install --now"), None);
        assert_eq!(
            plain.reason("read tasks/install/NOTES.md"),
            Some("names tasks/<slug>")
        );
    }

    #[test]
    fn a_longer_name_does_not_attach_to_its_prefix() {
        let short = Slug::new("svc-ipld-car-shmem").unwrap();
        assert_eq!(
            short.reason("see tasks/svc-ipld-car-shmem/SYSTEM.md"),
            Some("names tasks/<slug>")
        );
        assert_eq!(short.reason("see tasks/svc-ipld-car-shmem-twitterstorm/SYSTEM.md"), None);

        let dated = Slug::new("2026-10-03-relay").unwrap();
        assert_eq!(dated.reason("2026-10-03-relay-wasm was the follow-up"), None);
        assert_eq!(dated.reason("2026-10-03-relay (done)"), Some("mentions a dated slug"));
    }

    #[test]
    fn short_and_archived_names_are_not_slugs() {
        assert!(Slug::new("x").is_none());
        assert!(Slug::new("_ARCHIVE").is_none());
        assert!(Slug::new("result").is_some());
    }
}
