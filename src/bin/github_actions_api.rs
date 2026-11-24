// github-actions-api — the process the GitHub tile's buttons call.
//
// The web tier renders the tile and answers data questions; this binary is the
// half that acts: it talks to api.github.com, writes the record store, cuts
// task dirs, pulls PR heads, adds worktrees and runs suites. It exists as a
// separate process for the same reason the pipeline API does (see
// src/plugins/pipelight.rs): a run takes minutes, a tile action must not hold
// an actix worker of the public pastebin hostage to it, and the boundary
// between "renders" and "acts" should be a port, not a code comment.
//
// Bind is loopback by default. Behind nginx, `location /gh-api/` proxies here
// (the tile tries `<base>/gh-api` first); with the pastebin on 127.0.0.1:8090
// there is no nginx in front, so the tile falls back to the gh zone
// 127.64.4.1:8460 (the chrooted service's own address).
// directly — CORS is open for exactly that reason, as on the pipeline API.
//
//   GH_ACTIONS_ADDR   default 127.0.0.1:8460
//   GH_STATE_FILE, GH_TASKS_ROOT, GH_PROJECTS_FILE, GH_WORKTREE_ROOT,
//   GH_MIRROR_ROOT, GH_REPO_PATH, GH_CARGO_TARGET_DIR, GH_TEST_TIMEOUT_SECS,
//   GITHUB_TOKEN / GH_TOKEN — see github_ops::GithubConfig::from_env

use actix_cors::Cors;
use actix_web::{web, App, HttpResponse, HttpServer, Responder};
use kant_pastebin::github_ops::{self, GithubConfig};
use kant_pastebin::github_refs::RefKind;
use kant_pastebin::pr_triage;
use serde::Deserialize;
use serde_json::{json, Value};

/// The tile sends one flat shape; which keys matter depends on the op. Empty
/// strings arrive (an untouched worktree-name input) and mean "absent".
#[derive(Debug, Default, Deserialize)]
struct Req {
    owner: Option<String>,
    repo: Option<String>,
    kind: Option<String>,
    #[serde(default, deserialize_with = "de_number")]
    number: Option<u32>,
    project: Option<String>,
    title: Option<String>,
    name: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    suite: Option<String>,
}

/// The triage request. `repos` is `["owner/repo", …]`; with none, the repos
/// something already attached to are used — that is what "active" can mean
/// without inventing a second registry. `max_prs` bounds the per-repo read
/// (two GitHub requests per PR), default 10.
#[derive(Debug, Default, Deserialize)]
struct TriageReq {
    #[serde(default)]
    repos: Vec<String>,
    #[serde(default)]
    max_prs: Option<usize>,
}

/// The dispatch request: `{owner, repo, branch, sha?, workflow?}`. The branch
/// is the ref GitHub runs on, so it is required; `sha` is only used to find the
/// workflow that already ran on the PR's head, and `workflow` overrides that
/// lookup. Nothing here decides *what* runs beyond naming one workflow.
#[derive(Debug, Default, Deserialize)]
struct DispatchReq {
    #[serde(default)]
    owner: String,
    #[serde(default)]
    repo: String,
    #[serde(default, alias = "ref")]
    branch: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    workflow: Option<String>,
    /// The PR's head repo (`owner/repo`). When it is not the repo being
    /// dispatched in, the branch is a fork's and a workflow_dispatch is
    /// impossible; the run the PR already made is re-run instead.
    #[serde(default)]
    head_repo: Option<String>,
}

/// A number that may arrive as `35` or `"35"`. The tile parses before it
/// sends, but any client (a curl one-liner, an older cached page) may not, and
/// "invalid type: string" is a worse answer than the number itself.
fn de_number<'de, D>(de: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<u32>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a u32 or a string of digits")
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            u32::try_from(v).map(Some).map_err(E::custom)
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            u32::try_from(v).map(Some).map_err(E::custom)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let s = v.trim();
            if s.is_empty() {
                return Ok(None);
            }
            s.parse::<u32>().map(Some).map_err(E::custom)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }
    de.deserialize_any(V)
}

impl Req {
    fn owner_repo(&self) -> Result<(&str, &str), HttpResponse> {
        let o = nonempty(self.owner.as_deref()).ok_or_else(|| bad("missing owner"))?;
        let r = nonempty(self.repo.as_deref()).ok_or_else(|| bad("missing repo"))?;
        Ok((o, r))
    }
    fn kind(&self) -> Result<RefKind, HttpResponse> {
        let k = nonempty(self.kind.as_deref()).unwrap_or("repo");
        RefKind::parse(k).ok_or_else(|| bad(&format!("unknown kind {k:?} — issue | pull | repo")))
    }
    fn project(&self) -> &str {
        match nonempty(self.project.as_deref()) {
            Some(p) => p,
            None => "global",
        }
    }
}

fn nonempty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn ok(result: Value) -> HttpResponse {
    HttpResponse::Ok().json(json!({ "status": "ok", "result": result }))
}

fn bad(msg: &str) -> HttpResponse {
    HttpResponse::BadRequest().json(json!({ "status": "error", "error": msg }))
}

fn failed(msg: &str) -> HttpResponse {
    HttpResponse::InternalServerError().json(json!({ "status": "error", "error": msg }))
}

/// Env with a default — the status endpoints read their paths from the unit
/// (GH_SELINUX_STATUS, GH_ZKPERF_ROOT) so the chroot layout stays in the
/// unit file, not in code.
fn gh_env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// GET /selinux/status — the root-side snapshot (`semodule -l` +
/// /etc/selinux/config) that `/usr/local/bin/selinux-status-snapshot`
/// materializes. The store itself is root-only and this API is mdupont, so
/// the snapshot is the honest channel; a missing one is reported as such
/// (the tile shows "run selinux-status-snapshot"), not as an error page.
async fn get_selinux_status() -> impl Responder {
    let path = gh_env(
        "GH_SELINUX_STATUS",
        "/var/lib/github-actions-api/selinux-status.json",
    );
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) => ok(v),
            Err(e) => ok(json!({ "available": false,
                                 "error": format!("snapshot unreadable: {e}") })),
        },
        Err(e) => ok(json!({
            "available": false,
            "error": format!("no snapshot at {path} — run selinux-status-snapshot ({e})"),
        })),
    }
}

#[derive(Default, Deserialize)]
struct ZkQ {
    dir: Option<String>,
}

fn zkperf_root() -> String {
    gh_env(
        "GH_ZKPERF_ROOT",
        "/mnt/data1/time-2026/04-april/01/zkperf-clean/data",
    )
}

/// Resolve `?dir=` (validated — it arrives from a tile or a curl) or the
/// newest `bench-*` recording under the root. No separators, no `..`: the
/// name is joined onto the root verbatim.
fn resolve_bench_dir(root: &str, dir: Option<&str>) -> Result<std::path::PathBuf, String> {
    if let Some(d) = dir {
        if d.is_empty() || d.contains('/') || d.contains("..") || d.contains('\0') {
            return Err(format!("bad dir {d:?}"));
        }
        return Ok(std::path::PathBuf::from(root).join(d));
    }
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    for entry in std::fs::read_dir(root).map_err(|e| format!("{root}: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("bench-") {
            continue;
        }
        let m = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().map(|(t, _)| m > *t).unwrap_or(true) {
            newest = Some((m, name));
        }
    }
    newest
        .map(|(_, name)| std::path::PathBuf::from(root).join(name))
        .ok_or_else(|| format!("no bench-* dir under {root}"))
}

/// GET /zkperf/status[?dir=] — what the recorded bench holds: the phase
/// artifacts (access.json / .te / .lean / .pp), the audit shards, the last
/// recorded commitment. Pure directory reads; the chain data comes from the
/// read-only /mnt/data1 bind.
async fn get_zkperf_status(q: web::Query<ZkQ>) -> impl Responder {
    let root = zkperf_root();
    let dir = match resolve_bench_dir(&root, q.dir.as_deref()) {
        Ok(d) => d,
        Err(e) => return bad(&e),
    };
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => return failed(&format!("{}: {e}", dir.display())),
    };
    let mut files: Vec<String> = Vec::new();
    let mut shards: Vec<String> = Vec::new();
    let mut updated_unix: u64 = 0;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let m = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        updated_unix = updated_unix.max(m);
        if name.starts_with("audit_") && name.ends_with(".cbor") {
            shards.push(name);
        } else {
            files.push(name);
        }
    }
    shards.sort();
    files.sort();
    let commitment = std::fs::read_to_string(dir.join("commitment.txt"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    ok(json!({
        "root": root,
        "dir": name,
        "files": files,
        "shards": shards,
        "commitment": commitment,
        "updated_unix": updated_unix,
    }))
}

/// POST /zkperf/verify[?dir=] — run `zkperf-audit verify` against the
/// recorded chain (the binary sits in the rootfs; the bench is a read-only
/// bind). Verification is hashing a handful of small files, so it runs
/// inline behind `web::block` — no worker is held hostage.
async fn post_zkperf_verify(q: web::Query<ZkQ>) -> impl Responder {
    let root = zkperf_root();
    let dir = match resolve_bench_dir(&root, q.dir.as_deref()) {
        Ok(d) => d,
        Err(e) => return bad(&e),
    };
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let out = web::block(move || {
        std::process::Command::new("/usr/local/bin/zkperf-audit")
            .arg("verify")
            .arg(&dir)
            .output()
    })
    .await;
    let out = match out {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return failed(&format!("spawn zkperf-audit: {e}")),
        Err(e) => return failed(&format!("blocking task: {e}")),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The last JSON line carries {"compliant":…,"root_commitment":…}.
    let parsed: Option<Value> = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .and_then(|l| serde_json::from_str(l.trim()).ok());
    let mut result = parsed.unwrap_or_else(|| json!({}));
    let rc = out.status.code().unwrap_or(-1);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("rc".into(), json!(rc));
        obj.insert("dir".into(), json!(name));
        if obj.get("compliant") != Some(&Value::Bool(true)) && !stderr.trim().is_empty() {
            obj.insert("error".into(), json!(stderr.trim()));
        }
    }
    ok(result)
}

async fn health() -> impl Responder {
    HttpResponse::Ok().json(json!({
        "status": "ok",
        "service": "github-actions-api",
        "version": "0.1.0",
    }))
}

async fn index() -> impl Responder {
    HttpResponse::Ok().json(json!({
        "service": "github-actions-api",
        "endpoints": {
            "GET  /health": "liveness",
            "GET  /state": "the record store every button enriches",
            "GET  /projects": "projects a task may attach to (projects.json)",
            "POST /fetch": "{owner,repo,kind,number?} — read api.github.com",
            "POST /attach": "{owner,repo,kind,number?,project?,title?} — upsert the record",
            "POST /task": "{owner,repo,kind,number?,project?,title?} — task dir + projects.json",
            "POST /pull": "{owner,repo,number,branch?} — fetch refs/pull/N/head into a local branch",
            "POST /worktree": "{name,branch,owner?,repo?} — git worktree add under GH_WORKTREE_ROOT",
            "POST /test": "{worktree,suite?} — auto | unit | e2e, or a script path; auto = whatever suite the worktree has (tests/run_*.sh, scripts/test.sh, npm test, cargo test, make test, pytest)",
            "POST /triage": "{repos?:[owner/repo],max_prs?} — every open PR: Actions verdict, security read, priority",
            "GET  /pr-queue": "the queue the last triage wrote",
            "POST /dispatch": "{owner,repo,branch,sha?,workflow?} — run a workflow on a PR branch",
        },
    }))
}

async fn get_state(cfg: web::Data<GithubConfig>) -> impl Responder {
    match github_ops::state_json(&cfg) {
        Ok(v) => HttpResponse::Ok().json(json!({ "status": "ok", "result": v })),
        Err(e) => failed(&e),
    }
}

async fn get_projects(cfg: web::Data<GithubConfig>) -> impl Responder {
    match github_ops::list_projects(&cfg) {
        Ok(v) => ok(v),
        Err(e) => bad(&e),
    }
}

/// The queue file lives beside the record store: same volume, same owner, and
/// a `pr-queue.json` that can be read without the API running.
fn queue_path(cfg: &GithubConfig) -> std::path::PathBuf {
    cfg.state_file
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("pr-queue.json")
}

/// Which repos to read. Explicit when the caller said so, otherwise the ones
/// the record store has actually touched, deduped in first-seen order.
fn triage_repos(cfg: &GithubConfig, req: &TriageReq) -> Result<Vec<(String, String)>, String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    if req.repos.is_empty() {
        let state = github_ops::load_state(cfg)?;
        for r in &state.records {
            let p = (r.owner.clone(), r.repo.clone());
            if !pairs.contains(&p) {
                pairs.push(p);
            }
        }
        if pairs.is_empty() {
            return Err("no repos to triage: send {\"repos\":[\"owner/repo\"]}".to_string());
        }
    } else {
        for spec in &req.repos {
            let mut it = spec.split('/');
            match (it.next(), it.next(), it.next()) {
                (Some(o), Some(r), None) if !o.is_empty() && !r.is_empty() => {
                    pairs.push((o.to_string(), r.to_string()));
                }
                _ => return Err(format!("not owner/repo: {spec}")),
            }
        }
    }
    Ok(pairs)
}

/// Read every open PR of the given repos, read its Actions verdict and its
/// diff, rank it, and remember the queue. Slow by nature (two GitHub reads per
/// PR) — the tile polls for the answer instead of this holding an actix
/// worker hostage any longer than the reads take.
async fn post_triage(cfg: web::Data<GithubConfig>, body: web::Json<TriageReq>) -> impl Responder {
    let pairs = match triage_repos(&cfg, &body) {
        Ok(p) => p,
        Err(e) => return bad(&e),
    };
    let max_prs = body.max_prs.unwrap_or(10).clamp(1, 50);
    match pr_triage::inventory(&cfg, &pairs, max_prs).await {
        Ok(v) => {
            let path = queue_path(&cfg);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // A queue that could not be remembered is still an answer; say so
            // in the body rather than failing the request.
            let mut v = v;
            if let Err(e) = std::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap_or_default()) {
                v["note"] = json!(format!("queue not saved to {}: {e}", path.display()));
            }
            ok(v)
        }
        Err(e) => failed(&e),
    }
}

/// Queue a GitHub Actions run on a PR's branch. A write, so it says exactly what
/// it dispatched and hands back the run it can see; a dispatch GitHub accepted
/// whose run has not appeared yet is still `dispatched: true` with `run: null`.
async fn post_dispatch(cfg: web::Data<GithubConfig>, body: web::Json<DispatchReq>) -> impl Responder {
    if body.owner.is_empty() || body.repo.is_empty() {
        return bad("send {\"owner\":\"…\",\"repo\":\"…\",\"branch\":\"…\"}");
    }
    match pr_triage::dispatch(
        &cfg,
        &body.owner,
        &body.repo,
        &body.branch,
        &body.sha,
        body.workflow.as_deref(),
        body.head_repo.as_deref(),
    )
    .await
    {
        Ok(v) => ok(v),
        // A refused dispatch is the caller's to fix (naming, scope, a workflow
        // without workflow_dispatch on) or GitHub's (rate limit), and the text
        // says which; 400 is right for the first and close enough for the rest.
        Err(e) => bad(&e),
    }
}

/// The last computed queue, so a tile can show priorities without re-reading
/// every PR (and without spending the rate limit).
async fn get_pr_queue(cfg: web::Data<GithubConfig>) -> impl Responder {
    let path = queue_path(&cfg);
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) => ok(v),
            Err(e) => ok(json!({ "available": false, "path": path, "error": e.to_string() })),
        },
        Err(e) => ok(json!({ "available": false, "path": path, "error": e.to_string() })),
    }
}

/// `kind` is the ref's type; the number follows the kind (an issue/PR number,
/// absent for a repo). Validation of owner/repo happens in github_ops too —
/// this handler's check exists to answer 400 with a sentence, not 500 with a
/// backtrace-shaped message.
async fn post_fetch(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let (owner, repo) = match body.owner_repo() {
        Ok(v) => v,
        Err(r) => return r,
    };
    let kind = match body.kind() {
        Ok(k) => k,
        Err(r) => return r,
    };
    if matches!(kind, RefKind::Issue | RefKind::Pull) && body.number.is_none() {
        return bad("issue/pull fetch needs a number");
    }
    match github_ops::fetch_ref(&cfg, owner, repo, kind, body.number).await {
        Ok(data) => ok(json!({
            "ref": { "owner": owner, "repo": repo, "kind": kind.as_str(), "number": body.number },
            "data": data,
        })),
        Err(e) => failed(&e),
    }
}

async fn post_attach(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let (owner, repo) = match body.owner_repo() {
        Ok(v) => v,
        Err(r) => return r,
    };
    let kind = match body.kind() {
        Ok(k) => k,
        Err(r) => return r,
    };
    match github_ops::attach(&cfg, owner, repo, kind, body.number, body.project(), body.title.as_deref())
    {
        Ok(rec) => ok(serde_json::to_value(&rec).unwrap_or(Value::Null)),
        Err(e) => bad(&e),
    }
}

async fn post_task(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let (owner, repo) = match body.owner_repo() {
        Ok(v) => v,
        Err(r) => return r,
    };
    let kind = match body.kind() {
        Ok(k) => k,
        Err(r) => return r,
    };
    match github_ops::create_task(
        &cfg,
        owner,
        repo,
        kind,
        body.number,
        body.project(),
        body.title.as_deref(),
    ) {
        Ok((rec, msg)) => ok(json!({ "message": msg, "record": rec })),
        Err(e) => bad(&e),
    }
}

async fn post_pull(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let (owner, repo) = match body.owner_repo() {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(number) = body.number else {
        return bad("pull needs a number");
    };
    if number == 0 {
        return bad("pull needs a number ≥ 1");
    }
    let branch = nonempty(body.branch.as_deref());
    // Refuse the unsafe branch here so a paste-supplied flag reads as a bad
    // request, not a server fault — github_ops re-checks regardless.
    if let Some(b) = branch {
        if !kant_pastebin::github_refs::is_safe_branch(b) {
            return bad(&format!("unsafe branch name: {b}"));
        }
    }
    match github_ops::pull_branch(&cfg, owner, repo, number, branch).await {
        Ok((dir, branch)) => ok(json!({
            "message": format!("fetched refs/pull/{number}/head → {branch} in {}", dir.display()),
            "repo_dir": dir.display().to_string(),
            "branch": branch,
        })),
        Err(e) => failed(&e),
    }
}

async fn post_worktree(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let (Some(name), Some(branch)) = (nonempty(body.name.as_deref()), nonempty(body.branch.as_deref()))
    else {
        return bad("worktree needs name and branch");
    };
    if !kant_pastebin::github_refs::is_safe_component(name) {
        return bad(&format!("unsafe worktree name: {name}"));
    }
    if !kant_pastebin::github_refs::is_safe_branch(branch) {
        return bad(&format!("unsafe branch name: {branch}"));
    }
    let owner = nonempty(body.owner.as_deref());
    let repo = nonempty(body.repo.as_deref());
    if owner.is_some() != repo.is_some() {
        return bad("owner and repo go together, or neither");
    }
    match github_ops::add_worktree(&cfg, name, branch, owner, repo).await {
        Ok((path, base)) => ok(json!({
            "message": format!("worktree {} on {branch} at {}", name, path.display()),
            "path": path.display().to_string(),
            "base": base.display().to_string(),
            "branch": branch,
        })),
        Err(e) => failed(&e),
    }
}

async fn post_test(cfg: web::Data<GithubConfig>, body: web::Json<Req>) -> impl Responder {
    let Some(worktree) = nonempty(body.worktree.as_deref()).or(nonempty(body.name.as_deref()))
    else {
        return bad("test needs worktree");
    };
    let suite = nonempty(body.suite.as_deref()).unwrap_or("quick");
    match github_ops::run_tests(&cfg, worktree, suite).await {
        // The result carries its own status — "a failing suite" is data the
        // tile prints, not an HTTP failure to hide behind.
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => bad(&e),
    }
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let addr = std::env::var("GH_ACTIONS_ADDR").unwrap_or_else(|_| "127.0.0.1:8460".to_string());
    let cfg = GithubConfig::from_env();

    eprintln!("🐙 github-actions-api on http://{addr}");
    eprintln!("   state     {}", cfg.state_file.display());
    eprintln!("   tasks     {}", cfg.tasks_root.display());
    eprintln!("   projects  {}", cfg.projects_file.display());
    eprintln!("   worktrees {}", cfg.worktree_root.display());
    eprintln!("   mirrors   {}", cfg.mirror_root.display());
    eprintln!(
        "   token     {}",
        if cfg.github_token.is_some() {
            "present"
        } else {
            "none (60 req/h to api.github.com)"
        }
    );

    let data = web::Data::new(cfg);
    HttpServer::new(move || {
        App::new()
            .wrap(Cors::permissive())
            .app_data(data.clone())
            .app_data(web::JsonConfig::default().limit(1024 * 64))
            .route("/", web::get().to(index))
            .route("/health", web::get().to(health))
            // /state and /projects accept both verbs: the tile's control bar
            // POSTs uniformly (one ghPost), a human or curl reads with GET.
            .route("/state", web::get().to(get_state))
            .route("/state", web::post().to(get_state))
            .route("/projects", web::get().to(get_projects))
            .route("/projects", web::post().to(get_projects))
            .route("/fetch", web::post().to(post_fetch))
            .route("/attach", web::post().to(post_attach))
            .route("/task", web::post().to(post_task))
            .route("/pull", web::post().to(post_pull))
            .route("/worktree", web::post().to(post_worktree))
            .route("/test", web::post().to(post_test))
            .route("/triage", web::post().to(post_triage))
            .route("/pr-queue", web::get().to(get_pr_queue))
            .route("/dispatch", web::post().to(post_dispatch))
            // status tiles (selinux + zkperf): data + the one action
            .route("/selinux/status", web::get().to(get_selinux_status))
            .route("/zkperf/status", web::get().to(get_zkperf_status))
            .route("/zkperf/verify", web::post().to(post_zkperf_verify))
    })
    .bind(&addr)?
    .run()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression: the tile's onclick hands the number over as a string ("35"),
    // and an older cached page may still send one after the tile was fixed.
    #[test]
    fn number_accepts_both_json_shapes() {
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b","number":35}"#).unwrap();
        assert_eq!(r.number, Some(35));
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b","number":"35"}"#).unwrap();
        assert_eq!(r.number, Some(35));
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b"}"#).unwrap();
        assert_eq!(r.number, None);
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b","number":""}"#).unwrap();
        assert_eq!(r.number, None);
        assert!(serde_json::from_str::<Req>(r#"{"number":"abc"}"#).is_err());
    }

    #[test]
    fn kind_defaults_to_repo_and_validates() {
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b"}"#).unwrap();
        assert!(matches!(r.kind(), Ok(RefKind::Repo)));
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b","kind":"pr"}"#).unwrap();
        assert!(matches!(r.kind(), Ok(RefKind::Pull)));
        let r: Req = serde_json::from_str(r#"{"owner":"a","repo":"b","kind":"nonsense"}"#).unwrap();
        assert!(r.kind().is_err());
        assert!(r.owner_repo().is_ok());
        assert!(Req::default().owner_repo().is_err());
    }
}
