//! The chain view: task → chat/logs → git → pull request → approval.
//!
//! Nothing here runs anything, and nothing shells out. The web tier already
//! reads the spool; this module reads four more things and joins them, so that a
//! task can be followed from the conversation that asked for it to the human
//! decision that lets the code move:
//!
//!   `~/dotagents/tasks/**`   the task docs (`SYSTEM.md`, `TASK.md`, top-level `.md`)
//!   `~/projects/tmux/logs/`  capture bundles (`context/sessions.json`,
//!                            `context/*.prs.txt`, `capture.txt`) and task-run `.cast`s
//!   `<worktree>/.git`        which branch a path the task names is on
//!   the priority journal     which pastes asked for that code, and what a human said
//!
//! Every join is textual and is shown as such: a task names a path, the path's
//! `HEAD` names a branch, a capture bundle recorded that branch or path, a
//! `prs.txt` line carries that branch. The one guess — matching a priority item
//! to a task by repository name — is labelled a guess on the page instead of
//! being presented as a fact.
//!
//! Why files and not `git`/`task-runner`: the web tier is a data server. Reading
//! `HEAD` gives the branch and costs one `open(2)`; asking git would mean
//! spawning a process per row on a request path. What this view cannot say —
//! dirtiness, ahead/behind, PR state — it does not pretend to say.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A file served through `/surface/file` may not be bigger than this. A capture
/// `capture.txt` is a few hundred KB; a spool dump is not a log.
pub const FILE_LIMIT: u64 = 2 * 1024 * 1024;

/// How many named paths a single task doc may contribute. Enrichment docs quote
/// paths in prose; the first few are the repository the task is about.
const PATHS_PER_TASK: usize = 6;

// ── where the sources live ──────────────────────────────────────────────────

pub fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `~/x`, `$HOME/x` and plain paths, resolved without a shell.
pub fn expand_path(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    if raw == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}

fn env_path(var: &str, fallback: &str) -> PathBuf {
    let raw = match std::env::var(var) {
        Ok(value) if !value.trim().is_empty() => value,
        _ => match home_dir() {
            Some(home) => return home.join(fallback),
            None => return PathBuf::from(fallback),
        },
    };
    expand_path(&raw)
}

/// Every tree that holds task docs. `KANT_TASKS_DIR` takes a colon-separated
/// list, because the backlog is not all in one place: the dotagents tasks live
/// in one checkout, a project's own backlog (say `~/projects/vaicu/tasks`) in
/// another, and both are task docs the pages should read.
pub fn tasks_dirs() -> Vec<PathBuf> {
    let raw = match std::env::var("KANT_TASKS_DIR") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => match home_dir() {
            Some(home) => home.join("dotagents/tasks").display().to_string(),
            None => "dotagents/tasks".to_string(),
        },
    };
    split_dirs(&raw)
}

fn split_dirs(raw: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for part in raw.split(':') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let path = expand_path(part);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// The first task tree, for messages that name one directory. Code that reads
/// task docs should use `tasks_dirs`, or it will miss every tree but this one.
pub fn tasks_dir() -> PathBuf {
    tasks_dirs()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("dotagents/tasks"))
}

pub fn capture_dir() -> PathBuf {
    env_path("KANT_CAPTURE_DIR", "projects/tmux/logs")
}

pub fn spool_dir() -> String {
    std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into())
}

// ── reading a task doc ──────────────────────────────────────────────────────

/// `key: value` pairs from a task doc, with the decoration removed: `- **Key:**
/// value`, `>key: value` and `**Key:** value` are the same field. First
/// occurrence wins, because a doc's header is the authority and the body quotes
/// older versions of it.
pub fn fields(content: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line).trim_start();
        let cleaned: String = line.chars().filter(|c| *c != '*' && *c != '>').collect();
        let Some((key, value)) = cleaned.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        // `http://…` would otherwise become a field called `http`.
        if key.is_empty() || key.contains(' ') || key.len() > 24 || value.is_empty() {
            continue;
        }
        out.entry(key).or_insert_with(|| value.to_string());
    }
    out
}

/// The first line of a multi-line field, without the em-dash tail. `IN PROGRESS
/// — the feed is proven …` becomes `IN PROGRESS`, which is what a badge can show.
/// The leading date of a title, as `YYYY-MM-DD` so it sorts against docs that
/// declare `Opened:` in the same form. `# Task: 20261114 - x` and
/// `# Task: 2026-11-14 - x` both answer.
fn date_in_title(title: &str) -> Option<String> {
    let first = title.split_whitespace().next()?;
    let digits: String = first.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 8 && first.len() == 8 {
        return Some(format!(
            "{}-{}-{}",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8]
        ));
    }
    if digits.len() == 8 && first.len() == 10 && first.matches('-').count() == 2 {
        return Some(first.to_string());
    }
    None
}

pub fn headline(value: &str) -> String {
    let first = value.split(" — ").next().unwrap_or(value).trim();
    let first = first.split(" - ").next().unwrap_or(first).trim();
    let mut out = String::new();
    for word in first.split_whitespace() {
        if !out.is_empty() && out.len() + 1 + word.len() > 48 {
            out.push('…');
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub fn title_of(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("# Task:") {
            let rest = rest.trim();
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Absolute, existing paths quoted in backticks. A quoted file contributes its
/// directory: the question is which worktree the task is about, not which line.
pub fn quoted_paths(content: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    for (index, span) in content.split('`').enumerate() {
        if index % 2 == 0 {
            continue;
        }
        let token = span.trim().trim_end_matches([',', '.', ';', ')', ':']);
        if !(token.starts_with('/') || token.starts_with("~/")) {
            continue;
        }
        let path = expand_path(token);
        let root = if path.is_dir() {
            path
        } else if path.is_file() {
            match path.parent() {
                Some(parent) => parent.to_path_buf(),
                None => continue,
            }
        } else {
            continue;
        };
        if roots.iter().any(|seen| seen == &root) {
            continue;
        }
        roots.push(root.clone());
        out.push(root.display().to_string());
    }
    // A doc names its worktree and also `/opt` or an `/etc/systemd/...` drop-in
    // directory. Keep the checkout first, then the rest, so the cap keeps the
    // path the task is actually about.
    out.sort_by_key(|path| !looks_like_checkout(path));
    out.truncate(PATHS_PER_TASK);
    out
}

fn looks_like_checkout(path: &str) -> bool {
    let path = expand_path(path);
    path.join(".git").exists()
}

/// `PR #594`, `PRs #589/#590` — the numbers a task doc cites as pull requests.
///
/// A number only counts when the word before it is `PR`/`PRs`, or when it
/// continues a list (`#589/#590`, `#1, #2`) after one that did. Undercounting is
/// deliberate: `#12` in prose is an issue or a heading, and a wrong PR number on
/// this page would be a wrong claim about the forge.
pub fn pr_refs(content: &str) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for line in content.lines() {
        if !line.to_ascii_lowercase().contains("pr") {
            continue;
        }
        let mut rest = line.to_string();
        let mut started = false;
        while let Some(at) = rest.find('#') {
            let before = rest[..at].trim_end().to_ascii_lowercase();
            let after = rest[at + 1..].to_string();
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            let numbered = before.ends_with("pr") || before.ends_with("prs");
            let continues = started && (before.ends_with(',') || before.ends_with('/'));
            if !digits.is_empty() {
                started = numbered || continues;
                if started {
                    if let Ok(number) = digits.parse::<u32>() {
                        if !out.contains(&number) {
                            out.push(number);
                        }
                    }
                }
            }
            rest = after[digits.len()..].to_string();
        }
    }
    out
}

// ── git, read as files ──────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GitRef {
    pub path: String,
    pub exists: bool,
    pub branch: String,
    /// For a linked worktree, the repository whose `.git/worktrees/<name>` this
    /// worktree is; empty for a plain checkout.
    pub worktree_of: String,
}

/// `ref: refs/heads/x` → `x`; a raw sha → `detached@<sha7>`.
pub fn parse_head(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("ref:") {
        let rest = rest.trim();
        if let Some(branch) = rest.strip_prefix("refs/heads/") {
            return Some(branch.to_string());
        }
        return None;
    }
    if text.len() >= 7 && text.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(format!("detached@{}", &text[..7]));
    }
    None
}

fn read_head(git_dir: &Path) -> Option<String> {
    parse_head(&fs::read_to_string(git_dir.join("HEAD")).ok()?)
}

fn join_from(base: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// The branch a path is on, without invoking git.
pub fn git_ref(path: &str) -> GitRef {
    let root = expand_path(path);
    let mut out = GitRef {
        path: root.display().to_string(),
        exists: root.is_dir(),
        ..GitRef::default()
    };
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        out.branch = read_head(&dot_git).unwrap_or_default();
        return out;
    }
    if !dot_git.is_file() {
        return out;
    }
    // A linked worktree: `.git` is a file pointing at `<repo>/.git/worktrees/<name>`.
    let Ok(pointer) = fs::read_to_string(&dot_git) else {
        return out;
    };
    let Some(raw) = pointer.trim().strip_prefix("gitdir:") else {
        return out;
    };
    let git_dir = join_from(&root, raw.trim());
    out.branch = read_head(&git_dir).unwrap_or_default();
    if let Ok(common) = fs::read_to_string(git_dir.join("commondir")) {
        // `commondir` is usually `../..`: the repository's own `.git`. Resolve it
        // before taking the parent, or the answer is `<repo>/.git/worktrees/x/..`.
        let common = join_from(&git_dir, common.trim());
        let common = common.canonicalize().unwrap_or(common);
        if let Some(repo) = common.parent() {
            out.worktree_of = repo.display().to_string();
        }
    }
    out
}

// ── capture bundles ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize)]
pub struct SessionHit {
    pub target: String,
    pub branch: String,
    pub agent: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Pr {
    pub number: u32,
    pub branch: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LogHit {
    pub bundle: String,
    pub dir: String,
    pub captured_at: String,
    pub sessions: Vec<SessionHit>,
    /// The task's own run recordings (`capture-task-<slug>-<stamp>.cast`).
    pub casts: Vec<String>,
}

/// One capture bundle on disk: what tmux sessions it saw, and what the forge
/// said about their branches at that moment.
#[derive(Clone, Debug, Default)]
pub struct Bundle {
    pub name: String,
    pub dir: PathBuf,
    pub captured_at: String,
    pub sessions: Vec<SessionHit>,
    pub session_paths: Vec<String>,
    pub prs: Vec<Pr>,
}

#[derive(Deserialize)]
struct SessionsFile {
    #[serde(default)]
    captured_at: String,
    #[serde(default)]
    sessions: Vec<SessionRow>,
}

#[derive(Deserialize)]
struct SessionRow {
    #[serde(default)]
    target: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    agent: String,
}

/// `#594 buffy/host-ops-scripts-20261030 feat(ops): …` — the line format the
/// legacy capture writes into `context/<branch>.prs.txt`.
pub fn parse_pr_line(line: &str) -> Option<Pr> {
    let line = line.trim();
    let rest = line.strip_prefix('#')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let number = digits.parse::<u32>().ok()?;
    let rest = rest[digits.len()..].trim();
    let (branch, title) = match rest.split_once(' ') {
        Some((branch, title)) => (branch.to_string(), title.trim().to_string()),
        None => (rest.to_string(), String::new()),
    };
    Some(Pr {
        number,
        branch,
        title,
    })
}

fn bundle_prs(dir: &Path) -> Vec<Pr> {
    let mut out: Vec<Pr> = Vec::new();
    let Ok(entries) = fs::read_dir(dir.join("context")) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !name.ends_with(".prs.txt") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            if let Some(pr) = parse_pr_line(line) {
                if !out.iter().any(|seen| seen.number == pr.number) {
                    out.push(pr);
                }
            }
        }
    }
    out
}

/// Task-run recordings live at the root of the log directory as
/// `capture-task-<slug>-<stamp>.cast`; the slug is the join.
pub fn cast_slug(file_name: &str) -> Option<String> {
    let rest = file_name.strip_prefix("capture-task-")?;
    let rest = rest.strip_suffix(".cast")?;
    // Strip the trailing `-YYYYMMDD_HHMMSS_<hex>` stamp.
    let cut = rest.rfind("-_").or_else(|| rest.rfind('-'))?;
    let slug = &rest[..cut];
    if slug.is_empty() {
        None
    } else {
        Some(slug.to_string())
    }
}

/// Every bundle under the capture directory, newest name first, plus the casts.
pub fn scan_bundles(root: &Path) -> (Vec<Bundle>, Vec<(String, PathBuf)>) {
    let mut bundles: Vec<Bundle> = Vec::new();
    let mut casts: Vec<(String, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return (bundles, casts);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_file() && name.ends_with(".cast") {
            if let Some(slug) = cast_slug(&name) {
                casts.push((slug, path));
            }
            continue;
        }
        if !path.is_dir() || !(name.starts_with("capture-") || name.starts_with("ops-capture-")) {
            continue;
        }
        let mut bundle = Bundle {
            name: name.clone(),
            dir: path.clone(),
            ..Bundle::default()
        };
        if let Ok(text) = fs::read_to_string(path.join("context/sessions.json")) {
            if let Ok(file) = serde_json::from_str::<SessionsFile>(&text) {
                bundle.captured_at = file.captured_at;
                for row in file.sessions {
                    if row.path.is_empty() && row.branch.is_empty() {
                        continue;
                    }
                    if !row.path.is_empty() {
                        bundle.session_paths.push(row.path.clone());
                    }
                    bundle.sessions.push(SessionHit {
                        target: row.target,
                        branch: row.branch,
                        agent: row.agent,
                    });
                }
            }
        }
        bundle.prs = bundle_prs(&path);
        bundles.push(bundle);
    }
    bundles.sort_by(|a, b| b.name.cmp(&a.name));
    (bundles, casts)
}

// ── the join ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize)]
pub struct Approval {
    pub id: String,
    pub state: String,
    pub repo: String,
    /// `true` when the item was matched by repository name rather than by a path
    /// or branch the task names.
    pub guess: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Task {
    pub slug: String,
    pub title: String,
    pub priority: String,
    pub status: String,
    pub opened: String,
    pub file: String,
    pub paths: Vec<String>,
    /// `owner/name` for every GitHub repository the doc cites: this is the join
    /// key for the priority queue, because a local checkout directory and the
    /// repository it came from do not share a name (`mfng/tracker` is checked out
    /// under `twitterstorm/tracker`).
    pub repos: Vec<String>,
    pub git: Vec<GitRef>,
    pub prs: Vec<Pr>,
    /// PRs the doc cites that no bundle could attach a branch or title to.
    pub pr_numbers_only: Vec<u32>,
    pub logs: Vec<LogHit>,
    pub approvals: Vec<Approval>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Unclaimed {
    pub path: String,
    pub branch: String,
    pub bundles: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Counts {
    pub tasks: usize,
    pub matched: usize,
    pub with_git: usize,
    pub with_logs: usize,
    pub with_prs: usize,
    pub pending_approvals: usize,
    pub unclaimed: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct View {
    pub scanned_at: String,
    pub tasks_dir: String,
    pub capture_dir: String,
    pub q: String,
    pub limit: usize,
    pub counts: Counts,
    pub tasks: Vec<Task>,
    pub unclaimed: Vec<Unclaimed>,
}

fn priority_rank(priority: &str) -> u8 {
    let digits: String = priority
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u8>().unwrap_or(9)
}

/// The doc for a task directory: `TASK.md` is a runner's record, `SYSTEM.md` is
/// the task itself, `PROTOCOL.md` the fallback.
fn dir_doc(dir: &Path) -> Option<PathBuf> {
    ["TASK.md", "SYSTEM.md", "PROTOCOL.md"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

/// Top-level aggregates (`ISSUES-MIRROR.md`, `OPEN-ISSUES.md`) are indexes of
/// tasks, not tasks: they have no `# Task:` heading and no `Name:` field.
fn is_task_doc(content: &str) -> bool {
    title_of(content).is_some() || fields(content).contains_key("name")
}

pub fn scan_tasks(root: &Path) -> Vec<Task> {
    let mut docs: Vec<(String, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            let slug = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(doc) = dir_doc(&path) {
                docs.push((slug, doc));
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            let slug = path
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            docs.push((slug, path));
        }
    }

    let mut out: Vec<Task> = Vec::new();
    for (slug, file) in docs {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        if !is_task_doc(&content) {
            continue;
        }
        let map = fields(&content);
        let get = |key: &str| map.get(key).cloned().unwrap_or_default();
        let paths = quoted_paths(&content);
        let title = title_of(&content).unwrap_or_else(|| slug.clone());
        // `Opened:` in the older docs, `Found:` in the `SYSTEM.md` ones.
        let mut opened = match get("opened") {
            value if !value.is_empty() => value,
            _ => get("found"),
        };
        // Docs that date themselves in the title (`# Task: 20261114 - …`) have
        // no `Opened:` field; the title's date is still the ordering key.
        if opened.trim().is_empty() {
            opened = date_in_title(&title).unwrap_or_default();
        }
        out.push(Task {
            title,
            priority: headline(&get("priority")),
            status: headline(&get("status")),
            opened: headline(&opened),
            file: file.display().to_string(),
            paths,
            repos: cited_repos(&content),
            slug,
            pr_numbers_only: pr_refs(&content),
            ..Task::default()
        });
    }
    out
}

fn path_claimed(task_paths: &[String], session_path: &str) -> bool {
    task_paths.iter().any(|task_path| {
        session_path == task_path
            || session_path.starts_with(&format!("{task_path}/"))
            || task_path.starts_with(&format!("{session_path}/"))
    })
}

/// `owner/name` → `name`, so a priority item can be tried against the directory
/// names a task quotes.
fn repo_name(repo: &str) -> &str {
    repo.rsplit('/').next().unwrap_or(repo)
}

/// A priority item belongs to a task when the paste it came from links a
/// repository that the task's path *is*: `/mnt/data1/twitterstorm/tracker` ends
/// with `twitterstorm/tracker`. Matching on the bare name would attach every
/// paste that merely mentions `tracker` — a thousand of them — and call each one
/// an approval request.
/// The repositories a task doc points at: `github.com/owner/name` anywhere in
/// the text, with the `.git`, path and query trimmed off.
pub fn cited_repos(content: &str) -> Vec<String> {
    fn repo_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
    }
    let mut out: Vec<String> = Vec::new();
    let mut rest = content;
    while let Some(at) = rest.find("github.com") {
        let after = &rest[at + "github.com".len()..];
        // `github.com/o/n`, `github.com:o/n`, `git@github.com:o/n.git`.
        let after = match after.as_bytes().first() {
            Some(b'/') | Some(b':') => &after[1..],
            _ => after,
        };
        let Some((owner, tail)) = after.split_once('/') else {
            rest = after;
            continue;
        };
        let owner: String = owner.chars().take_while(|c| repo_char(*c)).collect();
        let name: String = tail.chars().take_while(|c| repo_char(*c)).collect();
        let name = name.trim_end_matches(".git");
        if !owner.is_empty() && !name.is_empty() {
            let pair = format!("{owner}/{name}");
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
        rest = tail;
    }
    out
}

/// `owner/name` out of every shape a link can take: `o/n`, `github.com/o/n`,
/// `https://github.com/o/n`, `git@github.com:o/n.git`.
pub fn repo_pair(repo: &str) -> Option<String> {
    let mut text = repo.trim();
    for prefix in ["https://", "http://", "ssh://", "git@"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest;
        }
    }
    let text = text.trim_end_matches('/').trim_end_matches(".git");
    let text = text.replace(':', "/");
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    Some(format!(
        "{}/{}",
        parts[parts.len() - 2],
        parts[parts.len() - 1]
    ))
}

fn attach_approvals(task: &mut Task, items: &[crate::priority::Item]) {
    if task.repos.is_empty() {
        return;
    }
    for item in items {
        let repo = item
            .links
            .github
            .iter()
            .find(|github| {
                repo_pair(&github.repo)
                    .map(|pair| task.repos.iter().any(|cited| *cited == pair))
                    .unwrap_or(false)
            })
            .map(|github| github.repo.clone());
        let Some(repo) = repo else {
            continue;
        };
        if task.approvals.iter().any(|seen| seen.id == item.id) {
            continue;
        }
        task.approvals.push(Approval {
            id: item.id.clone(),
            state: item.state.clone(),
            repo: repo_pair(&repo).unwrap_or(repo),
            guess: false,
        });
    }
    // A live decision is the one worth showing first; the rest are counted.
    task.approvals.sort_by_key(|approval| match approval.state.as_str() {
        "approved" | "running" => 0,
        "pending" => 1,
        _ => 2,
    });
}

fn attach_evidence(task: &mut Task, bundles: &[Bundle], casts: &[(String, PathBuf)]) {
    let branches: BTreeSet<String> = task
        .git
        .iter()
        .map(|state| state.branch.clone())
        .filter(|branch| !branch.is_empty())
        .collect();

    for bundle in bundles {
        // A session belongs to the task when its branch is a branch the task's
        // paths are on, or when the path it was in is one the task names.
        let mut hits: Vec<SessionHit> = Vec::new();
        for (index, path) in bundle.session_paths.iter().enumerate() {
            let Some(session) = bundle.sessions.get(index) else {
                continue;
            };
            let by_branch = !session.branch.is_empty() && branches.contains(&session.branch);
            if by_branch || path_claimed(&task.paths, path) {
                hits.push(session.clone());
            }
        }
        for session in &bundle.sessions {
            if !session.branch.is_empty()
                && branches.contains(&session.branch)
                && !hits.iter().any(|hit| hit.target == session.target)
            {
                hits.push(session.clone());
            }
        }
        if hits.is_empty() {
            continue;
        }
        for pr in &bundle.prs {
            if branches.contains(&pr.branch) && !task.prs.iter().any(|seen| seen.number == pr.number) {
                task.prs.push(pr.clone());
            }
        }
        task.logs.push(LogHit {
            bundle: bundle.name.clone(),
            dir: bundle.dir.display().to_string(),
            captured_at: bundle.captured_at.clone(),
            sessions: hits,
            casts: Vec::new(),
        });
    }

    for (slug, path) in casts {
        if *slug != task.slug {
            continue;
        }
        let name = path.display().to_string();
        if let Some(first) = task.logs.first_mut() {
            first.casts.push(name.clone());
        } else {
            task.logs.push(LogHit {
                bundle: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                dir: path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
                casts: vec![name],
                ..LogHit::default()
            });
        }
    }
}

/// Build the whole view: read, join, filter, count.
pub fn build(spool: &str, q: &str, limit: usize) -> View {
    let tasks_roots = tasks_dirs();
    let capture_root = capture_dir();
    let mut tasks: Vec<Task> = Vec::new();
    for root in &tasks_roots {
        for task in scan_tasks(root) {
            // The same slug in two trees is one task; the first tree wins.
            if tasks.iter().any(|seen| seen.slug == task.slug) {
                continue;
            }
            tasks.push(task);
        }
    }
    let (bundles, casts) = scan_bundles(&capture_root);
    let items = crate::priority::items(spool);

    for task in &mut tasks {
        task.git = task.paths.iter().map(|path| git_ref(path)).collect();
        attach_approvals(task, &items);
        attach_evidence(task, &bundles, &casts);
        // A PR number the doc cites is a PR whose branch and title a capture may
        // know; when no capture knows it, the number is still worth showing.
        let cited = std::mem::take(&mut task.pr_numbers_only);
        for number in cited {
            match bundles
                .iter()
                .flat_map(|bundle| bundle.prs.iter())
                .find(|pr| pr.number == number)
                .cloned()
            {
                Some(pr) => task.prs.push(pr),
                None => task.pr_numbers_only.push(number),
            }
        }
        // The same pull request can arrive twice: cited by the doc and joined
        // from a capture's `prs.txt`.
        let mut seen: Vec<u32> = Vec::new();
        task.prs.retain(|pr| {
            let fresh = !seen.contains(&pr.number);
            seen.push(pr.number);
            fresh
        });
        for pr in &task.prs {
            task.pr_numbers_only.retain(|number| *number != pr.number);
        }
        task.prs.sort_by_key(|pr| std::cmp::Reverse(pr.number));
    }

    // Priority first, then newest task, because the dated slugs sort by time.
    tasks.sort_by(|a, b| {
        priority_rank(&a.priority)
            .cmp(&priority_rank(&b.priority))
            .then_with(|| b.opened.cmp(&a.opened))
            .then_with(|| b.slug.cmp(&a.slug))
    });

    // Which worktrees have a task is a fact about the host, not about the filter:
    // compute it from every task before `q` narrows the table.
    let all_paths: Vec<String> = tasks
        .iter()
        .flat_map(|task| task.paths.iter().cloned())
        .collect();

    let needle = q.trim().to_ascii_lowercase();
    let matched: Vec<Task> = tasks
        .into_iter()
        .filter(|task| {
            needle.is_empty()
                || task.slug.to_ascii_lowercase().contains(&needle)
                || task.title.to_ascii_lowercase().contains(&needle)
                || task.status.to_ascii_lowercase().contains(&needle)
                || task
                    .git
                    .iter()
                    .any(|state| state.branch.to_ascii_lowercase().contains(&needle))
                || task
                    .paths
                    .iter()
                    .any(|path| path.to_ascii_lowercase().contains(&needle))
        })
        .collect();

    let mut unclaimed: Vec<Unclaimed> = Vec::new();
    for bundle in &bundles {
        for (index, path) in bundle.session_paths.iter().enumerate() {
            if path.is_empty() || path_claimed(&all_paths, path) {
                continue;
            }
            let branch = bundle
                .sessions
                .get(index)
                .map(|session| session.branch.clone())
                .unwrap_or_default();
            match unclaimed
                .iter_mut()
                .find(|row| &row.path == path && row.branch == branch)
            {
                Some(row) => {
                    if !row.bundles.contains(&bundle.name) {
                        row.bundles.push(bundle.name.clone());
                    }
                }
                None => unclaimed.push(Unclaimed {
                    path: path.clone(),
                    branch,
                    bundles: vec![bundle.name.clone()],
                }),
            }
        }
    }
    unclaimed.sort_by(|a, b| b.bundles.len().cmp(&a.bundles.len()));

    let counts = Counts {
        tasks: matched.len(),
        matched: matched.len().min(limit),
        with_git: matched.iter().filter(|t| !t.git.is_empty()).count(),
        with_logs: matched.iter().filter(|t| !t.logs.is_empty()).count(),
        with_prs: matched.iter().filter(|t| !t.prs.is_empty() || !t.pr_numbers_only.is_empty()).count(),
        pending_approvals: {
            let mut seen: Vec<&str> = Vec::new();
            let mut count = 0;
            for approval in matched.iter().flat_map(|task| task.approvals.iter()) {
                if seen.contains(&approval.id.as_str()) {
                    continue;
                }
                seen.push(approval.id.as_str());
                if matches!(approval.state.as_str(), "pending" | "approved" | "running") {
                    count += 1;
                }
            }
            count
        },
        unclaimed: unclaimed.len(),
    };

    View {
        scanned_at: now_stamp(),
        tasks_dir: tasks_roots
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        capture_dir: capture_root.display().to_string(),
        q: q.to_string(),
        limit,
        counts,
        tasks: matched.into_iter().take(limit).collect(),
        unclaimed,
    }
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

// ── serving the files the page links ────────────────────────────────────────

/// Read a file the task page links, but only from the two directories the page
/// itself reads. Both sides are canonicalized, so `..` cannot walk out of them.
pub fn read_allowed(raw: &str, limit: u64) -> Result<(String, String), String> {
    let path = expand_path(raw);
    let canon = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut roots: Vec<PathBuf> = tasks_dirs();
    roots.push(capture_dir());
    let allowed = roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| canon.starts_with(&root));
    if !allowed {
        let names: Vec<String> = roots
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        return Err(format!(
            "{} is outside the task and capture directories ({})",
            canon.display(),
            names.join(", ")
        ));
    }
    let meta = fs::metadata(&canon).map_err(|error| error.to_string())?;
    if meta.is_dir() {
        return Err(format!("{} is a directory", canon.display()));
    }
    if meta.len() > limit {
        return Err(format!(
            "{} is {} bytes, over the {limit} byte limit",
            canon.display(),
            meta.len()
        ));
    }
    let bytes = fs::read(&canon).map_err(|error| error.to_string())?;
    Ok((
        canon.display().to_string(),
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

// ── the page ────────────────────────────────────────────────────────────────

fn escape(raw: &str) -> String {
    crate::priority::html_escape(raw)
}

fn url_encode(raw: &str) -> String {
    urlencoding::encode(raw).into_owned()
}

fn badge(state: &str) -> String {
    let color = match state {
        "passed" | "done" | "DONE" | "APPROVED" => "#0f0",
        "failed" | "error" | "rejected" => "#f66",
        "running" => "#ffcc00",
        "approved" => "#3cf",
        "pending" | "open" | "OPEN" | "IN PROGRESS" => "#ffcc00",
        _ => "#8b949e",
    };
    format!(
        "<span class=\"badge\" style=\"border-color:{color};color:{color}\">{}</span>",
        escape(state)
    )
}

fn file_link(base: &str, path: &str, label: &str) -> String {
    format!(
        "<a href=\"{base}/surface/file?path={}\">{}</a>",
        url_encode(path),
        escape(label)
    )
}

fn render_git(task: &Task) -> String {
    if task.git.is_empty() {
        return "<span class=\"dim\">no path named</span>".to_string();
    }
    task.git
        .iter()
        .map(|state| {
            let branch = if state.branch.is_empty() {
                "<span class=\"dim\">not a checkout</span>".to_string()
            } else {
                format!("<code>{}</code>", escape(&state.branch))
            };
            let repo = if state.worktree_of.is_empty() {
                String::new()
            } else {
                format!(
                    " <span class=\"dim\">worktree of {}</span>",
                    escape(&state.worktree_of)
                )
            };
            let missing = if state.exists {
                String::new()
            } else {
                " <span class=\"warn\">missing</span>".to_string()
            };
            format!(
                "{branch}{repo}<div class=\"path\">{}{missing}</div>",
                escape(&state.path)
            )
        })
        .collect::<Vec<_>>()
        .join("<div class=\"sep\"></div>")
}

fn render_prs(task: &Task) -> String {
    if task.prs.is_empty() && task.pr_numbers_only.is_empty() {
        return "<span class=\"dim\">—</span>".to_string();
    }
    let mut rows: Vec<String> = task
        .prs
        .iter()
        .map(|pr| {
            format!(
                "<div class=\"pr\">#{number} <code>{branch}</code></div><div class=\"dim\">{title}</div>",
                number = pr.number,
                branch = escape(&pr.branch),
                title = escape(&pr.title)
            )
        })
        .collect();
    for number in &task.pr_numbers_only {
        rows.push(format!(
            "<div class=\"pr\">#{number} <span class=\"dim\">cited in the task, no branch in any capture</span></div>"
        ));
    }
    rows.join("")
}

fn render_logs(task: &Task, base: &str) -> String {
    if task.logs.is_empty() {
        return "<span class=\"dim\">—</span>".to_string();
    }
    task.logs
        .iter()
        .take(3)
        .map(|hit| {
            let mut out = String::new();
            if !hit.dir.is_empty() && Path::new(&hit.dir).is_dir() {
                let capture = format!("{}/capture.txt", hit.dir);
                let label = if Path::new(&capture).is_file() {
                    format!("{} → capture.txt", hit.bundle)
                } else {
                    hit.bundle.clone()
                };
                out.push_str(&format!(
                    "<div>{}</div>",
                    file_link(base, &capture, &label)
                ));
            }
            if !hit.captured_at.is_empty() {
                out.push_str(&format!(
                    "<div class=\"dim\">{}</div>",
                    escape(&hit.captured_at)
                ));
            }
            for cast in &hit.casts {
                out.push_str(&format!(
                    "<div>{}</div>",
                    file_link(base, cast, "run recording (.cast)")
                ));
            }
            if !hit.sessions.is_empty() {
                let agents: Vec<String> = hit
                    .sessions
                    .iter()
                    .map(|session| {
                        let agent = if session.agent.is_empty() {
                            "tmux".to_string()
                        } else {
                            session.agent.clone()
                        };
                        // A hit that matched by path has no branch: name the pane
                        // instead of printing an empty code span.
                        let where_ = if session.branch.is_empty() {
                            session.target.clone()
                        } else {
                            session.branch.clone()
                        };
                        format!("{} <code>{}</code>", escape(&agent), escape(&where_))
                    })
                    .filter(|line| !line.trim().is_empty())
                    .collect();
                out.push_str(&format!(
                    "<div class=\"dim\">{}</div>",
                    agents.join(" · ")
                ));
            }
            out
        })
        .collect::<Vec<_>>()
        .join("<div class=\"sep\"></div>")
}

/// The queue side of the chain. A repository the doc cites can be named by one
/// paste or by a thousand, so the cell counts per repository and links to the
/// filtered queue instead of listing rows: the count is the signal, the queue is
/// where a decision happens.
fn render_approvals(task: &Task, base: &str) -> String {
    if task.approvals.is_empty() {
        return "<span class=\"dim\">no paste links this repo</span>".to_string();
    }
    let mut by_repo: BTreeMap<&str, Vec<&Approval>> = BTreeMap::new();
    for approval in &task.approvals {
        by_repo.entry(approval.repo.as_str()).or_default().push(approval);
    }
    by_repo
        .into_iter()
        .map(|(repo, approvals)| {
            let pending = approvals.iter().filter(|a| a.state == "pending").count();
            let decided: Vec<&&Approval> = approvals
                .iter()
                .filter(|a| matches!(a.state.as_str(), "approved" | "running" | "passed" | "failed"))
                .collect();
            let live = decided
                .iter()
                .take(2)
                .map(|approval| {
                    format!(
                        "<div>{}-<a href=\"{base}/paste/{id}\">{state}</a></div>",
                        badge(&approval.state),
                        base = base,
                        id = escape(&approval.id),
                        state = escape(&approval.state)
                    )
                })
                .collect::<String>();
            format!(
                "<div>{count} paste(s) link <a href=\"{base}/priority?repo={enc}\">{repo}</a></div><div class=\"dim\">{pending} pending{more}</div>{live}",
                count = approvals.len(),
                base = base,
                enc = url_encode(&repo_pair(repo).unwrap_or_else(|| repo.to_string())),
                repo = escape(&repo_pair(repo).unwrap_or_else(|| repo.to_string())),
                pending = pending,
                more = if decided.is_empty() {
                    String::new()
                } else {
                    format!(" · {} decided", decided.len())
                },
                live = live
            )
        })
        .collect::<Vec<_>>()
        .join("<div class=\"sep\"></div>")
}

pub fn render_page(base_path: &str, view: &View) -> String {
    let base = base_path.trim_end_matches('/').to_string();
    let rows = view
        .tasks
        .iter()
        .map(|task| {
            let title = if task.title == task.slug {
                escape(&task.slug)
            } else {
                format!("{}<div class=\"slug\">{}</div>", escape(&task.title), escape(&task.slug))
            };
            let priority = if task.priority.is_empty() {
                String::new()
            } else {
                format!(" {} ", badge(&task.priority))
            };
            let status = if task.status.is_empty() {
                String::new()
            } else {
                format!(" {}", badge(&task.status))
            };
            format!(
                "<tr><td>{priority}{title}{status}<div class=\"path\">{file}</div></td><td>{git}</td><td>{prs}</td><td>{logs}</td><td>{approvals}</td></tr>",
                priority = priority,
                title = title,
                status = status,
                file = file_link(&base, &task.file, "task doc"),
                git = render_git(task),
                prs = render_prs(task),
                logs = render_logs(task, &base),
                approvals = render_approvals(task, &base),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let unclaimed = if view.unclaimed.is_empty() {
        String::new()
    } else {
        let rows = view
            .unclaimed
            .iter()
            .take(40)
            .map(|row| {
                format!(
                    "<tr><td><code>{branch}</code></td><td class=\"path\">{path}</td><td class=\"dim\">{bundles} {count} bundle(s)</td></tr>",
                    branch = escape(&row.branch),
                    path = escape(&row.path),
                    bundles = if row.bundles.len() == 1 {
                        escape(&row.bundles[0])
                    } else {
                        format!("{} … {}", escape(&row.bundles[0]), escape(row.bundles.last().unwrap()))
                    },
                    count = row.bundles.len()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            r#"<h2>Worktrees no task names</h2>
<p class="dim">Sessions a capture saw whose path nothing in {tasks_dir} mentions. These are the branches that are being worked on without a task doc — the gap this view exists to make visible.</p>
<table><tr><th>branch</th><th>path</th><th>captures</th></tr>{rows}</table>"#,
            tasks_dir = escape(&view.tasks_dir)
        )
    };

    let shown = format!(
        "{} of {} tasks{}",
        view.counts.matched,
        view.counts.tasks,
        if view.counts.tasks > view.counts.matched {
            format!(" — <a href=\"?q={q}&limit={next}\">show more</a>", q = url_encode(&view.q), next = view.limit * 2)
        } else {
            String::new()
        }
    );

    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8">
<title>Task chain — task → logs → git → PR → approval</title>
<style>
body{{font-family:monospace;max-width:1400px;margin:20px auto;padding:20px;background:#0a0a0a;color:#ddd}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;font-size:20px}}
h2{{color:#0f0;font-size:16px;margin-top:28px}}
.nav{{background:#111;padding:10px;margin:10px 0;border:1px solid #0f0}}
.chain{{color:#8b949e;font-size:12px;margin:6px 0 14px 0}}
.chain b{{color:#0f0;font-weight:normal}}
table{{width:100%;border-collapse:collapse;font-size:12px}}
th{{text-align:left;color:#0f0;border-bottom:1px solid #333;padding:6px;font-weight:normal}}
td{{border-bottom:1px solid #1c1c1c;padding:6px;vertical-align:top}}
.badge{{border:1px solid;border-radius:3px;padding:0 4px;font-size:10px;white-space:nowrap}}
.dim{{color:#666;font-size:11px}}
.path{{color:#555;font-size:10px;word-break:break-all}}
.warn{{color:#f66;font-size:10px}}
.slug{{color:#8b949e;font-size:10px}}
.pr{{color:#3cf}}
.sep{{height:6px}}
form{{margin:10px 0}}
input{{background:#161b22;color:#ddd;border:1px solid #30363d;padding:4px 8px;font-family:monospace}}
</style></head><body>
<div class="nav"><a href="{base}/">🏠 Home</a> <a href="{base}/browse">📚 Browse</a> <a href="{base}/priority">🚦 Priority</a> <a href="{base}/cids">🔗 CID refs</a> <a href="{base}/api/tasks">JSON</a></div>
<h1>Task chain</h1>
<div class="chain"><b>task</b> → chat / capture logs → <b>worktree branch</b> → pull request → <b>approval</b> · every join is a file read: task docs, <code>context/sessions.json</code>, <code>.git/HEAD</code>, <code>context/*.prs.txt</code>, the priority journal</div>
<div class="dim">{scanned} tasks · {with_git} name a worktree · {with_logs} appear in a capture · {with_prs} cite a PR · {pending} open approval(s) · {unclaimed_n} unclaimed worktree(s) · read {tasks_dir} and {capture_dir} at {at}</div>
<form method="get"><input name="q" value="{q}" placeholder="filter slug, status, branch, path" size="40"> <input type="hidden" name="limit" value="{limit}"> <button type="submit">filter</button> <span class="dim">{shown}</span></form>
<table>
<tr><th style="width:22%">task</th><th style="width:20%">worktree / branch</th><th style="width:16%">pull request</th><th style="width:24%">logs</th><th style="width:14%">approval</th></tr>
{rows}
</table>
{unclaimed}
</body></html>"#,
        scanned = view.counts.tasks,
        with_git = view.counts.with_git,
        with_logs = view.counts.with_logs,
        with_prs = view.counts.with_prs,
        pending = view.counts.pending_approvals,
        unclaimed_n = view.counts.unclaimed,
        tasks_dir = escape(&view.tasks_dir),
        capture_dir = escape(&view.capture_dir),
        at = escape(&view.scanned_at),
        q = escape(&view.q),
        limit = view.limit,
        shown = shown,
        rows = rows,
        unclaimed = unclaimed,
        base = base,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Task: tile the priority queue\n- **Name:** 2026-11-01-example\n- **Priority:** P0 — run first\n- **Status:** IN PROGRESS — the feed is live\n- **Opened:** 2026-11-01\n- **Repo/scripts:** `/mnt/data1/twitterstorm/worktrees/host-ops-20261030` (`scripts/x.sh`)\n\nPR #594 and #12 are not PRs.\nSee PR #590.\n";

    #[test]
    fn fields_survive_the_doc_decoration() {
        let map = fields(DOC);
        assert_eq!(map.get("priority").map(String::as_str), Some("P0 — run first"));
        assert_eq!(map.get("opened").map(String::as_str), Some("2026-11-01"));
        assert_eq!(map.get("name").map(String::as_str), Some("2026-11-01-example"));
    }

    #[test]
    fn headlines_stop_at_the_dash() {
        assert_eq!(headline("IN PROGRESS — the feed is live"), "IN PROGRESS");
        assert_eq!(headline("open"), "open");
    }

    #[test]
    fn pr_refs_are_the_ones_the_text_calls_prs() {
        // `#594` and `#12` are only numbered lines; `PR #590` is the citation.
        assert_eq!(pr_refs(DOC), vec![594, 590]);
        // A list continues: `PRs #589/#590` is two pull requests.
        assert_eq!(pr_refs("PRs #589/#590 landed"), vec![589, 590]);
    }

    #[test]
    fn head_parsing_handles_branches_and_detached() {
        assert_eq!(parse_head("ref: refs/heads/feat/x\n").as_deref(), Some("feat/x"));
        assert_eq!(
            parse_head("5a8262519d0b\n").as_deref(),
            Some("detached@5a82625")
        );
        assert_eq!(parse_head("garbage"), None);
    }

    #[test]
    fn pr_lines_parse_the_legacy_capture_format() {
        let pr = parse_pr_line("    #594 buffy/host-ops-scripts-20261030 feat(ops): nix-GC audit").unwrap();
        assert_eq!(pr.number, 594);
        assert_eq!(pr.branch, "buffy/host-ops-scripts-20261030");
        assert!(pr.title.starts_with("feat(ops)"));
        assert!(parse_pr_line("no number here").is_none());
    }

    #[test]
    fn cast_names_carry_the_task_slug() {
        assert_eq!(
            cast_slug("capture-task-2026-11-12-b4-nspawn-boot-20261113_141424_b3dfbfbd.cast").as_deref(),
            Some("2026-11-12-b4-nspawn-boot")
        );
        assert_eq!(cast_slug("capture-20260608_083514.txt"), None);
    }

    #[test]
    fn quoted_paths_ignore_prose_and_files() {
        // Only the backticked absolute path is a candidate; the inline script is
        // in the same span and is not a directory.
        let paths = quoted_paths("see `/tmp` and `/nonexistent/nope` and `relative/path`");
        assert_eq!(paths, vec!["/tmp".to_string()]);
    }

    #[test]
    fn a_session_under_a_task_path_is_claimed() {
        assert!(path_claimed(&["/a/b".into()], "/a/b/c"));
        assert!(path_claimed(&["/a/b/c".into()], "/a/b"));
        assert!(!path_claimed(&["/a/b".into()], "/a/bc"));
    }

    #[test]
    fn cited_repos_come_out_as_owner_name() {
        let repos = cited_repos(
            "see https://github.com/mfng/tracker/issues/292 and git@github.com:a/b.git\n",
        );
        assert_eq!(repos, vec!["mfng/tracker".to_string(), "a/b".to_string()]);
    }

    #[test]
    fn a_link_reduces_to_owner_name() {
        assert_eq!(repo_pair("mfng/tracker").as_deref(), Some("mfng/tracker"));
        assert_eq!(
            repo_pair("https://github.com/mfng/tracker").as_deref(),
            Some("mfng/tracker")
        );
        assert_eq!(
            repo_pair("git@github.com:mfng/tracker.git").as_deref(),
            Some("mfng/tracker")
        );
        // Only the name is not a repository.
        assert_eq!(repo_pair("tracker"), None);
    }

    #[test]
    fn a_title_date_is_an_opening_date() {
        assert_eq!(date_in_title("20261114 - SheafAxioms").as_deref(), Some("2026-11-14"));
        assert_eq!(date_in_title("2026-11-14 - x").as_deref(), Some("2026-11-14"));
        assert_eq!(date_in_title("fix the login"), None);
        assert_eq!(date_in_title("202611 - short"), None);
    }

    #[test]
    fn tasks_dir_list_skips_blanks_and_repeats() {
        let dirs = split_dirs(":/a/tasks:: /b/tasks :/a/tasks:");
        assert_eq!(dirs, vec![PathBuf::from("/a/tasks"), PathBuf::from("/b/tasks")]);
    }

    #[test]
    fn aggregate_indexes_are_not_tasks() {
        assert!(!is_task_doc("# Open issues\n\n| id | title |\n"));
        assert!(is_task_doc("# Task: x\n"));
        assert!(is_task_doc("- **Name:** y\n"));
    }

    #[test]
    fn read_allowed_refuses_paths_outside_the_two_roots() {
        let error = read_allowed("/etc/passwd", FILE_LIMIT).unwrap_err();
        assert!(error.contains("outside"), "{error}");
        let error = read_allowed("/etc/hostname", FILE_LIMIT).unwrap_err();
        assert!(error.contains("outside"), "{error}");
    }
}
