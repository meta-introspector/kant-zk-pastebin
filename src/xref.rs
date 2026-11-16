//! xref — one graph over the six things the pastebin already knows.
//!
//! `/tasks` follows a task out to git, captures and approvals. The
//! `task-attachments` tile answers which pastes were written for a task. Both
//! stop at their own edge. This module joins them into a single view:
//!
//!   paste  → task          the slug (`task-attachments` cache), or — when the
//!                          paste never spells it — a pull request or a
//!                          repository that exactly one doc claims
//!   paste  → repo / pull / commit / CID   the priority scan's `Links`
//!   task   → repo / pull / commit         the doc's `Repo:` lines and PR numbers
//!   task   → chat          capture bundles (`context/sessions.json`) and
//!                          `capture-task-<slug>-*.cast` recordings
//!   paste  → chat          a paste whose title or filename names a bundle
//!   chat   → pull          the bundle's `context/*.prs.txt` (via `/tasks`)
//!
//! Nothing here fetches, opens a socket or shells out: every edge is a file
//! read of something already on this host. What it cannot know it says so —
//! a pull request's review state, a commit's contents and whether a branch is
//! ahead are all outside the pastebin, and the page prints "state unknown"
//! rather than a guess.
//!
//! Two products come out of it: the page (`/xref`) and the plan (`/xref/plan`,
//! also written to `<spool>/.priority/xref-plan.md`), which is the queue a
//! person would work through — per task, strongest priority first, with the one
//! next action the evidence supports.
//!
//! The third product is quieter: `<spool>/.priority/xref-posts.json` maps a
//! paste to the task it belongs to, so the priority queue can say which task a
//! paste it is asking about was written for. That file is written here, read by
//! `priority::items`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::priority::{html_escape, Item};
use crate::surface::{self, Task};
use crate::task_attachments::{self, Post};

/// Unclaimed references the plan lists. A list of everything is not a plan.
const ORPHANS_SHOWN: usize = 40;

/// How much of a task doc the project filter reads. Docs are a few KB; this is
/// a ceiling, so a 40 MB `TASK.md` cannot make a request slow.
const DOC_LIMIT: u64 = 512 * 1024;

const POSTS_MAP: &str = "xref-posts.json";
const PLAN: &str = "xref-plan.md";

// ── the graph ───────────────────────────────────────────────────────────────

/// A pull request or a commit: an `owner/repo` plus the thing pinned inside it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Ref {
    /// `owner/repo#12` for a pull request, `owner/repo@abc1234` for a commit,
    /// `path@branch` for a worktree's `HEAD`.
    pub id: String,
    /// `pull`, `commit` or `branch`: three different claims, and the counts keep
    /// them apart.
    pub kind: String,
    pub repo: String,
    pub reference: String,
    /// How the row knows, joined when several sources agree: `doc`, `post`,
    /// `capture bundle`.
    pub source: String,
}

/// An IPFS object a paste points at, or the paste's own record CID.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Cid {
    pub cid: String,
    /// `dir`, `block`, or `record` for the paste's own CID.
    pub kind: String,
    pub post: String,
}

/// A chat: one capture bundle, or one task-run recording.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Chat {
    pub bundle: String,
    pub branch: String,
    pub agent: String,
    /// `capture bundle`, `run recording`, or `post names the bundle`.
    pub via: String,
}

/// One task and everything joined to it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Row {
    pub slug: String,
    pub title: String,
    pub priority: String,
    pub status: String,
    pub opened: String,
    pub file: String,
    pub repos: Vec<String>,
    pub prs: Vec<Ref>,
    pub commits: Vec<Ref>,
    /// Worktree `HEAD`s: a branch is not a commit, so it is not counted as one.
    pub branches: Vec<Ref>,
    pub cids: Vec<Cid>,
    pub chats: Vec<Chat>,
    pub posts: Vec<Post>,
    /// Posts filed against the task, shown or not.
    pub post_count: usize,
    /// The single next action the evidence supports.
    pub next: String,
}

/// A reference some paste cites that no task claims: the part of the backlog
/// nobody has written a task for.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Orphan {
    /// `repo`, `pull`, `commit` or `cid`.
    pub kind: String,
    pub id: String,
    pub posts: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Counts {
    pub tasks: usize,
    pub matched: usize,
    pub posts: usize,
    pub repos: usize,
    pub prs: usize,
    pub commits: usize,
    pub branches: usize,
    pub cids: usize,
    pub chats: usize,
    pub with_posts: usize,
    pub with_prs: usize,
    pub orphans: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Graph {
    pub scanned_at: String,
    pub spool: String,
    pub q: String,
    pub project: String,
    pub counts: Counts,
    pub tasks: Vec<Row>,
    pub orphans: Vec<Orphan>,
    pub plan_path: String,
}

// ── collecting the sources ──────────────────────────────────────────────────

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn state_dir(spool: &str) -> std::path::PathBuf {
    crate::priority::state_dir(spool)
}

/// One line of the spool index: enough for the chat join and for titles, with
/// no file opened.
#[derive(Default)]
struct IndexLine {
    title: String,
    filename: String,
    cid: Option<String>,
}

fn index_lines(spool: &str) -> BTreeMap<String, IndexLine> {
    let mut out = BTreeMap::new();
    let Ok(text) = fs::read_to_string(Path::new(spool).join("index.jsonl")) else {
        return out;
    };
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = value.get("id").and_then(Value::as_str) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        out.insert(
            id.to_string(),
            IndexLine {
                title: value
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                filename: value
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                cid: value
                    .get("cid")
                    .and_then(Value::as_str)
                    .map(|cid| cid.to_string()),
            },
        );
    }
    out
}

/// The task doc's own text, for the project filter: a doc that names
/// `solfunmeme` in prose is a solfunmeme task even when its slug is not.
fn doc_text(file: &str) -> String {
    let path = Path::new(file);
    match fs::metadata(path) {
        Ok(meta) if meta.len() <= DOC_LIMIT => fs::read_to_string(path).unwrap_or_default(),
        _ => String::new(),
    }
}

/// A commit a doc names in prose: `commit 5739532`, `(commit abc1234)`. Only a
/// hex token immediately after the word `commit` counts — a witness hash in a
/// table, a `sha256:` prefix or a bare hash in prose is not a commit, and the
/// page would be lying if it said so.
fn prose_commits(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let words: Vec<&str> = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';' | '<' | '>')       })
        .filter(|word| !word.is_empty())
        .collect();
    for pair in words.windows(2) {
        let word = pair[0].trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if !word.eq_ignore_ascii_case("commit") && !word.eq_ignore_ascii_case("commits") {
            continue;
        }
        let token = pair[1].trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if token.len() < 7 || token.len() > 40 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

// ── merging ─────────────────────────────────────────────────────────────────

/// The same reference from two sources is one reference whose provenance is
/// both: a PR the doc cites and a paste links is stronger than either alone.
fn add_ref(list: &mut Vec<Ref>, item: Ref) {
    if item.id.is_empty() {
        return;
    }
    if let Some(seen) = list.iter_mut().find(|seen| seen.id == item.id) {
        for part in item.source.split(", ").filter(|p| !p.is_empty()) {
            if !seen.source.split(", ").any(|have| have == part) {
                if !seen.source.is_empty() {
                    seen.source.push_str(", ");
                }
                seen.source.push_str(part);
            }
        }
        return;
    }
    list.push(item);
}

fn add_cid(list: &mut Vec<Cid>, item: Cid) {
    if item.cid.is_empty() {
        return;
    }
    if list.iter().any(|seen| seen.cid == item.cid && seen.post == item.post) {
        return;
    }
    list.push(item);
}

fn add_chat(list: &mut Vec<Chat>, item: Chat) {
    if item.bundle.is_empty() {
        return;
    }
    if list
        .iter()
        .any(|seen| seen.bundle == item.bundle && seen.branch == item.branch && seen.via == item.via)
    {
        return;
    }
    list.push(item);
}

fn pr_number(reference: &str) -> u32 {
    reference.parse::<u32>().unwrap_or(0)
}

// ── the next action ─────────────────────────────────────────────────────────

/// What a person should do with this task next, from the evidence alone.
///
/// The order is deliberately the order of the blockers: a decision already
/// waiting outranks a rerun, a rerun outranks a review, and a review outranks
/// "nothing to do". Nothing here invents work — a task with no evidence says
/// exactly which evidence is missing.
fn next_action(
    task: &Task,
    prs: &[Ref],
    cids: &[Cid],
    chats: &[Chat],
    posts: &[Post],
    items: &BTreeMap<String, Item>,
) -> String {
    if let Some(approval) = task.approvals.iter().find(|approval| {
        matches!(
            approval.state.as_str(),
            "pending" | "approved" | "running"
        )
    }) {
        return format!(
            "decide {} ({}){}",
            approval.id,
            approval.state,
            if approval.guess {
                " — matched by repo name, not by a path"
            } else {
                ""
            }
        );
    }

    for post in posts {
        let Some(item) = items.get(&post.id) else {
            continue;
        };
        let Some(run) = &item.last_run else {
            continue;
        };
        if matches!(run.state.as_str(), "failed" | "error") {
            return format!(
                "rerun {} — its last {} run {}",
                post.id,
                if run.recipe.is_empty() {
                    "recipe"
                } else {
                    &run.recipe
                },
                run.state
            );
        }
    }

    if posts.is_empty() && prs.is_empty() && cids.is_empty() {
        let mut missing: Vec<&str> = Vec::new();
        if task.paths.is_empty() {
            missing.push("no worktree path");
        }
        if chats.is_empty() {
            missing.push("no capture");
        }
        if missing.is_empty() {
            return "no post, pull request or CID names it".into();
        }
        return format!("no evidence yet ({})", missing.join(", "));
    }

    if !prs.is_empty() && task.git.is_empty() {
        return format!(
            "review {} from outside — no local worktree names it, so branch state is unknown",
            prs[0].id
        );
    }
    if !prs.is_empty() {
        return format!("review {} — state unknown, the pastebin holds no PR state", prs[0].id);
    }
    if !chats.is_empty() && posts.is_empty() {
        return format!(
            "read the capture ({}) — no paste names the task yet",
            chats[0].bundle
        );
    }
    format!("{} post(s) filed, nothing pending", posts.len())
}

// ── the build ───────────────────────────────────────────────────────────────

/// Whether a row answers `project`. Case-insensitive, and matched against the
/// fields a reader would search by, plus the doc body — `solfunmeme` appears in
/// prose far more often than in a slug.
fn project_hit(row: &Row, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let in_text = |text: &str| text.to_ascii_lowercase().contains(needle);
    in_text(&row.slug)
        || in_text(&row.title)
        || in_text(&row.status)
        || row.repos.iter().any(|repo| in_text(repo))
        || row.prs.iter().any(|pr| in_text(&pr.id))
        || row.commits.iter().any(|commit| in_text(&commit.id))
        || in_text(&doc_text(&row.file))
}

/// Whether a row answers `q`: the same fields, before the project filter.
fn query_hit(row: &Row, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let in_text = |text: &str| text.to_ascii_lowercase().contains(needle);
    in_text(&row.slug) || in_text(&row.title) || in_text(&row.status) || in_text(&row.file)
}

/// Build the graph. Four reads, all of them of things already scanned:
/// `/tasks` (task docs, captures, git HEAD, the queue), the priority scan
/// (per-paste links), the tile's cached attachment walk (paste → task) and the
/// spool index (titles and filenames).
/// What one task doc claims, read once: its repositories, its pull requests,
/// and the doc's own text and links. The claims are what let a paste that never
/// spells the slug attach to the task it was written for.
struct Claim {
    doc: String,
    links: crate::priority::Links,
    repos: BTreeSet<String>,
    prs: BTreeSet<String>,
}

fn claim_of(task: &Task) -> Claim {
    let doc = doc_text(&task.file);
    let links = crate::priority::extract(&doc);
    let doc_repo = task.repos.first().cloned().unwrap_or_default();
    let mut repos: BTreeSet<String> = task.repos.iter().cloned().collect();
    let mut prs: BTreeSet<String> = BTreeSet::new();
    for pr in &task.prs {
        prs.insert(format!("{doc_repo}#{}", pr.number));
    }
    for number in &task.pr_numbers_only {
        prs.insert(format!("{doc_repo}#{number}"));
    }
    for gh in &links.github {
        match gh.kind.as_str() {
            "pull" => match &gh.reference {
                Some(number) => {
                    prs.insert(format!("{}#{number}", gh.repo));
                }
                None => {
                    repos.insert(gh.repo.clone());
                }
            },
            _ => {
                repos.insert(gh.repo.clone());
            }
        }
    }
    Claim {
        doc,
        links,
        repos,
        prs,
    }
}

pub fn build(spool: &str, q: &str, project: &str, limit: usize) -> Graph {
    let view = surface::build(spool, "", 1000);
    let items: BTreeMap<String, Item> = crate::priority::items(spool)
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect();
    let attach = task_attachments::cache();
    let (bundles, casts) = surface::scan_bundles(&surface::capture_dir());
    let index = index_lines(spool);

    // What each doc claims, then who owns each claim. A pull request and a
    // repository are only a join when exactly one doc claims them: `mfng/tracker`
    // is named by 33 tasks, and attaching every paste that cites it to all 33
    // would be a fan-out dressed up as evidence.
    let claims: Vec<Claim> = view.tasks.iter().map(claim_of).collect();
    let mut by_pr: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut by_repo: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (owner, claim) in claims.iter().enumerate() {
        for pr in &claim.prs {
            by_pr.entry(pr.as_str()).or_default().push(owner);
        }
        for repo in &claim.repos {
            by_repo.entry(repo.as_str()).or_default().push(owner);
        }
    }

    // Paste id → the tasks it belongs to, with the rule that joined it. A paste
    // that names a PR is joined by the PR first; only when no PR decides it does
    // its repository get a say, so one strong join is never widened by a weak.
    let mut linked: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
    for (id, item) in &items {
        let mut joined = false;
        for gh in &item.links.github {
            if gh.kind != "pull" {
                continue;
            }
            let Some(number) = &gh.reference else {
                continue;
            };
            let key = format!("{}#{number}", gh.repo);
            if let Some(owners) = by_pr.get(key.as_str()) {
                if owners.len() == 1 {
                    linked
                        .entry(owners[0])
                        .or_default()
                        .push((id.clone(), format!("cites {key}, the doc's own pull request")));
                    joined = true;
                }
            }
        }
        if joined {
            continue;
        }
        for gh in &item.links.github {
            if matches!(gh.kind.as_str(), "pull" | "commit") {
                continue;
            }
            if let Some(owners) = by_repo.get(gh.repo.as_str()) {
                if owners.len() == 1 {
                    linked
                        .entry(owners[0])
                        .or_default()
                        .push((id.clone(), format!("cites {}, the only doc that names it", gh.repo)));
                }
            }
        }
    }

    let mut rows: Vec<Row> = Vec::new();
    let mut claimed: BTreeSet<String> = BTreeSet::new();

    for (owner, task) in view.tasks.iter().enumerate() {
        let claim = &claims[owner];
        let mut posts: Vec<Post> = attach
            .matched
            .iter()
            .find(|task_posts| task_posts.slug == task.slug)
            .map(|task_posts| task_posts.posts.clone())
            .unwrap_or_default();
        let mut seen: BTreeSet<String> = posts.iter().map(|post| post.id.clone()).collect();
        for (id, reason) in linked.get(&owner).cloned().unwrap_or_default() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let line = index.get(&id);
            posts.push(Post {
                title: line.map(|line| line.title.clone()).unwrap_or_default(),
                cid: line.and_then(|line| line.cid.clone()),
                id,
                reason,
            });
        }
        posts.sort_by(|a, b| b.id.cmp(&a.id));

        let mut row = Row {
            slug: task.slug.clone(),
            title: task.title.clone(),
            priority: task.priority.clone(),
            status: task.status.clone(),
            opened: task.opened.clone(),
            file: task.file.clone(),
            ..Row::default()
        };
        let mut repos: BTreeSet<String> = claim.repos.clone();
        let doc_repo = task.repos.first().cloned().unwrap_or_default();

        // The doc's own claims.
        for pr in &task.prs {
            add_ref(
                &mut row.prs,
                Ref {
                    id: format!("{doc_repo}#{}", pr.number),
                    kind: "pull".into(),
                    repo: doc_repo.clone(),
                    reference: pr.number.to_string(),
                    source: "capture bundle".into(),
                },
            );
        }
        for number in &task.pr_numbers_only {
            add_ref(
                &mut row.prs,
                Ref {
                    id: format!("{doc_repo}#{number}"),
                    kind: "pull".into(),
                    repo: doc_repo.clone(),
                    reference: number.to_string(),
                    source: "doc".into(),
                },
            );
        }
        // A worktree the doc names contributes its branch, which is a fact about
        // the checkout, not a commit: the two are counted apart.
        for git in &task.git {
            if !git.branch.is_empty() {
                add_ref(
                    &mut row.branches,
                    Ref {
                        id: format!("{}@{}", git.path, git.branch),
                        kind: "branch".into(),
                        repo: git.path.clone(),
                        reference: git.branch.clone(),
                        source: "worktree HEAD".into(),
                    },
                );
            }
        }

        // The doc's own links, read with the same extractor the pastes use: a
        // doc that pins a commit or cites a CID is evidence in its own right,
        // and it is often the only place the commit appears.
        for gh in &claim.links.github {
            match gh.kind.as_str() {
                "pull" => match &gh.reference {
                    Some(number) => add_ref(
                        &mut row.prs,
                        Ref {
                            id: format!("{}#{number}", gh.repo),
                            kind: "pull".into(),
                            repo: gh.repo.clone(),
                            reference: number.clone(),
                            source: "doc".into(),
                        },
                    ),
                    None => {
                        repos.insert(gh.repo.clone());
                    }
                },
                "commit" => match &gh.reference {
                    Some(sha) => add_ref(
                        &mut row.commits,
                        Ref {
                            id: format!("{}@{sha}", gh.repo),
                            kind: "commit".into(),
                            repo: gh.repo.clone(),
                            reference: sha.clone(),
                            source: "doc".into(),
                        },
                    ),
                    None => {
                        repos.insert(gh.repo.clone());
                    }
                },
                _ => {
                    repos.insert(gh.repo.clone());
                }
            }
        }
        for ipfs in &claim.links.ipfs {
            add_cid(
                &mut row.cids,
                Cid {
                    cid: ipfs.cid.clone(),
                    kind: ipfs.kind.clone(),
                    // Empty: the doc cited it, no paste did.
                    post: String::new(),
                },
            );
        }
        // `lean-worker (commit 5739532)` is a commit the doc names in prose,
        // with no URL to extract: the one place a hand-written log records a
        // pinned revision.
        for sha in prose_commits(&claim.doc) {
            add_ref(
                &mut row.commits,
                Ref {
                    id: if doc_repo.is_empty() {
                        sha.clone()
                    } else {
                        format!("{doc_repo}@{sha}")
                    },
                    kind: "commit".into(),
                    repo: doc_repo.clone(),
                    reference: sha,
                    source: "doc prose".into(),
                },
            );
        }

        // The chats `/tasks` joined to this task.
        for log in &task.logs {
            if log.sessions.is_empty() {
                add_chat(
                    &mut row.chats,
                    Chat {
                        bundle: log.bundle.clone(),
                        via: "capture bundle".into(),
                        ..Chat::default()
                    },
                );
            }
            for session in &log.sessions {
                add_chat(
                    &mut row.chats,
                    Chat {
                        bundle: log.bundle.clone(),
                        branch: session.branch.clone(),
                        agent: session.agent.clone(),
                        via: "capture bundle".into(),
                    },
                );
            }
            for cast in &log.casts {
                add_chat(
                    &mut row.chats,
                    Chat {
                        bundle: cast.clone(),
                        via: "run recording".into(),
                        ..Chat::default()
                    },
                );
            }
        }

        // The posts, and everything each post cites.
        for post in &posts {
            claimed.insert(post.id.clone());
            if let Some(item) = items.get(&post.id) {
                for gh in &item.links.github {
                    match gh.kind.as_str() {
                        "pull" => match &gh.reference {
                            Some(number) => add_ref(
                                &mut row.prs,
                                Ref {
                                    id: format!("{}#{number}", gh.repo),
                                    kind: "pull".into(),
                                    repo: gh.repo.clone(),
                                    reference: number.clone(),
                                    source: "post".into(),
                                },
                            ),
                            None => {}
                        },
                        "commit" => match &gh.reference {
                            Some(sha) => add_ref(
                                &mut row.commits,
                                Ref {
                                    id: format!("{}@{sha}", gh.repo),
                                    kind: "commit".into(),
                                    repo: gh.repo.clone(),
                                    reference: sha.clone(),
                                    source: "post".into(),
                                },
                            ),
                            None => {}
                        },
                        // A post's repositories are the post's business. Widening
                        // the row with them would let one log that lists 200
                        // repositories claim all 200 for its task.
                        _ => {}
                    }
                }
                for ipfs in &item.links.ipfs {
                    add_cid(
                        &mut row.cids,
                        Cid {
                            cid: ipfs.cid.clone(),
                            kind: ipfs.kind.clone(),
                            post: post.id.clone(),
                        },
                    );
                }
            }
            // The paste's own record: its CID is a join in its own right, so a
            // task's row links the content the task was asked about.
            if let Some(cid) = &post.cid {
                add_cid(
                    &mut row.cids,
                    Cid {
                        cid: cid.clone(),
                        kind: "record".into(),
                        post: post.id.clone(),
                    },
                );
            }
            // A paste whose title or filename names a bundle is a paste *about*
            // that chat — the one textual chat join that is not a guess.
            let title = index
                .get(&post.id)
                .map(|line| format!("{} {}", line.title, line.filename))
                .unwrap_or_else(|| post.title.clone());
            for bundle in &bundles {
                if !title.is_empty() && title.contains(&bundle.name) {
                    add_chat(
                        &mut row.chats,
                        Chat {
                            bundle: bundle.name.clone(),
                            branch: bundle
                                .sessions
                                .first()
                                .map(|session| session.branch.clone())
                                .unwrap_or_default(),
                            agent: bundle
                                .sessions
                                .first()
                                .map(|session| session.agent.clone())
                                .unwrap_or_default(),
                            via: "post names the bundle".into(),
                        },
                    );
                }
            }
        }
        // A run recording exists per task slug, so it joins without a post.
        for (slug, path) in &casts {
            if slug == &task.slug {
                add_chat(
                    &mut row.chats,
                    Chat {
                        bundle: path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        via: "run recording".into(),
                        ..Chat::default()
                    },
                );
            }
        }

        row.repos = repos.into_iter().collect();
        row.prs.sort_by(|a, b| {
            a.repo
                .cmp(&b.repo)
                .then_with(|| pr_number(&b.reference).cmp(&pr_number(&a.reference)))
        });
        row.commits.sort_by(|a, b| a.id.cmp(&b.id));
        row.branches.sort_by(|a, b| a.id.cmp(&b.id));
        row.cids.sort_by(|a, b| a.cid.cmp(&b.cid));
        row.chats.sort_by(|a, b| a.bundle.cmp(&b.bundle));
        row.next = next_action(task, &row.prs, &row.cids, &row.chats, &posts, &items);
        row.post_count = posts.len();
        row.posts = posts;
        rows.push(row);
    }

    // Unclaimed: what the pastes ask for and no task doc mentions.
    let mut orphans: Vec<Orphan> = Vec::new();
    let mut push_orphan = |kind: &str, id: &str, post: &str| {
        if let Some(seen) = orphans
            .iter_mut()
            .find(|orphan| orphan.kind == kind && orphan.id == id)
        {
            if !seen.posts.iter().any(|have| have == post) && seen.posts.len() < 3 {
                seen.posts.push(post.to_string());
            }
            return;
        }
        orphans.push(Orphan {
            kind: kind.to_string(),
            id: id.to_string(),
            posts: vec![post.to_string()],
        });
    };
    for (id, item) in &items {
        if claimed.contains(id) {
            continue;
        }
        for gh in &item.links.github {
            match gh.kind.as_str() {
                "pull" => {
                    if let Some(number) = &gh.reference {
                        push_orphan("pull", &format!("{}#{number}", gh.repo), id);
                    }
                }
                "commit" => {
                    if let Some(sha) = &gh.reference {
                        push_orphan("commit", &format!("{}@{sha}", gh.repo), id);
                    }
                }
                _ => push_orphan("repo", &gh.repo, id),
            }
        }
        for ipfs in &item.links.ipfs {
            push_orphan("cid", &ipfs.cid, id);
        }
    }
    // A pull request is stronger evidence of unplanned work than a bare repo.
    let rank = |kind: &str| match kind {
        "pull" => 0,
        "commit" => 1,
        "repo" => 2,
        _ => 3,
    };
    // Most-cited first inside each kind: the 40 a reader sees are the ones
    // several pastes asked for, not the alphabetically lucky ones.
    orphans.sort_by(|a, b| {
        rank(&a.kind)
            .cmp(&rank(&b.kind))
            .then_with(|| b.posts.len().cmp(&a.posts.len()))
            .then_with(|| a.id.cmp(&b.id))
    });
    let orphan_total = orphans.len();
    orphans.truncate(ORPHANS_SHOWN);

    // The three filters, then the queue order: priority, then newest task.
    let needle = q.trim().to_ascii_lowercase();
    let project = project.trim().to_ascii_lowercase();
    let mut matched: Vec<Row> = rows
        .into_iter()
        .filter(|row| query_hit(row, &needle) && project_hit(row, &project))
        .collect();
    matched.sort_by(|a, b| {
        priority_rank(&a.priority)
            .cmp(&priority_rank(&b.priority))
            .then_with(|| b.opened.cmp(&a.opened))
            .then_with(|| b.slug.cmp(&a.slug))
    });

    let counts = Counts {
        tasks: matched.len(),
        matched: matched.len().min(limit),
        posts: {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            for row in &matched {
                for post in &row.posts {
                    seen.insert(post.id.as_str());
                }
            }
            seen.len()
        },
        repos: distinct(&matched, |row| row.repos.iter()),
        prs: distinct(&matched, |row| row.prs.iter().map(|pr| &pr.id)),
        commits: distinct(&matched, |row| row.commits.iter().map(|commit| &commit.id)),
        branches: distinct(&matched, |row| row.branches.iter().map(|branch| &branch.id)),
        cids: distinct(&matched, |row| row.cids.iter().map(|cid| &cid.cid)),
        chats: distinct(&matched, |row| row.chats.iter().map(|chat| &chat.bundle)),
        with_posts: matched.iter().filter(|row| row.post_count > 0).count(),
        with_prs: matched.iter().filter(|row| !row.prs.is_empty()).count(),
        orphans: orphan_total,
    };

    // Before the page limit truncates the list: the queue's attribution must
    // cover every task, not the first screenful.
    if q.trim().is_empty() && project.is_empty() {
        write_posts_map(&matched, spool);
    }

    Graph {
        scanned_at: now_stamp(),
        spool: spool.to_string(),
        q: q.to_string(),
        project: project.clone(),
        counts,
        tasks: matched.into_iter().take(limit).collect(),
        orphans,
        plan_path: state_dir(spool)
            .join(plan_file(&project))
            .display()
            .to_string(),
    }
}

fn distinct<'a, I>(rows: &'a [Row], field: impl Fn(&'a Row) -> I) -> usize
where
    I: Iterator<Item = &'a String>,
{
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for row in rows {
        for value in field(row) {
            seen.insert(value.as_str());
        }
    }
    seen.len()
}

fn priority_rank(priority: &str) -> u8 {
    let digits: String = priority
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u8>().unwrap_or(9)
}

// ── the plan ────────────────────────────────────────────────────────────────

/// Write the paste → task map the priority queue reads back.
///
/// Only an unfiltered build writes it: a project-scoped view would replace the
/// map with the handful of pastes that project owns, and the queue would lose
/// every other attribution.
fn write_posts_map(rows: &[Row], spool: &str) -> Option<String> {
    let mut map: BTreeMap<&str, &str> = BTreeMap::new();
    for row in rows {
        for post in &row.posts {
            map.entry(post.id.as_str()).or_insert(row.slug.as_str());
        }
    }
    let dir = state_dir(spool);
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(POSTS_MAP);
    let text = serde_json::to_string(&map).ok()?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).ok()?;
    fs::rename(&tmp, &path).ok()?;
    Some(path.display().to_string())
}

/// The plan, as Markdown: one section per priority band, one bullet per task,
/// and the unclaimed references at the end so the list of work the backlog has
/// not absorbed is part of the plan rather than an afterthought.
pub fn plan(graph: &Graph) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Plan — {} task(s){}\n\n",
        graph.counts.tasks,
        if graph.project.is_empty() {
            String::new()
        } else {
            format!(" matching `{}`", graph.project)
        }
    ));
    out.push_str(&format!(
        "Built {} from `{}` — {} posts, {} repos, {} pull requests, {} commits, \
         {} worktree branches, {} CIDs, {} chats.\n\n",
        graph.scanned_at,
        graph.spool,
        graph.counts.posts,
        graph.counts.repos,
        graph.counts.prs,
        graph.counts.commits,
        graph.counts.branches,
        graph.counts.cids,
        graph.counts.chats
    ));

    let mut band = String::new();
    for row in &graph.tasks {
        if row.priority != band {
            band = row.priority.clone();
            out.push_str(&format!(
                "\n## {}\n\n",
                if band.trim().is_empty() {
                    "unprioritised"
                } else {
                    &band
                }
            ));
        }
        out.push_str(&format!(
            "### `{}` — {}\n\n- **next:** {}\n",
            row.slug,
            if row.title.trim().is_empty() {
                "(untitled)"
            } else {
                row.title.trim()
            },
            row.next
        ));
        let mut facts: Vec<String> = Vec::new();
        if !row.status.is_empty() {
            facts.push(format!("status {}", row.status));
        }
        if !row.opened.is_empty() {
            facts.push(format!("opened {}", row.opened));
        }
        facts.push(format!(
            "{} post(s)",
            row.post_count
        ));
        out.push_str(&format!("- **state:** {}\n", facts.join(" · ")));
        if !row.repos.is_empty() {
            out.push_str(&format!("- **repos:** {}\n", row.repos.join(", ")));
        }
        if !row.prs.is_empty() {
            let prs: Vec<String> = row
                .prs
                .iter()
                .map(|pr| format!("{} ({})", pr.id, pr.source))
                .collect();
            out.push_str(&format!("- **pull requests:** {}\n", prs.join(", ")));
        }
        if !row.commits.is_empty() {
            let commits: Vec<String> = row
                .commits
                .iter()
                .take(6)
                .map(|commit| format!("{} ({})", commit.id, commit.source))
                .collect();
            out.push_str(&format!("- **commits:** {}\n", commits.join(", ")));
        }
        if !row.branches.is_empty() {
            let branches: Vec<String> = row
                .branches
                .iter()
                .take(6)
                .map(|branch| format!("{} ({})", branch.id, branch.source))
                .collect();
            out.push_str(&format!("- **worktree branches:** {}\n", branches.join(", ")));
        }
        if !row.cids.is_empty() {
            let cids: Vec<String> = row
                .cids
                .iter()
                .take(5)
                .map(|cid| format!("{} {}", cid.cid, if cid.kind == "record" { "(record)" } else { "" }))
                .collect();
            out.push_str(&format!("- **CIDs:** {}\n", cids.join(", ")));
        }
        if !row.chats.is_empty() {
            let chats: Vec<String> = row
                .chats
                .iter()
                .take(5)
                .map(|chat| {
                    if chat.branch.is_empty() {
                        chat.bundle.clone()
                    } else {
                        format!("{} ({})", chat.bundle, chat.branch)
                    }
                })
                .collect();
            out.push_str(&format!("- **chats:** {}\n", chats.join(", ")));
        }
        if !row.posts.is_empty() {
            let posts: Vec<String> = row
                .posts
                .iter()
                .take(6)
                .map(|post| format!("`{}` ({})", post.id, post.reason))
                .collect();
            out.push_str(&format!("- **posts:** {}\n", posts.join(", ")));
        }
        out.push_str(&format!("- **doc:** `{}`\n\n", row.file));
    }

    if graph.orphans.is_empty() {
        out.push_str("\n## Unclaimed references\n\nEvery reference a paste cites is claimed by a task.\n");
        return out;
    }
    out.push_str(&format!(
        "\n## Unclaimed references ({}{})\n\n\
         Pastes cite these and no task doc names them — work nobody has written a task for.\n\n",
        graph.counts.orphans,
        if graph.counts.orphans > graph.orphans.len() {
            format!(", first {}", graph.orphans.len())
        } else {
            String::new()
        }
    ));
    for orphan in &graph.orphans {
        out.push_str(&format!(
            "- **{}** `{}` ← {}\n",
            orphan.kind,
            orphan.id,
            orphan
                .posts
                .iter()
                .map(|post| format!("`{post}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out
}

/// The plan file for a view: one file for the whole backlog, one per project
/// that is viewed, because "the plan for solfunmeme" is a different document
/// from "the plan".
fn plan_file(project: &str) -> String {
    let project: String = project
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let project = project.trim_matches('-').to_string();
    if project.is_empty() {
        PLAN.to_string()
    } else {
        format!("xref-plan-{project}.md")
    }
}

/// Build, write the plan and the post map, and return the path written.
pub fn write_plan(graph: &Graph, spool: &str) -> Option<String> {
    let dir = state_dir(spool);
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(plan_file(&graph.project));
    let tmp = path.with_extension("md.tmp");
    fs::write(&tmp, plan(graph)).ok()?;
    fs::rename(&tmp, &path).ok()?;
    Some(path.display().to_string())
}

// ── the page ────────────────────────────────────────────────────────────────

fn escape(text: &str) -> String {
    html_escape(text)
}

fn chip(label: &str, value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    format!("<span class=\"chip\">{} {}</span>", escape(label), escape(value))
}

fn refs_html(refs: &[Ref], href: impl Fn(&Ref) -> String, limit: usize) -> String {
    if refs.is_empty() {
        return "<span class=\"none\">—</span>".into();
    }
    let mut out = String::new();
    for r in refs.iter().take(limit) {
        let url = href(r);
        if url.is_empty() {
            out.push_str(&format!(
                "<span>{}</span><span class=\"src\">{}</span> ",
                escape(&r.reference_title()),
                escape(&r.source)
            ));
            continue;
        }
        out.push_str(&format!(
            "<a href=\"{}\" target=\"_blank\">{}</a><span class=\"src\">{}</span> ",
            escape(&url),
            escape(&r.reference_title()),
            escape(&r.source)
        ));
    }
    let more = refs.len().saturating_sub(limit);
    if more > 0 {
        out.push_str(&format!("<span class=\"none\">+{more}</span>"));
    }
    out
}

impl Ref {
    /// What the page prints for a reference: the pinned part, which is the
    /// distinctive half (`#12`, `@abc1234`, `main`).
    fn reference_title(&self) -> String {
        if self.reference.is_empty() {
            self.id.clone()
        } else if self.reference.chars().all(|c| c.is_ascii_digit()) {
            format!("#{}", self.reference)
        } else {
            self.reference.clone()
        }
    }
}

fn cids_html(cids: &[Cid], base: &str) -> String {
    if cids.is_empty() {
        return "<span class=\"none\">—</span>".into();
    }
    let mut out = String::new();
    for cid in cids.iter().take(3) {
        let short: String = cid.cid.chars().take(16).collect();
        out.push_str(&format!(
            "<a href=\"{base}/ipfs/{cid}\" target=\"_blank\">🧩 {short}…</a>\
             <span class=\"src\">{kind}</span> ",
            base = base,
            cid = escape(&cid.cid),
            short = escape(&short),
            kind = escape(&cid.kind)
        ));
    }
    let more = cids.len().saturating_sub(3);
    if more > 0 {
        out.push_str(&format!("<span class=\"none\">+{more}</span>"));
    }
    out
}

fn chats_html(chats: &[Chat]) -> String {
    if chats.is_empty() {
        return "<span class=\"none\">—</span>".into();
    }
    let mut out = String::new();
    for chat in chats.iter().take(3) {
        out.push_str(&format!(
            "<span class=\"chat\" title=\"{via}\">{bundle}</span>\
             <span class=\"src\">{branch}</span> ",
            via = escape(&chat.via),
            bundle = escape(&chat.bundle),
            branch = escape(&chat.branch)
        ));
    }
    let more = chats.len().saturating_sub(3);
    if more > 0 {
        out.push_str(&format!("<span class=\"none\">+{more}</span>"));
    }
    out
}

fn posts_html(posts: &[Post], total: usize, base: &str) -> String {
    if posts.is_empty() {
        return "<span class=\"none\">none</span>".into();
    }
    let mut out = String::new();
    for post in posts.iter().take(3) {
        out.push_str(&format!(
            "<a href=\"{base}/paste/{id}\">{title}</a><span class=\"src\">{reason}</span> ",
            base = base,
            id = escape(&post.id),
            title = escape(if post.title.trim().is_empty() {
                &post.id
            } else {
                &post.title
            }),
            reason = escape(&post.reason)
        ));
    }
    if total > 3 {
        out.push_str(&format!("<span class=\"none\">+{}</span>", total - 3));
    }
    out
}

/// Render the cross-reference page.
pub fn render_page(base: &str, graph: &Graph) -> String {
    let rows: String = graph
        .tasks
        .iter()
        .map(|row| {
            let query = urlencode(&row.slug);
            format!(
                r#"<tr>
<td><a href="{base}/tasks?q={query}">{title}</a>
<div class="slug">{slug}</div>
<div class="chips">{prio}{status}</div>
<div class="next">→ {next}</div></td>
<td class="links">{repos}</td>
<td class="links">{prs}</td>
<td class="links">{commits}</td>
<td class="links">{cids}</td>
<td class="links">{chats}</td>
<td class="links">{posts}</td>
</tr>"#,
                base = base,
                query = query,
                title = escape(if row.title.trim().is_empty() {
                    &row.slug
                } else {
                    &row.title
                }),
                slug = escape(&row.slug),
                prio = chip("P", &row.priority),
                status = chip("·", &row.status),
                next = escape(&row.next),
                repos = if row.repos.is_empty() {
                    "<span class=\"none\">—</span>".to_string()
                } else {
                    row.repos
                        .iter()
                        .take(3)
                        .map(|repo| {
                            format!(
                                "<a href=\"https://github.com/{repo}\" target=\"_blank\">{repo}</a> ",
                                repo = escape(repo)
                            )
                        })
                        .collect::<String>()
                },
                prs = refs_html(
                    &row.prs,
                    |pr| {
                        if pr.repo.contains('/') {
                            format!("https://github.com/{}", pr.id.replace('#', "/pull/"))
                        } else {
                            String::new()
                        }
                    },
                    3
                ),
                commits = refs_html(
                    &row.commits,
                    |commit| {
                        if commit.repo.contains('/') {
                            format!("https://github.com/{}/commit/{}", commit.repo, commit.reference)
                        } else {
                            String::new()
                        }
                    },
                    2
                ),
                cids = cids_html(&row.cids, base),
                chats = chats_html(&row.chats),
                posts = posts_html(&row.posts, row.post_count, base),
            )
        })
        .collect();

    let orphans: String = graph
        .orphans
        .iter()
        .map(|orphan| {
            format!(
                "<tr><td>{kind}</td><td><code>{id}</code></td><td>{posts}</td></tr>",
                kind = escape(&orphan.kind),
                id = escape(&orphan.id),
                posts = orphan
                    .posts
                    .iter()
                    .map(|post| format!(
                        "<a href=\"{base}/paste/{id}\">{id}</a>",
                        base = base,
                        id = escape(post)
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect();

    let body = if rows.is_empty() {
        format!(
            "<div class=\"empty\">No task matches{}.</div>",
            if graph.project.is_empty() && graph.q.is_empty() {
                String::new()
            } else {
                format!(" `{}`", escape(&graph.project))
            }
        )
    } else {
        format!(
            r#"<table>
<thead><tr><th>task</th><th>repos</th><th>pull requests</th><th>commits / branches</th><th>CIDs</th><th>chats</th><th>posts</th></tr></thead>
<tbody>{rows}</tbody>
</table>"#
        )
    };

    let orphan_block = if graph.orphans.is_empty() {
        String::new()
    } else {
        format!(
            r#"<h2>Unclaimed references ({total}{shown})</h2>
<p class="head">Pastes cite these; no task doc names them.</p>
<table><thead><tr><th>kind</th><th>reference</th><th>posted by</th></tr></thead><tbody>{rows}</tbody></table>"#,
            total = graph.counts.orphans,
            shown = if graph.counts.orphans > graph.orphans.len() {
                format!(", first {}", graph.orphans.len())
            } else {
                String::new()
            },
            rows = orphans
        )
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Cross reference</title>
<style>
  body {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; margin: 0; padding: 20px; background: #0a0a0a; color: #0f0; }}
  h1, h2 {{ color: #0ff; border-bottom: 1px solid #0ff; padding-bottom: 8px; }}
  h2 {{ margin-top: 32px; }}
  a {{ color: #0ff; }}
  table {{ border-collapse: collapse; width: 100%; font-size: .85em; }}
  th {{ text-align: left; padding: 6px; border-bottom: 1px solid #063; color: #5ff; }}
  td {{ padding: 6px; border-bottom: 1px dotted #123; vertical-align: top; }}
  td.links {{ max-width: 320px; line-height: 1.6; }}
  .slug {{ color: #5a5; font-size: .85em; word-break: break-all; }}
  .chips {{ margin: 4px 0; }}
  .chip {{ display: inline-block; padding: 1px 7px; margin-right: 4px; background: #032; border: 1px solid #0a5; border-radius: 10px; font-size: .75em; }}
  .src {{ color: #6a6; font-size: .75em; margin-right: 6px; }}
  .none {{ color: #444; }}
  .next {{ color: #9f9; font-size: .85em; margin-top: 4px; }}
  .chat {{ color: #ff0; font-size: .85em; }}
  .empty {{ text-align: center; color: #6a6; padding: 40px; }}
  .head {{ color: #5a5; font-size: .85em; }}
</style>
</head>
<body>
  <h1>🧭 Cross reference</h1>
  <div class="head">
    {tasks} task(s){project} · {posts} posts · {repos} repos · {prs} pull requests ·
    {commits} commits · {branches} branches · {cids} CIDs · {chats} chats ·
    {with_posts} tasks with posts · {with_prs} with PRs<br>
    built {stamp} · <a href="{base}/tasks">tasks</a> ·
    <a href="{base}/priority">queue</a> · <a href="{base}/tile/task-attachments">attachments</a> ·
    <a href="{base}/xref/plan{plan_query}">the plan</a> · plan file <code>{plan}</code>
  </div>
  {body}
  {orphans}
</body>
</html>"#,
        tasks = graph.counts.tasks,
        project = if graph.project.is_empty() {
            String::new()
        } else {
            format!(" matching `{}`", escape(&graph.project))
        },
        posts = graph.counts.posts,
        repos = graph.counts.repos,
        prs = graph.counts.prs,
        commits = graph.counts.commits,
        branches = graph.counts.branches,
        cids = graph.counts.cids,
        chats = graph.counts.chats,
        with_posts = graph.counts.with_posts,
        with_prs = graph.counts.with_prs,
        stamp = escape(&graph.scanned_at),
        base = base,
        plan_query = if graph.project.is_empty() {
            String::new()
        } else {
            format!("?project={}", urlencode(&graph.project))
        },
        plan = escape(&graph.plan_path),
        body = body,
        orphans = orphan_block,
    )
}

/// Percent-encode the few characters a slug can carry that a query cannot.
fn urlencode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The graph as JSON, for the API.
pub fn graph_json(graph: &Graph) -> Value {
    let mut value = json!(graph);
    if let Some(object) = value.as_object_mut() {
        object.insert("plan".into(), Value::String(plan(graph)));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::priority::RunRecord;

    fn post(id: &str) -> Post {
        Post {
            id: id.to_string(),
            title: id.to_string(),
            cid: None,
            reason: "names tasks/x".into(),
        }
    }

    #[test]
    fn a_reference_from_two_sources_keeps_both_sources() {
        let mut prs = Vec::new();
        add_ref(
            &mut prs,
            Ref {
                id: "o/r#4".into(),
                kind: "pull".into(),
                repo: "o/r".into(),
                reference: "4".into(),
                source: "doc".into(),
            },
        );
        add_ref(
            &mut prs,
            Ref {
                id: "o/r#4".into(),
                kind: "pull".into(),
                repo: "o/r".into(),
                reference: "4".into(),
                source: "post".into(),
            },
        );
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].source, "doc, post");
    }

    #[test]
    fn a_pending_decision_is_the_next_action() {
        let task = Task {
            slug: "t".into(),
            ..Task::default()
        };
        let mut task = task;
        task.approvals.push(surface::Approval {
            id: "paste-1".into(),
            state: "pending".into(),
            repo: "o/r".into(),
            guess: false,
        });
        let next = next_action(&task, &[], &[], &[], &[post("p1")], &BTreeMap::new());
        assert!(next.starts_with("decide paste-1"), "{next}");
    }

    #[test]
    fn a_pr_only_task_says_branch_state_is_unknown() {
        let task = Task {
            slug: "t".into(),
            ..Task::default()
        };
        let prs = vec![Ref {
            id: "jmikedupont2/lean-worker#20".into(),
            kind: "pull".into(),
            repo: "jmikedupont2/lean-worker".into(),
            reference: "20".into(),
            source: "doc".into(),
        }];
        let next = next_action(&task, &prs, &[], &[], &[], &BTreeMap::new());
        assert!(next.contains("review jmikedupont2/lean-worker#20"), "{next}");
        assert!(next.contains("branch state is unknown"), "{next}");
    }

    #[test]
    fn a_failed_run_asks_for_a_rerun() {
        let task = Task {
            slug: "t".into(),
            ..Task::default()
        };
        let mut items = BTreeMap::new();
        items.insert(
            "p1".to_string(),
            Item {
                id: "p1".into(),
                title: "t".into(),
                filename: String::new(),
                cid: None,
                timestamp: String::new(),
                links: Default::default(),
                priority: 10,
                state: "passed".into(),
                reviewer: None,
                note: None,
                decided_at: None,
                runs: 1,
                task: String::new(),
                last_run: Some(crate::priority::RunRecord {
                    state: "failed".into(),
                    recipe: "cargo".into(),
                    ..RunRecord::default()
                }),
            },
        );
        let next = next_action(&task, &[], &[], &[], &[post("p1")], &items);
        assert!(next.contains("rerun p1"), "{next}");
        assert!(next.contains("cargo"), "{next}");
    }

    #[test]
    fn a_task_nothing_names_says_what_is_missing() {
        let task = Task {
            slug: "t".into(),
            ..Task::default()
        };
        let next = next_action(&task, &[], &[], &[], &[], &BTreeMap::new());
        assert!(next.contains("no worktree path"), "{next}");
        assert!(next.contains("no capture"), "{next}");
    }

    #[test]
    fn a_commit_named_in_prose_is_a_commit() {
        assert_eq!(prose_commits("on lean-worker (commit 5739532)"), vec!["5739532"]);
        assert_eq!(prose_commits("**commit** `abc1234`"), vec!["abc1234"]);
        // A witness hash is not a commit, and neither is a plain number.
        assert!(prose_commits("witness ae541c0e1151181134c1368070dfcd6e346355c06f4104159196019b71f39a4c").is_empty());
        assert!(prose_commits("commit 12").is_empty());
    }

    #[test]
    fn the_project_filter_reads_prose_as_well_as_slugs() {
        let row = Row {
            slug: "plain".into(),
            file: "/nonexistent".into(),
            ..Row::default()
        };
        assert!(!project_hit(&row, "solfunmeme"));
        let row = Row {
            slug: "plain".into(),
            repos: vec!["jmikedupont2/solfunmeme".into()],
            ..Row::default()
        };
        assert!(project_hit(&row, "solfunmeme"));
        let row = Row {
            slug: "SolfunMeme-repro".into(),
            ..Row::default()
        };
        assert!(project_hit(&row, "solfunmeme"));
    }

    #[test]
    fn the_plan_banding_puts_the_strongest_priority_first() {
        let graph = Graph {
            scanned_at: "now".into(),
            spool: "/spool".into(),
            counts: Counts {
                tasks: 2,
                ..Counts::default()
            },
            tasks: vec![
                Row {
                    slug: "a".into(),
                    priority: "P0-CRITICAL".into(),
                    next: "x".into(),
                    ..Row::default()
                },
                Row {
                    slug: "b".into(),
                    priority: "P1".into(),
                    next: "y".into(),
                    ..Row::default()
                },
            ],
            ..Graph::default()
        };
        let text = plan(&graph);
        let p0 = text.find("## P0-CRITICAL").unwrap();
        let p1 = text.find("## P1").unwrap();
        assert!(p0 < p1);
        assert!(text.contains("`a`"));
    }
}
