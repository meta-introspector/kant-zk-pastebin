//! The pipeline API, with the tile session in front of it.
//!
//! Why a proxy and not a token in the page: `pipelight-api` is the only process
//! allowed to start a run, and it is open to anything that can reach
//! `127.0.0.1:8091`. The pastebin already holds the deployment secret
//! (`KANT_TILE_PUBLISH_TOKEN`, from the sops registry) and already trades it for
//! a cookie at `POST /api/tiles/login`; so the token belongs on this side of the
//! wire. A page's `fetch` to `/pipeline-api/…` is same-origin, carries that
//! cookie, and gets one of two answers:
//!
//!   200/202 — the request reached the API, which saw `Authorization: Bearer`
//!   401     — `NEEDS_SESSION`, and nothing was started
//!
//! The alternative — embedding the token in the rendered tile — would hand it to
//! every logged-in browser's page source, where any injected paste could read it.
//! nginx points `/pastebin/pipeline-api/` at this route instead of :8091, so the
//! public path and the API's own form path both pass through the same check.

use actix_web::{web, HttpRequest, HttpResponse};
use serde_json::json;

/// Where the runner listens. Loopback on purpose: this is the only front for it.
pub const UPSTREAM: &str = "http://127.0.0.1:8091";

/// `tail` is what nginx stripped from `/pastebin/pipeline-api/`; the API serves
/// the same thing under `/api/`.
pub fn upstream_url(tail: &str, query: &str) -> String {
    let tail = tail.trim_start_matches('/');
    let mut url = format!("{UPSTREAM}/api/{tail}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }
    url
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .unwrap_or_default()
}

/// One refusal shape for both a missing session and an unusable deployment,
/// because they are the same answer to the caller: log in, or ask the operator.
fn refuse((status, message): (u16, String)) -> HttpResponse {
    HttpResponse::build(
        actix_web::http::StatusCode::from_u16(status)
            .unwrap_or(actix_web::http::StatusCode::UNAUTHORIZED),
    )
    .insert_header(("cache-control", "no-store"))
    .json(json!({ "error": message }))
}

/// The runner's own form front: `POST /run?run=<pipeline>`.
///
/// This is what the action buttons on `fast-progress`, `fast-chain` and
/// `ipfs-control` post to through nginx's `/pastebin/run/`. Those pages are
/// static and public, so they cannot carry a credential; the session check here
/// is the credential, and the answer to a reader without one is 401 rather than
/// a deploy. Same check, same refusal as [`proxy`].
pub async fn run(req: HttpRequest, body: web::Bytes) -> HttpResponse {
    let mut url = format!("{UPSTREAM}/");
    if !req.query_string().is_empty() {
        url.push('?');
        url.push_str(req.query_string());
    }
    forward(&req, body, &url).await
}

pub async fn proxy(
    req: HttpRequest,
    body: web::Bytes,
    tail: web::Path<String>,
) -> HttpResponse {
    let url = upstream_url(&tail.into_inner(), req.query_string());
    forward(&req, body, &url).await
}

async fn forward(req: &HttpRequest, body: web::Bytes, url: &str) -> HttpResponse {
    if let Err(refusal) = crate::tile_host::session_allowed(req) {
        return refuse(refusal);
    }
    let token = crate::tile_host::exec_token();
    if token.is_empty() {
        return refuse((
            503,
            "the pipeline front has no token: set KANT_TILE_PUBLISH_TOKEN on the pastebin".to_string(),
        ));
    }

    let method = reqwest::Method::from_bytes(req.method().as_str().as_bytes())
        .unwrap_or(reqwest::Method::POST);
    let mut outbound = client().request(method, url).bearer_auth(&token);
    if let Some(ctype) = req
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
    {
        outbound = outbound.header("content-type", ctype);
    }
    if !body.is_empty() {
        outbound = outbound.body(body.to_vec());
    }

    match outbound.send().await {
        Ok(upstream) => {
            let status = actix_web::http::StatusCode::from_u16(upstream.status().as_u16())
                .unwrap_or(actix_web::http::StatusCode::BAD_GATEWAY);
            let ctype = upstream
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let bytes = upstream.bytes().await.unwrap_or_default();
            HttpResponse::build(status)
                .insert_header(("content-type", ctype))
                .insert_header(("cache-control", "no-store"))
                .body(bytes)
        }
        Err(error) => HttpResponse::BadGateway()
            .insert_header(("cache-control", "no-store"))
            .json(json!({ "error": format!("pipelight-api unreachable: {error}") })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_nginx_tail_onto_the_api_prefix() {
        assert_eq!(
            upstream_url("pipelines", ""),
            "http://127.0.0.1:8091/api/pipelines"
        );
        assert_eq!(
            upstream_url("/pipelines/fast-deploy/run", ""),
            "http://127.0.0.1:8091/api/pipelines/fast-deploy/run"
        );
        assert_eq!(
            upstream_url("approvals", "take=1"),
            "http://127.0.0.1:8091/api/approvals?take=1"
        );
    }

    #[test]
    fn keeps_the_query_that_carries_the_decision() {
        assert_eq!(
            upstream_url("approvals/a1", "decide=1&token=x"),
            "http://127.0.0.1:8091/api/approvals/a1?decide=1&token=x"
        );
    }
}
