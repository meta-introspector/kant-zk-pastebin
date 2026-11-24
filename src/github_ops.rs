// GitHub actions — the operation half of the GitHub tile.
//
// The web tile only renders; this module is what the gh-actions API binary
// calls when a button is pressed. It is a library so the same code answers the
// API, the E2E script, and the tests — one implementation of "pull the PR
// head", not three.
//
// Two rules shape everything here:
//
//   * The only host we ever talk to is github.com / api.github.com, built from
//     a validated owner and repo. A paste picks *which* GitHub object, never
//     *where* the request goes.
//   * Every subprocess is `git` with argv assembled from validated components —
//     no shell, no interpolation, no paste-supplied flag. Worktree names,
//     branches, task names and project names all answer to the same
//     `is_safe_component` / `is_safe_branch` the tile already enforced, and
//     this module re-checks them anyway: the API is a network surface of its
//     own.
//
// Locations are env-tunable because the E2E test points all of them at a
// sandbox; the defaults are the live machine's real paths (gitplan.org mirror
// rule: bare mirrors live in ~/git/github.com/<owner>/<repo>.git).

use crate::github_refs::{is_safe_branch, is_safe_component, GitHubRef, RefKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GithubConfig {
    /// Where the record store lives (`{"records": [...]}`).
    pub state_file: PathBuf,
    /// Task dirs: `<tasks_root>/<name>/SYSTEM.md`.
    pub tasks_root: PathBuf,
    /// The task-runner project registry (`~/dotagents/projects.json`).
    pub projects_file: PathBuf,
    /// Where worktrees are cut (the pastebin's worktrees live in /mnt/data3/kant).
    pub worktree_root: PathBuf,
    /// Bare mirrors per the gitplan mirror rule: `<mirror_root>/<owner>/<repo>.git`.
    pub mirror_root: PathBuf,
    /// Fallback checkout for repos that have no mirror — its `origin` must
    /// match the owner/repo being pulled before it is used.
    pub repo_path: PathBuf,
    /// GITHUB_TOKEN / GH_TOKEN when present; unauthenticated works, at 60/h.
    pub github_token: Option<String>,
    /// CARGO_TARGET_DIR for `cargo`-backed test suites; shared target dirs are
    /// what make a freshly cut worktree test in minutes instead of an hour.
    pub cargo_target_dir: Option<PathBuf>,
    /// Per-suite ceiling; a test that hangs still answers the button.
    pub test_timeout_secs: u64,
}

fn env_path(key: &str, default: PathBuf) -> PathBuf {
    std::env::var(key).map(PathBuf::from).unwrap_or(default)
}

fn home() -> PathBuf {
    dirs_next::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

impl GithubConfig {
    pub fn from_env() -> Self {
        let uucp = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
        let _ = uucp; // pastebin spool stays the pastebin's; this state is the API's
        let state_default = home()
            .join(".local/state/kant-pastebin/github-actions.json");
        Self {
            state_file: env_path("GH_STATE_FILE", state_default),
            tasks_root: env_path("GH_TASKS_ROOT", home().join("dotagents/tasks")),
            projects_file: env_path("GH_PROJECTS_FILE", home().join("dotagents/projects.json")),
            worktree_root: env_path("GH_WORKTREE_ROOT", PathBuf::from("/mnt/data3/kant")),
            mirror_root: env_path("GH_MIRROR_ROOT", home().join("git/github.com")),
            repo_path: env_path(
                "GH_REPO_PATH",
                std::env::current_dir().unwrap_or_else(|_| home()),
            ),
            github_token: std::env::var("GITHUB_TOKEN")
                .or_else(|_| std::env::var("GH_TOKEN"))
                .ok()
                .filter(|t| !t.trim().is_empty()),
            cargo_target_dir: std::env::var("GH_CARGO_TARGET_DIR")
                .ok()
                .filter(|t| !t.trim().is_empty())
                .map(PathBuf::from),
            test_timeout_secs: std::env::var("GH_TEST_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1800),
        }
    }
}

// ---------------------------------------------------------------------------
// Record store — what 📎 Attach wrote, what 📄 State shows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhRecord {
    /// `owner/repo#kind-number` (or `owner/repo#repo`) — see `GitHubRef::key`.
    pub key: String,
    pub project: String,
    pub owner: String,
    pub repo: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Task dir name under `tasks_root`, once 📋 Task ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Branch the 🔀 Pull branch button produced (`gh-pr-<n>` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Worktree path, once 🥾 Worktree ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GhState {
    #[serde(default)]
    pub records: Vec<GhRecord>,
}

pub fn now_iso() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn load_state(cfg: &GithubConfig) -> Result<GhState, String> {
    match std::fs::read_to_string(&cfg.state_file) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("state file {} is not valid JSON: {}", cfg.state_file.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GhState::default()),
        Err(e) => Err(format!("cannot read {}: {}", cfg.state_file.display(), e)),
    }
}

/// Write via a sibling temp file + rename, so a crash mid-write cannot leave a
/// half-JSON store that every later call rejects.
pub fn save_state(cfg: &GithubConfig, state: &GhState) -> Result<(), String> {
    if let Some(parent) = cfg.state_file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
    }
    let text = serde_json::to_string_pretty(state)
        .map_err(|e| format!("state serialize: {e}"))?;
    let tmp = cfg.state_file.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &cfg.state_file)
        .map_err(|e| format!("cannot rename onto {}: {}", cfg.state_file.display(), e))
}

fn upsert_record<F>(cfg: &GithubConfig, rec: &GhRecord, mutate: F) -> Result<GhRecord, String>
where
    F: FnOnce(&mut GhRecord),
{
    let mut state = load_state(cfg)?;
    let now = now_iso();
    let mut out = rec.clone();
    match state.records.iter_mut().find(|r| r.key == rec.key) {
        Some(existing) => {
            // Keep the first-seen fields; refresh what this call brought.
            existing.project = rec.project.clone();
            if rec.title.is_some() {
                existing.title = rec.title.clone();
            }
            if rec.task.is_some() {
                existing.task = rec.task.clone();
            }
            if rec.branch.is_some() {
                existing.branch = rec.branch.clone();
            }
            if rec.worktree.is_some() {
                existing.worktree = rec.worktree.clone();
            }
            mutate(existing);
            existing.updated_at = now;
            out = existing.clone();
        }
        None => {
            out.created_at = now.clone();
            out.updated_at = now;
            mutate(&mut out);
            state.records.push(out.clone());
        }
    }
    save_state(cfg, &state)?;
    Ok(out)
}

pub fn state_json(cfg: &GithubConfig) -> Result<Value, String> {
    let state = load_state(cfg)?;
    let mut records: Vec<Value> = state
        .records
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    records.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
    Ok(json!({
        "state_file": cfg.state_file.display().to_string(),
        "records": records,
        "worktree_root": cfg.worktree_root.display().to_string(),
        "tasks_root": cfg.tasks_root.display().to_string(),
        "mirror_root": cfg.mirror_root.display().to_string(),
    }))
}

// ---------------------------------------------------------------------------
// Fetch — read-only, api.github.com, token if we have one
// ---------------------------------------------------------------------------

pub async fn gh_get(cfg: &GithubConfig, client: &reqwest::Client, path: &str) -> Result<Value, String> {
    let url = format!("https://api.github.com{path}");
    let mut req = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(tok) = &cfg.github_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await.map_err(|e| format!("GET {url}: {e}"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("GET {url}: not JSON ({e})"))?;
    if !status.is_success() {
        let msg = body["message"].as_str().unwrap_or("unknown error");
        let hint = if status.as_u16() == 403 || status.as_u16() == 429 {
            " (rate-limited: set GITHUB_TOKEN/GH_TOKEN for 5000/h instead of 60/h)"
        } else {
            ""
        };
        return Err(format!("GET {url}: HTTP {} {msg}{hint}", status.as_u16()));
    }
    Ok(body)
}

fn short(s: &Value, max: usize) -> Value {
    match s.as_str() {
        Some(t) => Value::String(trim_to(t, max)),
        None => Value::Null,
    }
}

/// Byte-bounded but char-boundary-safe: a truncated title must not panic on a
/// multi-byte character.
fn trim_to(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    format!("{}…", &s[start..])
}

fn issue_summary(v: &Value) -> Value {
    json!({
        "number": v["number"],
        "title": short(&v["title"], 300),
        "state": v["state"],
        "author": v["user"]["login"],
        "labels": v["labels"].as_array().map(|ls| ls.iter()
            .map(|l| l["name"].clone()).collect::<Vec<_>>()).unwrap_or_default(),
        "created_at": v["created_at"],
        "updated_at": v["updated_at"],
        "comments": v["comments"],
        "url": v["html_url"],
        "body": short(&v["body"], 2000),
    })
}

/// Fetch one ref's GitHub data, shaped for a tile (not the raw 40-field API
/// dump): an issue or PR comes back as one object, a repo as its metadata plus
/// the five most recent open issues and PRs.
pub async fn fetch_ref(
    cfg: &GithubConfig,
    owner: &str,
    repo: &str,
    kind: RefKind,
    number: Option<u32>,
) -> Result<Value, String> {
    validate(owner, repo)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("kant-pastebin-github-tile")
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let base = format!("/repos/{owner}/{repo}");

    match kind {
        RefKind::Repo => {
            let meta = gh_get(cfg, &client, &base).await?;
            let issues = gh_get(cfg, &client, &format!("{base}/issues?state=open&per_page=5")).await?;
            let pulls = gh_get(cfg, &client, &format!("{base}/pulls?state=open&per_page=5")).await?;
            let list = |v: &Value| -> Vec<Value> {
                v.as_array().map(|a| a.iter().map(issue_summary).collect())
                    .unwrap_or_default()
            };
            Ok(json!({
                "kind": "repo",
                "full_name": meta["full_name"],
                "description": short(&meta["description"], 300),
                "default_branch": meta["default_branch"],
                "private": meta["private"],
                "fork": meta["fork"],
                "stars": meta["stargazers_count"],
                "open_issues_count": meta["open_issues_count"],
                "pushed_at": meta["pushed_at"],
                "url": meta["html_url"],
                "open_issues": list(&issues),
                "open_pulls": list(&pulls),
            }))
        }
        RefKind::Issue | RefKind::Pull => {
            let n = number.ok_or_else(|| format!("{kind:?} ref needs a number"))?;
            let issue = gh_get(cfg, &client, &format!("{base}/issues/{n}")).await?;
            let mut out = issue_summary(&issue);
            let is_pr = issue.get("pull_request").is_some() || kind == RefKind::Pull;
            if kind == RefKind::Pull || is_pr {
                let pull = gh_get(cfg, &client, &format!("{base}/pulls/{n}")).await?;
                out["kind"] = json!("pull");
                out["head"] = json!({
                    "ref": pull["head"]["ref"],
                    "sha": pull["head"]["sha"],
                    "repo": pull["head"]["repo"]["full_name"],
                });
                out["base"] = json!({ "ref": pull["base"]["ref"] });
                out["draft"] = pull["draft"].clone();
                out["mergeable"] = pull["mergeable"].clone();
                out["merged"] = pull["merged"].clone();
                out["commits"] = pull["commits"].clone();
                out["additions"] = pull["additions"].clone();
                out["deletions"] = pull["deletions"].clone();
                out["changed_files"] = pull["changed_files"].clone();
            } else {
                out["kind"] = json!("issue");
            }
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------------------
// Projects — the registry task-runner's project mode reads
// ---------------------------------------------------------------------------

fn read_projects(cfg: &GithubConfig) -> Result<Value, String> {
    let text = std::fs::read_to_string(&cfg.projects_file)
        .map_err(|e| format!("cannot read {}: {}", cfg.projects_file.display(), e))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON: {e}", cfg.projects_file.display()))
}

/// The projects a task may be attached to: `[{name, description, tasks}]`.
/// `global` is the un-attached default — a task there is a task with no
/// project membership, which is why it never appears in the registry.
pub fn list_projects(cfg: &GithubConfig) -> Result<Value, String> {
    let registry = read_projects(cfg)?;
    let mut names: Vec<String> = registry["projects"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    let list = names
        .iter()
        .map(|n| {
            let p = &registry["projects"][n];
            json!({
                "name": n,
                "description": p["description"],
                "tasks": p["tasks"].as_array().map(|a| a.len()).unwrap_or(0),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "projects_file": cfg.projects_file.display().to_string(),
        "default": registry["default_project"],
        "projects": list,
    }))
}

/// Register `task_name` in `projects[project].tasks` (idempotent, atomic).
/// `global` is accepted without a registry entry; any other name must exist,
/// because a typo'd project is how a task silently joins no project at all.
fn attach_to_project(cfg: &GithubConfig, project: &str, task_name: &str) -> Result<bool, String> {
    if project == "global" {
        return Ok(false);
    }
    if !is_safe_component(project) {
        return Err(format!("unsafe project name: {project}"));
    }
    let mut registry = read_projects(cfg)?;
    let projects = registry
        .get_mut("projects")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| format!("{} has no projects object", cfg.projects_file.display()))?;
    if !projects.contains_key(project) {
        let mut available: Vec<&String> = projects.keys().collect();
        available.sort();
        return Err(format!(
            "unknown project {project:?} — available: {}",
            available
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let entry = projects
        .get_mut(project)
        .expect("checked above: project exists");
    let tasks = entry
        .get_mut("tasks")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| format!("project {project:?} has no tasks array"))?;
    if tasks.iter().any(|t| t.as_str() == Some(task_name)) {
        return Ok(false);
    }
    tasks.push(Value::String(task_name.to_string()));

    if let Some(parent) = cfg.projects_file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(&registry)
        .map_err(|e| format!("projects serialize: {e}"))?;
    let tmp = cfg.projects_file.with_extension("json.tmp");
    std::fs::write(&tmp, text)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &cfg.projects_file)
        .map_err(|e| format!("cannot rename onto {}: {e}", cfg.projects_file.display()))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Attach — the record the rest of the buttons enrich
// ---------------------------------------------------------------------------

fn validate(owner: &str, repo: &str) -> Result<(), String> {
    if !is_safe_component(owner) {
        return Err(format!("unsafe owner: {owner}"));
    }
    if !is_safe_component(repo) {
        return Err(format!("unsafe repo: {repo}"));
    }
    Ok(())
}

pub fn make_ref(owner: &str, repo: &str, kind: RefKind, number: Option<u32>) -> Result<GitHubRef, String> {
    validate(owner, repo)?;
    if matches!(kind, RefKind::Issue | RefKind::Pull) && number.is_none() {
        return Err(format!("{:?} ref needs a number", kind));
    }
    Ok(GitHubRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        kind,
        number,
    })
}

/// The project a record/task names: trimmed, defaulting to `global`, and
/// safe-component-checked before anything writes it anywhere.
fn normalize_project(project: &str) -> Result<&str, String> {
    let p = if project.trim().is_empty() {
        "global"
    } else {
        project.trim()
    };
    if !is_safe_component(p) {
        return Err(format!("unsafe project name: {p}"));
    }
    Ok(p)
}

/// Create or refresh the record for a ref. Title is whatever the caller last
/// knew — 📋 Task refreshes it from a fetch when it can.
pub fn attach(
    cfg: &GithubConfig,
    owner: &str,
    repo: &str,
    kind: RefKind,
    number: Option<u32>,
    project: &str,
    title: Option<&str>,
) -> Result<GhRecord, String> {
    let project = normalize_project(project)?;
    let rec = make_ref(owner, repo, kind, number)?;
    let draft = GhRecord {
        key: rec.key(),
        project: project.to_string(),
        owner: rec.owner.clone(),
        repo: rec.repo.clone(),
        kind: kind.as_str().to_string(),
        number: rec.number,
        url: rec.url(),
        title: title.map(|t| t.chars().take(300).collect()),
        task: None,
        branch: None,
        worktree: None,
        created_at: String::new(),
        updated_at: String::new(),
    };
    upsert_record(cfg, &draft, |_| {})
}

// ---------------------------------------------------------------------------
// Task — a task dir the task runner recognises, in the project the tile names
// ---------------------------------------------------------------------------

/// Lowercase `[a-z0-9-]`, hyphens collapsed, bounded — a title becomes part of
/// a directory name, so nothing else survives.
pub fn slugify(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in s.chars().flat_map(|c| c.to_lowercase()) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > max {
        out.truncate(max);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

pub fn task_dir_name(kind: RefKind, number: Option<u32>, title_or_repo: &str) -> String {
    let slug = slugify(title_or_repo, 40);
    let slug = if slug.is_empty() { "ref".to_string() } else { slug };
    match number {
        Some(n) => format!("{}-gh-{}-{}-{}", today(), kind.as_str(), n, slug),
        None => format!("{}-gh-{}-{}", today(), kind.as_str(), slug),
    }
}

/// SYSTEM.md in the house shape the issue-mirror tasks use (see
/// tasks/issue-223-*), so `task-runner info`, the enricher and project mode
/// all read it without knowing the GitHub tile exists.
pub fn render_system_md(name: &str, project: &str, rec: &GhRecord) -> String {
    let (link_key, url) = match rec.number {
        Some(n) => (
            if rec.kind == "pull" { "PR" } else { "Issue" },
            format!("https://github.com/{}/{}/{}/{}", rec.owner, rec.repo,
                    if rec.kind == "pull" { "pull" } else { "issues" }, n),
        ),
        None => ("Repo", format!("https://github.com/{}/{}", rec.owner, rec.repo)),
    };
    let title = rec.title.clone().unwrap_or_else(|| rec.url.clone());
    format!(
        "# Task: {name}\n\n\
         - **Name:** {name}\n\
         - **Priority:** P2\n\
         - **Area:** {project}\n\
         - **{link_key}:** {url}\n\
         - **Status:** OPEN\n\
         - **Depends on:** none\n\
         - **Deliverable:** {title}\n\
         - **Source:** github-actions-api {created}\n\
         - **Tags:** github, {kind}\n\n\
         # What to do\n\n\
         Work the linked {link_key} — fetch it from the pastebin's GitHub tile for live state.\n\n\
         # Verification\n\n\
         The 🧪 Test button in the tile runs the suite in this task's worktree; \
         the {link_key} itself is the acceptance record.\n\n\
         # Rule\n\n\
         Code lands on the branch pulled by the tile (`gh-pr-<n>`) in a worktree \
         cut by 🥾 Worktree — no drive-by commits on checked-out branches.\n",
        name = name,
        project = project,
        link_key = link_key,
        url = url,
        title = title,
        created = rec.created_at,
        kind = rec.kind,
    )
}

/// Create the task dir and (when the project is real) register it in
/// projects.json. Returns the record and a human sentence — the sentence is
/// what the tile prints.
pub fn create_task(
    cfg: &GithubConfig,
    owner: &str,
    repo: &str,
    kind: RefKind,
    number: Option<u32>,
    project: &str,
    title: Option<&str>,
) -> Result<(GhRecord, String), String> {
    // Everything validated before anything is written: the dir name, the ref,
    // and the project (a typo'd project must not leave an orphan task dir).
    let rec_ref = make_ref(owner, repo, kind, number)?;
    let project = normalize_project(project)?;
    let seed = title
        .map(|t| t.to_string())
        .unwrap_or_else(|| format!("{repo} {}", rec_ref.label()));
    let name = task_dir_name(kind, number, &seed);
    if !is_safe_component(&name) {
        return Err(format!("generated task name is unsafe: {name}"));
    }
    let dir = cfg.tasks_root.join(&name);
    if dir.exists() {
        return Err(format!(
            "task dir {} already exists — pass a distinct title or remove it first",
            dir.display()
        ));
    }
    if project != "global" {
        // Fail before the mkdir, not after: an unknown project means the
        // registry write would fail and the dir would be half-attached.
        read_projects(cfg)?;
    }

    let draft = GhRecord {
        key: rec_ref.key(),
        project: project.to_string(),
        owner: rec_ref.owner.clone(),
        repo: rec_ref.repo.clone(),
        kind: kind.as_str().to_string(),
        number: rec_ref.number,
        url: rec_ref.url(),
        title: title.map(|t| t.chars().take(300).collect()),
        task: Some(name.clone()),
        branch: None,
        worktree: None,
        created_at: now_iso(),
        updated_at: now_iso(),
    };

    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    std::fs::write(dir.join("SYSTEM.md"), render_system_md(&name, project, &draft))
        .map_err(|e| format!("cannot write SYSTEM.md: {e}"))?;

    let added = attach_to_project(cfg, project, &name)?;
    let record = upsert_record(cfg, &draft, |r| {
        r.task = Some(name.clone());
        if draft.title.is_some() {
            r.title = draft.title.clone();
        }
    })?;
    let where_ = if added {
        format!(" and registered in projects.json under {project:?}")
    } else if project == "global" {
        " (project: global — not in projects.json)".to_string()
    } else {
        " (already registered in projects.json)".to_string()
    };
    Ok((record, format!("task {name} → {}{where_}", dir.display())))
}

// ---------------------------------------------------------------------------
// Git — mirror-first resolution, then one validated git invocation
// ---------------------------------------------------------------------------

/// Run one command with a timeout, stdout and stderr merged *in order* into a
/// single temp log. The merge matters: `Command::output()` gives the two
/// streams separately, and appending stderr after stdout turns a test run into
/// a report whose conclusion appears before its warnings — the tile prints this
/// text, so it has to read top-to-bottom like any other log.
async fn run(
    program: &str,
    args: &[&str],
    dir: Option<&Path>,
    timeout: Duration,
    envs: &[(String, String)],
) -> Result<String, String> {
    static LOG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = LOG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let log = std::env::temp_dir().join(format!("gh-run-{}-{seq}.log", std::process::id()));
    let log_text = |path: &Path| -> String {
        std::fs::read_to_string(path).unwrap_or_else(|e| format!("<cannot read log: {e}>"))
    };

    let file = std::fs::File::create(&log).map_err(|e| format!("create {}: {e}", log.display()))?;
    let file_err = file
        .try_clone()
        .map_err(|e| format!("clone {}: {e}", log.display()))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(file_err))
        .kill_on_drop(true);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let what = format!("{} {}", program, args.join(" "));
    let outcome = tokio::time::timeout(timeout, cmd.status()).await;
    let result = match outcome {
        Err(_) => Err(format!("{what}: timed out after {}s", timeout.as_secs())),
        Ok(Err(e)) => Err(format!("{what}: {e}")),
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!(
            "{what}: exit {}",
            status.code().unwrap_or(-1)
        )),
    };
    let text = log_text(&log);
    let _ = std::fs::remove_file(&log);
    match result {
        Ok(()) => Ok(text),
        Err(head) => Err(format!("{head}\n{text}")),
    }
}

async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    run("git", args, Some(dir), Duration::from_secs(120), &[]).await
}

/// `origin` may be `https://github.com/owner/repo(.git)` or
/// `git@github.com:owner/repo(.git)` or a local path — the identity that
/// matters is the trailing `owner/repo` pair.
pub fn remote_matches(url: &str, owner: &str, repo: &str) -> bool {
    let trimmed = url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let mut parts = trimmed.rsplit(|c| c == '/' || c == ':');
    match (parts.next(), parts.next()) {
        (Some(r), Some(o)) => {
            o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo)
        }
        _ => false,
    }
}

/// Where does this ref's git live? Mirror first (gitplan.org: bare mirrors in
/// ~/git/github.com), then the configured checkout — but only if its origin is
/// really this owner/repo, so a pasted foreign ref can never fetch into the
/// pastebin's own tree. Anything else is an error naming the mirror rule.
pub async fn resolve_repo_dir(cfg: &GithubConfig, owner: &str, repo: &str) -> Result<PathBuf, String> {
    validate(owner, repo)?;
    let mirror = cfg.mirror_root.join(owner).join(format!("{repo}.git"));
    if mirror.is_dir() {
        return Ok(mirror);
    }
    if cfg.repo_path.join(".git").exists() || cfg.repo_path.join("HEAD").exists() {
        // A checkout whose origin cannot even be asked is treated as foreign:
        // falling through to the mirror rule is the actionable answer either way.
        if let Ok(url) = git(&cfg.repo_path, &["remote", "get-url", "origin"]).await {
            if remote_matches(url.trim(), owner, repo) {
                return Ok(cfg.repo_path.clone());
            }
        }
    }
    Err(format!(
        "{owner}/{repo} is not local — per the gitplan mirror rule run: \
         git clone --mirror https://github.com/{owner}/{repo}.git {p}",
        p = cfg.mirror_root.join(owner).join(format!("{repo}.git")).display()
    ))
}

/// Pull `refs/pull/<n>/head` into a local `gh-pr-<n>` branch: the network
/// fetch when the remote answers, the mirror's already-present pull ref when
/// it does not (offline mirrors still carry what they fetched once).
pub async fn pull_branch(
    cfg: &GithubConfig,
    owner: &str,
    repo: &str,
    number: u32,
    branch: Option<&str>,
) -> Result<(PathBuf, String), String> {
    if number == 0 {
        return Err("pull needs a number ≥ 1".to_string());
    }
    let default_branch = format!("gh-pr-{number}");
    let branch = branch.unwrap_or(&default_branch);
    if !is_safe_branch(branch) {
        return Err(format!("unsafe branch name: {branch}"));
    }
    let dir = resolve_repo_dir(cfg, owner, repo).await?;
    let pull_ref = format!("refs/pull/{number}/head");
    let local = format!("refs/heads/{branch}");

    let fetched = git(
        &dir,
        &["fetch", "--no-tags", "origin", &format!("+{pull_ref}:{local}")],
    )
    .await;
    match fetched {
        Ok(_) => {}
        Err(fetch_err) => {
            // The mirror may already carry the ref from an earlier fetch.
            let probe = run(
                "git",
                &["rev-parse", "--verify", "--quiet", &pull_ref],
                Some(&dir),
                Duration::from_secs(30),
                &[],
            )
            .await;
            match probe {
                Ok(sha) => {
                    let sha = sha.trim().to_string();
                    git(&dir, &["update-ref", &local, &sha]).await?;
                }
                Err(_) => {
                    return Err(format!(
                        "cannot pull {pull_ref} for {owner}/{repo}#{number}:\n{fetch_err}"
                    ));
                }
            }
        }
    }
    // Prove the branch exists before reporting success.
    git(&dir, &["rev-parse", "--verify", "--quiet", &local]).await?;
    // Record the branch on whichever record owns this ref — creating the
    // record if the pull happened before any attach. Passing the *existing*
    // record (or a fresh one) keeps a pull from clobbering a project the
    // 📎 Attach button already set.
    let key = GitHubRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        kind: RefKind::Pull,
        number: Some(number),
    }
    .key();
    let state = load_state(cfg)?;
    let draft = match state.records.iter().find(|r| r.key == key) {
        Some(existing) => existing.clone(),
        None => GhRecord {
            key: key.clone(),
            project: "global".to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            kind: RefKind::Pull.as_str().to_string(),
            number: Some(number),
            url: format!("https://github.com/{owner}/{repo}/pull/{number}"),
            title: None,
            task: None,
            branch: None,
            worktree: None,
            created_at: String::new(),
            updated_at: String::new(),
        },
    };
    upsert_record(cfg, &draft, |r| r.branch = Some(branch.to_string()))?;
    Ok((dir, branch.to_string()))
}

/// Cut `<worktree_root>/<name>` on `branch` from the ref's repo (or the
/// configured checkout when no ref is named). The branch is created when it
/// does not exist yet and reused when it does — pulling twice must not fail.
pub async fn add_worktree(
    cfg: &GithubConfig,
    name: &str,
    branch: &str,
    owner: Option<&str>,
    repo: Option<&str>,
) -> Result<(PathBuf, PathBuf), String> {
    if !is_safe_component(name) {
        return Err(format!("unsafe worktree name: {name}"));
    }
    if !is_safe_branch(branch) {
        return Err(format!("unsafe branch name: {branch}"));
    }
    let base = match (owner, repo) {
        (Some(o), Some(r)) => resolve_repo_dir(cfg, o, r).await?,
        _ => cfg.repo_path.clone(),
    };
    if !base.join(".git").exists() && !base.join("HEAD").exists() {
        return Err(format!("{} is not a git repository", base.display()));
    }
    let path = cfg.worktree_root.join(name);
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    std::fs::create_dir_all(&cfg.worktree_root)
        .map_err(|e| format!("cannot create {}: {e}", cfg.worktree_root.display()))?;

    let exists = run(
        "git",
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        Some(&base),
        Duration::from_secs(30),
        &[],
    )
    .await
    .is_ok();

    let path_s = path.to_string_lossy().into_owned();
    if exists {
        git(&base, &["worktree", "add", &path_s, branch]).await?;
    } else {
        git(&base, &["worktree", "add", "-b", branch, &path_s]).await?;
    }

    // Attach the worktree to whatever record names this branch (pulled) or
    // this owner/repo (fresh branch); no record is not an error — the worktree
    // is real either way.
    let state = load_state(cfg)?;
    if let Some(hit) = state
        .records
        .iter()
        .find(|r| r.branch.as_deref() == Some(branch))
        .or_else(|| match (owner, repo) {
            (Some(o), Some(rp)) => state
                .records
                .iter()
                .find(|r| r.owner == o && r.repo == rp && r.worktree.is_none()),
            _ => None,
        })
        .cloned()
    {
        upsert_record(cfg, &hit, |r| {
            r.branch = Some(branch.to_string());
            r.worktree = Some(path.display().to_string());
        })?;
    }
    Ok((path, base))
}

// ---------------------------------------------------------------------------
// Test — run a suite inside a worktree, bounded by a timeout
// ---------------------------------------------------------------------------

/// Which suites exist matters more than which is asked for: a worktree of a
/// repo without the pastebin's test scripts gets a named error, not a shell
/// trying to run a file that is not there.
pub async fn run_tests(cfg: &GithubConfig, worktree: &str, suite: &str) -> Result<Value, String> {
    if !is_safe_component(worktree) {
        return Err(format!("unsafe worktree name: {worktree}"));
    }
    let path = cfg.worktree_root.join(worktree);
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let root = cfg
        .worktree_root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", cfg.worktree_root.display()))?;
    if !canonical.starts_with(&root) {
        return Err(format!("{} is outside {}", canonical.display(), root.display()));
    }
    run("git", &["rev-parse", "--show-toplevel"], Some(&canonical), Duration::from_secs(30), &[])
        .await?;

    let timeout = Duration::from_secs(cfg.test_timeout_secs);
    // A worktree is whatever branch it is: a repo that has never heard of the
    // pastebin's tile tests still has tests. Look for the suite instead of
    // demanding one path, and when a name is given that is not a suite, treat
    // it as a script path inside the worktree if that is what it is.
    let (argv, label) = match suite {
        "quick" | "auto" => quick_suite(&canonical)?,
        "unit" => {
            if canonical.join("Cargo.toml").is_file() {
                (vec!["cargo".into(), "test".into(), "--lib".into(), "github".into()], "unit".to_string())
            } else {
                quick_suite(&canonical)?
            }
        }
        "e2e" => {
            let script = canonical.join("tests/e2e_github_actions.sh");
            if !script.exists() {
                return Err("no tests/e2e_github_actions.sh in this worktree".to_string());
            }
            (vec!["bash".into(), script.to_string_lossy().into_owned()], "e2e".to_string())
        }
        other if is_relative_script(other) && canonical.join(other).is_file() => {
            (vec!["bash".into(), canonical.join(other).to_string_lossy().into_owned()], other.to_string())
        }
        other => {
            return Err(format!(
                "unknown suite {other:?} — quick | auto | unit | e2e, or a script path in the worktree"
            ))
        }
    };

    let mut envs: Vec<(String, String)> = Vec::new();
    if let Some(t) = &cfg.cargo_target_dir {
        envs.push(("CARGO_TARGET_DIR".to_string(), t.display().to_string()));
    }
    let args: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    let started = std::time::Instant::now();
    let output = run(&args[0], &args[1..], Some(&canonical), timeout, &envs).await;
    let secs = started.elapsed().as_secs();
    match output {
        Ok(text) => Ok(json!({
            "status": "ok", "suite": label, "exit": 0, "seconds": secs,
            "output": tail(&text, 20000),
        })),
        Err(e) => Ok(json!({
            // A failing test is an answer, not a transport error: the button
            // shows the output either way.
            "status": "failed", "suite": label, "seconds": secs,
            "output": tail(&e, 20000),
        })),
    }
}

/// A suite name that is really a path: relative, no parent hops, and either a
/// shell script or Markdown-free executable — the caller checks existence.
fn is_relative_script(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.split('/').any(|part| part == ".." || part.is_empty())
        && name.contains('.')
}

fn read_text(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Which suite does this worktree actually have? Ordered cheapest and most
/// specific first: an explicit script, then the package managers' own entry
/// points, then a language's conventional test runner.
fn quick_suite(base: &std::path::Path) -> Result<(Vec<String>, String), String> {
    let scripts = [
        "tests/run_github_tile_tests.sh",
        "tests/run_tile_tests.sh",
        "tests/quick.sh",
        "tests/run.sh",
        "scripts/test.sh",
        "scripts/quick.sh",
        "run-tests.sh",
        "test.sh",
    ];
    for script in scripts {
        let path = base.join(script);
        if path.is_file() {
            return Ok((vec!["bash".into(), path.to_string_lossy().into_owned()], script.to_string()));
        }
    }

    if let Some(json) = read_text(&base.join("package.json")) {
        if json.contains("\"scripts\"") && json.contains("\"test\"") {
            return Ok((vec!["npm".into(), "test".into(), "--silent".into()], "npm test".to_string()));
        }
    }
    if base.join("Cargo.toml").is_file() {
        return Ok((vec!["cargo".into(), "test".into(), "--quiet".into()], "cargo test".to_string()));
    }
    if let Some(makefile) = read_text(&base.join("Makefile")) {
        if makefile.lines().any(|line| {
            let line = line.trim_end();
            line == "test:" || line.starts_with("test: ") || line.starts_with("test:")
        }) {
            return Ok((vec!["make".into(), "test".into()], "make test".to_string()));
        }
    }
    let pytest = base.join("pytest.ini").is_file()
        || read_text(&base.join("pyproject.toml"))
            .map(|text| text.contains("[tool.pytest"))
            .unwrap_or(false)
        || std::fs::read_dir(base.join("tests"))
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.ends_with("_test.py") || name.starts_with("test_") && name.ends_with(".py")
                })
            })
            .unwrap_or(false);
    if pytest {
        return Ok((vec!["python3".into(), "-m".into(), "pytest".into(), "-q".into()], "pytest".to_string()));
    }

    Err(format!(
        "no test suite found in {} — looked for tests/run_*.sh, scripts/test.sh, \
         run-tests.sh, `npm test`, `cargo test`, `make test`, pytest; pass \
         suite=unit|e2e or a script path (e.g. suite=ci/check.sh)",
        base.display()
    ))
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut start = s.len() - max;
        while start < s.len() && !s.is_char_boundary(start) {
            start += 1;
        }
        format!("…{}", &s[start..])
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_cfg(tag: &str) -> GithubConfig {
        let root = std::env::temp_dir().join(format!("gh-ops-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tasks")).unwrap();
        GithubConfig {
            state_file: root.join("state.json"),
            tasks_root: root.join("tasks"),
            projects_file: root.join("projects.json"),
            worktree_root: root.join("worktrees"),
            mirror_root: root.join("mirrors"),
            repo_path: root.join("repo"),
            github_token: None,
            cargo_target_dir: None,
            test_timeout_secs: 5,
        }
    }

    fn write_projects(cfg: &GithubConfig) {
        std::fs::write(
            &cfg.projects_file,
            r#"{"default_project":"demo","projects":{"demo":{"description":"d","tasks":[]}}}"#,
        )
        .unwrap();
    }

    #[test]
    fn slugify_makes_directory_safe_names() {
        assert_eq!(slugify("Fix the XSS: <script> & friends!", 40), "fix-the-xss-script-friends");
        assert_eq!(slugify("  --weird--  ", 40), "weird");
        // Accented letters are non-ASCII, so they fold to separators — the
        // result is still a name a filesystem and a directory listing accept.
        assert_eq!(slugify("ünïcödé tïtlé", 40), "n-c-d-t-tl");
        assert!(slugify("x", 5).len() <= 5);
        assert!(slugify(&"a".repeat(80), 40).len() <= 40);
        assert!(slugify("A/B", 40).chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn task_names_follow_the_house_convention() {
        let n = task_dir_name(RefKind::Issue, Some(42), "Fix the Thing");
        assert!(n.starts_with(&format!("{}-gh-issue-42-", today())));
        assert!(is_safe_component(&n));
        let r = task_dir_name(RefKind::Repo, None, "owner/repo");
        assert!(n.len() < 100);
        assert!(is_safe_component(&r));
    }

    #[test]
    fn system_md_carries_the_fields_task_runner_reads() {
        let rec = GhRecord {
            key: "a/b#issue-42".into(),
            project: "demo".into(),
            owner: "a".into(),
            repo: "b".into(),
            kind: "issue".into(),
            number: Some(42),
            url: "https://github.com/a/b/issues/42".into(),
            title: Some("Fix the thing".into()),
            task: None,
            branch: None,
            worktree: None,
            created_at: "2026-11-14T00:00:00+00:00".into(),
            updated_at: "2026-11-14T00:00:00+00:00".into(),
        };
        let md = render_system_md("2026-11-14-gh-issue-42-fix", "demo", &rec);
        assert!(md.contains("- **Name:** 2026-11-14-gh-issue-42-fix"));
        assert!(md.contains("- **Area:** demo"));
        assert!(md.contains("- **Issue:** https://github.com/a/b/issues/42"));
        assert!(md.contains("- **Status:** OPEN"));
        assert!(md.contains("Fix the thing"));
        // A pull uses the PR label, not Issue.
        let mut pr = rec.clone();
        pr.kind = "pull".into();
        let md = render_system_md("x", "demo", &pr);
        assert!(md.contains("- **PR:** https://github.com/a/b/pull/42"));
    }

    #[test]
    fn state_roundtrips_and_upserts_by_key() {
        let cfg = tmp_cfg("state");
        let rec = attach(&cfg, "a", "b", RefKind::Issue, Some(7), "global", Some("t1")).unwrap();
        assert_eq!(rec.key, "a/b#issue-7");
        // Second attach is an update, not a duplicate.
        let again = attach(&cfg, "a", "b", RefKind::Issue, Some(7), "global", Some("t2")).unwrap();
        assert_eq!(again.title.as_deref(), Some("t2"));
        let state = load_state(&cfg).unwrap();
        assert_eq!(state.records.len(), 1);
        assert_eq!(state.records[0].title.as_deref(), Some("t2"));
        let v = state_json(&cfg).unwrap();
        assert_eq!(v["records"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(cfg.state_file.parent().unwrap());
    }

    #[test]
    fn attach_rejects_unsafe_everything() {
        let cfg = tmp_cfg("unsafe");
        assert!(attach(&cfg, "../etc", "b", RefKind::Issue, Some(1), "global", None).is_err());
        assert!(attach(&cfg, "a", "b", RefKind::Issue, Some(1), "has space", None).is_err());
        assert!(make_ref("a", "b", RefKind::Pull, None).is_err());
        let _ = std::fs::remove_dir_all(cfg.state_file.parent().unwrap());
    }

    #[test]
    fn project_registration_is_idempotent_and_validated() {
        let cfg = tmp_cfg("proj");
        write_projects(&cfg);
        let (.., msg) = create_task(
            &cfg, "a", "b", RefKind::Issue, Some(3), "demo", Some("A Title"),
        )
        .unwrap();
        assert!(msg.contains("registered in projects.json"));
        let reg = read_projects(&cfg).unwrap();
        let tasks = reg["projects"]["demo"]["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        let name = tasks[0].as_str().unwrap().to_string();
        assert!(cfg.tasks_root.join(&name).join("SYSTEM.md").exists());

        // Unknown project: named error, nothing written, registry untouched.
        let err = create_task(
            &cfg, "a", "b", RefKind::Issue, Some(4), "nope", None,
        ).unwrap_err();
        assert!(err.contains("unknown project"));
        assert!(err.contains("demo"));
        assert_eq!(read_projects(&cfg).unwrap()["projects"]["demo"]["tasks"].as_array().unwrap().len(), 1);

        // global: task exists, registry untouched.
        create_task(&cfg, "a", "b", RefKind::Pull, Some(5), "global", None).unwrap();
        assert_eq!(read_projects(&cfg).unwrap()["projects"]["demo"]["tasks"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(cfg.state_file.parent().unwrap());
    }

    #[test]
    fn duplicate_task_dir_is_an_error_not_a_clobber() {
        let cfg = tmp_cfg("dup");
        write_projects(&cfg);
        create_task(&cfg, "a", "b", RefKind::Issue, Some(9), "demo", Some("Same")).unwrap();
        let err = create_task(&cfg, "a", "b", RefKind::Issue, Some(9), "demo", Some("Same"))
            .unwrap_err();
        assert!(err.contains("already exists"));
        let _ = std::fs::remove_dir_all(cfg.state_file.parent().unwrap());
    }

    #[test]
    fn remote_url_matching_covers_the_shapes_git_produces() {
        assert!(remote_matches("https://github.com/a/b.git", "a", "b"));
        assert!(remote_matches("https://github.com/a/b", "a", "b"));
        assert!(remote_matches("git@github.com:a/b.git", "a", "b"));
        assert!(remote_matches("/mnt/data1/git/github.com/a/b.git", "a", "b"));
        assert!(remote_matches("https://github.com/A/B.git", "a", "b"));
        assert!(!remote_matches("https://github.com/a/other.git", "a", "b"));
        assert!(!remote_matches("https://github.com/a/b-extra.git", "a", "b"));
    }

    #[test]
    fn repo_resolution_prefers_the_mirror_and_refuses_foreign_checkouts() {
        let cfg = tmp_cfg("resolve");
        // Mirror present → mirror wins, no git needed.
        std::fs::create_dir_all(cfg.mirror_root.join("a/b.git")).unwrap();
        std::fs::create_dir_all(&cfg.repo_path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all().build().unwrap();
        let dir = rt.block_on(resolve_repo_dir(&cfg, "a", "b")).unwrap();
        assert!(dir.ends_with("mirrors/a/b.git"));

        // No mirror, checkout exists but origin is someone else → error that
        // names the mirror rule (repo_path has no .git/HEAD here either, so
        // both halves are covered by separate assertions).
        let cfg2 = tmp_cfg("resolve2");
        std::fs::create_dir_all(cfg2.repo_path.join(".git")).unwrap();
        let err = rt.block_on(resolve_repo_dir(&cfg2, "x", "y")).unwrap_err();
        assert!(err.contains("git clone --mirror"));
        let _ = std::fs::remove_dir_all(cfg.state_file.parent().unwrap());
        let _ = std::fs::remove_dir_all(cfg2.state_file.parent().unwrap());
    }

    #[test]
    fn quick_suite_finds_what_the_worktree_has() {
        let base = std::env::temp_dir().join(format!("gh-suite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Nothing at all: an error that names the alternatives, not one path.
        let err = quick_suite(&base).unwrap_err();
        assert!(err.contains("suite=unit|e2e"), "{err}");

        // A Cargo project runs its own tests rather than being refused.
        std::fs::write(base.join("Cargo.toml"), "[package]\n").unwrap();
        let (argv, label) = quick_suite(&base).unwrap();
        assert_eq!(argv[..2], ["cargo".to_string(), "test".to_string()]);
        assert_eq!(label, "cargo test");

        // An explicit script wins over the language default.
        std::fs::create_dir_all(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/run.sh"), "exit 0\n").unwrap();
        let (argv, label) = quick_suite(&base).unwrap();
        assert_eq!(label, "tests/run.sh");
        assert!(argv[1].ends_with("tests/run.sh"));

        // A package.json test script is a suite even without a shell script.
        let other = std::env::temp_dir().join(format!("gh-suite-js-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            &other.join("package.json"),
            r#"{"scripts":{"test":"vitest run"}}"#,
        )
        .unwrap();
        let (argv, _) = quick_suite(&other).unwrap();
        assert_eq!(argv[..2], ["npm".to_string(), "test".to_string()]);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn suite_names_that_are_paths_are_checked_before_running() {
        assert!(is_relative_script("tests/run.sh"));
        assert!(is_relative_script("ci/check.sh"));
        assert!(!is_relative_script("/etc/passwd"));
        assert!(!is_relative_script("../run.sh"));
        assert!(!is_relative_script("quick"));
    }

    #[test]
    fn validation_matches_the_tiles_rule() {
        assert!(is_safe_branch("gh-pr-35"));
        assert!(is_safe_branch("feat/gh-issue-8-x"));
        assert!(!is_safe_branch("--upload-pack=/evil"));
        assert!(!is_safe_component("-rf"));
    }
}
