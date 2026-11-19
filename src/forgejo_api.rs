//! `/forgejo-api/…` — the forge's rows, for tiles.
//!
//! A tile is rendered synchronously, but the forge is a network away, so the
//! two are joined the way this server already joins a tile to a slow action:
//! the tile renders the frame, and its script asks these endpoints for the rows
//! and fills it in. The endpoints are the only place `FORGEJO_TOKEN` is used, so
//! a token never reaches a browser.
//!
//! The paths are the model's own: `/forgejo-api/repo/{owner}/{repo}/issues`
//! is `client.issues(&repo)` with the query string passed through the typed
//! filters. Only parameters this layer understands are forwarded — an unknown
//! one is ignored rather than relayed, so a paste cannot smuggle a parameter
//! into the forge request.

use std::collections::HashMap;

use actix_web::{web, HttpResponse};
use serde_json::json;

use crate::forgejo::{self, AnyState, IssueKind, RepoRef};

type Params = HashMap<String, String>;

/// The configured forge. Built per request: it is a handle, not a connection,
/// and the environment is read once per call so a restart is not needed to
/// change the address.
fn forge() -> forgejo::Client<forgejo::Http> {
    forgejo::client_from_env()
}

fn ok(data: serde_json::Value) -> HttpResponse {
    HttpResponse::Ok().json(json!({ "ok": true, "data": data }))
}

fn fail(error: forgejo::Error) -> HttpResponse {
    let status = match &error {
        forgejo::Error::Input(_) => 400,
        forgejo::Error::Http { status: 404, .. } => 404,
        forgejo::Error::Http { status: 401 | 403, .. } => 403,
        _ => 502,
    };
    HttpResponse::build(actix_web::http::StatusCode::from_u16(status).unwrap_or(
        actix_web::http::StatusCode::BAD_GATEWAY,
    ))
    .json(json!({ "ok": false, "error": error.to_string() }))
}

fn repo_ref(owner: &str, name: &str) -> std::result::Result<RepoRef, HttpResponse> {
    RepoRef::new(owner, name).map_err(fail)
}

/// Page size: the tile shows a handful, and an unqualified query is cheap.
fn limit(params: &Params) -> u32 {
    params
        .get("limit")
        .and_then(|l| l.parse::<u32>().ok())
        .unwrap_or(forgejo::DEFAULT_LIMIT)
        .clamp(1, 100)
}

fn page(params: &Params) -> u32 {
    params
        .get("page")
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1)
}

fn state(params: &Params) -> AnyState {
    match params.get("state").map(|s| s.as_str()) {
        Some("closed") => AnyState::Closed,
        Some("all") => AnyState::All,
        _ => AnyState::Open,
    }
}

/// What the request named, echoed back so a tile can label its own card.
fn source(owner: &str, name: &str) -> serde_json::Value {
    json!({ "owner": owner, "name": name })
}

// ---------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------

/// GET /forgejo-api/repo/{owner}/{repo}
pub async fn repo(path: web::Path<(String, String)>) -> HttpResponse {
    let (owner, name) = path.into_inner();
    let repo = match repo_ref(&owner, &name) {
        Ok(r) => r,
        Err(response) => return response,
    };
    match forge().repo(&repo).one().await {
        Ok(row) => {
            let issues = forge()
                .issues(&repo)
                .state(AnyState::Open)
                .limit(5)
                .page()
                .await;
            // Pull requests are issues with `type=pulls`; the `/pulls` table
            // itself is not served by every deployment (404 behind this
            // host's proxy), while the issues table always is.
            let pulls = forge()
                .issues(&repo)
                .kind(IssueKind::Pulls)
                .state(AnyState::Open)
                .limit(5)
                .page()
                .await;
            // The open lists are what a forge card is for, but failing to list
            // them leaves a usable repository card, so neither is fatal.
            let (open_issues, issues_total) = match issues {
                Ok(found) => (found.items, found.total),
                Err(_) => (Vec::new(), None),
            };
            let (open_pulls, pulls_total) = match pulls {
                Ok(found) => (found.items, found.total),
                Err(_) => (Vec::new(), None),
            };
            ok(json!({
                "source": source(&owner, &name),
                "repo": row,
                "open_issues": open_issues,
                "open_issues_total": issues_total,
                "open_pulls": open_pulls,
                "open_pulls_total": pulls_total,
            }))
        }
        Err(e) => fail(e),
    }
}

/// GET /forgejo-api/repos?q=…
///
/// Repository search. Forgejo's search answers with its own envelope, which the
/// `Select` for this table unwraps.
pub async fn repos(params: web::Query<Params>) -> HttpResponse {
    let query = params.get("q").map(|q| q.as_str()).unwrap_or("").to_string();
    match forge()
        .repos()
        .search(&query)
        .limit(limit(&params))
        .page()
        .await
    {
        Ok(found) => ok(json!({
            "query": query,
            "repos": found.items,
            "total": found.total,
        })),
        Err(e) => fail(e),
    }
}

// ---------------------------------------------------------------------------
// Issues and pull requests
// ---------------------------------------------------------------------------

/// GET /forgejo-api/repo/{owner}/{repo}/issues?state=&labels=&q=&limit=&page=
pub async fn issues(path: web::Path<(String, String)>, params: web::Query<Params>) -> HttpResponse {
    let (owner, name) = path.into_inner();
    let repo = match repo_ref(&owner, &name) {
        Ok(r) => r,
        Err(response) => return response,
    };

    let forgejo = forge();
    let mut query = forgejo
        .issues(&repo)
        .state(state(&params))
        .kind(IssueKind::Issues)
        .limit(limit(&params))
        .at_page(page(&params));
    if let Some(labels) = params.get("labels").filter(|l| !l.is_empty()) {
        let labels: Vec<&str> = labels.split(',').map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
        query = query.labels(&labels);
    }
    if let Some(q) = params.get("q").filter(|q| !q.is_empty()) {
        query = query.search(q);
    }

    match query.page().await {
        Ok(found) => ok(json!({
            "source": source(&owner, &name),
            "kind": "issues",
            "state": state(&params).as_str(),
            "issues": found.items,
            "total": found.total,
            "page": found.page,
            "next_page": found.next_page(),
        })),
        Err(e) => fail(e),
    }
}

/// GET /forgejo-api/repo/{owner}/{repo}/pulls?state=&limit=&page=
pub async fn pulls(path: web::Path<(String, String)>, params: web::Query<Params>) -> HttpResponse {
    let (owner, name) = path.into_inner();
    let repo = match repo_ref(&owner, &name) {
        Ok(r) => r,
        Err(response) => return response,
    };

    match forge()
        .issues(&repo)
        .kind(IssueKind::Pulls)
        .state(state(&params))
        .limit(limit(&params))
        .at_page(page(&params))
        .page()
        .await
    {
        Ok(found) => ok(json!({
            "source": source(&owner, &name),
            "kind": "pulls",
            "state": state(&params).as_str(),
            "pulls": found.items,
            "total": found.total,
            "page": found.page,
            "next_page": found.next_page(),
        })),
        Err(e) => fail(e),
    }
}

/// GET /forgejo-api/repo/{owner}/{repo}/issues/{number}
///
/// One issue and its thread. The comments are fetched in the same call because
/// a card that shows an issue without its discussion is showing half of it.
pub async fn issue(path: web::Path<(String, String, i64)>) -> HttpResponse {
    let (owner, name, number) = path.into_inner();
    let repo = match repo_ref(&owner, &name) {
        Ok(r) => r,
        Err(response) => return response,
    };

    let issue = match forge().issue(&repo, number).one().await {
        Ok(issue) => issue,
        Err(e) => return fail(e),
    };
    let comments = forge()
        .issue_comments(&repo, number)
        .limit(50)
        .all()
        .await
        .unwrap_or_default();

    ok(json!({
        "source": source(&owner, &name),
        "kind": if issue.is_pull() { "pull" } else { "issue" },
        "issue": issue,
        "comments": comments,
        // The canonical URL, so the tile can link out to the forge itself.
        "html_url": issue.html_url,
    }))
}

/// GET /forgejo-api/health — is the forge reachable, and which version is it?
pub async fn health() -> HttpResponse {
    match forge().get_json("/version", Vec::new()).await {
        Ok(value) => ok(json!({
            "forgejo": value,
            "url": std::env::var("FORGEJO_URL").unwrap_or_else(|_| "http://127.0.0.1:3000".into()),
        })),
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_state_reads_as_open() {
        let mut params = Params::new();
        assert_eq!(state(&params), AnyState::Open);
        params.insert("state".into(), "closed".into());
        assert_eq!(state(&params), AnyState::Closed);
        params.insert("state".into(), "all".into());
        assert_eq!(state(&params), AnyState::All);
        params.insert("state".into(), "nonsense".into());
        assert_eq!(state(&params), AnyState::Open);
    }

    #[test]
    fn limits_are_clamped_to_what_a_tile_can_show() {
        let mut params = Params::new();
        assert_eq!(limit(&params), forgejo::DEFAULT_LIMIT);
        params.insert("limit".into(), "0".into());
        assert_eq!(limit(&params), 1);
        params.insert("limit".into(), "100000".into());
        assert_eq!(limit(&params), 100);
        params.insert("limit".into(), "not a number".into());
        assert_eq!(limit(&params), forgejo::DEFAULT_LIMIT);
    }

    #[test]
    fn pages_start_at_one() {
        let mut params = Params::new();
        assert_eq!(page(&params), 1);
        params.insert("page".into(), "0".into());
        assert_eq!(page(&params), 1);
        params.insert("page".into(), "3".into());
        assert_eq!(page(&params), 3);
    }

    #[test]
    fn a_refused_reference_is_a_bad_request_not_a_request() {
        assert!(repo_ref("mdupont", "kant").is_ok());
        assert!(repo_ref("mdupont", "ka nt").is_err());
        assert!(repo_ref("..", "kant").is_err());
    }

    #[test]
    fn error_statuses_follow_the_cause() {
        assert_eq!(fail(forgejo::Error::Input("bad".into())).status().as_u16(), 400);
        assert_eq!(
            fail(forgejo::Error::Http { status: 404, message: "nope".into() })
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            fail(forgejo::Error::Http { status: 500, message: "boom".into() })
                .status()
                .as_u16(),
            502
        );
        assert_eq!(
            fail(forgejo::Error::Transport("refused".into())).status().as_u16(),
            502
        );
    }
}
