//! # HTTP block API
//!
//! This is the node's own API — the replacement for kubo's `:5001`. It exists
//! because blocks have to arrive from somewhere that is not the same process:
//! CI mirroring the reference index, a migration script, another host pushing
//! a block it holds.
//!
//! Writes are token-gated by `IPFS_WRITE_TOKEN` (header `x-ipfs-token` or
//! `Authorization: Bearer …`). With no token configured the write routes
//! refuse everything: behind nginx every request looks like loopback, so
//! "allow local" would mean "allow the internet" on this host.
//!
//! | route | |
//! |---|---|
//! | `GET  /api/ipfs/stats` | block/pin counts, repo path |
//! | `GET  /api/ipfs/pins` | pinned roots |
//! | `GET  /api/ipfs/block/{cid}` | raw block bytes |
//! | `PUT  /api/ipfs/block/{cid}` | store a block, hash-verified |
//! | `POST /api/ipfs/pin/{cid}` | pin a complete local root |
//! | `POST /api/ipfs/unpin/{cid}` | forget a pin (blocks stay) |
//! | `POST /api/ipfs/mirror` | fetch missing children from gateways, pin |
//! | `POST /api/ipfs/add` | add one file's bytes, answer its root CID |

use actix_web::{web, HttpRequest, HttpResponse, Result};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::ipfs;
use crate::ipfs_node;

/// Compare two tokens without leaking their length or a prefix through timing.
fn token_matches(given: &str, expected: &str) -> bool {
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    a == b
}

/// Is this request allowed to write blocks or pins?
fn authorized(req: &HttpRequest) -> bool {
    let header = req
        .headers()
        .get("x-ipfs-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            req.headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "))
                .map(str::to_string)
        });
    match std::env::var("IPFS_WRITE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
    {
        Some(expected) => header
            .map(|given| token_matches(&given, &expected))
            .unwrap_or(false),
        None => false,
    }
}

fn forbidden() -> HttpResponse {
    HttpResponse::Forbidden().json(json!({
        "error": "writes require the x-ipfs-token header; this node has no IPFS_WRITE_TOKEN configured"
    }))
}

/// `GET /api/ipfs/stats`
pub async fn stats() -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(ipfs_node::stats()))
}

/// `GET /api/ipfs/pins`
pub async fn pins() -> Result<HttpResponse> {
    let pins = ipfs_node::pins();
    Ok(HttpResponse::Ok().json(json!({ "count": pins.len(), "pins": pins })))
}

/// `POST /api/ipfs/pin/{cid}`
pub async fn pin(req: HttpRequest, path: web::Path<String>) -> Result<HttpResponse> {
    if !authorized(&req) {
        return Ok(forbidden());
    }
    let cid = path.into_inner();
    match ipfs_node::pin(&cid, "api") {
        Ok(entry) => Ok(HttpResponse::Ok().json(json!({ "pinned": true, "pin": entry }))),
        Err(e) => Ok(HttpResponse::Conflict().json(json!({ "pinned": false, "error": e }))),
    }
}

/// `POST /api/ipfs/unpin/{cid}`
pub async fn unpin(req: HttpRequest, path: web::Path<String>) -> Result<HttpResponse> {
    if !authorized(&req) {
        return Ok(forbidden());
    }
    let cid = path.into_inner();
    match ipfs_node::unpin(&cid) {
        Ok(true) => Ok(HttpResponse::Ok().json(json!({ "unpinned": true, "cid": cid }))),
        Ok(false) => Ok(HttpResponse::NotFound().json(json!({
            "unpinned": false,
            "error": "that CID was not pinned"
        }))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(json!({ "error": e }))),
    }
}

/// `POST /api/ipfs/add` — add one file's bytes, answer its root CID.
///
/// The blockstore's writer has always been in this process ([`ipfs::ipfs_add_bytes`]);
/// this route is how a migration script or CI reaches it without going through
/// the paste upload path (which also mints a paste). The body is the file, not
/// a framing: a caller that has the bytes gets the same CID the adder gives.
pub async fn add(req: HttpRequest, body: web::Bytes) -> Result<HttpResponse> {
    if !authorized(&req) {
        return Ok(forbidden());
    }
    if body.is_empty() {
        return Ok(HttpResponse::BadRequest().json(json!({ "error": "body is empty" })));
    }
    match ipfs::ipfs_add_bytes(&body) {
        Some(cid) => Ok(HttpResponse::Ok().json(json!({ "cid": cid, "bytes": body.len() }))),
        None => Ok(HttpResponse::InternalServerError()
            .json(json!({ "error": "the adder could not write the blocks" }))),
    }
}

/// `GET /api/ipfs/block/{cid}` — raw block, for CI and for peers that mirror
/// from us.
pub async fn block_get(path: web::Path<String>) -> Result<HttpResponse> {
    let cid = path.into_inner();
    match ipfs::ipfs_cat(&cid) {
        Some(block) => Ok(HttpResponse::Ok()
            .content_type("application/vnd.ipld.raw")
            .insert_header(("X-Content-Type-Options", "nosniff"))
            .body(block)),
        None => Ok(HttpResponse::NotFound().json(json!({
            "error": "block not in this node",
            "cid": cid
        }))),
    }
}

/// `PUT /api/ipfs/block/{cid}` — store one block, only if it hashes to `cid`.
pub async fn block_put(
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Bytes,
) -> Result<HttpResponse> {
    if !authorized(&req) {
        return Ok(forbidden());
    }
    let cid = path.into_inner();
    if body.len() > ipfs_node::MAX_BLOCK_BYTES {
        return Ok(HttpResponse::PayloadTooLarge().json(json!({
            "error": format!("block exceeds {} bytes", ipfs_node::MAX_BLOCK_BYTES)
        })));
    }
    match ipfs::put_verified(&cid, &body) {
        Ok(_) => {
            ipfs_node::invalidate_stats();
            Ok(HttpResponse::Ok().json(json!({
                "stored": true,
                "cid": cid,
                "bytes": body.len()
            })))
        }
        Err(e) => Ok(HttpResponse::BadRequest().json(json!({ "stored": false, "error": e }))),
    }
}

#[derive(Deserialize)]
pub struct MirrorRequest {
    pub cids: Vec<String>,
}

/// `POST /api/ipfs/mirror` — fetch missing children from the public gateways,
/// verify them, then pin.
pub async fn mirror(req: HttpRequest, body: web::Json<MirrorRequest>) -> Result<HttpResponse> {
    if !authorized(&req) {
        return Ok(forbidden());
    }
    if body.cids.is_empty() {
        return Ok(HttpResponse::BadRequest().json(json!({ "error": "cids is empty" })));
    }
    if body.cids.len() > ipfs_node::MAX_ROOTS_PER_REQUEST {
        return Ok(HttpResponse::BadRequest().json(json!({
            "error": format!(
                "at most {} roots per request (got {})",
                ipfs_node::MAX_ROOTS_PER_REQUEST,
                body.cids.len()
            )
        })));
    }
    let report = ipfs_node::mirror(&body.cids).await;
    Ok(HttpResponse::Ok().json(json!({
        "gateways": ipfs_node::gateways(),
        "report": report,
    })))
}
