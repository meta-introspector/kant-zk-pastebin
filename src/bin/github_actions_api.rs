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
            "POST /test": "{worktree,suite?} — quick | unit | e2e inside that worktree",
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
