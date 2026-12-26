//! Tagged rooms on the pastebin: create/join a room as a tagged post, surface
//! tagged rooms and room posts, and publish a paste into a room on IPFS after
//! the PII + secret scan gate.

use std::env;
use std::sync::Arc;

use actix_web::{web, HttpResponse};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::Paste;
use crate::package_routes::PackageRoutes;
use crate::room_control::Control;

#[derive(Deserialize, Default)]
pub struct FilterQuery {
    tag: Option<String>,
    q: Option<String>,
    workflow: Option<String>,
}

fn base_path() -> String {
    env::var("BASE_PATH").unwrap_or_else(|_| "".to_string())
}

fn spool_dir() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string())
}

fn esc(s: &str) -> String {
    crate::view::html_escape(s)
}

fn clean_tags_value(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        for part in raw.split(',') {
            let tag: String = part
                .trim()
                .trim_start_matches('#')
                .to_lowercase()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
                .take(48)
                .collect();
            if !tag.is_empty() && !out.contains(&tag) {
                out.push(tag);
            }
        }
    };
    match v {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    push(s);
                }
            }
        }
        Some(Value::String(s)) => push(s),
        _ => {}
    }
    out.truncate(16);
    out
}

fn room_tag(room: &str) -> String {
    format!("room:{}", &room[..room.len().min(12)])
}

fn merge_tags(mut a: Vec<String>, b: Vec<String>) -> Vec<String> {
    for t in b {
        if !a.contains(&t) {
            a.push(t);
        }
    }
    a.truncate(16);
    a
}

pub(crate) fn find_paste(id: &str) -> Option<(String, String, Vec<String>)> {
    let dir = spool_dir();
    let entries = crate::handlers::read_index_entries(&dir);
    let entry = entries
        .into_iter()
        .rev()
        .find(|e| e.id == id || e.cid == id)
        .or_else(|| {
            crate::ipfs::paste_id_for_cid(std::path::Path::new(&dir), id).and_then(|resolved| {
                crate::handlers::read_index_entries(&dir)
                    .into_iter()
                    .rev()
                    .find(|e| e.id == resolved)
            })
        })?;
    let content = crate::handlers::read_paste_content(&entry.uucp_path)?;
    Some((entry.id, content, entry.keywords))
}

async fn post_metadata(title: String, content: String, keywords: Vec<String>) -> Option<String> {
    let paste = Paste {
        content: Some(content),
        cid: None,
        title: Some(title),
        description: None,
        keywords: Some(keywords),
        reply_to: None,
    };
    let resp = crate::handlers::create_paste_as(paste, &spool_dir(), Some("room"))
        .await
        .ok()?;
    let bytes = actix_web::body::to_bytes(resp.into_body()).await.ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get("id")?
        .as_str()
        .map(|id| id.to_string())
}

async fn post_room_metadata(v: &Value) -> Option<String> {
    let room = v.get("room").and_then(|x| x.as_str())?.to_string();
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&room[..room.len().min(12)])
        .to_string();
    let tags: Vec<String> = v
        .get("tags")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut keywords = vec!["room".to_string(), room_tag(&room)];
    keywords = merge_tags(keywords, tags.clone());
    let content = format!(
        "Room: {name}\nRoom id: {room}\nTags: {}\n\nJoin with the invite link shared by the room creator.\n",
        tags.join(", ")
    );
    let _ = post_metadata(format!("Room: {name}"), content, keywords).await;
    Some(room)
}

/// `GET /rooms?tag=&q=`
pub async fn page(
    ctrl: web::Data<Arc<Control>>,
    query: web::Query<FilterQuery>,
) -> HttpResponse {
    let bp = base_path();
    let tag = query.tag.as_deref().unwrap_or("").trim();
    let q = query.q.as_deref().unwrap_or("").trim();
    let rooms = ctrl
        .list_rooms(if tag.is_empty() { None } else { Some(tag) }, if q.is_empty() { None } else { Some(q) })
        .unwrap_or_else(|_| json!({ "rooms": [] }));
    let posts = ctrl
        .list_posts(if tag.is_empty() { None } else { Some(tag) }, if q.is_empty() { None } else { Some(q) })
        .unwrap_or_else(|_| json!({ "posts": [] }));

    let mut room_cards = String::new();
    for r in rooms["rooms"].as_array().into_iter().flatten() {
        let room = r["room"].as_str().unwrap_or("");
        let name = r["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&room[..room.len().min(12)]);
        let tags: String = r["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str())
            .map(|t| {
                format!(
                    r#"<a class="tag" href="{bp}/rooms?tag={t}">#{t}</a>"#,
                    bp = esc(&bp),
                    t = esc(t)
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        room_cards.push_str(&format!(
            r#"<article class="card" data-room="{room}">
<h3>{name}</h3>
<div class="meta">room <code>{short}</code> · {pastes} post(s) · {tags}</div>
<div class="room-actions"><a class="channel-link" href="{bp}/channel/{room}">📢 channel</a> <button type="button" class="share-room" data-share-room data-room="{room}" data-name="{name}">🤝 Share room with friend</button><span class="share-status" aria-live="polite"></span></div>
</article>"#,
            room = esc(room),
            name = esc(name),
            short = esc(&room[..room.len().min(16)]),
            pastes = r["pastes"].as_u64().unwrap_or(0),
            tags = tags,
        ));
    }
    if room_cards.is_empty() {
        room_cards.push_str("<p class=\"meta\">No tagged rooms yet.</p>");
    }

    let mut post_cards = String::new();
    for p in posts["posts"].as_array().into_iter().flatten() {
        let id = p["id"].as_str().unwrap_or("");
        let room = p["room"].as_str().unwrap_or("");
        let title = p["title"].as_str().unwrap_or(id);
        let cid = p["cipher_cid"].as_str().unwrap_or("");
        let tags: String = p["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str())
            .map(|t| {
                format!(
                    r#"<a class="tag" href="{bp}/rooms?tag={t}">#{t}</a>"#,
                    bp = esc(&bp),
                    t = esc(t)
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let source = p["source_paste"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| {
                format!(
                    r#" · shared from <a href="{bp}/paste/{s}">paste</a>"#,
                    bp = esc(&bp),
                    s = esc(s)
                )
            })
            .unwrap_or_default();
        post_cards.push_str(&format!(
            r#"<article class="card">
<h3>{title}</h3>
<div class="meta">room <a href="{bp}/rooms?q={room}">{short}</a> · IPFS <code>{cid}</code>{source} · {tags}</div>
</article>"#,
            title = esc(title),
            bp = esc(&bp),
            room = esc(room),
            short = esc(&room[..room.len().min(16)]),
            cid = esc(cid),
            source = source,
            tags = tags,
        ));
    }
    if post_cards.is_empty() {
        post_cards.push_str("<p class=\"meta\">No tagged room posts yet.</p>");
    }

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Rooms · Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:900px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
input,textarea{{background:#111;color:#0f0;border:1px solid #0f0;padding:6px;font-family:monospace;box-sizing:border-box}}
button{{background:#0f0;color:#000;border:none;padding:8px 14px;cursor:pointer;font-weight:bold}}
.nav{{background:#111;padding:10px;margin-bottom:15px;border:1px solid #0f0}}
.nav a{{margin-right:12px}}
.card{{border:1px solid #1f4d1f;background:#0d120d;padding:10px;margin:10px 0}}
.meta{{color:#888;font-size:12px;margin-top:4px}}
.tag{{display:inline-block;background:#111a11;border:1px solid #1f4d1f;border-radius:3px;padding:1px 6px;margin:2px 4px 0 0;font-size:11px;color:#7ad17a}}
form{{background:#111;border:1px solid #0f0;padding:12px;margin:12px 0}}
input[type=text]{{width:100%;margin:4px 0 8px}}
.status{{color:#ff0;font-size:12px;margin-top:6px;white-space:pre-wrap}}
.room-actions{{margin-top:8px;display:flex;gap:8px;align-items:center;flex-wrap:wrap}}
.share-room{{padding:6px 10px}}
.share-status{{color:#ff0;font-size:12px}}
</style>
</head><body>
<nav class="nav"><a href="{bp}/">🏠 Home</a><a href="{bp}/browse">📚 Browse</a><a href="{bp}/rooms">🚪 Rooms</a><a href="{bp}/packages">📦 Nora packages</a><a href="{bp}/ipfs">🧩 IPFS Index</a></nav>
<h1>🚪 Tagged Rooms</h1>
<p class="meta">A room is posted with tags; join it with the invite link shared by its creator. Publishing a post seals it, pins the ciphertext on IPFS, and runs the PII + secret scan first.</p>

<form id="createRoom">
<h2>Post a room</h2>
<input type="text" id="roomName" placeholder="room name" maxlength="120">
<input type="text" id="roomTags" placeholder="tags (comma separated)">
<input type="text" id="roomRelay" placeholder="relay (optional)">
<button type="submit">Post room with tags</button>
<div class="status" id="createStatus"></div>
</form>

<form id="joinRoom">
<h2>Join a room</h2>
<textarea id="joinInvite" rows="3" style="width:100%" placeholder="paste the kzinvite link or code"></textarea>
<input type="text" id="joinTags" placeholder="tags for this room (optional)">
<button type="submit">Join room</button>
<div class="status" id="joinStatus"></div>
</form>

<form method="get" action="{bp}/rooms">
<label>Tag <input type="text" name="tag" value="{tag}" placeholder="any"></label>
<label>Search <input type="text" name="q" value="{q}" placeholder="room or post title"></label>
<button type="submit">Filter</button>
</form>

<h2>Rooms</h2>
{room_cards}
<h2>Tagged room posts</h2>
{post_cards}

<script>
const bp = {bp_js};
function tagsOf(id) {{
  return document.getElementById(id).value.split(',').map(s => s.trim()).filter(Boolean);
}}
document.getElementById('createRoom').onsubmit = async (e) => {{
  e.preventDefault();
  const status = document.getElementById('createStatus');
  status.textContent = 'creating room, scanning tags, posting metadata…';
  const relay = document.getElementById('roomRelay').value.trim();
  const body = {{ name: document.getElementById('roomName').value.trim(), tags: tagsOf('roomTags') }};
  if (relay) body.relay = relay;
  const res = await fetch(bp + '/api/rooms', {{ method: 'POST', headers: {{'Content-Type': 'application/json'}}, body: JSON.stringify(body) }});
  const d = await res.json().catch(() => ({{}}));
  if (!res.ok || !d.ok) {{ status.textContent = 'Error: ' + (d.error || res.status); return; }}
  status.textContent = 'room posted: ' + d.room + '\ninvite link (keep private): ' + d.link;
  setTimeout(() => location.reload(), 1500);
}};
document.getElementById('joinRoom').onsubmit = async (e) => {{
  e.preventDefault();
  const status = document.getElementById('joinStatus');
  status.textContent = 'joining room…';
  const res = await fetch(bp + '/api/rooms/join', {{ method: 'POST', headers: {{'Content-Type': 'application/json'}}, body: JSON.stringify({{ invite: document.getElementById('joinInvite').value.trim(), tags: tagsOf('joinTags') }}) }});
  const d = await res.json().catch(() => ({{}}));
  if (!res.ok || !d.ok) {{ status.textContent = 'Error: ' + (d.error || res.status); return; }}
  status.textContent = 'joined room ' + d.room + ' — opening channel…';
  setTimeout(() => location.assign(bp + '/channel/' + encodeURIComponent(d.room)), 600);
}};
function fallbackCopy(text) {{
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.setAttribute('readonly', '');
  ta.style.position = 'fixed';
  ta.style.left = '-9999px';
  document.body.appendChild(ta);
  ta.select();
  let ok = false;
  try {{ ok = document.execCommand('copy'); }} catch (e) {{}}
  document.body.removeChild(ta);
  return ok;
}}
async function shareRoom(btn) {{
  const room = btn.getAttribute('data-room');
  const name = btn.getAttribute('data-name') || room.slice(0, 12);
  const status = btn.parentElement.querySelector('.share-status');
  status.textContent = 'preparing invite…';
  try {{
    const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/link', {{ method: 'POST' }});
    const d = await res.json().catch(() => ({{}}));
    if (!res.ok || !d.ok || !d.link) throw new Error(d.error || ('HTTP ' + res.status));
    const link = d.link;
    if (navigator.share) {{
      try {{
        await navigator.share({{ title: 'Join room: ' + name, text: 'Join my encrypted room:', url: link }});
        status.textContent = 'shared';
        return;
      }} catch (err) {{
        if (err && err.name === 'AbortError') {{ status.textContent = ''; return; }}
      }}
    }}
    let copied = false;
    if (navigator.clipboard && navigator.clipboard.writeText) {{
      try {{ await navigator.clipboard.writeText(link); copied = true; }} catch (e) {{}}
    }}
    if (!copied) copied = fallbackCopy(link);
    if (copied) {{
      status.textContent = 'invite link copied — send it to your friend';
    }} else {{
      status.textContent = 'copy failed';
      window.prompt('Copy this room invite link', link);
    }}
  }} catch (err) {{
    status.textContent = 'share failed: ' + (err && err.message ? err.message : err);
  }}
}}
document.querySelectorAll('[data-share-room]').forEach(btn => btn.addEventListener('click', () => shareRoom(btn)));
(function openInviteFromHash() {{
  const raw = decodeURIComponent(location.hash.slice(1));
  const tag = '6b7a696e76697465';
  const at = raw.toLowerCase().indexOf(tag);
  if (at < 0) return;
  const m = raw.slice(at).match(/^[0-9a-fA-F:]+/);
  if (!m) return;
  document.getElementById('joinInvite').value = m[0];
  document.getElementById('joinRoom').requestSubmit();
}})();
</script>
</body></html>"#,
        bp = esc(&bp),
        bp_js = crate::view::js_string(&bp),
        tag = esc(tag),
        q = esc(q),
        room_cards = room_cards,
        post_cards = post_cards,
    );
    HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html)
}

pub async fn api_list_rooms(
    ctrl: web::Data<Arc<Control>>,
    query: web::Query<FilterQuery>,
) -> HttpResponse {
    match ctrl.list_rooms(query.tag.as_deref(), query.q.as_deref()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => HttpResponse::BadRequest().json(json!({ "ok": false, "error": e })),
    }
}

pub async fn api_list_posts(
    ctrl: web::Data<Arc<Control>>,
    query: web::Query<FilterQuery>,
) -> HttpResponse {
    match ctrl.list_posts(query.tag.as_deref(), query.q.as_deref()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => HttpResponse::BadRequest().json(json!({ "ok": false, "error": e })),
    }
}

pub async fn api_create_room(
    ctrl: web::Data<Arc<Control>>,
    body: web::Json<Value>,
) -> HttpResponse {
    let input = body.into_inner().to_string();
    match ctrl.create_room(&input) {
        Ok(v) => {
            post_room_metadata(&v).await;
            HttpResponse::Ok().json(v)
        }
        Err(e) => HttpResponse::BadRequest().json(json!({ "ok": false, "error": e })),
    }
}

pub async fn api_join_room(
    ctrl: web::Data<Arc<Control>>,
    body: web::Json<Value>,
) -> HttpResponse {
    let input = body.into_inner().to_string();
    match ctrl.join_room(&input) {
        Ok(v) => {
            post_room_metadata(&v).await;
            HttpResponse::Ok().json(v)
        }
        Err(e) => HttpResponse::BadRequest().json(json!({ "ok": false, "error": e })),
    }
}

/// `POST /api/rooms/{room}/link`: mint the room's invite link on demand for
/// the “Share room with friend” button. Kept out of the listing HTML.
pub async fn api_room_link(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
) -> HttpResponse {
    let room = path.into_inner();
    match ctrl.room_link_for(&room) {
        Ok(v) => HttpResponse::Ok()
            .insert_header(("Cache-Control", "no-store"))
            .json(v),
        Err(e) => {
            let status = if e.to_ascii_lowercase().contains("unknown room") {
                actix_web::http::StatusCode::NOT_FOUND
            } else {
                actix_web::http::StatusCode::BAD_REQUEST
            };
            HttpResponse::build(status)
                .insert_header(("Cache-Control", "no-store"))
                .json(json!({ "ok": false, "error": e }))
        }
    }
}

pub async fn api_scan(
    ctrl: web::Data<Arc<Control>>,
    body: web::Json<Value>,
) -> HttpResponse {
    let input = body.into_inner().to_string();
    match ctrl.scan(&input) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => HttpResponse::BadRequest().json(json!({ "ok": false, "error": e })),
    }
}

/// `POST /api/rooms/{room}/publish` (room may be `__new__`/empty to create
/// one from the post): scan PII + secrets, seal, pin ciphertext on IPFS.
pub async fn api_publish(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
    body: web::Json<Value>,
) -> HttpResponse {
    let body = body.into_inner();
    let mut paste_id = body
        .get("paste_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let mut text = body
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut title = body
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut tags = clean_tags_value(body.get("tags"));
    let mut source_paste = String::new();

    if let Some(id) = paste_id.take() {
        match find_paste(&id) {
            Some((resolved, content, keywords)) => {
                text = Some(content);
                if title.as_deref().unwrap_or("").trim().is_empty() {
                    let entry = crate::handlers::read_index_entries(&spool_dir())
                        .into_iter()
                        .rev()
                        .find(|e| e.id == resolved || e.cid == id);
                    title = entry.map(|e| e.title).filter(|s| !s.trim().is_empty());
                }
                tags = merge_tags(tags, keywords.into_iter().map(|t| t.to_lowercase()).collect());
                source_paste = resolved;
            }
            None => {
                return HttpResponse::NotFound().json(json!({
                    "ok": false,
                    "error": format!("paste content unavailable for id: {id}")
                }));
            }
        }
    }
    let Some(text) = text.filter(|s| !s.is_empty()) else {
        return HttpResponse::BadRequest().json(json!({
            "ok": false,
            "error": "publish needs paste_id or text"
        }));
    };

    let mut room = path.into_inner().trim().to_string();
    let mut created: Option<Value> = None;
    if room.is_empty() || room == "__new__" {
        let post_title = title.clone().unwrap_or_else(|| "room post".to_string());
        let input = json!({
            "name": post_title,
            "tags": tags.clone(),
        });
        match ctrl.create_room(&input.to_string()) {
            Ok(v) => {
                post_room_metadata(&v).await;
                room = v["room"].as_str().unwrap_or("").to_string();
                created = Some(v);
            }
            Err(e) => {
                return HttpResponse::BadRequest().json(json!({ "ok": false, "error": e }));
            }
        }
    }

    let input = json!({
        "text": text,
        "title": title,
        "tags": tags,
        "source_paste": source_paste,
    });
    match ctrl.dispose(&room, &input.to_string()).await {
        Ok(mut v) => {
            if let Some(c) = created {
                v["room_created"] = json!({
                    "room": c["room"],
                    "name": c["name"],
                    "tags": c["tags"],
                    "link": c["link"],
                    "code": c["code"],
                });
            }
            // A metadata post, not the plaintext: browse can surface it by tag
            // without ever putting the sealed body in the public spool.
            let title = v["title"].as_str().unwrap_or("room post").to_string();
            let post_tags: Vec<String> = v["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect();
            let mut keywords = vec!["room-post".to_string(), room_tag(&room)];
            keywords = merge_tags(keywords, post_tags);
            let content = format!(
                "Room: {room}\nRoom post: {id}\nTitle: {title}\nTags: {tags}\nCiphertext CID: {cid}\nSource paste: {src}\n",
                room = room,
                id = v["id"].as_str().unwrap_or(""),
                title = title,
                tags = keywords.join(", "),
                cid = v["cipher_cid"].as_str().unwrap_or(""),
                src = source_paste,
            );
            let meta_title = format!("Room post: {}", title);
            post_metadata(meta_title, content, keywords).await;
            HttpResponse::Ok().json(v)
        }
        Err(e) => {
            let status = if e.to_ascii_lowercase().contains("privacy scan refused") {
                actix_web::http::StatusCode::UNPROCESSABLE_ENTITY
            } else if e.to_ascii_lowercase().contains("unknown room") {
                actix_web::http::StatusCode::NOT_FOUND
            } else if e.to_ascii_lowercase().contains("ipfs") {
                actix_web::http::StatusCode::BAD_GATEWAY
            } else {
                actix_web::http::StatusCode::BAD_REQUEST
            };
            HttpResponse::build(status).json(json!({ "ok": false, "error": e }))
        }
    }
}

fn base_url_host() -> String {
    env::var("BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://solana.solfunmeme.com".to_string())
}

fn microsite_public_base() -> String {
    env::var("MICROSITE_PUBLIC_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/microsite", base_url_host()))
}

/// Relay used for rooms created by the public-microsite flow. The room-zos
/// default (`kant.cicada71.net`) sits behind a Cloudflare challenge and cannot
/// serve the browser chat client, so default to the working Worker relay.
const DEFAULT_MICROSITE_RELAY: &str = "https://kant-zk-relay-wasm.jmikedupont2.workers.dev";

fn microsite_relay_override() -> Option<String> {
    env::var("KANT_MICROSITE_RELAY")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

fn microsite_root() -> Result<std::path::PathBuf, String> {
    env::var("KANT_MICROSITE_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "KANT_MICROSITE_DIR is not configured".to_string())
}

fn microsite_spec_dir() -> std::path::PathBuf {
    env::var("KANT_MICROSITE_SPEC_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(&spool_dir()).join(".microsites"))
}

fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in title.chars() {
        let lc = c.to_ascii_lowercase();
        if lc.is_ascii_alphanumeric() {
            out.push(lc);
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "paste".to_string()
    } else {
        out
    }
}

fn short_hash(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(s.as_bytes());
    hex::encode(&d[..4])
}

fn read_microsite_manifest(root: &std::path::Path, slug: &str) -> Option<Value> {
    let text = std::fs::read_to_string(root.join(slug).join("manifest.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn existing_microsite_json(
    ctrl: &Control,
    slug: &str,
    manifest: &Value,
) -> Value {
    let room = manifest["room"].as_str().unwrap_or("");
    let relay_override = microsite_relay_override();
    let invite_link = ctrl
        .room_link_for_relay(room, relay_override.as_deref())
        .ok()
        .and_then(|v| v["link"].as_str().map(str::to_string))
        .unwrap_or_default();
    let microsite_url = format!("{}/{}/", microsite_public_base(), slug);
    json!({
        "ok": true,
        "existing": true,
        "slug": slug,
        "microsite_url": microsite_url,
        "public_page": microsite_url,
        "room": room,
        "relay": manifest["relay"],
        "invite_link": invite_link,
        "room_post": manifest["roomPost"],
        "cipher_cid": manifest["cipherCid"],
        "content_cid": manifest["contentCid"],
        "source_paste": manifest["sourcePaste"],
    })
}

/// `POST /api/microsite/publish` — turn one paste into a public microsite:
/// scrub secrets, run the PII/secret scan, seal the post into a room (new or
/// existing), pin the ciphertext on IPFS, write a spec, run the Node builder
/// into `KANT_MICROSITE_DIR`, and return the public URL + invite link.
pub async fn api_publish_microsite(
    ctrl: web::Data<Arc<Control>>,
    body: web::Json<Value>,
) -> HttpResponse {
    let body = body.into_inner();
    let paste_id = body
        .get("paste_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(paste_id) = paste_id else {
        return HttpResponse::BadRequest()
            .json(json!({ "ok": false, "error": "publish needs paste_id" }));
    };
    let Some((resolved, raw_content, keywords)) = find_paste(&paste_id) else {
        return HttpResponse::NotFound().json(json!({
            "ok": false,
            "error": format!("paste content unavailable for id: {paste_id}")
        }));
    };
    let entries = crate::handlers::read_index_entries(&spool_dir());
    let entry = entries.iter().rev().find(|e| e.id == resolved).cloned();
    let title_raw = body
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| entry.as_ref().map(|e| e.title.clone()).filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| resolved.clone());
    let title = crate::redact::scrub(&title_raw);
    let summary_raw = body
        .get("summary")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            entry
                .as_ref()
                .and_then(|e| e.description.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| format!("Public microsite for {title}: content, IPFS provenance, and a chat room invite."));
    let summary = crate::redact::scrub(&summary_raw);
    let content = crate::redact::scrub(&raw_content);

    // The public page embeds the content verbatim, so run the same privacy
    // gate as a room publication before anything is sealed or built.
    let scan = crate::privacy_scan::scan(&format!("{title}\n{summary}\n{content}"));
    if !scan.clean() {
        return HttpResponse::UnprocessableEntity().json(json!({
            "ok": false,
            "error": format!(
                "privacy scan refused public microsite: found {} — redact it in the paste before publishing",
                scan.findings().join(", ")
            ),
            "scan": scan.to_json(),
        }));
    }

    let mut tags = clean_tags_value(body.get("tags"));
    tags = merge_tags(
        tags,
        keywords
            .into_iter()
            .filter(|k| !k.starts_with("cid-"))
            .map(|k| k.to_lowercase())
            .collect(),
    );

    let root = match microsite_root() {
        Ok(p) => p,
        Err(e) => return HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e })),
    };
    let source_paste = format!("{}/paste/{}", public_base(), resolved);
    let requested_slug = body
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_slug = requested_slug.is_some();
    let mut slug = if let Some(raw) = requested_slug {
        let s = raw.to_ascii_lowercase();
        let slug_ok = s.len() <= 64
            && s.chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !slug_ok {
            return HttpResponse::BadRequest().json(json!({
                "ok": false,
                "error": "slug must start with a-z/0-9 and use only a-z, 0-9, and - (max 64 chars)"
            }));
        }
        s
    } else {
        let base = slugify_title(&title);
        if let Some(m) = read_microsite_manifest(&root, &base) {
            if m["sourcePaste"].as_str() == Some(source_paste.as_str()) {
                return HttpResponse::Ok().json(existing_microsite_json(&ctrl, &base, &m));
            }
            format!("{}-{}", base, short_hash(&resolved))
        } else {
            base
        }
    };
    if let Some(m) = read_microsite_manifest(&root, &slug) {
        if m["sourcePaste"].as_str() == Some(source_paste.as_str()) {
            return HttpResponse::Ok().json(existing_microsite_json(&ctrl, &slug, &m));
        }
        if explicit_slug {
            return HttpResponse::Conflict().json(json!({
                "ok": false,
                "error": format!("microsite slug already exists for another paste: {slug}")
            }));
        }
        // Extremely unlikely hash collision for an automatic slug: fall back
        // to the full paste id token.
        slug = format!("{}-{}", slug, &resolved[resolved.len().saturating_sub(8)..]);
        if read_microsite_manifest(&root, &slug).is_some() {
            return HttpResponse::Conflict().json(json!({
                "ok": false,
                "error": format!("could not choose a free microsite slug for {resolved}")
            }));
        }
    }

    let requested_room = body
        .get("room")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let mut created_room: Option<Value> = None;
    let preferred_relay = microsite_relay_override()
        .unwrap_or_else(|| DEFAULT_MICROSITE_RELAY.to_string());
    let room_value = if requested_room.is_empty() || requested_room == "__new__" {
        let input = json!({
            "name": title.clone(),
            "tags": tags.clone(),
            "relay": preferred_relay,
        });
        match ctrl.create_room(&input.to_string()) {
            Ok(v) => {
                post_room_metadata(&v).await;
                created_room = Some(v.clone());
                v
            }
            Err(e) => return err_reply(e),
        }
    } else {
        match ctrl.room_link_for_relay(requested_room, microsite_relay_override().as_deref()) {
            Ok(mut v) => {
                let has_relay = v
                    .get("relay")
                    .and_then(|r| r.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !has_relay {
                    if let Ok(info) = ctrl.room_info(requested_room) {
                        v["relay"] = info["relay"].clone();
                    }
                }
                v
            }
            Err(e) => return err_reply(e),
        }
    };
    let room = room_value["room"].as_str().unwrap_or(requested_room).to_string();
    let invite_link = room_value["link"].as_str().unwrap_or("").trim().to_string();
    if invite_link.is_empty() {
        return HttpResponse::BadGateway()
            .json(json!({ "ok": false, "error": "room has no invite link for the microsite" }));
    }
    let relay = microsite_relay_override().unwrap_or_else(|| {
        room_value["relay"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string()
    });
    let relay_lower = relay.to_ascii_lowercase();
    if !(relay_lower.starts_with("http://") || relay_lower.starts_with("https://")) {
        return HttpResponse::BadGateway()
            .json(json!({ "ok": false, "error": "room has no http(s) relay configured" }));
    }

    let dispose_input = json!({
        "text": content,
        "title": title,
        "tags": tags,
        "source_paste": resolved,
    });
    let disposed = match ctrl.dispose(&room, &dispose_input.to_string()).await {
        Ok(v) => v,
        Err(e) => return err_reply(e),
    };
    let cipher_cid = disposed["cipher_cid"].as_str().unwrap_or("").to_string();
    let room_post = disposed["id"].as_str().unwrap_or("").to_string();

    let spec = json!({
        "slug": slug,
        "title": title,
        "summary": summary,
        "content": content,
        "invite": invite_link,
        "relay": relay,
        "sourcePaste": source_paste,
        "cipherCid": cipher_cid,
        "roomPost": room_post,
        "ipfsBase": format!("{}/ipfs", public_base()),
        "fullClient": format!("{}/", public_base()),
    });
    let spec_dir = microsite_spec_dir();
    if let Err(e) = std::fs::create_dir_all(&spec_dir) {
        return HttpResponse::InternalServerError().json(json!({
            "ok": false,
            "error": format!("could not create microsite spec dir {}: {e}", spec_dir.display())
        }));
    }
    let spec_path = spec_dir.join(format!("{slug}.json"));
    let spec_text = match serde_json::to_string_pretty(&spec) {
        Ok(t) => t,
        Err(e) => return HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e.to_string() })),
    };
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&spec_path)
        {
            Ok(f) => f,
            Err(e) => {
                return HttpResponse::InternalServerError().json(json!({
                    "ok": false,
                    "error": format!("could not write spec {}: {e}", spec_path.display())
                }))
            }
        };
        if let Err(e) = f.write_all(spec_text.as_bytes()) {
            return HttpResponse::InternalServerError().json(json!({
                "ok": false,
                "error": format!("could not write spec {}: {e}", spec_path.display())
            }));
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = std::fs::write(&spec_path, spec_text.as_bytes()) {
            return HttpResponse::InternalServerError().json(json!({
                "ok": false,
                "error": format!("could not write spec {}: {e}", spec_path.display())
            }));
        }
    }

    let node = env::var("KANT_MICROSITE_NODE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node".to_string());
    let script = env::var("KANT_MICROSITE_SCRIPT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "scripts/build-microsite.mjs".to_string());
    let build = tokio::process::Command::new(&node)
        .arg(&script)
        .arg("--spec")
        .arg(&spec_path)
        .arg("--out")
        .arg(&root)
        .output()
        .await;
    match build {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            return HttpResponse::BadGateway().json(json!({
                "ok": false,
                "error": format!("microsite builder failed: {}", err.trim())
            }));
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(json!({
                "ok": false,
                "error": format!("could not run microsite builder ({node} {script}): {e}")
            }));
        }
    }
    let manifest = read_microsite_manifest(&root, &slug);
    let microsite_url = format!("{}/{}/", microsite_public_base(), slug);

    // Metadata paste (no plaintext), same pattern as a room publication.
    let post_title = disposed["title"].as_str().unwrap_or("room post").to_string();
    let post_tags: Vec<String> = disposed["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(|s| s.to_string()))
        .collect();
    let mut meta_keywords = vec!["microsite".to_string(), "room-post".to_string(), room_tag(&room)];
    meta_keywords = merge_tags(meta_keywords, post_tags);
    let meta_content = format!(
        "Microsite: {microsite_url}\nRoom: {room}\nRoom post: {room_post}\nTitle: {post_title}\nTags: {tags}\nCiphertext CID: {cipher_cid}\nSource paste: {source_paste}\n",
        tags = meta_keywords.join(", "),
    );
    post_metadata(format!("Microsite: {post_title}"), meta_content, meta_keywords).await;

    let mut out = json!({
        "ok": true,
        "existing": false,
        "slug": slug,
        "microsite_url": microsite_url,
        "public_page": microsite_url,
        "room": room,
        "relay": relay,
        "invite_link": invite_link,
        "room_post": room_post,
        "cipher_cid": cipher_cid,
        "content_cid": manifest.as_ref().and_then(|m| m["contentCid"].as_str()).unwrap_or(""),
        "redacted": disposed["redacted"],
        "scan": disposed["scan"],
        "source_paste": source_paste,
    });
    if let Some(c) = created_room {
        out["room_created"] = json!({
            "room": c["room"],
            "name": c["name"],
            "tags": c["tags"],
            "link": c["link"],
        });
    }
    HttpResponse::Ok().json(out)
}

#[derive(Deserialize, Default)]
pub struct MicrositeSlugQuery {
    slug: Option<String>,
}

fn valid_microsite_slug(slug: &str) -> bool {
    let s = slug.trim();
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn microsite_cf_queue_dir() -> std::path::PathBuf {
    env::var("KANT_MICROSITE_CF_QUEUE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/mnt/data3/kant/microsite-publish-queue"))
}

fn microsite_cf_base() -> String {
    env::var("KANT_MICROSITE_CF_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://kant-zk-relay-wasm.jmikedupont2.workers.dev".to_string())
}

fn microsite_cf_url(slug: &str) -> String {
    format!("{}/microsite/{}/", microsite_cf_base(), slug)
}

/// `POST /api/microsite/cf-publish` — queue a publish of the built microsite
/// bundle to the Cloudflare Worker. The queue drain runs as the owner of the
/// SOPS key and wrangler, since the pastebin service cannot read either.
pub async fn api_microsite_cf_publish(body: web::Json<Value>) -> HttpResponse {
    let body = body.into_inner();
    let slug = body
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !valid_microsite_slug(slug) {
        return HttpResponse::BadRequest()
            .json(json!({ "ok": false, "error": "invalid microsite slug" }));
    }
    let root = match microsite_root() {
        Ok(p) => p,
        Err(e) => {
            return HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e }))
        }
    };
    if read_microsite_manifest(&root, slug).is_none()
        && !root.join(slug).join("index.html").is_file()
    {
        return HttpResponse::NotFound()
            .json(json!({ "ok": false, "error": format!("unknown microsite: {slug}") }));
    }
    let queue = microsite_cf_queue_dir();
    let done = queue.join("done");
    if let Err(e) = std::fs::create_dir_all(&done) {
        return HttpResponse::InternalServerError().json(json!({
            "ok": false,
            "error": format!("could not open microsite publish queue {}: {e}", queue.display())
        }));
    }
    let suffix = format!("-{slug}.json");
    if let Ok(rd) = std::fs::read_dir(&queue) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if ent.path().is_file() && name.ends_with(&suffix) {
                return HttpResponse::Ok().json(json!({
                    "ok": true,
                    "queued": true,
                    "slug": slug,
                    "job": name,
                    "cf_url": microsite_cf_url(slug),
                    "status_url": format!("/api/microsite/cf-status?slug={slug}"),
                }));
            }
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let stem = format!("{now}-{slug}");
    let job_path = queue.join(format!("{stem}.json"));
    let tmp_path = queue.join(format!(".{stem}.json.tmp"));
    let job = json!({
        "slug": slug,
        "action": "publish",
        "queued_by": "microsite-button",
    });
    let text = serde_json::to_string_pretty(&job).unwrap_or_default() + "\n";
    if let Err(e) = std::fs::write(&tmp_path, text) {
        return HttpResponse::InternalServerError().json(json!({
            "ok": false,
            "error": format!("could not write microsite publish job: {e}")
        }));
    }
    if let Err(e) = std::fs::rename(&tmp_path, &job_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return HttpResponse::InternalServerError().json(json!({
            "ok": false,
            "error": format!("could not queue microsite publish job: {e}")
        }));
    }
    HttpResponse::Ok().json(json!({
        "ok": true,
        "queued": true,
        "slug": slug,
        "job": format!("{stem}.json"),
        "cf_url": microsite_cf_url(slug),
        "status_url": format!("/api/microsite/cf-status?slug={slug}"),
    }))
}

/// `GET /api/microsite/cf-status?slug=...` — whether a CF publish is pending,
/// finished, or never ran, plus the drain's result when it has one.
pub async fn api_microsite_cf_status(query: web::Query<MicrositeSlugQuery>) -> HttpResponse {
    let slug = query.slug.as_deref().unwrap_or("").trim();
    if !valid_microsite_slug(slug) {
        return HttpResponse::BadRequest()
            .json(json!({ "ok": false, "error": "invalid microsite slug" }));
    }
    let queue = microsite_cf_queue_dir();
    let done = queue.join("done");
    let suffix = format!("-{slug}.json");
    if let Ok(rd) = std::fs::read_dir(&queue) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if ent.path().is_file() && name.ends_with(&suffix) {
                return HttpResponse::Ok().json(json!({
                    "ok": true,
                    "state": "queued",
                    "slug": slug,
                    "job": name,
                    "cf_url": microsite_cf_url(slug),
                }));
            }
        }
    }
    let mut best: Option<(String, Value)> = None;
    if let Ok(rd) = std::fs::read_dir(&done) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if !ent.path().is_file() || !name.ends_with(&suffix) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(ent.path()) else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if best.as_ref().map(|(n, _)| name > *n).unwrap_or(true) {
                best = Some((name, v));
            }
        }
    }
    match best {
        Some((_, result)) => HttpResponse::Ok().json(json!({
            "ok": true,
            "state": "done",
            "slug": slug,
            "result": result,
        })),
        None => HttpResponse::Ok().json(json!({
            "ok": true,
            "state": "none",
            "slug": slug,
            "cf_url": microsite_cf_url(slug),
        })),
    }
}

/// `POST /api/microsite/sync-chats` — poll the microsite's room on its relay
/// and archive the transcript via the Node chat-sync helper. The page also
/// polls its own client before calling this, so chat stays readable even if
/// the archive step fails.
pub async fn api_microsite_sync_chats(body: web::Json<Value>) -> HttpResponse {
    let body = body.into_inner();
    let slug = body
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !valid_microsite_slug(slug) {
        return HttpResponse::BadRequest()
            .json(json!({ "ok": false, "error": "invalid microsite slug" }));
    }
    let root = match microsite_root() {
        Ok(p) => p,
        Err(e) => {
            return HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e }))
        }
    };
    if !root.join(slug).join("index.html").is_file() {
        return HttpResponse::NotFound()
            .json(json!({ "ok": false, "error": format!("unknown microsite: {slug}") }));
    }
    let node = env::var("KANT_MICROSITE_NODE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node".to_string());
    let script = env::var("KANT_MICROSITE_SYNC_SCRIPT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            env::var("KANT_MICROSITE_SCRIPT")
                .ok()
                .and_then(|s| {
                    std::path::Path::new(&s)
                        .parent()
                        .map(|p| p.join("sync-microsite-chats.mjs").to_string_lossy().to_string())
                })
                .unwrap_or_else(|| "scripts/sync-microsite-chats.mjs".to_string())
        });
    let backend = env::var("KANT_MICROSITE_LOCAL_API")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8090".to_string());
    let output = tokio::process::Command::new(&node)
        .arg(&script)
        .arg("--slug")
        .arg(slug)
        .arg("--root")
        .arg(&root)
        .arg("--backend")
        .arg(&backend)
        .output()
        .await;
    let parsed = |text: &str| -> Option<Value> {
        serde_json::from_str::<Value>(text.trim().lines().last().unwrap_or(""))
            .ok()
    };
    match output {
        Ok(o) if o.status.success() => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            match parsed(&stdout) {
                Some(v) if v.get("ok").and_then(Value::as_bool) != Some(false) => {
                    HttpResponse::Ok().json(v)
                }
                Some(v) => HttpResponse::BadGateway().json(v),
                None => HttpResponse::BadGateway().json(json!({
                    "ok": false,
                    "error": format!("chat sync answered unreadably: {}", stdout.trim())
                })),
            }
        }
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            let detail = parsed(&stdout).and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| {
                    let err = stderr.trim();
                    if err.is_empty() { stdout.trim().to_string() } else { err.to_string() }
                });
            HttpResponse::BadGateway().json(json!({
                "ok": false,
                "error": format!("chat sync failed: {detail}")
            }))
        }
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "ok": false,
            "error": format!("could not run chat sync ({node} {script}): {e}")
        })),
    }
}

pub async fn api_open_paste(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    let (room, id) = path.into_inner();
    match ctrl.open_paste(&room, &id).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => {
            let status = if e.to_ascii_lowercase().contains("unknown") {
                actix_web::http::StatusCode::NOT_FOUND
            } else {
                actix_web::http::StatusCode::BAD_REQUEST
            };
            HttpResponse::build(status).json(json!({ "ok": false, "error": e }))
        }
    }
}


// ---------------------------------------------------------------------------
// Nora packages: tags, workflow routes, and connection to rooms by tag
// ---------------------------------------------------------------------------

fn public_base() -> String {
    let base = env::var("BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8090".to_string());
    let bp = base_path();
    let bp = bp.trim().trim_end_matches('/');
    format!("{base}{bp}")
}

fn channel_url(room: &str) -> String {
    format!("{}/channel/{}", public_base(), room)
}

fn room_tags_of(info: &Value) -> Vec<String> {
    info.get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn files_of(ctrl: &Control, room: &str) -> Vec<Value> {
    ctrl.list_pastes(room)
        .ok()
        .and_then(|v| v.get("pastes").and_then(|p| p.as_array()).cloned())
        .unwrap_or_default()
}

/// Public facts for a room as a channel: tags, connected Nora packages, the
/// sealed files, and the channel post id. Never the invite code, secret or key.
fn channel_data(ctrl: &Control, routes: &PackageRoutes, room: &str) -> Result<Value, String> {
    let info = ctrl.room_info(room)?;
    let tags = room_tags_of(&info);
    let packages = routes.packages_for_tags(&tags)?;
    let files = files_of(ctrl, room);
    Ok(json!({
        "ok": true,
        "room": info["room"],
        "name": info["name"],
        "tags": info["tags"],
        "peer": info["peer"],
        "created": info["created"],
        "channel_post": info["channel_post"],
        "channel_url": channel_url(room),
        "packages": packages,
        "files": files,
        "invite_note": "room members derive the decode key from the room invite; the invite link is not in this public answer",
    }))
}

fn err_reply(e: String) -> HttpResponse {
    let lower = e.to_ascii_lowercase();
    let status = if lower.contains("unknown room") || lower.contains("unknown paste") || lower.contains("not published in nora") {
        actix_web::http::StatusCode::NOT_FOUND
    } else if lower.contains("privacy scan refused") {
        actix_web::http::StatusCode::UNPROCESSABLE_ENTITY
    } else if lower.contains("nora index") || lower.contains("nora download") || lower.contains("ipfs") {
        actix_web::http::StatusCode::BAD_GATEWAY
    } else {
        actix_web::http::StatusCode::BAD_REQUEST
    };
    HttpResponse::build(status).json(json!({ "ok": false, "error": e }))
}

pub async fn api_workflows(routes: web::Data<Arc<PackageRoutes>>) -> HttpResponse {
    match routes.workflows_json() {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e })),
    }
}

pub async fn api_list_packages(
    routes: web::Data<Arc<PackageRoutes>>,
    query: web::Query<FilterQuery>,
) -> HttpResponse {
    match routes.list_packages(query.tag.as_deref(), query.workflow.as_deref()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

pub async fn api_tag_package(
    routes: web::Data<Arc<PackageRoutes>>,
    body: web::Json<Value>,
) -> HttpResponse {
    match routes.tag_package(&body.into_inner().to_string()).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

pub async fn api_route_package(
    routes: web::Data<Arc<PackageRoutes>>,
    body: web::Json<Value>,
) -> HttpResponse {
    match routes.route_tag(&body.into_inner().to_string()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

/// `GET /packages` — tag Nora packages and route tags to publishing workflows.
pub async fn packages_page(routes: web::Data<Arc<PackageRoutes>>) -> HttpResponse {
    let bp = base_path();
    let wf = routes.workflows_json();
    let wf_notice = match &wf {
        Ok(v) => format!(
            "{} declared workflow(s) from {}",
            v["total"].as_u64().unwrap_or(0),
            v["source"].as_str().unwrap_or("")
        ),
        Err(e) => format!("workflows not readable: {e}"),
    };
    let wf_options: String = wf
        .ok()
        .and_then(|v| v.get("workflows").and_then(|w| w.as_array()).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|w| {
            let name = w["name"].as_str()?;
            let parts = w["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(" → ");
            let publishes = if w["publishes"].as_bool().unwrap_or(false) {
                " · publishes"
            } else {
                ""
            };
            Some(format!(
                r#"<option value="{name}">{name} ({parts}){publishes}</option>"#,
                name = esc(name),
                parts = esc(&parts),
                publishes = publishes
            ))
        })
        .collect();

    let mut h = String::new();
    h.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    h.push_str("<title>Nora packages · Kant Pastebin</title><style>");
    h.push_str("body{font-family:monospace;max-width:960px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}a{color:#0ff;text-decoration:none}input,select{background:#111;color:#0f0;border:1px solid #0f0;padding:6px;font-family:monospace;box-sizing:border-box;margin:4px 0 8px}button{background:#0f0;color:#000;border:none;padding:8px 14px;cursor:pointer;font-weight:bold}.nav{background:#111;padding:10px;margin-bottom:15px;border:1px solid #0f0}.nav a{margin-right:12px}.card{border:1px solid #1f4d1f;background:#0d120d;padding:10px;margin:10px 0}.meta{color:#888;font-size:12px;margin-top:4px}.tag{display:inline-block;background:#111a11;border:1px solid #1f4d1f;border-radius:3px;padding:1px 6px;margin:2px 4px 0 0;font-size:11px;color:#7ad17a}form{background:#111;border:1px solid #0f0;padding:12px;margin:12px 0}.status{color:#ff0;font-size:12px;margin-top:6px;white-space:pre-wrap}.muted{color:#888;font-size:12px}</style></head><body>");
    h.push_str(&format!(
        "<nav class=\"nav\"><a href=\"{bp}/\">🏠 Home</a><a href=\"{bp}/browse\">📚 Browse</a><a href=\"{bp}/rooms\">🚪 Rooms</a><a href=\"{bp}/packages\">📦 Nora packages</a><a href=\"{bp}/ipfs\">🧩 IPFS Index</a></nav>",
        bp = esc(&bp)
    ));
    h.push_str("<h1>📦 Nora packages → workflows</h1>");
    h.push_str(&format!("<p class=\"muted\">{}</p>", esc(&wf_notice)));
    h.push_str("<p class=\"muted\">A package is checked against the Nora sparse index before its tags are stored. A route connects a tag to a declared workflow; a workflow's parts are its pipeline steps. A room connects to a package when they share a tag.</p>");
    h.push_str(&format!(
        r#"<form id="tagForm"><h2>Tag a Nora package</h2>
<input type="text" id="pkgName" placeholder="package name (crate)" style="width:60%">
<input type="text" id="pkgTags" placeholder="tags, comma separated" style="width:60%">
<button type="submit">Tag package</button><div class="status" id="tagStatus"></div></form>
<form id="routeForm"><h2>Route a tag to a workflow</h2>
<input type="text" id="routeTag" placeholder="tag, comma separated">
<select id="routeWorkflow">{wf_options}</select>
<button type="submit">Route tag</button><div class="status" id="routeStatus"></div></form>
<h2>Packages</h2><div id="pkgList" class="muted">loading…</div>
<h2>Routes</h2><div id="routeList" class="muted">loading…</div>"#,
        wf_options = wf_options
    ));
    h.push_str(&format!(
        "<script>const bp = {};</script>",
        crate::view::js_string(&bp)
    ));
    h.push_str(r#"<script>
function tagsOf(id){return document.getElementById(id).value.split(',').map(s=>s.trim()).filter(Boolean);}
function esc(s){return String(s).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#x27;'}[c]));}
async function load(){
  const res = await fetch(bp + '/api/packages');
  const d = await res.json().catch(()=>({}));
  if(!d.ok){document.getElementById('pkgList').textContent='Error: '+(d.error||res.status);return;}
  const pkgs = d.packages||[];
  document.getElementById('pkgList').innerHTML = pkgs.length ? pkgs.map(p =>
    '<article class="card"><h3>'+esc(p.name)+' <span class="muted">'+esc(p.version)+'</span></h3><div>'+
    (p.tags||[]).map(t=>'<span class="tag">#'+esc(t)+'</span>').join(' ')+
    '</div><div class="meta">workflows: '+((p.workflows||[]).map(esc).join(', ')||'none')+' · updated '+esc(p.updated)+'</div></article>'
  ).join('') : 'no tagged packages yet';
  const routes = d.routes||[];
  document.getElementById('routeList').innerHTML = routes.length ? routes.map(r =>
    '<div class="meta">#'+esc(r.tag)+' → '+esc(r.workflow)+'</div>'
  ).join('') : 'no routes yet';
}
document.getElementById('tagForm').onsubmit = async (e) => {
  e.preventDefault();
  const st = document.getElementById('tagStatus');
  st.textContent = 'checking package in Nora…';
  const res = await fetch(bp + '/api/packages/tag', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({package:document.getElementById('pkgName').value.trim(),tags:tagsOf('pkgTags')})});
  const d = await res.json().catch(()=>({}));
  st.textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'tagged '+d.package.name+' '+d.version+' — workflows: '+((d.workflows||[]).join(', ')||'none');
  load();
};
document.getElementById('routeForm').onsubmit = async (e) => {
  e.preventDefault();
  const st = document.getElementById('routeStatus');
  const res = await fetch(bp + '/api/packages/route', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({tags:tagsOf('routeTag'),workflow:document.getElementById('routeWorkflow').value})});
  const d = await res.json().catch(()=>({}));
  st.textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'routed '+((d.tags||[]).join(', '))+' → '+d.workflow;
  load();
};
load();
</script></body></html>"#);
    HttpResponse::Ok().content_type("text/html; charset=utf-8").body(h)
}

/// `GET /api/channel/{room}` — public room channel facts (no secret).
pub async fn api_channel(
    ctrl: web::Data<Arc<Control>>,
    routes: web::Data<Arc<PackageRoutes>>,
    path: web::Path<String>,
) -> HttpResponse {
    match channel_data(&ctrl, &routes, &path.into_inner()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

pub async fn api_list_pastes(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
) -> HttpResponse {
    match ctrl.list_pastes(&path.into_inner()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

pub async fn api_room_tags(
    ctrl: web::Data<Arc<Control>>,
    path: web::Path<String>,
    body: web::Json<Value>,
) -> HttpResponse {
    match ctrl.set_room_tags(&path.into_inner(), &body.into_inner().to_string()) {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => err_reply(e),
    }
}

/// `POST /api/rooms/{room}/channel` — share the room as a public channel post
/// on the pastebin. The post carries the channel URL, tags, package names and
/// ciphertext CIDs, never the invite code or key.
pub async fn api_share_channel(
    ctrl: web::Data<Arc<Control>>,
    routes: web::Data<Arc<PackageRoutes>>,
    path: web::Path<String>,
) -> HttpResponse {
    let room = path.into_inner();
    let data = match channel_data(&ctrl, &routes, &room) {
        Ok(v) => v,
        Err(e) => return err_reply(e),
    };
    let existing = data["channel_post"].as_str().unwrap_or("").to_string();
    if !existing.is_empty() {
        return HttpResponse::Ok().json(json!({
            "ok": true,
            "room": room,
            "channel_post": existing,
            "post_id": existing,
            "channel_url": data["channel_url"],
            "existing": true,
        }));
    }
    let name = data["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| room[..room.len().min(12)].to_string());
    let tags = room_tags_of(&data);
    let packages = data["packages"].as_array().cloned().unwrap_or_default();
    let files = data["files"].as_array().cloned().unwrap_or_default();
    let url = data["channel_url"].as_str().unwrap_or("").to_string();
    let mut content = format!(
        "Channel: {name}\nRoom: {room}\nChannel page: {url}\nTags: {tags}\n\nFiles in the room: {n}\n",
        tags = tags.join(", "),
        n = files.len()
    );
    for f in &files {
        content.push_str(&format!(
            "- {title} ({id}) ciphertext {cid}\n",
            title = f["title"].as_str().unwrap_or(""),
            id = f["id"].as_str().unwrap_or(""),
            cid = f["cipher_cid"].as_str().unwrap_or("")
        ));
    }
    content.push_str(&format!("\nTagged Nora packages: {}\n", packages.len()));
    for p in &packages {
        let wfs: Vec<String> = p["workflows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(|s| s.to_string()))
            .collect();
        content.push_str(&format!(
            "- {name} {version} tags: {tags} -> workflows: {wfs}\n",
            name = p["name"].as_str().unwrap_or(""),
            version = p["version"].as_str().unwrap_or(""),
            tags = p["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            wfs = if wfs.is_empty() { "none".to_string() } else { wfs.join(", ") }
        ));
    }
    content.push_str("\nRoom members derive the decode key from the room invite. The invite link is not in this post.\n");
    let mut keywords = vec!["room".to_string(), "channel".to_string(), room_tag(&room)];
    keywords = merge_tags(keywords, tags.clone());
    let post_id = post_metadata(format!("Room channel: {name}"), content, keywords).await;
    let Some(post_id) = post_id else {
        return HttpResponse::BadGateway()
            .json(json!({ "ok": false, "error": "could not create the channel post" }));
    };
    if let Err(e) = ctrl.set_channel_post(&room, &post_id) {
        return err_reply(e);
    }
    HttpResponse::Ok().json(json!({
        "ok": true,
        "room": room,
        "channel_post": post_id,
        "post_id": post_id,
        "channel_url": url,
        "existing": false,
    }))
}

/// `POST /api/rooms/{room}/packages` — seal a Nora crate into the room as an
/// encrypted file, tagged so it connects to the room. Members open it with the
/// room key derived from the invite; the plaintext never reaches disk or IPFS.
pub async fn api_publish_package(
    ctrl: web::Data<Arc<Control>>,
    routes: web::Data<Arc<PackageRoutes>>,
    path: web::Path<String>,
    body: web::Json<Value>,
) -> HttpResponse {
    let room = path.into_inner();
    let mut body = body.into_inner();
    let pkg = body
        .get("package")
        .or_else(|| body.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let stored = routes.tags_for_package(&pkg);
    let mut tags = clean_tags_value(body.get("tags"));
    tags = merge_tags(tags, stored);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("tags".to_string(), json!(tags));
    }
    match ctrl.publish_package(&room, &body.to_string()).await {
        Ok(v) => {
            let title = v["title"].as_str().unwrap_or("room file").to_string();
            let post_tags: Vec<String> = v["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect();
            let mut keywords = vec!["room-post".to_string(), room_tag(&room)];
            keywords = merge_tags(keywords, post_tags.clone());
            let content = format!(
                "Room: {room}\nRoom file: {id}\nTitle: {title}\nPackage: {pkg} {ver}\nTags: {tags}\nCiphertext CID: {cid}\nSource: {src}\n",
                id = v["id"].as_str().unwrap_or(""),
                ver = v["package_version"].as_str().unwrap_or(""),
                tags = keywords.join(", "),
                cid = v["cipher_cid"].as_str().unwrap_or(""),
                src = format!("nora:{pkg}@{}", v["package_version"].as_str().unwrap_or("")),
            );
            let _ = post_metadata(format!("Room file: {title}"), content, keywords).await;
            HttpResponse::Ok().json(v)
        }
        Err(e) => err_reply(e),
    }
}

/// `GET /channel/{room}` — the public channel page for one room.
pub async fn channel_page(
    ctrl: web::Data<Arc<Control>>,
    routes: web::Data<Arc<PackageRoutes>>,
    path: web::Path<String>,
) -> HttpResponse {
    let room = path.into_inner();
    let data = match channel_data(&ctrl, &routes, &room) {
        Ok(v) => v,
        Err(e) => {
            return HttpResponse::NotFound()
                .content_type("text/html; charset=utf-8")
                .body(format!("<h1>Channel not found</h1><p>{}</p>", esc(&e)));
        }
    };
    let bp = base_path();
    let name = data["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| room[..room.len().min(12)].to_string());
    let tags: String = room_tags_of(&data)
        .iter()
        .map(|t| format!("<span class=\"tag\">#{}</span>", esc(t)))
        .collect::<Vec<_>>()
        .join(" ");
    let files = data["files"].as_array().cloned().unwrap_or_default();
    let packages = data["packages"].as_array().cloned().unwrap_or_default();
    let channel_post = data["channel_post"].as_str().unwrap_or("").to_string();
    let channel_url = data["channel_url"].as_str().unwrap_or("").to_string();

    let mut files_html = String::new();
    for f in &files {
        let id = f["id"].as_str().unwrap_or("");
        files_html.push_str(&format!(
            r#"<article class="card"><h3>{title}</h3><div class="meta">id <code>{id}</code> · kind {kind} · tags {tags} · ciphertext <code>{cid}</code></div><button type="button" data-open="{id}" data-room="{room}">🔓 Open (room key)</button><pre class="status" id="open-{id}"></pre></article>"#,
            title = esc(f["title"].as_str().unwrap_or(id)),
            id = esc(id),
            kind = esc(f["kind"].as_str().unwrap_or("text")),
            tags = esc(&f["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")),
            cid = esc(f["cipher_cid"].as_str().unwrap_or("")),
            room = esc(&room),
        ));
    }
    if files_html.is_empty() {
        files_html.push_str("<p class=\"muted\">No files sealed in this room yet.</p>");
    }

    let mut packages_html = String::new();
    for p in &packages {
        let wfs: Vec<String> = p["workflows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(|s| s.to_string()))
            .collect();
        packages_html.push_str(&format!(
            r#"<article class="card"><h3>{name} <span class="muted">{version}</span></h3><div class="meta">tags {tags} · matched {matched} · workflows {wfs}</div></article>"#,
            name = esc(p["name"].as_str().unwrap_or("")),
            version = esc(p["version"].as_str().unwrap_or("")),
            tags = esc(&p["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")),
            matched = esc(&p["matched_tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")),
            wfs = esc(&if wfs.is_empty() { "none".to_string() } else { wfs.join(", ") }),
        ));
    }
    if packages_html.is_empty() {
        packages_html.push_str("<p class=\"muted\">No Nora packages tagged for this room yet. Add tags to the room below, then tag packages with the same tag.</p>");
    }

    let mut h = String::new();
    h.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    h.push_str("<title>Channel · Kant Pastebin</title><style>");
    h.push_str("body{font-family:monospace;max-width:960px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}a{color:#0ff;text-decoration:none}input,textarea{background:#111;color:#0f0;border:1px solid #0f0;padding:6px;font-family:monospace;box-sizing:border-box;margin:4px 0 8px}button{background:#0f0;color:#000;border:none;padding:8px 14px;cursor:pointer;font-weight:bold}.nav{background:#111;padding:10px;margin-bottom:15px;border:1px solid #0f0}.nav a{margin-right:12px}.card{border:1px solid #1f4d1f;background:#0d120d;padding:10px;margin:10px 0}.meta{color:#888;font-size:12px;margin-top:4px}.tag{display:inline-block;background:#111a11;border:1px solid #1f4d1f;border-radius:3px;padding:1px 6px;margin:2px 4px 0 0;font-size:11px;color:#7ad17a}form{background:#111;border:1px solid #0f0;padding:12px;margin:12px 0}.status{color:#ff0;font-size:12px;margin-top:6px;white-space:pre-wrap}.muted{color:#888;font-size:12px}</style></head><body>");
    h.push_str(&format!(
        "<nav class=\"nav\"><a href=\"{bp}/\">🏠 Home</a><a href=\"{bp}/browse\">📚 Browse</a><a href=\"{bp}/rooms\">🚪 Rooms</a><a href=\"{bp}/packages\">📦 Nora packages</a><a href=\"{bp}/channel/{room}\">📢 Channel</a></nav>",
        bp = esc(&bp),
        room = esc(&room)
    ));
    h.push_str(&format!("<h1>📢 {}</h1>", esc(&name)));
    h.push_str(&format!(
        "<p class=\"muted\">room <code>{}</code> · {}</p>",
        esc(&room),
        tags
    ));
    h.push_str(&format!("<p class=\"muted\">public channel page: <code>{}</code></p>", esc(&channel_url)));
    h.push_str(&format!(
        r#"<div class="card"><b>Share this room as a channel</b><div class="meta">A channel post lists the room, its tagged packages and file ciphertext CIDs. The invite link stays private.</div><button type="button" id="btnShareChannel">📢 Share as channel post</button> <button type="button" id="btnInvite">🔑 Show invite link</button><pre class="status" id="shareStatus"></pre></div>"#
    ));
    if !channel_post.is_empty() {
        h.push_str(&format!(
            "<p class=\"muted\">channel post: <a href=\"{bp}/paste/{post}\">{post}</a></p>",
            bp = esc(&bp),
            post = esc(&channel_post)
        ));
    }
    h.push_str("<h2>Files in the room</h2>");
    h.push_str(&files_html);
    h.push_str(&format!(
        r#"<form id="pkgForm"><h2>Publish a Nora package into this room</h2><div class="meta">The crate archive is sealed with the room key and stored as ciphertext. Members open it with the key derived from the room invite.</div><input type="text" id="pubPkg" placeholder="package name" style="width:50%"><input type="text" id="pubVer" placeholder="version (optional)" style="width:25%"><input type="text" id="pubTags" placeholder="tags (optional)" style="width:50%"><button type="submit">Seal package into room</button><div class="status" id="pubStatus"></div></form>"#
    ));
    h.push_str("<h2>Tagged Nora packages</h2>");
    h.push_str(&packages_html);
    h.push_str(&format!(
        r#"<form id="tagForm"><h2>Connect packages to this room via tags</h2><input type="text" id="roomTags" placeholder="add room tags, comma separated" style="width:50%"><button type="submit">Add room tags</button><div class="status" id="tagRoomStatus"></div></form>"#
    ));
    h.push_str(&format!(
        r#"<form id="joinForm"><h2>Join this room</h2><div class="meta">Paste the invite link shared by the room creator. Joining stores the room key; members derive the decode key for every file in the room.</div><textarea id="joinInvite" rows="3" style="width:100%" placeholder="kzinvite link or code"></textarea><button type="submit">Join room</button><div class="status" id="joinStatus"></div></form>"#
    ));
    h.push_str(&format!(
        "<script>const bp = {}; const room = {};</script>",
        crate::view::js_string(&bp),
        crate::view::js_string(&room)
    ));
    h.push_str(r#"<script>
function tagsSplit(v){return v.split(',').map(s=>s.trim()).filter(Boolean);}
function show(id, text){document.getElementById(id).textContent = text;}
async function shareChannel(){
  const st = document.getElementById('shareStatus');
  st.textContent = 'creating channel post…';
  const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/channel', {method:'POST'});
  const d = await res.json().catch(()=>({}));
  st.textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'channel post: '+d.post_id+'\n'+d.channel_url;
}
async function showInvite(){
  const st = document.getElementById('shareStatus');
  st.textContent = 'preparing invite…';
  const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/link', {method:'POST'});
  const d = await res.json().catch(()=>({}));
  st.textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'invite link (share with members only): '+d.link;
}
document.getElementById('btnShareChannel').onclick = shareChannel;
document.getElementById('btnInvite').onclick = showInvite;
document.getElementById('tagForm').onsubmit = async (e) => {
  e.preventDefault();
  const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/tags', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({tags:tagsSplit(document.getElementById('roomTags').value)})});
  const d = await res.json().catch(()=>({}));
  document.getElementById('tagRoomStatus').textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'room tags: '+(d.tags||[]).join(', ');
  if(res.ok&&d.ok) setTimeout(()=>location.reload(), 800);
};
document.getElementById('pkgForm').onsubmit = async (e) => {
  e.preventDefault();
  const st = document.getElementById('pubStatus');
  st.textContent = 'fetching package from Nora and sealing…';
  const body = {package:document.getElementById('pubPkg').value.trim(), tags:tagsSplit(document.getElementById('pubTags').value)};
  const ver = document.getElementById('pubVer').value.trim();
  if(ver) body.version = ver;
  const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/packages', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
  const d = await res.json().catch(()=>({}));
  st.textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'sealed '+d.package+' '+d.package_version+' ('+d.bytes+' bytes) as '+d.id+' · ciphertext '+d.cipher_cid;
  if(res.ok&&d.ok) setTimeout(()=>location.reload(), 1200);
};
document.getElementById('joinForm').onsubmit = async (e) => {
  e.preventDefault();
  const res = await fetch(bp + '/api/rooms/join', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({invite:document.getElementById('joinInvite').value.trim()})});
  const d = await res.json().catch(()=>({}));
  document.getElementById('joinStatus').textContent = (!res.ok||!d.ok) ? 'Error: '+(d.error||res.status) : 'joined room '+d.room+' — you can open its files now';
};
document.querySelectorAll('[data-open]').forEach(btn => btn.addEventListener('click', async () => {
  const id = btn.getAttribute('data-open');
  const st = document.getElementById('open-'+id);
  st.textContent = 'fetching ciphertext, checking hash, decrypting with the room key…';
  const res = await fetch(bp + '/api/rooms/' + encodeURIComponent(room) + '/pastes/' + encodeURIComponent(id));
  const d = await res.json().catch(()=>({}));
  if(!res.ok||!d.ok){ st.textContent = 'Error: '+(d.error||res.status); return; }
  st.textContent = d.encoding === 'utf-8' ? d.text : ('binary file, '+d.bytes+' bytes — base64: '+String(d.base64||'').slice(0,120)+'…');
}));
</script></body></html>"#);
    HttpResponse::Ok().content_type("text/html; charset=utf-8").body(h)
}
