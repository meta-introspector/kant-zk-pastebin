//! `room-control` — the Rust HTTP control plane for Kant rooms.
//!
//! It surfaces the `room-zos` verbs and adds post disposition into encrypted
//! IPFS pastes:
//!
//! ```text
//! GET  /health
//! POST /rooms                     create a room (secret -> room, code, link)
//! POST /rooms/join                join a room from a kzinvite code or link
//! POST /rooms/link                re-emit a share link with overrides
//! GET  /rooms?tag=&q=             tagged rooms as posts (no secret)
//! GET  /posts?tag=&q=             tagged room pastes across rooms (no plaintext)
//! POST /scan                      PII + secret scan before publishing
//! GET  /rooms/{room}              room facts (no secret)
//! GET  /rooms/{room}/posts?cursor=N   read relay lines, advance the cursor
//! POST /rooms/{room}/pastes       dispose posts into one encrypted paste
//! GET  /rooms/{room}/pastes       list room pastes (no plaintext)
//! GET  /rooms/{room}/pastes/{id}  fetch, verify and decrypt one paste
//! GET  /rooms/{room}/pastes/{id}/cipher  raw ciphertext block
//! ```
//!
//! Environment:
//!   ROOM_CONTROL_BIND      default 127.0.0.1:8790
//!   ROOM_CONTROL_STATE     default ~/.local/share/kant-room-control/state.json
//!   ROOM_CONTROL_IPFS_API  default http://127.0.0.1:8094
//!   IPFS_WRITE_TOKEN       sent as x-ipfs-token to the IPFS add route
//!
//! ```text
//! room-control [serve|version]
//! ```

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use actix_web::{route, web, App, HttpResponse, HttpServer};
use serde::Deserialize;
use serde_json::{json, Value};

use kant_pastebin::room_control::{Control, DEFAULT_IPFS_API};

#[derive(Deserialize)]
struct CursorQuery {
    cursor: Option<u64>,
}

#[derive(Deserialize)]
struct ListQuery {
    tag: Option<String>,
    q: Option<String>,
}

fn status_for(err: &str) -> u16 {
    let lower = err.to_ascii_lowercase();
    if lower.contains("unknown room") || lower.contains("unknown paste") {
        404
    } else if lower.contains("privacy scan refused") {
        422
    } else if lower.contains("relay")
        || lower.contains("ipfs")
        || lower.contains("decrypt")
        || lower.contains("does not hash")
    {
        502
    } else {
        400
    }
}

fn reply(result: Result<Value, String>) -> HttpResponse {
    match result {
        Ok(value) => HttpResponse::Ok().json(value),
        Err(e) => {
            let status = status_for(&e);
            HttpResponse::build(actix_web::http::StatusCode::from_u16(status).unwrap_or(
                actix_web::http::StatusCode::BAD_REQUEST,
            ))
            .json(json!({ "ok": false, "error": e }))
        }
    }
}

fn body_string(body: &web::Bytes) -> String {
    String::from_utf8_lossy(body).trim().to_string()
}

#[route("/health", method = "GET", method = "HEAD")]
async fn health(ctrl: web::Data<Arc<Control>>) -> HttpResponse {
    HttpResponse::Ok().json(ctrl.stats())
}

#[route("/rooms", method = "GET")]
async fn list_rooms(
    ctrl: web::Data<Arc<Control>>,
    query: web::Query<ListQuery>,
) -> HttpResponse {
    reply(ctrl.list_rooms(query.tag.as_deref(), query.q.as_deref()))
}

#[route("/posts", method = "GET")]
async fn list_posts(
    ctrl: web::Data<Arc<Control>>,
    query: web::Query<ListQuery>,
) -> HttpResponse {
    reply(ctrl.list_posts(query.tag.as_deref(), query.q.as_deref()))
}

#[route("/scan", method = "POST")]
async fn scan(ctrl: web::Data<Arc<Control>>, body: web::Bytes) -> HttpResponse {
    let input = body_string(&body);
    let input = if input.is_empty() { "{}".to_string() } else { input };
    reply(ctrl.scan(&input))
}

#[route("/rooms", method = "POST")]
async fn create_room(ctrl: web::Data<Arc<Control>>, body: web::Bytes) -> HttpResponse {
    let input = body_string(&body);
    let input = if input.is_empty() { "{}".to_string() } else { input };
    reply(ctrl.create_room(&input))
}

#[route("/rooms/join", method = "POST")]
async fn join_room(ctrl: web::Data<Arc<Control>>, body: web::Bytes) -> HttpResponse {
    reply(ctrl.join_room(&body_string(&body)))
}

#[route("/rooms/link", method = "POST")]
async fn link_room(ctrl: web::Data<Arc<Control>>, body: web::Bytes) -> HttpResponse {
    reply(ctrl.link_room(&body_string(&body)))
}

#[route("/rooms/{room}", method = "GET")]
async fn room_info(ctrl: web::Data<Arc<Control>>, path: web::Path<String>) -> HttpResponse {
    reply(ctrl.room_info(&path.into_inner()))
}

#[route("/rooms/{room}/posts", method = "GET")]
async fn fetch_posts(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
    query: web::Query<CursorQuery>,
) -> HttpResponse {
    let room = path.into_inner();
    match ctrl.fetch_posts(&room, query.cursor).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => reply(Err(e)),
    }
}

#[route("/rooms/{room}/pastes", method = "GET")]
async fn list_pastes(ctrl: web::Data<Arc<Control>>, path: web::Path<String>) -> HttpResponse {
    reply(ctrl.list_pastes(&path.into_inner()))
}

#[route("/rooms/{room}/pastes", method = "POST")]
async fn dispose(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
    body: web::Bytes,
) -> HttpResponse {
    let room = path.into_inner();
    let input = body_string(&body);
    let input = if input.is_empty() { "{}".to_string() } else { input };
    match ctrl.dispose(&room, &input).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => reply(Err(e)),
    }
}

#[route("/rooms/{room}/pastes/{id}", method = "GET")]
async fn open_paste(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    let (room, id) = path.into_inner();
    match ctrl.open_paste(&room, &id).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => reply(Err(e)),
    }
}

#[route("/rooms/{room}/pastes/{id}/cipher", method = "GET")]
async fn paste_cipher(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    let (room, id) = path.into_inner();
    match ctrl.paste_cipher(&room, &id).await {
        Ok((paste, bytes)) => HttpResponse::Ok()
            .content_type("application/octet-stream")
            .insert_header(("X-Cipher-Cid", paste.cipher_cid))
            .body(bytes),
        Err(e) => reply(Err(e)),
    }
}

fn default_state_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/kant-room-control/state.json")
}

#[actix_web::main]
async fn main() -> io::Result<()> {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".to_string());
    if cmd == "version" {
        println!("room-control {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cmd != "serve" {
        eprintln!("usage: room-control [serve|version]");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad command"));
    }

    let bind = std::env::var("ROOM_CONTROL_BIND").unwrap_or_else(|_| "127.0.0.1:8790".to_string());
    let state_path = match std::env::var("ROOM_CONTROL_STATE") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => default_state_path(),
    };
    let ipfs_api = std::env::var("ROOM_CONTROL_IPFS_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_IPFS_API.to_string());
    let ipfs_token = std::env::var("IPFS_WRITE_TOKEN").ok();

    let ctrl = Control::open(state_path.clone(), Some(ipfs_api.clone()), ipfs_token)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let data = web::Data::new(Arc::new(ctrl));

    eprintln!(
        "room-control: listening on http://{bind} state={} ipfs={ipfs_api}",
        state_path.display()
    );

    HttpServer::new(move || {
        App::new()
            .app_data(data.clone())
            .service(health)
            .service(list_rooms)
            .service(list_posts)
            .service(scan)
            .service(create_room)
            .service(join_room)
            .service(link_room)
            .service(room_info)
            .service(fetch_posts)
            .service(list_pastes)
            .service(dispose)
            .service(open_paste)
            .service(paste_cipher)
    })
    .bind(&bind)?
    .run()
    .await
}
