// Handlers - Request handlers for kant-pastebin microservice
use crate::archive::*;
use crate::archive_utils::*;
use crate::mesh::MeshState;
use crate::model::{
    Avatar, Identity, MeshMessage, MeshMessageKind, MeshPeer, Paste, PasteIndex, Response,
    BatchImportRequest, ReportBug, SplitMode, SplitProfile, SplitProfileRequest, SplitUnit, ThreadPost,
};
use crate::plugins;
use crate::plugins::goap;
use crate::plugins::pipelight;
use crate::storage::Storage;
use crate::{
    github_refs, ipfs, ipfs_archive, ipfs_daemon, ipfs_get, ipfs_index, plugin, priority, storage,
    tagging, task_attachments, view,
};
use actix_web::{web, HttpRequest, HttpResponse, Result as ActixResult, Result};
use chrono::Utc;
use ciborium;
use futures_util::StreamExt;
use log::{debug, error, warn};
use reqwest;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::{collections::HashMap, env, fs, sync::Mutex};
use urlencoding::encode;

use once_cell::sync::Lazy;

/// The commands a reader can paste to fetch a paste.
struct AccessCommands {
    ipfs: String,
    raw: String,
    reply: String,
}

/// The URL a paste should advertise for itself.
///
/// `BASE_URL` wins when set, for a deployment that wants to name its public
/// origin explicitly. Otherwise the request's own scheme and host are used,
/// which honour `X-Forwarded-Proto` / `X-Forwarded-Host`, so a paste served
/// through a proxy advertises the public URL rather than the loopback address
/// the process happens to bind.
pub(crate) fn normalized_base_url(req: &actix_web::HttpRequest, base_path: &str) -> String {
    let normalized_base_path = if base_path.is_empty() {
        String::new()
    } else if base_path.starts_with('/') {
        base_path.to_string()
    } else {
        format!("/{}", base_path)
    };

    match env::var("BASE_URL") {
        Ok(base_url) if !base_url.trim().is_empty() => {
            let base_url = base_url.trim_end_matches('/');
            if normalized_base_path.is_empty() || base_url.ends_with(&normalized_base_path) {
                base_url.to_string()
            } else {
                format!("{}{}", base_url, normalized_base_path)
            }
        }
        _ => {
            let connection = req.connection_info();
            format!(
                "{}://{}{}",
                connection.scheme(),
                connection.host(),
                normalized_base_path
            )
        }
    }
}

fn access_commands(base_url: &str, id: &str, ipfs_cid: Option<&str>) -> AccessCommands {
    let ipfs = if let Some(cid) = ipfs_cid {
        format!("curl {}/ipfs/{}", base_url, cid)
    } else {
        "# No IPFS CID available".to_string()
    };

    AccessCommands {
        ipfs,
        raw: format!("curl {}/raw/{}", base_url, id),
        reply: format!(
            "curl -X POST {}/paste -H 'Content-Type: application/json' -d '{{\"content\":\"...\",\"reply_to\":\"{}\"}}'",
            base_url, id
        ),
    }
}

// ─── Full error capture — saves replayable test case ───────────────
/// Captures the full request details on failure and writes a replayable
/// test case document to /var/log/nginx/error-docs/cases/.
pub fn capture_error_case(
    handler: &str,
    req: &HttpRequest,
    body_preview: &str,
    status: u16,
    resp_body: &str,
    err_detail: &str,
) {
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp/pastebin".to_string());
    let cases_dir = format!("{}/../error-cases", uucp_dir);
    let _ = fs::create_dir_all(&cases_dir);

    let client = req.peer_addr().map(|a| a.to_string()).unwrap_or_else(|| "unknown".to_string());
    let method = req.method().to_string();
    let uri = req.uri().to_string();

    // Build replayable curl command
    let mut curl = format!("curl -sk -X {method}\
", method = method);
    for (k, v) in req.headers().iter() {
        if k.as_str().to_lowercase() == "host" { continue; }
        if k.as_str().to_lowercase() == "content-length" { continue; }
        let val = v.to_str().unwrap_or("<binary>");
        curl.push_str(&format!("  -H '{k}: {val}'\
", k = k, val = val));
    }
    if status >= 400 && !body_preview.is_empty() {
        // Include body as --data-binary for replay
        curl.push_str(&format!("  --data-binary '{}'", body_preview.chars().take(200).collect::<String>()));
    }
    curl.push_str(&format!(" https://solana.solfunmeme.com{uri}", uri = uri));

    let headers_dump = req.headers().iter()
        .map(|(k, v)| format!("  {}: {}", k, v.to_str().unwrap_or("<binary>")))
        .collect::<Vec<_>>()
        .join("\n");

    let doc = format!(
        "---\ncase_id: case_{ts}_{handler}\ntimestamp: {ts}\nhandler: {handler}\nstatus: {status}\n---\n\n# Error Case: {handler}\n\n**Timestamp**: {ts}\n**Client**: {client}\n**Method**: {method}\n**URI**: {uri}\n**Status**: {status}\n**Detail**: {err_detail}\n\n## Replay Command\n\n```bash\n{curl}\n```\n\n## Request Headers\n\n```\n{headers_dump}\n```\n\n## Request Body Preview\n\n```\n{body_preview}\n```\n\n## Response Body\n\n```\n{resp_body}\n```\n\n---\n*Auto-captured by kant-pastebin error case logger*\n",
        ts = ts,
        handler = handler,
        status = status,
        client = client,
        method = method,
        uri = uri,
        err_detail = err_detail,
        curl = curl,
        headers_dump = headers_dump,
        body_preview = if body_preview.is_empty() { "(empty)".to_string() } else { body_preview.chars().take(500).collect() },
        resp_body = if resp_body.is_empty() { "(empty)".to_string() } else { resp_body.chars().take(1000).collect() },
    );

    let filename = format!("{}/case_{}_{}.md", cases_dir, ts, handler.replace(" ", "_").to_lowercase());
    match fs::write(&filename, &doc) {
        Ok(_) => warn!("[error-case] Saved replayable case: {}", filename),
        Err(e) => error!("[error-case] Failed to write {}: {}", filename, e),
    }
}

// ─── Helper: basic HTML lint ──────────────────────────────────────────
fn lint_html(html: &str) -> Vec<String> {
    let mut issues = Vec::new();
    let lower = html.to_lowercase();
    if !lower.contains("<html") || !lower.contains("</html>") {
        issues.push("missing <html> root".to_string());
    }
    if !lower.contains("<head>") || !lower.contains("</head>") {
        issues.push("missing <head>".to_string());
    }
    if !lower.contains("<body>") || !lower.contains("</body>") {
        issues.push("missing <body>".to_string());
    }
    if !lower.contains("<title>") || !lower.contains("</title>") {
        issues.push("missing <title>".to_string());
    }
    if !lower.contains("<meta charset") {
        issues.push("missing charset meta".to_string());
    }
    if !lower.contains("<pre") && !lower.contains("<pre>") {
        issues.push("missing <pre> content container".to_string());
    }
    let open_tags = html.matches("<select").count()
        + html.matches("<div").count()
        + html.matches("<script").count()
        + html.matches("<style").count();
    let close_tags = html.matches("</select>").count()
        + html.matches("</div>").count()
        + html.matches("</script>").count()
        + html.matches("</style>").count();
    if open_tags != close_tags {
        issues.push(format!("unbalanced tags: open={} close={}", open_tags, close_tags));
    }
    issues
}

// ─── Helper: append an entry to index.jsonl ──────────────────────────
/// Log an error case as an individual research document in /var/log/nginx/error-docs/
fn log_error_case(handler: &str, req: &Option<HttpRequest>, field_names: &[&str], err_msg: &str) {
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let slug = handler.replace(" ", "_").to_lowercase();
    let case_file = format!("/var/log/nginx/error-docs/case_{}_{}.md", ts, slug);

    let client = req.as_ref().map(|r| {
        r.peer_addr().map(|a| a.to_string()).unwrap_or_else(|| "unknown".to_string())
    }).unwrap_or_else(|| "unknown".to_string());

    let method = req.as_ref().map(|r| r.method().to_string()).unwrap_or_else(|| "?".to_string());
    let uri = req.as_ref().map(|r| r.uri().to_string()).unwrap_or_else(|| "?".to_string());
    let headers = req.as_ref().map(|r| {
        r.headers().iter()
            .map(|(k, v)| format!("  {}: {}", k, v.to_str().unwrap_or("<binary>")))
            .collect::<Vec<_>>()
            .join("\n")
    }).unwrap_or_else(|| "  (none)".to_string());

    let fields = field_names.iter().map(|f| format!("  - {}", f)).collect::<Vec<_>>().join("\n");

    let doc = format!(
        "---\ncase_id: {ts}\nhandler: {handler}\nseverity: error\n---\n\n# Error Case: {handler}\n\n**Timestamp**: {ts}\n**Client**: {client}\n**Method**: {method}\n**URI**: {uri}\n**Error**: {err_msg}\n\n## Request Headers\n\n```\n{headers}\n```\n\n## Fields Received\n\n{fields}\n\n## Resolution\n\n- [ ] Investigate root cause\n- [ ] Apply fix\n- [ ] Verify\n",
        ts = ts,
        handler = handler,
        client = client,
        method = method,
        uri = uri,
        err_msg = err_msg,
        headers = headers,
        fields = fields,
    );

    match std::fs::write(&case_file, &doc) {
        Ok(_) => warn!("[error-case] Created: {}", case_file),
        Err(e) => error!("[error-case] Failed to write {}: {}", case_file, e),
    }
}

pub fn write_index_entry(
    uucp_dir: &str,
    id: &str,
    title: &str,
    description: Option<&str>,
    keywords: Vec<String>,
    cid: &str,
    witness: &str,
    filename: &str,
    size: usize,
    ipfs_cid: Option<String>,
    reply_to: Option<String>,
    root: Option<String>,
) {
    let ngrams = tagging::extract_ngrams(&format!("{} {}", title, keywords.join(" ")), 3, 10);
    let entry = PasteIndex {
        author: String::new(),
        client: String::new(),
        user_agent: String::new(),
        id: id.to_string(),
        title: title.to_string(),
        description: description.map(|s| s.to_string()),
        keywords,
        cid: cid.to_string(),
        witness: witness.to_string(),
        timestamp: Utc::now().format("%Y%m%d_%H%M%S").to_string(),
        filename: filename.to_string(),
        ngrams,
        ipfs_cid,
        reply_to,
        size,
        uucp_path: format!("{}/{}", uucp_dir, filename),
        root,
    };
    let index_file = format!("{}/index.jsonl", uucp_dir);
    let line = format!("{}\n", serde_json::to_string(&entry).unwrap());
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&index_file)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()))
        .ok();
}

pub fn clean_field(value: &str) -> String {
    value.trim().to_string()
}

pub fn archive_name_title(name: &str) -> String {
    Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .trim_end_matches(".tar.gz")
        .trim_end_matches(".tgz")
        .trim_end_matches(".tar.bz2")
        .trim_end_matches(".tbz2")
        .trim_end_matches(".tbz")
        .trim_end_matches(".tar.xz")
        .trim_end_matches(".txz")
        .trim_end_matches(".tar")
        .trim_end_matches(".zip")
        .trim_end_matches(".gz")
        .trim_end_matches(".bz2")
        .trim_end_matches(".xz")
        .trim_end_matches('.')
        .to_string()
}

pub fn archive_name_description(title: &str, name: &str, entries: usize, bytes: usize) -> String {
    if title.is_empty() {
        format!(
            "Uploaded archive {} with {} entries and {} bytes",
            name, entries, bytes
        )
    } else {
        format!("{}: {} entries, {} bytes", title, entries, bytes)
    }
}

pub fn file_description(name: &str, mime: &str, size: usize, data: &[u8]) -> String {
    if mime.starts_with("text/")
        || name.to_lowercase().ends_with(".html")
        || name.to_lowercase().ends_with(".json")
    {
        let text = String::from_utf8_lossy(data);
        tagging::extract_html_title(&text)
            .or_else(|| {
                let desc = tagging::auto_describe(&text);
                if desc.is_empty() {
                    None
                } else {
                    Some(desc)
                }
            })
            .unwrap_or_else(|| format!("Uploaded file: {} ({} bytes)", name, size))
    } else {
        format!("Uploaded file: {} ({} bytes, {})", name, size, mime)
    }
}

/// GET / - Home page
pub async fn index(
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let reply_to = query.get("reply_to").map(|s| s.as_str()).unwrap_or("");
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let version = option_env!("CARGO_PKG_VERSION").unwrap_or("0.2.0");
    let git_commit = option_env!("GIT_COMMIT").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIME").unwrap_or("unknown");

    let html = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
textarea{{width:100%;height:300px;background:#111;color:#0f0;border:1px solid #0f0;padding:10px;font-family:monospace}}
input{{background:#111;color:#0f0;border:1px solid #0f0;padding:5px;width:100%}}
button{{background:#0f0;color:#000;border:none;padding:10px 20px;cursor:pointer;font-weight:bold;margin-right:10px}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.nav a{{margin-right:15px}}
</style>
</head><body>
<div class="nav">
<a href="{base_path}/">🏠 Home</a>
<a href="{base_path}/browse">📚 Browse</a>
<a href="{base_path}/rooms">🚪 Rooms</a>
<a href="{base_path}/agents">👥 Agents</a>
<a href="{base_path}/login" id="loginLink">🔑 Login</a>
<a href="{base_path}/runner">🚀 Runner</a>
<a href="{base_path}/ipfs">🧩 IPFS Index</a>
<a href="{base_path}/cids">🔗 CID refs</a>
<a href="{base_path}/priority">🚦 Priority</a>
<a href="{base_path}/tasks">🗂 Task chain</a>
<!-- The harbourmaster's office is docked here as a paste, not as a route:
     the paste is the `kant-tile/1` document for the tile, so its view renders
     the card and the mount that answers. Re-dock by pasting the document again
     and changing this id. -->
<a href="{base_path}/tiles">🧩 Tile mounts</a>
<a href="{base_path}/paste/20261120_150626_harbourmaster_s_office_the_night_watch_dqwk7aomrq6f">⚓ Harbourmaster</a>
<a href="{base_path}/hydration">💧 Hydration</a>
<a href="{base_path}/threads">🧵 Threads</a>
<a href="{base_path}/gallery">🖼️ Gallery</a>
<a href="{base_path}/git-browse">📁 Git</a>
<a href="{base_path}/splitter/">✂️ Splitter</a>
<a href="{base_path}/openapi.json">📖 API</a>
<a href="{base_path}/tile/ipfs">📦 IPFS</a>
<a href="{base_path}/tile/task-attachments">📋 Tasks</a>
<a href="{base_path}/tile/sparql-query">🔍 SPARQL</a>
<a href="{base_path}/tile/ipld-query">🔗 IPLD</a>
<a href="{base_path}/tile/nginx-fronts">🌐 Fronts</a>
<a href="{base_path}/tiles/goap">🎯 GOAP</a>
</div>
<h1>📋 Kant Pastebin</h1>
<p>UUCP + zkTLS + IPFS</p>
<p id="whoami" style="color:#888;font-size:12px">checking login…</p>
<form id="form">
<input type="text" id="title" placeholder="Title" value=""><br><br>
<input type="text" id="description" placeholder="Description" value=""><br><br>
<textarea id="content" placeholder="Paste content here..."></textarea><br><br>
<input type="file" id="file" accept="image/*,.html,.json,.svg,.mth,.mht,.tar.gz,.tar.bz2,.tar.xz,.zip,.gz,.bz2,.xz"><br><br>
<input type="text" id="keywords" placeholder="Keywords (comma separated)"><br><br>
<input type="hidden" id="reply_to" value="{reply_to}">
<button type="submit">📤 Share</button>
<button type="button" onclick="preview()">👁️ Preview</button>
<button type="button" onclick="sendToSplitter()">✂️ Split</button>
</form>
<!-- Live status tiles: each panel below is rendered by a .so tile under /tile/,
     fetched on load. The tiles are mounts named status-zos-plugin,
     status-pastebin-tiles, status-system-metrics, status-tmux-sessions. -->
<div id="status-tiles" style="margin-top:24px"></div>
<div style="margin:10px 0"><a href="{base_path}/report-bug" style="background:#0088ff;color:#fff;padding:8px 16px;border-radius:4px;text-decoration:none">🐞 Report a Bug</a></div>
<div id="result"></div>
<br><a href="{base_path}/browse">📚 Browse</a> | <a href="{base_path}/openapi.json">📖 API</a> | <a href="{base_path}/swagger-ui/">🔧 Swagger</a>
<div style="margin-top:20px;padding-top:10px;border-top:1px solid #0f0;font-size:0.8em;color:#080">kant-pastebin v{version} git:{git_commit} built:{build_time}</div>
<script>
const basePath = '{base_path}';
const form = document.getElementById('form');
const content = document.getElementById('content');

// Who is posting. A paste records its author, so the form needs a name behind
// it; the server enforces the same rule, this only says so before you type.
let agent = null;
fetch(basePath + '/api/whoami').then(r => r.json()).then(d => {{
  agent = d.agent;
  const el = document.getElementById('whoami');
  if (agent) {{
    el.innerHTML = '✍️ posting as <strong>' + agent + '</strong> · <a href="' + basePath + '/agents">agents</a>';
    document.getElementById('loginLink').textContent = '🔑 Logged in';
  }} else {{
    el.innerHTML = '✍️ not logged in — <a href="' + basePath + '/login">login</a> or <a href="' + basePath + '/account">create an account</a> to post';
  }}
}}).catch(() => {{}});

// Live status tiles: each panel is rendered by a .so tile under /tile/.
// The mounts answer at /tile/<name>; a failure keeps the page, not the panel.
const statusTiles = ['status-zos-plugin', 'status-pastebin-tiles', 'status-system-metrics', 'status-tmux-sessions'];
for (const t of statusTiles) {{
  const holder = document.createElement('div');
  holder.className = 'nav';
  holder.style.cssText = 'background:#1a1a1a;border-color:#0f0;padding:10px;margin-bottom:20px';
  holder.innerHTML = '<p style="color:#777;margin:2px 0 0">loading ' + t + '…</p>';
  document.getElementById('status-tiles').appendChild(holder);
  fetch(basePath + '/tile/' + t).then(r => r.ok ? r.text() : Promise.reject(r.status)).then(html => {{
    holder.innerHTML = html;
  }}).catch(() => {{
    holder.innerHTML = '<p style="color:#777;margin:2px 0 0">' + t + ' unavailable</p>';
  }});
}}

async function reportFailure(res) {{
  if (res.status === 401) {{
    window.location = basePath + '/login';
    return;
  }}
  let msg = 'Failed: ' + res.status;
  try {{ const j = await res.json(); if (j.error) msg = j.error; }} catch (_) {{}}
  alert(msg);
}}

content.addEventListener('keydown', (e) => {{
  if (e.ctrlKey && e.key === 'Enter') {{
    form.dispatchEvent(new Event('submit'));
  }}
}});

function preview() {{
  const div = document.createElement('div');
  div.style.cssText = 'position:fixed;top:0;left:0;width:100%;height:100%;background:#0a0a0a;z-index:1000;overflow:auto;padding:20px;box-sizing:border-box';
  div.innerHTML = '<button onclick=\"this.parentElement.remove()\" style=\"position:sticky;top:10px;float:right\">✕ Close</button><pre style=\"white-space:pre-wrap;word-wrap:break-word\">' + content.value + '</pre>';
  document.body.appendChild(div);
}}

function sendToSplitter() {{
  localStorage.setItem('splitter-text', content.value);
  window.open('{base_path}/splitter/', '_blank');
}}

form.onsubmit = async (e) => {{
  e.preventDefault();
  const btn = form.querySelector('button');
  btn.disabled = true;
  btn.textContent = '⏳ Posting...';
  
  try {{
    const fileInput = document.getElementById('file');
    let res;
    
    if (fileInput.files.length > 0) {{
      const fd = new FormData();
      const fn = fileInput.files[0].name;
      fd.append('file', fileInput.files[0]);
      fd.append('title', document.getElementById('title').value || '');
      fd.append('description', document.getElementById('description').value || '');
      const isArchive = fn.endsWith('.tar.gz') || fn.endsWith('.tgz') || fn.endsWith('.tar.bz2') || fn.endsWith('.tar.xz') || fn.endsWith('.zip') || fn.endsWith('.gz') || fn.endsWith('.bz2') || fn.endsWith('.xz');
      res = await fetch(basePath + (isArchive ? '/upload-archive' : '/upload'), {{ method: 'POST', body: fd }});
    }} else {{
      const data = {{
        content: content.value,
        title: document.getElementById('title').value || undefined,
        description: document.getElementById('description').value || undefined,
        keywords: document.getElementById('keywords').value.split(',').map(s=>s.trim()).filter(s=>s),
        reply_to: document.getElementById('reply_to').value || undefined
      }};
      res = await fetch(basePath + '/paste', {{
        method: 'POST',
        headers: {{'Content-Type': 'application/json'}},
        body: JSON.stringify(data)
      }});
    }}
    
    if (!res.ok) {{ await reportFailure(res); throw new Error('stopped'); }}
    const json = await res.json();
    window.location = basePath + json.url;
  }} catch(err) {{
    alert('Error: ' + err.message);
    btn.disabled = false;
    btn.textContent = '📤 Share';
  }}
}};
</script>
</body></html>"#
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// POST /paste - Create paste (JSON body)
#[utoipa::path(
    post,
    path = concat!(env!("BASE_PATH"), "/paste"),
    request_body = Paste,
    responses(
        (status = 200, description = "Paste created", body = Response)
    )
)]
pub async fn create_paste(
    data: web::Json<Paste>,
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    match current_agent(&req, &sessions) {
        Some(agent) => create_paste_as(data.into_inner(), &spool_dir(), Some(&agent)).await,
        None => Ok(login_required()),
    }
}

/// POST /paste - Create paste (URL-encoded form body)
pub async fn create_paste_form(
    form: web::Form<Paste>,
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    match current_agent(&req, &sessions) {
        Some(agent) => create_paste_as(form.into_inner(), &spool_dir(), Some(&agent)).await,
        None => Ok(login_required()),
    }
}

/// The account behind this request: a browser session cookie first, then a
/// bearer token for agents and scripts (`Authorization: Bearer <token>` or
/// `X-Agent-Token: <token>`). Nobody posts anonymously any more, because a
/// paste with no author is the thing this change exists to stop.
pub fn current_agent(
    req: &actix_web::HttpRequest,
    sessions: &crate::accounts::Sessions,
) -> Option<String> {
    if let Some(cookie) = req
        .headers()
        .get(actix_web::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = crate::accounts::session_token(cookie) {
            if let Some(name) = sessions.lookup(&token) {
                return Some(name);
            }
        }
    }
    if let Some(value) = req
        .headers()
        .get(actix_web::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "));
        if let Some(name) = token.and_then(crate::accounts::agent_for_token) {
            return Some(name);
        }
    }
    req.headers()
        .get("x-agent-token")
        .and_then(|v| v.to_str().ok())
        .and_then(crate::accounts::agent_for_token)
}

fn spool_dir() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string())
}

/// The 401 every gated route answers with: what is missing, and the two ways
/// to supply it (a login cookie, or an agent's bearer token).
pub fn login_required() -> HttpResponse {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    HttpResponse::Unauthorized().json(serde_json::json!({
        "error": "login required to post",
        "login": format!("{base_path}/login"),
        "account": format!("{base_path}/account"),
        "how": "POST /login {name, password} and send the kant_session cookie, or create an account and send Authorization: Bearer <token>",
    }))
}

/// Largest paste accepted, applied per field while streaming so an oversized body is
/// rejected mid-upload instead of after being buffered whole.
pub const MAX_PASTE_BYTES: usize = 256 * 1024 * 1024;

/// POST /paste - Create paste (multipart form body — e.g. curl -F)
pub async fn create_paste_multipart(
    mut payload: actix_multipart::Multipart,
    req: actix_web::HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    use futures_util::StreamExt as _;

    let mut content = String::new();
    let mut title = None;
    let mut description = None;
    let mut reply_to = None;

    while let Some(item) = payload.next().await {
        let mut field = item.map_err(|e| actix_web::error::ErrorBadRequest(e))?;
        let field_name = field.name().unwrap_or("").to_string();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = field.next().await {
            let data = chunk.map_err(|e| actix_web::error::ErrorBadRequest(e))?;
            if buf.len() + data.len() > MAX_PASTE_BYTES {
                return Ok(HttpResponse::PayloadTooLarge().json(serde_json::json!({
                    "error": format!("field '{field_name}' exceeds {MAX_PASTE_BYTES} bytes"),
                })));
            }
            buf.extend_from_slice(&data);
        }
        let val = String::from_utf8_lossy(&buf).to_string();
        match field_name.as_str() {
            "content" => content = val,
            "title" => title = Some(val),
            "description" => description = Some(val),
            "reply_to" => reply_to = Some(val),
            _ => {}
        }
    }

    if content.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": "no content"})));
    }

    let paste = Paste {
        content: Some(content),
        cid: None,
        title,
        description,
        keywords: None,
        reply_to,
    };
    match current_agent(&req, &sessions) {
        Some(agent) => create_paste_as(paste, &spool_dir(), Some(&agent)).await,
        None => Ok(login_required()),
    }
}

/// Cap a spool filename so it always fits a single path component.
///
/// The filename doubles as the paste id and as a URL path segment, and ext4 caps a path
/// component at 255 bytes. Auto-tagging is unbounded — `auto_tag` emits a `repo:...` tag for
/// every line mentioning github.com/gitlab.com plus a `meta:...` tag per `<meta>` line — so a
/// large paste can push the slug past 1400 bytes. `fs::write` below swallows that
/// ENAMETOOLONG, so the paste is acknowledged with an id that 404s forever. Bound it here and
/// keep the title prefix, which is the part that carries meaning.
const MAX_FILENAME_BYTES: usize = 240;

fn bound_filename(filename: String) -> String {
    const SUFFIX: &str = ".txt";
    if filename.len() <= MAX_FILENAME_BYTES {
        return filename;
    }
    let mut end = MAX_FILENAME_BYTES - SUFFIX.len();
    while end > 0 && !filename.is_char_boundary(end) {
        end -= 1;
    }
    // Slice by bytes, not chars: `end` is a byte index, and slugify keeps alphanumeric
    // Unicode letters, so `chars().take(end)` would overrun on multibyte input.
    let mut bounded = filename[..end].to_string();
    bounded.push_str(SUFFIX);
    bounded
}

/// True if the spool holds a stored file whose stem is exactly `id`
/// (`<id>.txt` for pastes, `<id>.<ext>` for uploads), excluding sidecars.
fn alias_target_exists(uucp_dir: &str, id: &str) -> bool {
    if id.is_empty() || id.contains('/') {
        return false;
    }
    if Path::new(&format!("{}/{}.txt", uucp_dir, id)).is_file() {
        return true;
    }
    fs::read_dir(uucp_dir)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.rsplit_once('.')
                    .map_or(false, |(stem, ext)| stem == id && ext != "cid" && ext != "meta")
                    && e.path().is_file()
            })
        })
        .unwrap_or(false)
}

/// Create `path` exclusively (`create_new`) and write `data` to it. An
/// existing file is never opened or truncated; a file this call created but
/// could not write completely is removed again.
fn write_new_file(path: &str, data: &[u8]) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    if let Err(e) = f.write_all(data) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// Append one line to the paste index.
fn append_index_line(index_file: &str, line: &str) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(index_file)
        .and_then(|mut f| f.write_all(line.as_bytes()))
}

/// 500 response for a paste that could not be stored completely.
fn persist_failed() -> HttpResponse {
    HttpResponse::InternalServerError()
        .json(serde_json::json!({"error": "failed to persist paste"}))
}

/// Store a spool file under a timestamped id without replacing another
/// request's file. If the file already exists it is accepted only when it
/// holds exactly `data` (the same record stored by an identical request in
/// the same second); any other existing file is a collision and an error.
fn store_spool_file(path: &str, data: &[u8]) -> std::io::Result<()> {
    for _ in 0..50 {
        match write_new_file(path, data) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match fs::read(path) {
                Ok(existing) if existing == data => return Ok(()),
                // An identical request is still writing the file: wait briefly.
                Ok(existing) if data.starts_with(&existing) => {
                    std::thread::sleep(std::time::Duration::from_millis(2))
                }
                // It failed and removed its partial file: try to create it again.
                Err(r) if r.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(e),
            },
            other => return other,
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "spool file is still being written by another request",
    ))
}

/// Store one paste: the single path used by `POST /paste`, the CID fetch and
/// collection creation. Callers that are not an HTTP handler (the CLI) use it
/// directly and read the JSON body of the response.
pub async fn create_paste_inner(paste: Paste) -> Result<HttpResponse> {
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    create_paste_as(paste, &uucp_dir, None).await
}

/// [`create_paste_inner`] into an explicit spool, for callers that are not
/// serving a request (the CID fetch and collection CLI, and the API when it
/// must honour the request's spool rather than the process environment).
pub async fn create_paste_in(paste: Paste, uucp_dir: &str) -> Result<HttpResponse> {
    create_paste_as(paste, uucp_dir, None).await
}

/// The one store path, with the account that posted it. `author` is `None`
/// only for internal callers (a CID import, a bug report captured by the
/// service itself); a request that carried no identity never reaches here.
pub async fn create_paste_as(
    paste: Paste,
    uucp_dir: &str,
    author: Option<&str>,
) -> Result<HttpResponse> {
    // Scrub first: everything below (title, description, ngrams, CID, IPFS
    // block, index line, shmem block) is derived from this string, so a live
    // secret must not survive past this line.
    let scrubbed = crate::redact::scrub(paste.content.as_deref().unwrap_or(""));
    let content = scrubbed.as_str();
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());

    // Detect Wikidata QID — trigger enrichment pipeline
    let trimmed = content.trim();
    if trimmed.starts_with('Q')
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
        && trimmed.len() >= 2
    {
        return enrich_qid(trimmed).await;
    }

    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();

    // Auto-generate title and tags
    let auto_tags = tagging::auto_tag(content);
    let cid_links = tagging::auto_link_cids(content, &base_path);
    let linked_content = cid_links;  // Use CID-linked content for storage
    let html_title = tagging::extract_html_title(&linked_content);
    let auto_desc = tagging::auto_describe(&linked_content);
    // Extract CID keywords from linked content
    let cid_keywords: Vec<String> = tagging::extract_cids(&linked_content)
        .into_iter()
        .map(|cid| format!("cid-{}", &cid[..cid.len().min(16)]))
        .collect();
    let all_tags: Vec<String> = auto_tags.into_iter().chain(cid_keywords).collect();
    let title_owned = paste
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            html_title.unwrap_or_else(|| {
                if !all_tags.is_empty() {
                    auto_desc.clone()
                } else {
                    "untitled".to_string()
                }
            })
        });
    let title = title_owned.as_str();
    let description = crate::redact::scrub(
        &paste
            .description
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| auto_desc.clone()),
    );
    let keywords = paste.keywords.clone().unwrap_or_else(|| {
        let mut tags = all_tags;
        // Also include original keywords
        if let Some(orig_kw) = paste.keywords {
            for kw in &orig_kw {
                if !tags.iter().any(|t| t == kw) {
                    tags.push(kw.clone());
                }
            }
        }
        tags
    });

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let witness = hex::encode(&hash);

    // Reuse the stored paste that already holds this content. The stored
    // filename carries the CID token, so the record itself answers the lookup;
    // a legacy `<cid>.cid` sidecar is still honoured when one exists.
    let existing_id = crate::ipfs::paste_id_for_cid(Path::new(uucp_dir), &local_cid).or_else(|| {
        fs::read_to_string(format!("{}/{}.cid", uucp_dir, local_cid))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| alias_target_exists(uucp_dir, s))
    });
    if let Some(existing_id) = existing_id {
        return Ok(HttpResponse::Ok().json(Response {
            id: existing_id.clone(),
            cid: local_cid.clone(),
            ipfs_cid: None,
            witness,
            url: format!("/paste/{}", existing_id),
            permalink: format!("/paste/{}", local_cid),
            uucp_path: "".to_string(),
            reply_to: paste.reply_to.clone(),
        }));
    }

    let slug_title = tagging::bounded_slug(&tagging::slugify(title));
    // The id is `<timestamp>_<slug>_<cid token>`: readable, short, and
    // content-addressed without a second file beside it.
    let filename = crate::ipfs::stamp_cid_token(
        &bound_filename(format!("{}_{}.txt", ts, slug_title)),
        &local_cid,
    );

    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    // Push to IPFS
    let ipfs_cid = ipfs::ipfs_add(content);
    let dasl_cid = crate::dasl::dasl_cid(content.as_bytes());

    let reply_to_str = paste.reply_to.as_deref().unwrap_or("");
    // The name was validated when the account was made, and again when the
    // session or token resolved, so it is safe as a header value. Strip the
    // newline anyway: the spool header is line-based and one in a name would
    // forge a `CID:` line.
    let author = author
        .map(|a| a.trim().replace(['\n', '\r'], ""))
        .filter(|a| !a.is_empty());
    let author_line = author
        .as_deref()
        .map(|a| format!("Author: {}\n", a))
        .unwrap_or_default();
    let section =
        crate::sheaf::Section::new(content.as_bytes(), crate::sheaf::Encoding::Raw);
    let paste_content = format!("--- {} ---\nTitle: {}\n{}Description: {}\nKeywords: {}\nCID: {}\nWitness: {}\nIPFS: {}\nDASL: {}\nReply-To: {}\n{}\n\n{}\n\n{}\n",
        id, title, author_line, description, keywords.join(", "), local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), dasl_cid, reply_to_str,
        crate::sheaf::sheaf_header(&section),
        content, section.to_rdfa());
    // Persist the paste first. `create_new` refuses to overwrite another
    // paste with the same filename (same-second collision).
    if let Err(e) = write_new_file(&uucp, paste_content.as_bytes()) {
        error!("[create_paste] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }

    // Copy the paste into the shmem pool as a DAG-CBOR block, addressed by the
    // paste's own CID (`pastebin/<cid>`). The spool file above remains the
    // readable copy, so a pool that is down cannot cost us the paste: the
    // failure is logged, and the paste is still created and returned.
    let block = crate::paste_block::PasteBlock {
        v: 1,
        id: id.clone(),
        cid: local_cid.clone(),
        witness: witness.clone(),
        ipfs: ipfs_cid.clone().unwrap_or_default(),
        dasl: dasl_cid.clone(),
        title: title.to_string(),
        description: description.clone(),
        keywords: keywords.clone(),
        created: ts.clone(),
        body: content.to_string(),
        // Written here, so the body is the original — no rendering to keep.
        spool: String::new(),
    };
    if let Err(e) = crate::paste_block::store(&block) {
        warn!("[create_paste] {}: not copied to the shmem pool: {}", id, e);
    }

    let ngrams = tagging::extract_ngrams(content, 3, 10);

    let index_entry = PasteIndex {
        author: author.clone().unwrap_or_default(),
        client: String::new(),
        user_agent: String::new(),
        id: id.clone(),
        title: if title == "untitled" {
            tagging::auto_describe(content)
        } else {
            title.to_string()
        },
        description: Some(description),
        keywords,
        cid: local_cid.clone(),
        witness: witness.clone(),
        timestamp: ts,
        filename: filename.clone(),
        ngrams,
        ipfs_cid: ipfs_cid.clone(),
        reply_to: paste.reply_to.clone(),
        size: content.len(),
        uucp_path: uucp.clone(),
        root: None,
    };

    let index_file = format!("{}/index.jsonl", uucp_dir);
    let index_line = format!("{}\n", serde_json::to_string(&index_entry).unwrap());
    if let Err(e) = append_index_line(&index_file, &index_line) {
        error!("[create_paste] failed to append index {}: {}", index_file, e);
        let _ = fs::remove_file(&uucp);
        return Ok(persist_failed());
    }
    // Nothing else is written: the CID is in the filename, so a CID permalink
    // is a scan away and no `<cid>.cid` sidecar is created.

    Ok(HttpResponse::Ok().json(Response {
        id: id.clone(),
        cid: local_cid,
        ipfs_cid,
        witness,
        url: format!("/paste/{}", id),
        permalink: format!("/paste/{}", id),
        uucp_path: uucp,
        reply_to: paste.reply_to,
    }))
}

/// POST /api/batch-import-ipfs — Pull IPFS blocks from local flatfs and create pastes.
/// Body: JSON { "cids": ["bafk...", "Qm..."], "title": "...", "description": "..." }
/// Returns: { "imported": [{"id":...,"ipfs_cid":...,"url":...}], "failed": [{"cid":...,"error":...}] }
pub async fn batch_import_ipfs(
    body: web::Json<BatchImportRequest>,
) -> Result<HttpResponse> {
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let title = body.title.clone().unwrap_or("IPFS import".to_string());
    let description = body.description.clone().unwrap_or_default();

    let mut imported = Vec::new();
    let mut failed = Vec::new();

    for cid in &body.cids {
        // Try to read the block from local flatfs
        match ipfs::ipfs_cat(cid) {
            Some(data) => {
                let content_str = String::from_utf8_lossy(&data).to_string();
                let paste = Paste {
                    content: Some(content_str),
                    cid: None,
                    title: Some(title.clone()),
                    description: Some(description.clone()),
                    keywords: Some(vec!["ipfs-import".to_string()]),
                    reply_to: None,
                };
                match create_paste_inner(paste).await {
                    Ok(resp) => {
                        // Get the response JSON body to extract the created paste info
                        let body_bytes = actix_web::body::to_bytes(resp.into_body()).await.unwrap_or_default();
                        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap_or_default();
                        imported.push(serde_json::json!({
                            "id": json["id"],
                            "ipfs_cid": json["ipfs_cid"],
                            "url": json["url"]
                        }));
                    }
                    Err(e) => failed.push(serde_json::json!({"cid": cid, "error": e.to_string()})),
                }
            }
            None => failed.push(serde_json::json!({"cid": cid, "error": "not in local flatfs repo"})),
        }
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "imported": imported,
        "failed": failed,
        "imported_count": imported.len(),
        "failed_count": failed.len()
    })))
}

/// POST /report-bug — Capture system state, recent tmux logs, and create an IPFS-persisted paste.
/// Body: JSON { "title": "...", "description": "..." }
/// Returns the created paste with IPFS CID.
pub async fn report_bug(data: web::Json<ReportBug>) -> Result<HttpResponse> {
    let title = data.title.clone().unwrap_or("Report Bug".to_string());
    let description = data.description.clone().unwrap_or("No description provided".to_string());
    // Gather recent tmux capture log paths from tmux.txt entries
    let recent_logs = collect_recent_tmux_logs();
    // Build content with title, description, and recent log entries
    let content = format!(
        "# Report Bug\n\n**Title:** {}\n\n**Description:** {}\n\n---\n\nRecent Tmux Log Files:\n{}\n\n--- End ---\n",
        title, description, recent_logs
    );
    // Use existing paste creation path to persist the bug report
    create_paste_inner(Paste { content: Some(content), cid: None, title: Some(title), description: Some(description), keywords: None, reply_to: None }).await
}

/// GET /report-bug — A standalone bug-report page with a form, the client log,
/// and the p2p/mesh status. The form POSTs to /api/report-bug.
pub async fn report_bug_page(
    state: web::Data<Arc<MeshState>>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let recent_logs = collect_recent_tmux_logs();
    let peers = state.get_peers();
    let peer_json = serde_json::to_string_pretty(&peers).unwrap_or_else(|_| "[]".to_string());

    let html = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Report a Bug — Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
textarea,input{{width:100%;background:#111;color:#0f0;border:1px solid #0f0;padding:8px;font-family:monospace;box-sizing:border-box;margin-bottom:8px}}
textarea{{min-height:120px}}
button{{background:#0f0;color:#000;border:none;padding:10px 20px;cursor:pointer;font-weight:bold;margin-right:10px}}
pre{{background:#111;border:1px solid #222;padding:10px;overflow:auto;max-height:40vh;color:#7a7}}
.card{{background:#111;border:1px solid #1a5;border-radius:10px;padding:14px;margin:12px 0}}
h2{{font-size:1rem;color:#0ff;margin-top:0}}
.nav{{background:#111;padding:10px;margin-bottom:16px;border:1px solid #0f0}}
.nav a{{margin-right:15px}}
</style></head><body>
<div class="nav">
<a href="{base_path}/">🏠 Home</a>
<a href="{base_path}/browse">📚 Browse</a>
<a href="{base_path}/diag">🩺 Diagnostics</a>
</div>
<h1>🐞 Report a Bug</h1>
<p>Send a bug report to the pastebin. It is content-addressed and pinned to IPFS, so you get a permanent link to hand to somebody else.</p>

<div class="card">
<h2>What happened</h2>
<input type="text" id="bugtitle" placeholder="a title" value="Bug Report">
<textarea id="bugdesc" placeholder="what happened"></textarea>
<button type="button" id="btn-reportbug">Report bug</button>
<div id="bugmsg" style="margin-top:8px;color:#7a7"></div>
</div>

<div class="card">
<h2>Client log</h2>
<p>Paste the browser-side diagnostics run here (copy it from the room's Diagnostics card, or the diagnostics page). It is appended to your report so nothing the network did is lost.</p>
<textarea id="clientlog" placeholder="paste your diagnostics run here (optional)"></textarea>
</div>

<div class="card">
<h2>Server diagnostics</h2>
<pre id="serverdiag">loading…</pre>
</div>

<div class="card">
<h2>P2P / mesh status</h2>
<pre id="meshpeers">{peer_json}</pre>
<p style="color:#7a7;font-size:.85rem">Reach this copy at: <span id="relaybase">(querying…)</span></p>
</div>

<div class="card">
<h2>Recent tmux capture logs</h2>
<pre>{recent_logs}</pre>
</div>

<script>
const basePath = '{base_path}';
function esc(s) {{ return String(s).replace(/[&<>]/g, c => ({{'&':'&amp;','<':'&lt;','>':'&gt;'}})[c]); }}
fetch(basePath + '/api/diagnostics').then(r => r.json()).then(j => {{
  document.getElementById('serverdiag').textContent = JSON.stringify(j, null, 2);
}}).catch(e => {{ document.getElementById('serverdiag').textContent = 'diagnostics unavailable: ' + e.message; }});
fetch(basePath + '/api/mesh/peers').then(r => r.json()).then(j => {{
  document.getElementById('relaybase').textContent = j.relay ? j.relay : (j.url ? j.url : 'see peers above');
}}).catch(() => {{}});
document.getElementById('btn-reportbug').onclick = () => {{
  const btn = document.getElementById('btn-reportbug');
  const msg = document.getElementById('bugmsg');
  btn.disabled = true;
  btn.textContent = '⏳ Posting...';
  msg.textContent = '';
  const clientlog = document.getElementById('clientlog').value;
  const desc = document.getElementById('bugdesc').value || 'No description provided';
  const description = desc + (clientlog ? '\n\n---\nEmbedded client log:\n' + clientlog : '');
  fetch(basePath + '/api/report-bug', {{
    method: 'POST',
    headers: {{'Content-Type': 'application/json'}},
    body: JSON.stringify({{
      title: document.getElementById('bugtitle').value || 'Bug Report',
      description: description
    }})
  }})
    .then(res => res.json())
    .then(json => {{
      if (json.id) {{
        msg.innerHTML = 'posted as <code>' + esc(json.id) + '</code> — <a href="' + basePath + '/paste/' + esc(json.id) + '">link</a> (IPFS: <code>' + esc(json.ipfs_cid || 'no cid') + '</code>)';
      }} else {{ msg.textContent = 'failed: ' + (json.error || 'unknown'); }}
    }})
    .catch(err => {{ msg.textContent = 'failed: ' + err.message; }})
    .finally(() => {{ btn.disabled = false; btn.textContent = 'Report bug'; }});
}};
</script>
</body></html>"#
    );

    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

/// Collect recent tmux capture log file paths for inclusion in bug reports.
/// Scans common log directories referenced by tmux.txt capture entries.
fn collect_recent_tmux_logs() -> String {
    let log_dirs = [
        "/mnt/data1/time-2026/02-february/21/kiro-session-recovery",
        "/mnt/data1/git/solana.solfunmeme.com/nix/perf/capture/nix-perf-tmux-capture",
        "/mnt/data1/tmp",
    ];
    let mut lines = Vec::new();
    for dir in &log_dirs {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.contains("tmux") || name.contains("rescue") || name.contains("capture") {
                        lines.push(format!("- {} (\"{}\")", name, path.display()));
                    }
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push("(no recent tmux capture logs found)".to_string());
    }
    lines.join("\n")
}

/// POST /upload - Upload file (multipart)

/// Save-first: write file to disk immediately, then return.
/// No NLP, no HTML extraction, no blocking calls in this handler.
fn find_file_in_dir(dir: &str, id: &str, requested_ext: &str) -> Option<std::path::PathBuf> {
    let entries: Vec<std::path::PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();

    if requested_ext.is_empty() {
        if let Some(gif) = entries.iter().find(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
            name.ends_with(".gif") && stem.ends_with(&format!("_{}", id))
                && !name.ends_with(".cid") && !name.ends_with(".meta")
        }).cloned() {
            return Some(gif);
        }
    }

    let mut matches: Vec<_> = entries
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
            stem == id && !name.ends_with(".cid") && !name.ends_with(".meta")
                && name.ends_with(requested_ext)
        })
        .cloned()
        .collect();
    if !matches.is_empty() {
        return matches.into_iter().next();
    }

    entries.into_iter().find(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
        stem.ends_with(&format!("_{}", id)) && !name.ends_with(".cid") && !name.ends_with(".meta")
            && name.ends_with(requested_ext)
    })
}

fn find_render_info(uucp_dir: &str, id: &str) -> Option<(String, String)> {
    let results_dir = format!("{}/svg2anim-results", uucp_dir);
    let entries = fs::read_dir(&results_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        if ext != "png" && ext != "gif" { continue; }
        let stem_with_ext = name.split_once('_').map(|(_, rest)| rest).unwrap_or(&name);
        let stem = stem_with_ext.rsplit_once('.').map(|(s, _)| s).unwrap_or(stem_with_ext);
        if stem == id {
            return Some((ext, name));
        }
    }
    None
}

pub async fn get_file(path: web::Path<String>) -> Result<HttpResponse> {
    let id_with_ext = path.into_inner();
    let (id, requested_ext) = id_with_ext.rsplit_once('.').map(|(s, e)| (s, e)).unwrap_or((&id_with_ext, ""));
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());

    let file = find_file_in_dir(&uucp_dir, &id, &requested_ext)
        .or_else(|| {
            let results_dir = format!("{}/svg2anim-results", uucp_dir);
            find_file_in_dir(&results_dir, &id, &requested_ext)
        });

    match file {
        Some(entry) => {
            let data = fs::read(&entry)
                .map_err(|_| actix_web::error::ErrorNotFound("read error"))?;
            let ext = entry
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin")
                .to_string();
            let mime = if ext == "mht" || ext == "mhtml" || ext == "mth" {
                mime_guess::mime::TEXT_HTML
            } else {
                mime_guess::from_ext(&ext).first_or_octet_stream()
            };
            Ok(HttpResponse::Ok().content_type(mime.to_string()).body(data))
        }
        None => Ok(HttpResponse::NotFound().body("File not found")),
    }
}

/// A paste id names exactly one spool file (`<id>.txt`, `<id>.<ext>.meta`).
/// Reject ids that are empty, hidden/relative (`.`/`..`), contain a path
/// separator or control character, or are too long for a filename.
/// The body of a spool file: the structured header (`Title:`, `Author:`, …)
/// is one block terminated by a blank line, exactly as `/paste/{id}` reads it.
/// The modes render this, never the header, so a mode view and the `<pre>`
/// show the same text.
pub(crate) fn paste_body(content: &str) -> String {
    let mut body_start = 0;
    for (i, line) in content.lines().enumerate() {
        if line.is_empty() && i > 0 {
            body_start = content.lines().take(i + 1).map(|l| l.len() + 1).sum();
            break;
        }
    }
    content.get(body_start..).unwrap_or("").to_string()
}

pub(crate) fn is_safe_paste_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 251
        && !id.starts_with('.')
        && !id.chars().any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Render an `@actions` block as buttons. A click posts the chosen item as a
/// reply paste to `id` with the clicking account as author — the answer is a
/// paste, so the loop reads it through the same index every other turn reads.
pub(crate) fn render_actions_tile(id: &str, base: &str, items: &[String]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut buttons = String::new();
    for item in items {
        buttons.push_str(&format!(
            "<button class=\"action-btn\" data-action=\"{}\">{}</button>",
            html_escape(item),
            html_escape(item)
        ));
    }
    // Every tile binds only its own buttons: two action tiles on one page must
    // not have their scripts answer a click twice.
    format!(
        r#"<div id="actions-{id}" class="actions-tile" style="margin:14px 0;padding:12px;border:1px solid #0f0;border-radius:6px">
  <h3 style="margin:0 0 8px">Next steps — pick one</h3>
  <div style="display:flex;flex-wrap:wrap;gap:8px">{buttons}</div>
  <div id="action-status-{id}" style="margin-top:8px;font-size:0.85em;color:#080"></div>
</div>
<script>
(function(){{
  var root = document.getElementById('actions-{id}');
  if (!root) return;
  var status = document.getElementById('action-status-{id}');
  root.querySelectorAll('.action-btn').forEach(function(b){{
    b.style.cssText = 'background:#031;color:#0f0;border:1px solid #0f0;border-radius:4px;padding:8px 12px;cursor:pointer;font-size:0.95em';
    b.addEventListener('click', function(){{
      var label = b.getAttribute('data-action');
      var original = b.textContent;
      b.disabled = true;
      b.textContent = 'posting…';
      fetch('{base}/paste', {{
        method: 'POST',
        headers: {{'Content-Type':'application/json'}},
        body: JSON.stringify({{ content: 'action: ' + label, title: 'action — ' + label, reply_to: '{id}' }})
      }}).then(function(r){{
        if (r.status === 401) {{ window.location = '{base}/login'; throw new Error('login required'); }}
        if (!r.ok) {{ throw new Error('HTTP ' + r.status); }}
        return r.json();
      }}).then(function(j){{
        window.location = '{base}/paste/' + j.id;
      }}).catch(function(e){{
        status.textContent = 'could not record the choice: ' + e.message;
        b.disabled = false;
        b.textContent = original;
      }});
    }});
  }});
}})();
</script>"#,
        base = base,
        id = id,
        buttons = buttons
    )
}

/// GET /paste/{id} - View paste
#[utoipa::path(
    get,
    path = concat!(env!("BASE_PATH"), "/paste/{id}"),
    params(
        ("id" = String, Path, description = "Paste ID")
    ),
    responses(
        (status = 200, description = "Paste HTML")
    )
)]
pub async fn get_paste(
    path: web::Path<String>,
    req: actix_web::HttpRequest,
    host: web::Data<crate::tile_host::TileHost>,
    registry: web::Data<std::sync::Mutex<plugin::PluginRegistry>>,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    let id = path.into_inner();
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let base_url = normalized_base_url(&req, &base_path);
    let git_commit = option_env!("GIT_COMMIT").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIME").unwrap_or("unknown");
    // Validate the raw id before it reaches the filesystem, then validate
    // again what the alias resolved to.
    if !is_safe_paste_id(&id) {
        return Ok(HttpResponse::BadRequest().body("Invalid paste id"));
    }
    // A CID permalink (bafk...) is an alias: resolve it to the real paste id.
    let id = resolve_cid_alias(&uucp_dir, &id);
    if !is_safe_paste_id(&id) {
        return Ok(HttpResponse::NotFound().body("Paste not found"));
    }

    // Load index for prev/next/related
    let index_file = format!("{}/index.jsonl", uucp_dir);
    let entries: Vec<PasteIndex> = fs::read_to_string(&index_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect();

    // A CID permalink does not always have an alias file: references imported
    // from a catalogue have none, so fall back to the catalogue's ipfs_cid.
    let id = if Path::new(&uucp_dir).join(format!("{}.txt", id)).is_file() {
        id
    } else {
        entries
            .iter()
            .find(|e| e.ipfs_cid.as_deref() == Some(id.as_str()))
            .map(|e| e.id.clone())
            .unwrap_or(id)
    };

    let current_idx = entries.iter().position(|e| e.id == id);
    let prev_id = current_idx.and_then(|i| {
        if i > 0 {
            entries.get(i - 1).map(|e| &e.id)
        } else {
            None
        }
    });
    let next_id = current_idx.and_then(|i| entries.get(i + 1).map(|e| &e.id));

    // Exact lookup: a text paste is stored as `<id>.txt`. Never select a
    // file by substring or by directory enumeration order.
    let content = fs::read_to_string(std::path::Path::new(&uucp_dir).join(format!("{}.txt", id)))
        .ok()
        .map(|c| crate::redact::scrub(&c));

    // Check for uploaded file with .meta sidecar
    let is_file = content.is_none();
    let meta_content = if is_file {
        fs::read_dir(&uucp_dir).ok().and_then(|entries| {
            entries
                .filter_map(|e| e.ok())
                .find(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let stem = name.rsplit_once('.').and_then(|(s, ext)| {
                        if ext == "meta" {
                            s.rsplit_once('.').map(|(s2, _)| s2)
                        } else {
                            None
                        }
                    });
                    stem == Some(id.as_str())
                })
                .and_then(|e| fs::read_to_string(e.path()).ok())
        })
    } else {
        None
    };

    match content {
        Some(content) => {
            // Parse structured header
            let mut headers = std::collections::HashMap::new();
            let mut body_start = 0;

            for (i, line) in content.lines().enumerate() {
                if line.is_empty() && i > 0 {
                    body_start = content.lines().take(i + 1).map(|l| l.len() + 1).sum();
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    headers.insert(key.trim(), value.trim());
                }
            }

            let title = headers.get("Title").map(|s| *s).unwrap_or(&id);
            // Who wrote it. The header is the record (it travels with the spool
            // file); the index row is the fallback for a paste whose header was
            // written before `Author:` existed.
            let author = headers
                .get("Author")
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.author.clone())
                        .filter(|a| !a.trim().is_empty())
                });
            // How it arrived. Same two sources as the author: the `Client:`
            // header the log ingest wrote into the spool file, then the index
            // row it updated beside it.
            let client = headers
                .get("Client")
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.client.clone())
                        .filter(|c| !c.trim().is_empty())
                });
            let user_agent = headers
                .get("User-Agent")
                .map(|s| s.to_string())
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.user_agent.clone())
                        .filter(|a| !a.trim().is_empty())
                });
            let via = match client.as_deref() {
                Some(c) => format!(
                    r#" <span style="color:#888" title="{ua}">· {icon} via {c}</span>"#,
                    ua = html_escape(user_agent.as_deref().unwrap_or("")),
                    icon = client_icon(c),
                    c = html_escape(c)
                ),
                None => String::new(),
            };
            let byline_html = match author.as_deref() {
                Some(a) => format!(
                    r#"<p class="byline">✍️ <a href="{bp}/browse?filter=author:{a}">{a}</a>{via}</p>"#,
                    bp = html_escape(&base_path),
                    a = html_escape(a),
                    via = via
                ),
                None => format!(
                    r#"<p class="byline" style="color:#666">✍️ unattributed <span style="color:#444">(posted before accounts)</span>{via}</p>"#,
                    via = via
                ),
            };
            let _cid = headers.get("CID").map(|s| *s).unwrap_or("");
            let ipfs_cid = headers
                .get("IPFS")
                .or(headers.get("ipfs_cid"))
                .map(|s| *s)
                .or_else(|| {
                    // Fallback to index if not in file header
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .and_then(|e| e.ipfs_cid.as_deref())
                });
            let body = &content[body_start..];
            // Marker lines (`@gallery`, `[[ops-board]]`) summon a tile above
            // the content; they are instructions, not prose. Both the <pre>
            // and every mode read the same stripped body, so a mode never
            // shows the incantation the plain view hides.
            let body_visible = crate::modes::strip_page_markers(body);

            // A reading mode is a view, not a rewrite: `?mode=` picks one for
            // this visit, while `mode:org` (a keyword) or `#+MODE: org` (the
            // first line) makes it the paste's own. Either way the raw <pre>
            // stays on the page underneath.
            let viewer = current_agent(&req, sessions.get_ref());
            let query_mode: Option<String> = req
                .query_string()
                .split('&')
                .find_map(|pair| pair.strip_prefix("mode="))
                .map(|v| v.to_string());
            let paste_keywords: &[String] = entries
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.keywords.as_slice())
                .unwrap_or(&[]);
            let mode_key = crate::modes::resolve(query_mode.as_deref(), paste_keywords, &body_visible);
            let mode_switcher = crate::modes::switch_bar(&id, &base_path, mode_key);
            let mode_view = match mode_key {
                Some(mode) => crate::modes::view(
                    mode,
                    &id,
                    title,
                    &body_visible,
                    &entries,
                    viewer.is_some(),
                    viewer.as_deref(),
                ),
                None => String::new(),
            };

            // A paste may name CIDs of other pastes (a collection). Resolve them
            // against the catalogue already loaded above, so the page links the
            // pastes instead of leaving the CID as plain text.
            let cid_refs_html = crate::cid_collection::resolve_with_entries(
                &uucp_dir,
                &entries,
                &id,
                ipfs::has_block,
            )
            .map(|resolution| crate::cid_collection::render_refs(&resolution, &base_path))
            .unwrap_or_default();

            let commands = access_commands(&base_url, &id, ipfs_cid);
            let ipfs_cmd = commands.ipfs;

            let file_cmd = format!("cat {}/{}.txt", uucp_dir, id);
            let curl_cmd = commands.raw;
            let reply_cmd = commands.reply;

            // Find related posts by keywords
            let current_entry = entries.iter().find(|e| e.id == id);
            let related: Vec<&PasteIndex> = if let Some(curr) = current_entry {
                entries
                    .iter()
                    .filter(|e| e.id != id && e.keywords.iter().any(|k| curr.keywords.contains(k)))
                    .take(5)
                    .collect()
            } else {
                vec![]
            };

            let prev_link = prev_id
                .map(|pid| {
                    format!(
                        r#"<a href="{}/paste/{}">← Prev</a>"#,
                        html_escape(&base_path),
                        html_escape(pid)
                    )
                })
                .unwrap_or_else(|| "".to_string());
            let next_link = next_id
                .map(|nid| {
                    format!(
                        r#"<a href="{}/paste/{}">Next →</a>"#,
                        html_escape(&base_path),
                        html_escape(nid)
                    )
                })
                .unwrap_or_else(|| "".to_string());

            let related_html = if !related.is_empty() {
                let items: String = related
                    .iter()
                    .map(|e| {
                        format!(
                            r#"<div style="padding:5px"><a href="{}/paste/{}">{}</a></div>"#,
                            html_escape(&base_path),
                            html_escape(&e.id),
                            html_escape(&e.title)
                        )
                    })
                    .collect();
                format!(
                    r#"<h3>Related Posts:</h3><div style="background:#111;padding:10px;margin:10px 0">{}</div>"#,
                    items
                )
            } else {
                "".to_string()
            };

            let pipelight_tile = if pipelight::is_pipelight_config(body) {
                // Names come from the paste so the tile can offer one Run per
                // pipeline; the API re-checks each against its allowlist.
                pipelight::render_tile_html(
                    &id,
                    &base_path,
                    &pipelight::pipeline_names(body),
                )
            } else {
                String::new()
            };

            // A `composition/1` paste is a build recipe. The compiler is the tile
            // service: it parses the TOML, parses the Nix with rnix, generates the
            // Rust tree and returns the fragment this page splices. The view slot
            // posts the paste's own bytes and renders the answer; when the service
            // is down the card says so rather than showing a stale plan.
            let composition_tile = if plugins::composition::is_composition(body) {
                plugins::composition::render_inline(&id, &base_path, body)
            } else {
                String::new()
            };

            // An approval paste is the question; the answer lives in the pipeline
            // API, which is also what a run consults. Rendering here keeps the
            // web tier a data server: these buttons call out, nothing runs here.
            let approval_tile = match plugins::approval::parse(body) {
                Some(req) => plugins::approval::render_tile_html(&id, &base_path, &req),
                None => String::new(),
            };

            // A `[[plan]]` block names the plan tile mount: the card's buttons
            // POST that service (state, schedule, surface, start). The gate stays
            // there — Start answers 409 until the approval is approved — so a
            // paste can drive the plan without becoming a second authority.
            let plan_tile = match plugins::plan::parse(body) {
                Some(req) => plugins::plan::render_tile_html(&id, &base_path, &req),
                None => String::new(),
            };

            // A restore-approval paste lists what would be linked and where from;
            // the tile records the approved subset as another paste, so the
            // decision is readable without this page being consulted again.
            let restore_tile = match plugins::restore::parse(body) {
                Some(req) => plugins::restore::render_tile_html(&id, &base_path, &req),
                None => String::new(),
            };

            let git2nora_tile = if plugins::git2nora::is_publishable_crate(body) {
                plugins::git2nora::render_git2nora_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let goap_tile = if goap::is_goap_config(body) {
                goap::render_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            // `@actions` turns a paste into a decision surface: each item is a
            // button, and a click posts that choice back as a reply to this
            // paste. Nothing runs here — the button writes a paste, and the
            // next cycle reads it. A viewer with no session is sent to /login,
            // because an unattributed choice would be indistinguishable from a
            // choice someone else made.
            let actions_tile = render_actions_tile(&id, &base_path, &crate::modes::action_items(body));

            // A paste that says `@gallery` shows the gallery itself: the same
            // cards `/gallery` builds (both call `gallery::*_cards`), filtered
            // by whatever follows the marker. There is no button because there
            // is nothing to run — it is a view of this host's spool, and it is
            // rendered with the page.
            let gallery_tile = if plugins::gallery::is_gallery(body) {
                plugins::gallery::render_tile_html(&id, &base_path, body)
            } else {
                String::new()
            };

            // A paste that is a `kant-tile/1` document is a tile, not a note
            // about one: the card names the mount and its launch state, and the
            // document itself is the thing the queue launches.
            let queued = priority::item(&priority_spool(), &id);
            // The mount answering at its root is the same test the live slot
            // uses, so the card can report "live" exactly when something is
            // actually being served above it.
            // A paste naming a mount that runs code renders live only for a
            // viewer with a tile session, so the paste is not a way around it.
            let tile_session = crate::tile_host::session_allowed(&req).is_ok();
            // The live tile is fetched with the viewer's own credential, so a
            // tile that asks a service who is asking sees the person reading,
            // not an anonymous fetch by this host.
            let live_tile = crate::tile_mount::render_paste_live_tile(
                body,
                host.get(),
                tile_session,
                crate::tile_mount::caller_credentials(&req),
            )
            .await;
            let tile_mount_tile = crate::tile_mount::render_paste_tile(
                body,
                &base_path,
                queued.as_ref(),
                !live_tile.is_empty(),
            );

            // Code links are a build request. The tile shows them and the
            // review gate; the queue entry supplies the state so the page does
            // not have to fetch it after it renders.
            let links_tile = if !tile_mount_tile.is_empty() {
                String::new()
            } else {
                let links = plugins::links::links_for(body.as_bytes());
                if links.is_empty() {
                    String::new()
                } else {
                    plugins::links::render_tiles(&id, &base_path, &links, queued.as_ref())
                }
            };

            // The GitHub tile: parse + buttons, like the approval and pipelight
            // tiles. The scan runs when the paste is *viewed* (older pastes get
            // working buttons too); every button POSTs to the gh-actions API —
            // nothing here fetches, writes, or spawns.
            let github_tile = {
                let gh_refs = github_refs::parse_refs(body);
                if gh_refs.is_empty() {
                    String::new()
                } else {
                    github_refs::render_tile_html(&id, &base_path, &gh_refs)
                }
            };

            // The zone tile: fronts the chrooted action deployment with a
            // live status preview (health + record store, browser-polled).
            // Content-triggered like the other tiles; nothing fetches here.
            let ghzone_tile = if plugins::ghzone::is_ghzone(body) {
                plugins::ghzone::render_ghzone_tile_html(&base_path)
            } else {
                String::new()
            };

            // The SELinux tile: the host policy store's loaded modules and
            // enforcement state, polled browser-side through the zone API (a
            // root snapshot feeds the API — the store is root-only).
            // Content-triggered like the other tiles; nothing fetches here.
            let selinux_tile = if plugins::selinux::is_selinux(body) {
                plugins::selinux::render_selinux_tile_html(&base_path)
            } else {
                String::new()
            };

            // A paste about lean-ctx gets its card. Until 2026-11-23 the plugin
            // rendered this HTML and nothing inserted it, so the card was dead
            // code behind a live endpoint; the buttons read the gateway's MCP
            // server through /plugin/lean-ctx/, never a canned answer.
            let lean_ctx_tile = if plugins::lean_ctx::is_lean_ctx(body) {
                plugins::lean_ctx::render_lean_ctx_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            // The PR queue tile: the ranked PRs the triage API holds, with a
            // dispatch button per row. Content-triggered by its marker, because
            // a card on every paste would offer a write nobody asked for.
            let pr_queue_tile = if plugins::pr_queue::is_pr_queue(body) {
                plugins::pr_queue::render_pr_queue_tile_html(&base_path)
            } else {
                String::new()
            };

            // The zkperf tile: the recorded policy pipeline (record →
            // generate → lean → semodule → audit chain), polled through the
            // zone API with a verify action. Content-triggered; nothing
            // fetches here either.
            let zkperf_tile = if plugins::zkperf::is_zkperf(body) {
                plugins::zkperf::render_zkperf_tile_html(&base_path)
            } else {
                String::new()
            };

            // The repo-onboard tile: the ZOS plugin's status document rendered
            // from the paste (identity, ops, checks, live results, next steps).
            // Its run buttons post to the session-gated `repo-onboard` mount,
            // so it gets the prefix this page is served under.
            let repo_onboard_tile = if plugins::repo_onboard::is_repo_onboard(body) {
                plugins::repo_onboard::render_tile_html(body, &base_path)
            } else {
                String::new()
            };

            // The task-enricher tile: surfaces ZOS plugin verbs (document, enrich)
            // and the /api/document enricher endpoint via the new task_enricher
            // pastebin plugin. The paste carries a JSON marker
            // `"tile": "task-enricher"` with `plugin {name, version, binary}` and
            // `ops {document, enrich}` whose run buttons invoke the zos-plugin binary
            // or POST to /api/document through the tile mount.
            let task_enricher_tile = if plugins::task_enricher::is_task_enricher(body) {
                plugins::task_enricher::render_tile_html(body, &base_path)
            } else {
                String::new()
            };

            // The ops board: the report's own probes. A paste that asks for it
            // gets buttons that check the upload round trip, scan the spool for
            // the lossy-upload signature, read any CID as an archive, and name
            // the build behind the page. Content-triggered, and the only tile
            // that writes anything (the upload probe stores one test file).
            let ops_tile = if plugins::ops::is_ops(body) {
                let cid = crate::cid_collection::cids_in(body)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                plugins::ops::render_ops_tile_html(&id, &base_path, &cid)
            } else {
                String::new()
            };

            // The QR tiles: a forge you can steer and the log of what it did.
            let qr_tile = if plugins::qr::is_qr(body) {
                let mut html = String::new();
                if plugins::qr::is_forge(body) {
                    html.push_str(&plugins::qr::render_forge_html(&base_path));
                }
                if plugins::qr::is_telemetry(body) {
                    html.push_str(&plugins::qr::render_telemetry_html(&base_path));
                }
                html
            } else {
                String::new()
            };

            // The registry renderers that had a card but no slot on this page
            // (only [[tile-plugins]] reached them), plus the tiles added with
            // them — fast (tile-service), pipeline (one named pipeline) and
            // vendormod. Same rule as the slots above: the paste's own marker
            // is the trigger, the buttons call out, nothing runs here.
            let gui2proof_tile = if plugins::gui2proof::is_gui2proof_config(body) {
                plugins::gui2proof::render_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let git_tile = if plugins::git::is_git(body) {
                plugins::git::render_git_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let forgejo_tile = if plugins::forgejo::is_forgejo(body) {
                plugins::forgejo::render_forgejo_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let nora_tile = if plugins::nora::is_nora(body) {
                plugins::nora::render_nora_tile_html(
                    &id,
                    &base_path,
                    &plugins::nora::paste_crate_name(body).unwrap_or_default(),
                )
            } else {
                String::new()
            };

            let pipelite_tile = if plugins::pipelite::is_pipelite(body) {
                plugins::pipelite::render_pipelite_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let pipeline_tile = if plugins::pipeline::is_pipeline(body) {
                plugins::pipeline::render_pipeline_tile_html(
                    &id,
                    &base_path,
                    &plugins::pipeline::pipeline_names_of(body),
                )
            } else {
                String::new()
            };

            let shmem_tile = if plugins::shmem::is_shmem(body) {
                plugins::shmem::render_shmem_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let sops_tile = if plugins::sops::is_sops(body) {
                plugins::sops::render_sops_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let tantivy_tile = if plugins::tantivy::is_tantivy(body) {
                plugins::tantivy::render_tantivy_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let fs_dedup_tile = if plugins::fs_dedup::is_fs_dedup(body) {
                plugins::fs_dedup::render_tile_html(body, &base_path, &id)
            } else {
                String::new()
            };

            let ipfs_card_tile = if plugins::ipfs::is_ipfs(body) {
                plugins::ipfs::render_ipfs_tile_html(&id, &base_path, body)
            } else {
                String::new()
            };

            let p2p_tile = if plugins::p2p::is_p2p(body) {
                plugins::p2p::render_p2p_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let screenshot_tile = if plugins::screenshot::is_screenshot(body) {
                plugins::screenshot::render_screenshot_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let fast_tile = if plugins::fast::is_fast(body) {
                plugins::fast::render_fast_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let vendormod_tile = if plugins::vendormod::is_vendormod(body) {
                plugins::vendormod::render_vendormod_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            let deck_tile = if plugins::deck::is_deck(body) {
                plugins::deck::render_deck_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            // A paste carrying [[tile-plugins]] asks every registered plugin for
            // its own card: each one is run with this paste and its `detect`, and
            // whatever tile_html comes back is shown. The registry renderers
            // (task, planner, lean-worker, …) still have no slot of their own
            // and are reached only here; git/forgejo/sops/shmem/tantivy/
            // pipelite/fs-dedup/ipfs/p2p/screenshot/fast/pipeline/vendormod/deck
            // gained dedicated slots above and are skipped when drawn. A plugin whose card
            // this page has already drawn in its own slot is skipped, so a
            // showcase shows each card once. Gated on the marker because it runs
            // the whole registry for one view (measured: 27 asked, 511 ms).
            let plugin_index_tile = if body.contains("[[tile-plugins]]") {
                let started = std::time::Instant::now();
                let own: [(&str, bool); 34] = [
                    ("composition", !composition_tile.is_empty()),
                    ("lean-ctx", !lean_ctx_tile.is_empty()),
                    ("selinux", !selinux_tile.is_empty()),
                    ("zkperf", !zkperf_tile.is_empty()),
                    ("repo-onboard", !repo_onboard_tile.is_empty()),
                    ("task-enricher", !task_enricher_tile.is_empty()),
                    ("ghzone", !ghzone_tile.is_empty()),
                    ("goap", !goap_tile.is_empty()),
                    ("gallery", !gallery_tile.is_empty()),
                    ("pipelight", !pipelight_tile.is_empty()),
                    ("approval", !approval_tile.is_empty()),
                    ("restore", !restore_tile.is_empty()),
                    ("links", !links_tile.is_empty()),
                    ("github", !github_tile.is_empty()),
                    ("pr-queue", !pr_queue_tile.is_empty()),
                    ("ops", !ops_tile.is_empty()),
                    ("qr", !qr_tile.is_empty()),
                    ("git2nora", !git2nora_tile.is_empty()),
                    ("gui2proof", !gui2proof_tile.is_empty()),
                    ("git", !git_tile.is_empty()),
                    ("forgejo", !forgejo_tile.is_empty()),
                    ("nora", !nora_tile.is_empty()),
                    ("pipelite", !pipelite_tile.is_empty()),
                    ("pipeline", !pipeline_tile.is_empty()),
                    ("shmem", !shmem_tile.is_empty()),
                    ("sops", !sops_tile.is_empty()),
                    ("tantivy", !tantivy_tile.is_empty()),
                    ("fs-dedup", !fs_dedup_tile.is_empty()),
                    ("ipfs", !ipfs_card_tile.is_empty()),
                    ("p2p", !p2p_tile.is_empty()),
                    ("screenshot", !screenshot_tile.is_empty()),
                    ("fast", !fast_tile.is_empty()),
                    ("vendormod", !vendormod_tile.is_empty()),
                    ("deck", !deck_tile.is_empty()),
                ];
                let skipped: Vec<&str> = own
                    .iter()
                    .filter(|(_, drawn)| *drawn)
                    .map(|(name, _)| *name)
                    .collect();
                let reg = match registry.lock() {
                    Ok(reg) => reg,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let mut names: Vec<String> =
                    reg.list().iter().map(|(n, _, _)| n.to_string()).collect();
                names.sort();
                let total = names.len();
                let mut executed = 0usize;
                let mut returned = 0usize;
                let mut cards = String::new();
                let mut quiet: Vec<String> = Vec::new();
                for name in &names {
                    if skipped.contains(&name.as_str()) {
                        continue;
                    }
                    executed += 1;
                    let mut extra = std::collections::HashMap::new();
                    extra.insert("action".to_string(), "detect".to_string());
                    extra.insert("base_path".to_string(), base_path.clone());
                    let input = plugin::PluginInput {
                        id: id.clone(),
                        content: body.as_bytes().to_vec(),
                        mime: "text/plain".into(),
                        url: format!("{}/paste/{}", base_url, id),
                        extra,
                    };
                    match reg.execute(name, &input) {
                        Ok(result) => match result.get("tile_html") {
                            Some(html) if !html.trim().is_empty() => {
                                returned += 1;
                                cards.push_str(html);
                            }
                            _ => quiet.push(name.clone()),
                        },
                        Err(_) => quiet.push(name.clone()),
                    }
                }
                let ms = started.elapsed().as_millis();
                let quiet_line = if quiet.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<div style=\"color:#666;font-size:11px;margin-top:8px\">no card from: {}</div>",
                        quiet.join(", ")
                    )
                };
                let skipped_line = if skipped.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<div style=\"color:#666;font-size:11px\">already drawn in their own slot: {}</div>",
                        skipped.join(", ")
                    )
                };
                format!(
                    r#"<div class="plugin-index-tile" style="background:#101820;border:1px solid #4cc9f0;border-radius:8px;padding:12px;margin:15px 0;font-family:monospace">
<h3 style="color:#4cc9f0;margin:0 0 4px 0">🗂 tile plugins · {returned} of {executed} run returned a card</h3>
<div style="color:#888;font-size:11px">{total} registered; each was handed this paste and its detect, {ms} ms in all. The cards below are the plugins' own.</div>
{skipped_line}
{quiet_line}
</div>{cards}"#,
                    returned = returned,
                    executed = executed,
                    total = total,
                    ms = ms,
                    skipped_line = skipped_line,
                    quiet_line = quiet_line,
                    cards = cards,
                )
            } else {
                String::new()
            };

            // A paste carrying [[zos-plugins]] gets the cdylib mounts — the
            // provider kind that is a plugin (and can carry an `op`, the
            // zos_plugin_invoke ABI) rather than a proxy. Read from the live
            // mount table the page already holds; nothing is fetched.
            let zos_tile = if body.contains("[[zos-plugins]]") {
                crate::tile_mount::render_zos_card(&host.get())
            } else {
                String::new()
            };


            struct Page {
                bp: String,
                id: String,
                title: String,
                byline_html: String,
                prev_link: String,
                next_link: String,
                ipfs_cmd: String,
                file_cmd: String,
                curl_cmd: String,
                reply_cmd: String,
                body: String,
                composition_tile: String,
                pipelight_tile: String,
                approval_tile: String,
                restore_tile: String,
                git2nora_tile: String,
                goap_tile: String,
                gallery_tile: String,
                actions_tile: String,
                links_tile: String,
                tile_mount_tile: String,
                live_tile: String,
                github_tile: String,
                ghzone_tile: String,
                selinux_tile: String,
                zkperf_tile: String,
                repo_onboard_tile: String,
                task_enricher_tile: String,
                lean_ctx_tile: String,
                pr_queue_tile: String,
                ops_tile: String,
                qr_tile: String,
                gui2proof_tile: String,
                git_tile: String,
                forgejo_tile: String,
                nora_tile: String,
                pipelite_tile: String,
                pipeline_tile: String,
                shmem_tile: String,
                sops_tile: String,
                tantivy_tile: String,
                fs_dedup_tile: String,
                ipfs_card_tile: String,
                p2p_tile: String,
                screenshot_tile: String,
                fast_tile: String,
                vendormod_tile: String,
                deck_tile: String,
                mode_switcher: String,
                mode_view: String,
                plugin_index_tile: String,
                zos_tile: String,
                related_html: String,
                cid_refs_html: String,
                ipfs_cid: String,
                ipfs_link: String,
                share_menu: String,
                share_script: String,
            }

            let page = Page {
                bp: base_path,
                id: id.to_string(),
                title: title.to_string(),
                byline_html: byline_html.clone(),
                prev_link: prev_link.clone(),
                next_link: next_link.clone(),
                ipfs_cmd: ipfs_cmd.to_string(),
                file_cmd: file_cmd.to_string(),
                curl_cmd: curl_cmd.to_string(),
                reply_cmd: reply_cmd.to_string(),
                // The marker is an instruction to this page, not a line of the
                // report: the board is drawn above, and a reader copying the
                // text should not get the incantation that summoned it.
                body: body_visible.clone(),
                composition_tile: composition_tile.to_string(),
                pipelight_tile: pipelight_tile.to_string(),
                approval_tile: approval_tile.to_string(),
                restore_tile: restore_tile.to_string(),
                git2nora_tile: git2nora_tile.to_string(),
                goap_tile: goap_tile.to_string(),
                gallery_tile: gallery_tile.to_string(),
                actions_tile: actions_tile.to_string(),
                links_tile: links_tile.to_string(),
                tile_mount_tile: tile_mount_tile.to_string(),
                live_tile: live_tile.to_string(),
                github_tile: github_tile.to_string(),
                ghzone_tile: ghzone_tile.to_string(),
                selinux_tile: selinux_tile.to_string(),
                zkperf_tile: zkperf_tile.to_string(),
                repo_onboard_tile: repo_onboard_tile.to_string(),
                task_enricher_tile: task_enricher_tile.to_string(),
                lean_ctx_tile: lean_ctx_tile.to_string(),
                pr_queue_tile: pr_queue_tile.to_string(),
                ops_tile: ops_tile.to_string(),
                qr_tile: qr_tile.to_string(),
                gui2proof_tile: gui2proof_tile.to_string(),
                git_tile: git_tile.to_string(),
                forgejo_tile: forgejo_tile.to_string(),
                nora_tile: nora_tile.to_string(),
                pipelite_tile: pipelite_tile.to_string(),
                pipeline_tile: pipeline_tile.to_string(),
                shmem_tile: shmem_tile.to_string(),
                sops_tile: sops_tile.to_string(),
                tantivy_tile: tantivy_tile.to_string(),
                fs_dedup_tile: fs_dedup_tile.to_string(),
                ipfs_card_tile: ipfs_card_tile.to_string(),
                p2p_tile: p2p_tile.to_string(),
                screenshot_tile: screenshot_tile.to_string(),
                fast_tile: fast_tile.to_string(),
                vendormod_tile: vendormod_tile.to_string(),
                deck_tile: deck_tile.to_string(),
                mode_switcher: mode_switcher.clone(),
                mode_view: mode_view.clone(),
                plugin_index_tile: plugin_index_tile.to_string(),
                zos_tile: zos_tile.to_string(),
                related_html: related_html.to_string(),
                cid_refs_html: cid_refs_html.clone(),
                ipfs_cid: ipfs_cid.map(|s| s.to_string()).unwrap_or_default(),
                ipfs_link: ipfs_cid
                    .map(|cid| {
                        format!(
                            r#"<a class="reply-btn" href="/ipfs/{cid}" target="_blank" style="background:#0088ff;color:#fff">🌐 IPFS: {short}</a>"#,
                            cid = html_escape(cid),
                            short = html_escape(&cid.chars().take(16).collect::<String>())
                        )
                    })
                    .unwrap_or_default(),
                share_menu: crate::share::render_share_menu(),
                share_script: crate::share::render_share_script().to_string(),
            };

            let html = format!(
                r##"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="UTF-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>
<script src="https://cdn.jsdelivr.net/npm/qrcode-generator@1.4.4/qrcode.min.js"></script>
<style>
body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
.nav{{background:#111;padding:10px;margin:10px 0;border:1px solid #0f0}}
pre{{background:#111;padding:20px;border:1px solid #0f0;overflow:auto;max-height:600px;word-wrap:break-word;white-space:pre-wrap}}
.reply-btn{{background:#0f0;color:#000;border:none;padding:5px 10px;cursor:pointer;margin:5px;display:inline-block}}
.share-wrap{{position:relative;display:inline-block;margin:5px}}
.share-menu{{position:absolute;left:0;top:100%;z-index:1000;background:#111;border:1px solid #0f0;padding:8px;min-width:230px;display:none}}
.share-menu.open{{display:block}}
.share-menu button{{display:block;width:100%;text-align:left;background:#0a0a0a;color:#0f0;border:1px solid #0f0;padding:6px 8px;margin:4px 0;cursor:pointer}}
.share-menu button:hover{{background:#0f0;color:#000}}
.cmd{{background:#111;padding:10px;margin:5px 0;border-left:3px solid #ff0;cursor:pointer;font-size:12px}}
.cmd:hover{{background:#222}}
.qr-modal{{position:fixed;top:50%;left:50%;transform:translate(-50%,-50%);background:#fff;padding:20px;border:3px solid #0f0;z-index:1000;display:none}}
.qr-modal h3{{color:#000}}
.preview-modal{{position:fixed;top:0;left:0;width:100%;height:100%;background:#fff;z-index:2000;overflow:auto;display:none}}
.preview-modal iframe{{width:100%;height:100%;border:none}}
.pipelight-tile{{background:#1a1a2e;border:1px solid #0f0;border-radius:8px;padding:15px;margin:15px 0}}
.pipelight-btn{{padding:8px 16px;border-radius:4px;border:none;cursor:pointer;font-size:14px}}
:focus-visible{{outline:2px solid #0ff;outline-offset:2px}}
.sr-only{{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0,0,0,0);white-space:nowrap;border:0}}
</style>
</head><body>
<a class="sr-only" href="#content">Skip to content</a>
<nav class="nav" aria-label="Site navigation"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/rooms">🚪 Rooms</a> <a href="{bp}/ipfs">🧩 IPFS Index</a> <a href="{bp}/cids">🔗 CID refs</a> <a href="{bp}/priority">🚦 Priority</a> <a href="{bp}/tasks">🗂 Tasks</a> <a href="{bp}/tiles">🧩 Tiles</a> <a href="{bp}/threads">🧵 Threads</a> <a href="{bp}/thread/{id}">Thread</a> <a href="{bp}/raw/{id}">📄 Raw</a> | {prev_link} {next_link}</nav>
<h1>{title}</h1>
<h2 class="sr-only">Content for paste: {title}</h2>
<main id="content-area">
{byline_html}
<a class="reply-btn" href="{bp}/?reply_to={id}">Reply</a>
<button type="button" class="reply-btn" onclick="navigator.clipboard.writeText(document.querySelector('pre').textContent);this.textContent='Copied'">Copy</button>
{share_menu}
<button type="button" class="reply-btn" onclick="showQR()" aria-haspopup="dialog">QR Code</button>
<button type="button" class="reply-btn" onclick="shareRDFa()">RDFa URL</button>
<button type="button" class="reply-btn" onclick="showPreview()">Preview</button>
{ipfs_link}
<a class="reply-btn" href="{bp}/paste/{id}/split">Split</a>
<div id="roomShareRow" style="margin:8px 0">
  <select id="roomShareTarget" aria-label="Room to share this post in"><option value="__new__">+ new room from this post</option></select>
  <button type="button" class="reply-btn" id="btnRoomShare" onclick="shareToRoom()">📦 Share on IPFS in a room</button>
  <span id="roomShareStatus" class="meta" style="margin-left:6px"></span>
</div>
<div id="micrositeRow" style="margin:8px 0">
  <input id="micrositeSlug" type="text" maxlength="64" placeholder="microsite slug (optional)" aria-label="Microsite slug" style="background:#111;color:#0f0;border:1px solid #0f0;padding:6px;font-family:monospace">
  <button type="button" class="reply-btn" id="btnMicrosite" onclick="publishMicrosite()">🌐 Publish public microsite</button>
  <span id="micrositeStatus" class="meta" style="margin-left:6px"></span>
</div>

<h3>Access Commands:</h3>
<button type="button" class="cmd" style="display:block;width:100%;text-align:left" onclick="navigator.clipboard.writeText({ipfs_cmd_attr});this.style.borderColor='#0f0'">$ {ipfs_cmd}</button>
<button type="button" class="cmd" style="display:block;width:100%;text-align:left" onclick="navigator.clipboard.writeText({file_cmd_attr});this.style.borderColor='#0f0'">$ {file_cmd}</button>
<button type="button" class="cmd" style="display:block;width:100%;text-align:left" onclick="navigator.clipboard.writeText({curl_cmd_attr});this.style.borderColor='#0f0'">$ {curl_cmd}</button>
<button type="button" class="cmd" style="display:block;width:100%;text-align:left" onclick="navigator.clipboard.writeText({reply_cmd_attr});this.style.borderColor='#0f0'">$ {reply_cmd}</button>

{plugin_index_tile}
{zos_tile}
{lean_ctx_tile}
{actions_tile}

<h2 id="content-heading">Content</h2>
{mode_switcher}
{mode_view}
<pre id="content" tabindex="0" aria-label="Paste content. Press Enter to copy." onkeydown="if(event.key==='Enter'){{this.click()}}" onclick="navigator.clipboard.writeText(this.textContent);this.style.borderColor='#0ff';setTimeout(()=>this.style.borderColor='#0f0',1500)" style="cursor:pointer">{body}</pre>
{cid_refs_html}
{composition_tile}
{approval_tile}
{plan_tile}
{restore_tile}
{tile_mount_tile}
{live_tile}
{links_tile}
{pipelight_tile}
{git2nora_tile}
{goap_tile}
{gallery_tile}
{github_tile}
{pr_queue_tile}
{ops_tile}
{qr_tile}
{ghzone_tile}
{selinux_tile}
{zkperf_tile}
{repo_onboard_tile}
{task_enricher_tile}
{gui2proof_tile}
{git_tile}
{forgejo_tile}
{nora_tile}
{pipelite_tile}
{pipeline_tile}
{shmem_tile}
{sops_tile}
{tantivy_tile}
{fs_dedup_tile}
{ipfs_card_tile}
{p2p_tile}
{screenshot_tile}
{fast_tile}
{vendormod_tile}
{deck_tile}
{related_html}
<aside id="sidebar" class="sidebar" aria-label="Similar posts sidebar">
  <h3>🔍 Similar Posts</h3>
  <div id="similarResults" class="sidebar-results" aria-live="polite"></div>
  <div class="sidebar-actions">
    <button type="button" class="reply-btn" onclick="bundleSelected()" style="width:100%">📦 Bundle Selected</button>
    <button type="button" class="reply-btn" onclick="toggleSidebar()" style="width:100%;margin-top:5px;background:#333;color:#0f0" aria-label="Close similar posts sidebar">✕ Close</button>
  </div>
</aside>
<div id="qrModal" class="qr-modal" role="dialog" aria-modal="true" aria-labelledby="qrTitle">
  <h3 id="qrTitle">{title}</h3>
  <canvas id="qrcode"></canvas><br>
  <button type="button" onclick="document.getElementById('qrModal').style.display='none'" aria-label="Close QR code dialog">Close</button>
</div>
<script>
const ipfsCid = {ipfs_cid_js};
const pasteUrl = window.location.href;
const currentPasteId = {id_js};
const title = {title_js};
console.log('[pastebin][debug] page id=' + currentPasteId + ' title=' + title + ' base_path=' + {bp_js});
console.log('[pastebin][debug] pre present=', !!document.querySelector('pre'));
console.log('[pastebin][debug] pre count=', document.querySelectorAll('pre').length);
if (!document.querySelector('pre')) console.error('[pastebin][lint] missing <pre> content container');
if (!document.title) console.warn('[pastebin][lint] missing <title>');
if (!document.querySelector('meta[charset]')) console.warn('[pastebin][lint] missing charset meta');

{share_script}
function fillRoomOptions(rooms) {{
  const sel = document.getElementById('roomShareTarget');
  if (!sel) return;
  const prev = sel.value;
  sel.innerHTML = '';
  for (const r of rooms || []) {{
    const o = document.createElement('option');
    o.value = r.room;
    o.textContent = (r.name || r.room.slice(0, 12)) + (r.tags && r.tags.length ? ' #' + r.tags.join(' #') : '');
    sel.appendChild(o);
  }}
  const fresh = document.createElement('option');
  fresh.value = '__new__';
  fresh.textContent = '+ new room from this post';
  sel.appendChild(fresh);
  if (prev && Array.from(sel.options).some(o => o.value === prev)) sel.value = prev;
  else if (sel.options.length > 1) sel.value = sel.options[0].value;
}}
fetch({bp_js} + '/api/rooms').then(r => r.json()).then(d => fillRoomOptions(d.rooms)).catch(() => {{}});
async function shareToRoom() {{
  const sel = document.getElementById('roomShareTarget');
  const status = document.getElementById('roomShareStatus');
  const btn = document.getElementById('btnRoomShare');
  const target = (sel && sel.value) || '__new__';
  if (btn) btn.disabled = true;
  status.textContent = 'scanning PII and secrets, sealing, pinning on IPFS…';
  try {{
    const res = await fetch({bp_js} + '/api/rooms/' + encodeURIComponent(target) + '/publish', {{
      method: 'POST', headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify({{ paste_id: currentPasteId }})
    }});
    const d = await res.json().catch(() => ({{}}));
    if (!res.ok || !d.ok) {{ status.textContent = 'Error: ' + (d.error || res.status); return; }}
    let msg = 'shared as ' + d.id + ' · IPFS ' + (d.cipher_cid || '');
    if (d.redacted) msg += ' · secrets masked';
    if (d.room_created) msg += ' · new room ' + (d.room_created.name || d.room_created.room.slice(0, 12)) + ' · invite: ' + d.room_created.link;
    status.textContent = msg;
  }} catch (e) {{
    status.textContent = 'Error: ' + e;
  }} finally {{
    if (btn) btn.disabled = false;
  }}
}}
async function publishMicrosite() {{
  const status = document.getElementById('micrositeStatus');
  const btn = document.getElementById('btnMicrosite');
  const slugInput = document.getElementById('micrositeSlug');
  const body = {{ paste_id: currentPasteId }};
  const slug = slugInput ? slugInput.value.trim() : '';
  if (slug) body.slug = slug;
  if (btn) btn.disabled = true;
  status.textContent = 'sealing to IPFS and building public microsite…';
  try {{
    const res = await fetch({bp_js} + '/api/microsite/publish', {{
      method: 'POST', headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify(body)
    }});
    const d = await res.json().catch(() => ({{}}));
    if (!res.ok || !d.ok) {{ status.textContent = 'Error: ' + (d.error || res.status); return; }}
    const link = d.microsite_url || ('/microsite/' + d.slug + '/');
    status.textContent = (d.existing ? 'existing microsite: ' : 'published microsite: ');
    const a = document.createElement('a');
    a.href = link; a.target = '_blank'; a.rel = 'noopener'; a.textContent = link;
    status.appendChild(a);
    if (d.room) status.append(' · room ' + d.room.slice(0, 12) + '…');
    if (d.invite_link) status.append(' · invite link is on the microsite');
  }} catch (e) {{
    status.textContent = 'Error: ' + e;
  }} finally {{
    if (btn) btn.disabled = false;
  }}
}}
function showQR() {{
  const modal = document.getElementById('qrModal');
  modal.style.display = 'block';
  const qr = qrcode(0, 'M');
  qr.addData(pasteUrl);
  qr.make();
  const canvas = document.getElementById('qrcode');
  const ctx = canvas.getContext('2d');
  const cells = qr.getModuleCount();
  const cellSize = 256 / cells;
  canvas.width = 256;
  canvas.height = 256;
  ctx.fillStyle = '#fff';
  ctx.fillRect(0, 0, 256, 256);
  ctx.fillStyle = '#000';
  for (let row = 0; row < cells; row++) {{
    for (let col = 0; col < cells; col++) {{
      if (qr.isDark(row, col)) {{
        ctx.fillRect(col * cellSize, row * cellSize, cellSize, cellSize);
      }}
    }}
  }}
}}

function shareRDFa() {{
  const rdfaUrl = pasteUrl + '#typeof=schema:CreativeWork&property=schema:name=' + encodeURIComponent(title) + (ipfsCid ? '&property=schema:identifier=' + encodeURIComponent(ipfsCid) : '');
  navigator.clipboard.writeText(rdfaUrl);
  alert('✅ RDFa URL copied:\\n\\n' + rdfaUrl);
}}

// Build the document handed to the preview iframe. A paste that is itself an
// HTML document is previewed as one; anything else goes inside a <pre> with its
// markup escaped, so text like "<b>" stays text.
function buildPreviewDocument(text) {{
  const looksLikeHtml = /^\s*(<!doctype\s+html|<html[\s>])/i.test(text);
  if (looksLikeHtml) return text;
  const escaped = text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  return '<!doctype html><meta charset="utf-8"><body style="margin:0;background:#fff">' +
    '<pre style="white-space:pre-wrap;word-wrap:break-word;font-family:monospace;padding:20px;line-height:1.6">' +
    escaped + '</pre></body>';
}}

function showPreview() {{
  const pre = document.getElementById('content') || document.querySelector('pre');
  const modal = document.createElement('div');
  modal.className = 'preview-modal';
  modal.setAttribute('role', 'dialog');
  modal.setAttribute('aria-modal', 'true');
  modal.setAttribute('aria-label', 'Paste preview');
  modal.style.display = 'block';

  const close = document.createElement('button');
  close.type = 'button';
  close.textContent = '✕ Close';
  close.setAttribute('aria-label', 'Close preview');
  close.style.cssText = 'position:fixed;top:10px;right:10px;z-index:3000;padding:10px 20px;background:#f00;color:#fff;border:none;cursor:pointer';
  close.onclick = function () {{ modal.remove(); }};

  const frame = document.createElement('iframe');
  // sandbox="" is the whole guard: no scripts, no same-origin access and no
  // top-level navigation, so a pasted <script> cannot reach this page's
  // storage or its fetch API. Never add allow-scripts/allow-same-origin.
  frame.setAttribute('sandbox', '');
  frame.setAttribute('title', 'Paste preview');
  frame.srcdoc = buildPreviewDocument(pre ? pre.textContent : '');

  modal.appendChild(close);
  modal.appendChild(frame);
  document.body.appendChild(modal);
  document.addEventListener('keydown', function onKey(e) {{
    if (e.key === 'Escape') {{ modal.remove(); document.removeEventListener('keydown', onKey); }}
  }});
}}

function toggleSidebar() {{
  const s = document.getElementById('sidebar');
  if (s.classList.contains('open')) {{
    s.classList.remove('open');
    return;
  }}
  s.classList.add('open');
  fetch('{bp}/api/similar/' + currentPasteId)
    .then(r => r.json())
    .then(d => {{
      const div = document.getElementById('similarResults');
      div.innerHTML = '';
      if (!d.results || d.results.length === 0) {{
        div.innerHTML = '<div style="color:#666;padding:10px">No similar posts found.</div>';
        return;
      }}
      d.results.forEach((r, i) => {{
        const item = document.createElement('div');
        item.className = 'sidebar-item';
        item.innerHTML = '<input type="checkbox" id="sim-' + i + '" value="' + r.id + '">' +
          '<label for="sim-' + i + '"><a href="' + r.url + '" onclick="event.stopPropagation()" style="color:#0ff;font-size:13px">' +
          r.title.slice(0, 40) + '</a><br><span class="ts">' + r.timestamp + '</span></label>';
        div.appendChild(item);
      }});
    }})
    .catch(e => {{
      document.getElementById('similarResults').innerHTML = '<div style="color:#f00">Error: ' + e + '</div>';
    }});
}}

function bundleSelected() {{
  const checks = document.querySelectorAll('#similarResults input:checked');
  if (checks.length === 0) {{ alert('Select at least one post.'); return; }}
  const pastes = [currentPasteId];
  checks.forEach(c => pastes.push(c.value));
  fetch('{bp}/api/bundle', {{
    method: 'POST',
    headers: {{'Content-Type': 'application/json'}},
    body: JSON.stringify({{pastes: pastes}})
  }})
    .then(r => r.json())
    .then(d => {{
      window.open(d.url, '_blank');
      toggleSidebar();
    }})
    .catch(e => alert('Bundle error: ' + e));
}}
</script>
<script src="{bp}/static/a11y.js"></script>
<div style="margin-top:20px;padding-top:10px;border-top:1px solid #333;font-size:11px;color:#666">
  kant-pastebin v0.2.0 | built {build_time} | git {git_commit:<7} | <a href="{bp}/api/version" style="color:#0ff">API version</a>
</div>
</body></html>"##,
                // Every value below is spool text: titles, bodies and CIDs are
                // attacker-controlled, so they are escaped for the context they
                // land in (HTML text/attribute vs a JS literal).
                title = html_escape(&page.title),
                title_js = view::js_string(&page.title),
                bp = html_escape(&page.bp),
                bp_js = view::js_string(&page.bp),
                id = html_escape(&page.id),
                id_js = view::js_string(&page.id),
                prev_link = page.prev_link,
                next_link = page.next_link,
                ipfs_cmd = html_escape(&page.ipfs_cmd),
                ipfs_cmd_attr = js_attr(&page.ipfs_cmd),
                file_cmd = html_escape(&page.file_cmd),
                file_cmd_attr = js_attr(&page.file_cmd),
                curl_cmd = html_escape(&page.curl_cmd),
                curl_cmd_attr = js_attr(&page.curl_cmd),
                reply_cmd = html_escape(&page.reply_cmd),
                reply_cmd_attr = js_attr(&page.reply_cmd),
                body = html_escape(&page.body),
                composition_tile = page.composition_tile,
                pipelight_tile = page.pipelight_tile,
                approval_tile = page.approval_tile,
                links_tile = page.links_tile,
                tile_mount_tile = page.tile_mount_tile,
                live_tile = page.live_tile,
                git2nora_tile = page.git2nora_tile,
                goap_tile = page.goap_tile,
                github_tile = page.github_tile,
                ghzone_tile = page.ghzone_tile,
                selinux_tile = page.selinux_tile,
                zkperf_tile = page.zkperf_tile,
                repo_onboard_tile = page.repo_onboard_tile,
                task_enricher_tile = page.task_enricher_tile,
                lean_ctx_tile = page.lean_ctx_tile,
                pr_queue_tile = page.pr_queue_tile,
                ops_tile = page.ops_tile,
                qr_tile = page.qr_tile,
                gui2proof_tile = page.gui2proof_tile,
                git_tile = page.git_tile,
                forgejo_tile = page.forgejo_tile,
                nora_tile = page.nora_tile,
                pipelite_tile = page.pipelite_tile,
                pipeline_tile = page.pipeline_tile,
                shmem_tile = page.shmem_tile,
                sops_tile = page.sops_tile,
                tantivy_tile = page.tantivy_tile,
                fs_dedup_tile = page.fs_dedup_tile,
                ipfs_card_tile = page.ipfs_card_tile,
                p2p_tile = page.p2p_tile,
                screenshot_tile = page.screenshot_tile,
                fast_tile = page.fast_tile,
                vendormod_tile = page.vendormod_tile,
                deck_tile = page.deck_tile,
                plugin_index_tile = page.plugin_index_tile,
                zos_tile = page.zos_tile,
                related_html = page.related_html,
                ipfs_cid_js = view::js_string(&page.ipfs_cid),
                ipfs_link = page.ipfs_link,
                share_menu = page.share_menu,
                share_script = page.share_script,
                build_time = option_env!("BUILD_TIME").unwrap_or("unknown"),
                git_commit = option_env!("GIT_COMMIT").unwrap_or("unknown")
            );

            let lint_issues = lint_html(&html);
            debug!(
                "paste={} title={} html_bytes={} lint={:?}",
                id, title, html.len(), lint_issues
            );

            // A logged-in pastebin account is already the human identity gate.
            // Bridge it to the executable-tile session so an authenticated
            // viewer does not have to paste the deployment token a second
            // time. The tile session remains HMAC-bound to
            // KANT_TILE_PUBLISH_TOKEN and is still required by the mount.
            let mut response = HttpResponse::Ok();
            if viewer.is_some() && !crate::tile_host::exec_token().is_empty() {
                let (cookie, _) = crate::tile_host::login_cookie();
                response.insert_header(("set-cookie", cookie));
            }
            Ok(response
                .content_type("text/html; charset=utf-8")
                .body(html))
        }
        None if meta_content.is_some() => {
            // File upload - parse meta and show image/file view
            let meta = meta_content.unwrap();
            let mut headers = std::collections::HashMap::new();
            for line in meta.lines() {
                if let Some((key, value)) = line.split_once(':') {
                    headers.insert(key.trim().to_string(), value.trim().to_string());
                }
            }
            let title = headers.get("Title").cloned().unwrap_or_else(|| id.clone());
            let mime = headers
                .get("Mime")
                .cloned()
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let ipfs_cid = headers.get("IPFS").cloned().unwrap_or_default();
            let cid = headers.get("CID").cloned().unwrap_or_default();
            let size = headers.get("Size").cloned().unwrap_or_default();

            let is_svg = mime == "image/svg+xml" || id.ends_with(".svg");
            let content_html = if is_svg {
                let render_info = find_render_info(&uucp_dir, &id);
                match render_info {
                    Some((ref render_ext, ref render_name)) => {
                        let render_url = format!("{}/render/{}", base_path, html_escape(render_name));
                        let render_label = match render_ext.as_str() {
                            "png" => "PNG",
                            "gif" => "GIF",
                            _ => "Render",
                        };
                        format!(r##"<div style="display:flex;gap:10px;align-items:start">
<div style="flex:1;text-align:center"><div style="font-size:12px;color:#0ff;margin-bottom:5px">SVG Source</div><object data="{}/file/{}" type="image/svg+xml" style="max-width:100%;border:1px solid #0f0;background:#fff"><a href="{}/file/{}">{}</a></object></div>
<div style="flex:1;text-align:center"><div style="font-size:12px;color:#0ff;margin-bottom:5px">{}</div><a href="{}"><img src="{}" style="max-width:100%;border:1px solid #0f0" alt=""></a></div>
</div><p style="margin-top:10px"><a href="{}/svg2anim/{}" style="color:#0f0" onclick="return confirm('Regenerate render?')">🔄 Re-render</a></p>"##,
                            base_path, id, base_path, id, html_escape(&title),
                            render_label, render_url, render_url, base_path, id)
                    }
                    None => {
                        format!(r##"<object data="{}/file/{}" type="image/svg+xml" style="max-width:100%;border:1px solid #0f0;background:#fff">
  <a href="{}/file/{}">{}</a>
</object>
<p style="margin-top:10px"><button onclick="fetch('{}/svg2anim/{}',{{method:'GET'}}).then(r=>r.json()).then(d=>{{window.location='{}/paste/'+d.id}})" style="background:#0f0;color:#000;border:none;padding:8px 16px;cursor:pointer;font-weight:bold">🎬 Render Animated GIF</button></p>"##,
                            base_path, id, base_path, id, html_escape(&title), base_path, id, base_path)
                    }
                }
            } else if mime.starts_with("image/") {
                format!(
                    r#"<img src="{}/file/{}" style="max-width:100%;border:1px solid #0f0" alt="{}">"#,
                    base_path,
                    html_escape(&id),
                    html_escape(&title)
                )
            } else {
                format!(
                    r#"<p>📎 <a href="{}/file/{}">{}</a> ({}, {} bytes)</p>"#,
                    base_path,
                    html_escape(&id),
                    html_escape(&title),
                    html_escape(&mime),
                    html_escape(&size)
                )
            };

            let html = format!(
                r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{}</title>
<style>body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}a{{color:#0ff}}</style>
</head><body>
<div><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/file/{}">📄 Raw</a></div>
<h1>{}</h1>
<p>CID: {} | IPFS: {}</p>
{}
<div style="margin-top:20px;padding-top:10px;border-top:1px solid #333;font-size:11px;color:#666">
  kant-pastebin v0.2.0 | git: <a href="https://github.com/erdfa/kant-pastebin/commit/{}">{}</a> | built {} | <a href="{}/api/version">API version</a>
</div>
</body></html>"#,
                html_escape(&title),
                base_path,
                base_path,
                base_path,
                html_escape(&id),
                html_escape(&title),
                html_escape(&cid),
                html_escape(&ipfs_cid),
                content_html,
                git_commit, git_commit, build_time, base_path
            );

            Ok(HttpResponse::Ok()
                .content_type("text/html; charset=utf-8")
                .body(html))
        }
        None => {
            // Last resort: find any file in spool matching this id
            let file = fs::read_dir(&uucp_dir).ok().and_then(|entries| {
                let entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
                let matches: Vec<_> = entries.iter().filter(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
                    !name.ends_with(".cid") && !name.ends_with(".meta") && !name.ends_with(".jsonl") && !name.ends_with(".txt")
                }).collect();
                // Pass 1: Prefer .gif files matching by suffix (rendered animation)
                let gif = matches.iter().find(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
                    name.ends_with(".gif") && stem.ends_with(&format!("_{}", id))
                });
                gif.or_else(|| {
                    // Pass 2: Exact stem match (original file like SVG)
                    matches.iter().find(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
                        stem == id
                    })
                }).or_else(|| {
                    // Pass 3: Suffix match fallback (timestamp-prefixed outputs)
                    matches.iter().find(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
                        stem.ends_with(&format!("_{}", id))
                    })
                }).map(|e| e.path())
            });
            match file {
                Some(entry) => {
                    let data = fs::read(&entry)
                        .map_err(|_| actix_web::error::ErrorNotFound("read error"))?;
                    let ext = entry.extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("bin")
                        .to_string();
                    let mime = mime_guess::from_ext(&ext).first_or_octet_stream();
                    let title = entries.iter()
                        .find(|e| e.id == id)
                        .map(|e| &e.title)
                        .cloned()
                        .unwrap_or_else(|| id.clone());
                    let display_mime = if ext == "mht" || ext == "mhtml" || ext == "mth" {
                        "text/html".to_string()
                    } else {
                        mime.to_string()
                    };

                    let is_svg = ext == "svg" || display_mime == "image/svg+xml";
                    let content_html = if is_svg {
                        let render_info = find_render_info(&uucp_dir, &id);
                        match render_info {
                            Some((ref render_ext, ref render_name)) => {
                                let render_url = format!("{}/render/{}", base_path, html_escape(render_name));
                                let render_label = match render_ext.as_str() {
                                    "png" => "PNG",
                                    "gif" => "GIF",
                                    _ => "Render",
                                };
                                format!(r##"<div style="display:flex;gap:10px;align-items:start">
<div style="flex:1;text-align:center"><div style="font-size:12px;color:#0ff;margin-bottom:5px">SVG Source</div><object data="{}/file/{}" type="image/svg+xml" style="max-width:100%;border:1px solid #0f0;background:#fff"><a href="{}/file/{}">{}</a></object></div>
<div style="flex:1;text-align:center"><div style="font-size:12px;color:#0ff;margin-bottom:5px">{}</div><a href="{}"><img src="{}" style="max-width:100%;border:1px solid #0f0" alt=""></a></div>
</div><p style="margin-top:10px"><a href="{}/svg2anim/{}" style="color:#0f0" onclick="return confirm('Regenerate render?')">🔄 Re-render</a></p>"##,
                                base_path, id, base_path, id, html_escape(&title),
                                render_label, render_url, render_url, base_path, id)
                            }
                            None => {
                                format!(r##"<object data="{}/file/{}" type="image/svg+xml" style="max-width:100%;border:1px solid #0f0;background:#fff">
  <a href="{}/file/{}">{}</a>
</object>
<p style="margin-top:10px"><button onclick="fetch('{}/svg2anim/{}',{{method:'GET'}}).then(r=>r.json()).then(d=>{{window.location='{}/paste/'+d.id}})" style="background:#0f0;color:#000;border:none;padding:8px 16px;cursor:pointer;font-weight:bold">🎬 Render Animated GIF</button></p>"##,
                                base_path, id, base_path, id, html_escape(&title), base_path, id, base_path)
                            }
                        }
                    } else if display_mime.starts_with("image/") {
                        format!(
                            r##"<img src="{}/file/{}" style="max-width:100%;border:1px solid #0f0" alt="{}">"##,
                            base_path, id, title
                        )
                    } else if ext == "mht" || ext == "mhtml" || ext == "mth" {
                        // Render MHT/MTH as inline HTML with download link
                        format!(
                            r##"<p>📎 <a href="{}/file/{}">{}</a> (MHT web archive, {} bytes)</p>
<iframe src="{}/file/{}" style="width:100%;height:600px;border:1px solid #0f0;background:#fff"></iframe>"##,
                            base_path, id, title, data.len(), base_path, id
                        )
                    } else if display_mime.starts_with("text/") {
                        // Escape for safe display
                        let escaped = data.iter().map(|&b| match b {
                            b'&' => "&amp;".to_string(),
                            b'<' => "&lt;".to_string(),
                            b'>' => "&gt;".to_string(),
                            _ => (b as char).to_string(),
                        }).collect::<String>();
                        format!(
                            r##"<pre style="white-space:pre-wrap;word-wrap:break-word">{}</pre>"##,
                            escaped
                        )
                    } else {
                        format!(
                            r##"<p>📎 <a href="{}/file/{}">{}</a> ({}, {} bytes)</p>"##,
                            base_path, id, title, display_mime, data.len()
                        )
                    };

                    let html = format!(
                        r##"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{}</title>
<style>body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}a{{color:#0ff}}</style>
</head><body>
<div><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/file/{}">📄 Raw</a></div>
<h1>{}</h1>
<p>MIME: {} | {} bytes</p>
<div style="margin-top:20px;padding-top:10px;border-top:1px solid #333;font-size:11px;color:#666">
  kant-pastebin v0.2.0 | git: <a href="https://github.com/erdfa/kant-pastebin/commit/{}">{}</a> | built {} | <a href="{}/api/version">API version</a>
</div>
{}
</body></html>"##,
                        title, base_path, base_path, base_path, id, title, display_mime, data.len(), git_commit, git_commit, build_time, base_path, content_html
                    );

                    Ok(HttpResponse::Ok()
                        .content_type("text/html; charset=utf-8")
                        .body(html))
                }
                None => Ok(HttpResponse::NotFound().body("Paste not found")),
            }
        }
    }
}

/// GET /health - Health check with version info
pub async fn health_check() -> Result<HttpResponse> {
    let version = option_env!("GIT_COMMIT").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIME").unwrap_or("unknown");
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_default();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "service": "kant-pastebin",
        "git_commit": version,
        "build_time": build_time,
        "binary": exe,
    })))
}

/// GET /api/version - Detailed version info
pub async fn api_version() -> Result<HttpResponse> {
    let version = option_env!("GIT_COMMIT").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIME").unwrap_or("unknown");
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_default();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "name": "kant-pastebin",
        "version": "0.2.0",
        "git_commit": version,
        "build_time": build_time,
        "binary": exe,
        "rustc": option_env!("CARGO_PKG_RUST_VERSION").unwrap_or("unknown"),
        "nix_build": exe.contains("/nix/store/"),
    })))
}

/// GET /api/diagnostics - Diagnostic info (open files, memory, etc.)
pub async fn api_diagnostics() -> Result<HttpResponse> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_default();

    let mut open_fds = 0;
    let mut open_files: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            open_fds += 1;
            if let Ok(target) = std::fs::read_link(entry.path()) {
                if let Some(path) = target.to_str() {
                    open_files.push(path.to_string());
                }
            }
        }
    }

    let mut file_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for path in &open_files {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("(none)");
        *file_counts.entry(ext.to_string()).or_default() += 1;
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "binary": exe,
        "open_fds": open_fds,
        "file_counts": file_counts,
        "service": "kant-pastebin",
    })))
}

/// GET /api/spool-integrity — count the spool files the pre-2026-11-28 upload
/// path rewrote.
///
/// `/upload` decoded multipart bodies with `String::from_utf8_lossy`, so every
/// byte that was not UTF-8 became `U+FFFD`. The parser is fixed; the files it
/// already wrote are still here, and this is how the ops board says how many
/// without shelling into the host. The signature and its thresholds live in
/// `spool_integrity`; this handler only supplies the spool and the runtime.
pub async fn api_spool_integrity() -> Result<HttpResponse> {
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    // The scan reads a bounded prefix of thousands of files: it runs off the
    // worker so a paste view is not held up behind it.
    let report = web::block(move || {
        crate::spool_integrity::scan(std::path::Path::new(&uucp_dir))
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(format!("scan failed: {e}")))?;
    Ok(HttpResponse::Ok().json(report))
}

// ---------------------------------------------------------------------------
// Multi-symbol QR transfer: config, split, join, telemetry.
//
// The tile and the CLI are two clients of these five routes; neither holds an
// algorithm of its own. The split is computed here so the frames a phone scans
// and the frames a script writes are the same bytes.
//
// These routes are open by design (the guard in `mutation_guard` gates only the
// four prefixes that run programs or rewrite the spool). A POST here appends a
// bounded telemetry line or replaces one small config file, both capped in
// their own modules — the store is not a place to put a payload.
// ---------------------------------------------------------------------------

fn qr_dir() -> std::path::PathBuf {
    crate::qr_forge::state_dir()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// GET /api/qr/config — what the tile should start with, and its limits.
///
/// The limits travel with the config so a client can clamp its own inputs
/// rather than discover the bounds through a 400.
pub async fn qr_config_get() -> Result<HttpResponse> {
    let dir = qr_dir();
    let config = web::block(move || crate::qr_forge::load_config_from(&dir))
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("config read: {e}")))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "config": config,
        "ec_levels": crate::qr_forge::ECC_LEVELS,
        "min_chunk": crate::qr_forge::MIN_CHUNK,
        "max_chunk": crate::qr_forge::MAX_CHUNK,
        "default_chunk": crate::qr_forge::DEFAULT_CHUNK,
        "max_text": crate::qr_forge::MAX_TEXT,
        "kinds": crate::qr_telemetry::KINDS,
        "state_dir": qr_dir().display().to_string(),
    })))
}

/// POST /api/qr/config — steer the tile from anywhere: a slider, or `qrctl`.
///
/// Fields are merged, so a CLI can change the chunk size without knowing the
/// label, and everything is clamped by `Config::sanitized` before it is stored.
pub async fn qr_config_post(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let dir = qr_dir();
    let body = body.into_inner();
    let saved = web::block(move || {
        let mut config = crate::qr_forge::load_config_from(&dir);
        if let Some(chunk) = body.get("chunk_size").and_then(|v| v.as_u64()) {
            config.chunk_size = chunk as usize;
        }
        if let Some(ec) = body.get("ec").and_then(|v| v.as_str()) {
            config.ec = ec.to_string();
        }
        if let Some(label) = body.get("label").and_then(|v| v.as_str()) {
            config.label = label.to_string();
        }
        let config = config.sanitized();
        crate::qr_forge::save_config_to(&dir, &config)
            .map_err(|e| format!("cannot write the config: {e}"))?;
        // `bytes` stays 0: a config change carries no payload, and a fake size
        // here would be a point the totals have to explain away later.
        let event = crate::qr_telemetry::Event {
            kind: "config".to_string(),
            chunk_size: config.chunk_size as u64,
            ec: config.ec.clone(),
            ..crate::qr_telemetry::Event::default()
        };
        let _ = crate::qr_telemetry::append(&dir, &[event.sanitized(now_ms()).unwrap_or_default()]);
        Ok::<_, String>(config)
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(format!("config write: {e}")))?;

    match saved {
        Ok(config) => Ok(HttpResponse::Ok().json(serde_json::json!({ "config": config }))),
        Err(error) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({ "error": error }))),
    }
}

/// POST /api/qr/split — frames plus their matrices, ready to draw or print.
///
/// `record: false` is the tile's live preview: it draws as somebody types
/// without teaching the model one data point per keystroke.
pub async fn qr_split(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let body = body.into_inner();
    let text = match body.get("text").and_then(|v| v.as_str()) {
        Some(text) => text.to_string(),
        None => {
            return Ok(HttpResponse::BadRequest()
                .json(serde_json::json!({ "error": "text is required" })))
        }
    };
    let record = body.get("record").and_then(|v| v.as_bool()).unwrap_or(true);
    let dir = qr_dir();

    let overrides = body.clone();
    let result = web::block(move || {
        let mut config = crate::qr_forge::load_config_from(&dir);
        if let Some(chunk) = overrides.get("chunk_size").and_then(|v| v.as_u64()) {
            config.chunk_size = chunk as usize;
        }
        if let Some(ec) = overrides.get("ec").and_then(|v| v.as_str()) {
            config.ec = ec.to_string();
        }
        if let Some(label) = overrides.get("label").and_then(|v| v.as_str()) {
            config.label = label.to_string();
        }
        let config = config.sanitized();
        let split = crate::qr_forge::split(&text, &config);
        if let Ok(split) = &split {
            if record {
                // QR version per symbol, derived from the matrix width the
                // encoder chose: (width - 17) / 4. The shared histogram then
                // counts both engines' symbols in one place.
                let qr_versions = split
                    .chunks
                    .iter()
                    .map(|c| (((c.width as i64) - 17) / 4).clamp(1, 40) as u8)
                    .collect();
                let event = crate::qr_telemetry::Event {
                    kind: "split".to_string(),
                    bytes: split.bytes as u64,
                    chunks: split.total as u64,
                    chunk_size: split.chunk_size as u64,
                    ec: split.ec.clone(),
                    label: split.label.clone(),
                    qr_versions,
                    detail: format!("crc {}", split.crc32),
                    ..crate::qr_telemetry::Event::default()
                };
                if let Some(event) = event.sanitized(now_ms()) {
                    let _ = crate::qr_telemetry::append(&dir, &[event]);
                }
            }
        }
        Ok::<_, String>(split)
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(format!("split: {e}")))?;

    match result {
        Ok(Ok(split)) => Ok(HttpResponse::Ok().json(split)),
        Ok(Err(error)) => Ok(HttpResponse::BadRequest().json(serde_json::json!({ "error": error }))),
        Err(error) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({ "error": error }))),
    }
}

/// POST /api/qr/join — validate and reassemble frames, in any order.
///
/// A set that is short a frame and a set whose payload changed both come back
/// as 200 with `ok: false` and the reason: a scan that failed is a result, not
/// a server error, and the tile draws it as one.
pub async fn qr_join(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let body = body.into_inner();
    let mut frames: Vec<String> = Vec::new();
    match body.get("frames") {
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    frames.push(text.to_string());
                }
            }
        }
        Some(serde_json::Value::String(text)) => {
            frames.extend(text.lines().map(|l| l.to_string()));
        }
        _ => {}
    }
    if let Some(text) = body.get("text").and_then(|v| v.as_str()) {
        // One textarea of frames, which is what the tile's verify box is.
        frames.extend(text.lines().map(|l| l.to_string()));
    }
    if frames.is_empty() {
        return Ok(HttpResponse::BadRequest()
            .json(serde_json::json!({ "error": "frames or text is required" })));
    }

    let dir = qr_dir();
    let joined = web::block(move || {
        let joined = crate::qr_forge::join(&frames);
        let event = crate::qr_telemetry::Event {
            kind: "verify".to_string(),
            bytes: joined.bytes as u64,
            chunks: joined.received as u64,
            ok: joined.ok,
            detail: joined.error.clone().unwrap_or_default(),
            ..crate::qr_telemetry::Event::default()
        };
        if let Some(event) = event.sanitized(now_ms()) {
            let _ = crate::qr_telemetry::append(&dir, &[event]);
        }
        joined
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(format!("join: {e}")))?;

    Ok(HttpResponse::Ok().json(joined))
}

/// POST /api/qr/telemetry — one batch of events from a tile or the CLI.
///
/// The service stamps the time, drops unknown kinds and clamps the numbers, so
/// the log stays something the model can read.
pub async fn qr_telemetry_post(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let body = body.into_inner();
    let items = match body.get("events").and_then(|v| v.as_array()) {
        Some(items) => items.clone(),
        None => {
            return Ok(HttpResponse::BadRequest()
                .json(serde_json::json!({ "error": "events[] is required" })))
        }
    };
    let stamp = now_ms();
    let mut events = Vec::new();
    let mut skipped = 0;
    for item in items.iter().take(crate::qr_telemetry::MAX_BATCH) {
        match serde_json::from_value::<crate::qr_telemetry::Event>(item.clone()) {
            Ok(event) => match event.sanitized(stamp) {
                Some(event) => events.push(event),
                None => skipped += 1,
            },
            Err(_) => skipped += 1,
        }
    }
    let dir = qr_dir();
    let accepted = events.len();
    let written = web::block(move || crate::qr_telemetry::append(&dir, &events))
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("telemetry: {e}")))?
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("telemetry write: {e}")))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "written": written,
        "accepted": accepted,
        "skipped": skipped,
    })))
}

/// GET /api/qr/telemetry — the log folded into counts, hours and a fit.
pub async fn qr_telemetry_get() -> Result<HttpResponse> {
    let dir = qr_dir();
    let summary = web::block(move || {
        let events = crate::qr_telemetry::read_events(&dir);
        let summary = crate::qr_telemetry::summarize(&events);
        let config = crate::qr_forge::load_config_from(&dir);
        let bytes = std::fs::metadata(crate::qr_telemetry::log_path(&dir))
            .map(|m| m.len())
            .unwrap_or(0);
        (summary, config, bytes)
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(format!("telemetry read: {e}")))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "summary": summary.0,
        "config": summary.1,
        "log_bytes": summary.2,
        "kinds": crate::qr_telemetry::KINDS,
    })))
}

/// GET /paste/{id}/split - Split paste content
pub async fn get_paste_split(path: web::Path<String>) -> Result<HttpResponse> {
    let id = path.into_inner();
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    // A paste id is a spool filename stem: reject ids that are empty,
    // hidden/relative (`.`/`..`), contain a path separator or control
    // character, or are too long for a filename.
    let is_safe_id = |s: &str| {
        !s.is_empty()
            && s.len() <= 251
            && !s.starts_with('.')
            && !s.chars().any(|c| c == '/' || c == '\\' || c.is_control())
    };
    if !is_safe_id(&id) {
        return Ok(HttpResponse::BadRequest().body("Invalid paste id"));
    }
    // A CID permalink (bafk...) is an alias: resolve it to the real paste id.
    let id = resolve_cid_alias(&uucp_dir, &id);
    if !is_safe_id(&id) {
        return Ok(HttpResponse::NotFound().body("Paste not found"));
    }
    let entries: Vec<PasteIndex> = fs::read_to_string(format!("{}/index.jsonl", uucp_dir))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect();

    // Exact lookup: a text paste is stored as `<id>.txt`. Never select a
    // file by substring or by directory enumeration order.
    let content =
        fs::read_to_string(std::path::Path::new(&uucp_dir).join(format!("{}.txt", id)))
            .ok()
            .map(|c| crate::redact::scrub(&c));

    let Some(content) = content else {
        return Ok(HttpResponse::NotFound().body("Paste not found"));
    };

    let mut headers = std::collections::HashMap::new();
    let mut body_start = 0;
    for (i, line) in content.lines().enumerate() {
        if line.is_empty() && i > 0 {
            body_start = content.lines().take(i + 1).map(|l| l.len() + 1).sum();
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_string(), value.trim().to_string());
        }
    }

    let title = headers
        .get("Title")
        .cloned()
        .or_else(|| entries.iter().find(|e| e.id == id).map(|e| e.title.clone()))
        .unwrap_or_else(|| id.clone());
    let timestamp = entries
        .iter()
        .find(|e| e.id == id)
        .map(|e| e.timestamp.clone())
        .unwrap_or_default();
    let paste = PasteIndex {
        author: String::new(),
        id,
        title,
        timestamp,
        ..PasteIndex::default()
    };

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(view::render_split_paste(
            &paste,
            &content[body_start..],
            &base_path,
        )))
}

/// GET /preview/{id} - Preview paste with rendering
pub async fn preview_paste(path: web::Path<String>) -> Result<HttpResponse> {
    let id = path.into_inner();
    let content = storage::load_content(&id).unwrap_or_else(|| "Paste not found".to_string());
    Ok(HttpResponse::Ok()
        .content_type("text/html")
        .body(view::render_preview(&id, &content)))
}

/// GET /raw/{id} - Raw text
pub async fn get_raw(path: web::Path<String>) -> Result<HttpResponse> {
    let id = path.into_inner();
    let content = read_paste_content_by_id(&id)
        .map(|c| crate::redact::scrub(&c))
        .unwrap_or_else(|| "Paste not found".to_string());
    Ok(HttpResponse::Ok().content_type("text/plain").body(content))
}

/// POST /upgrade - Upgrade all pastes with auto-tags
pub async fn upgrade_pastes() -> Result<HttpResponse> {
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let index_file = format!("{}/index.jsonl", uucp_dir);

    let entries: Vec<PasteIndex> = fs::read_to_string(&index_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect();

    let mut upgraded = 0;
    let mut new_entries = Vec::new();

    for entry in entries {
        let file_path = format!("{}/{}", uucp_dir, entry.filename);
        if let Ok(content) = fs::read_to_string(&file_path) {
            let body = content
                .lines()
                .skip_while(|line| !line.is_empty())
                .skip(1)
                .collect::<Vec<_>>()
                .join("\n");

            let auto_tags = tagging::auto_tag(&body);
            let description = tagging::auto_describe(&body);

            // Extract HTML title if present
            let new_title = if body.to_lowercase().contains("<html")
                || body.to_lowercase().contains("<!doctype")
            {
                tagging::extract_html_title(&body).unwrap_or_else(|| entry.title.clone())
            } else if entry.title == "untitled" || entry.title.is_empty() {
                description.clone()
            } else {
                entry.title.clone()
            };

            // Add IPFS CID if missing
            let ipfs_cid = if entry.ipfs_cid.is_none() || entry.ipfs_cid.as_deref() == Some("") {
                ipfs::ipfs_add(&body)
            } else {
                entry.ipfs_cid.clone()
            };

            let mut new_entry = entry.clone();
            new_entry.title = new_title;
            new_entry.ipfs_cid = ipfs_cid;
            new_entry.keywords.extend(auto_tags);
            new_entry.keywords.sort();
            new_entry.keywords.dedup();
            new_entry.description = Some(description);

            new_entries.push(new_entry);
            upgraded += 1;
        } else {
            new_entries.push(entry);
        }
    }

    let new_index: String = new_entries
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    fs::write(&index_file, new_index).ok();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "upgraded": upgraded,
        "total": new_entries.len()
    })))
}

/// GET /thread/{id} - Show a paginated threaded view of a paste and its replies
pub async fn get_thread(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let parent_id = path.into_inner();
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let page = query
        .get("page")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10);

    let posts = build_thread_posts(&uucp_dir, &parent_id);
    if posts.is_empty() {
        return Ok(HttpResponse::NotFound().body("Thread not found"));
    }
    let (page_posts, total_pages, page) = paged_thread_posts(&posts, page, limit);

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(view::render_thread_page(
            &base_path,
            &parent_id,
            page,
            total_pages,
            posts.len(),
            page_posts,
        )))
}

/// GET /thread/{id}/export - Download a thread as text, or zip-split it if too large
pub async fn export_thread(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let parent_id = path.into_inner();
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let max_bytes = query
        .get("max_bytes")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(5_000_000)
        .clamp(1, 50_000_000);
    let Some((_posts, content)) = build_thread_export(&uucp_dir, &parent_id) else {
        return Ok(HttpResponse::NotFound().body("Thread not found"));
    };
    let parts = split_export_text(&parent_id, &content, max_bytes);
    let base = safe_thread_export_filename(&parent_id);

    if parts.len() == 1 {
        let filename = format!("thread-{}.txt", base);
        return Ok(HttpResponse::Ok()
            .insert_header((
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", filename),
            ))
            .content_type("text/plain; charset=utf-8")
            .body(parts[0].1.clone()));
    }

    let mut buf = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut buf);
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options: zip::write::FileOptions<'_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in parts {
            zip.start_file(name, options)
                .map_err(actix_web::error::ErrorInternalServerError)?;
            zip.write_all(content.as_bytes())
                .map_err(actix_web::error::ErrorInternalServerError)?;
        }
        zip.finish()
            .map_err(actix_web::error::ErrorInternalServerError)?;
    }

    let filename = format!("thread-{}.zip", base);
    Ok(HttpResponse::Ok()
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", filename),
        ))
        .content_type("application/zip")
        .body(buf))
}

/// GET /api/thread/{id} - JSON paginated thread data
pub async fn api_thread(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let parent_id = path.into_inner();
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let page = query
        .get("page")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10);
    let posts = build_thread_posts(&uucp_dir, &parent_id);
    let (page_posts, total_pages, page) = paged_thread_posts(&posts, page, limit);

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "thread_id": &parent_id,
        "page": page,
        "limit": limit.clamp(1, 50),
        "total_pages": total_pages,
        "total": posts.len(),
        "posts": page_posts,
    })))
}

/// GET /threads - List thread roots with pagination
pub async fn threads(
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let page = query
        .get("page")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let entries = read_index_entries(&uucp_dir);
    let index_len = entries.len();
    let mut roots: Vec<PasteIndex> = if let Some((cached_entries, cached_len)) = read_threads_cache(&uucp_dir) {
        if cached_len == index_len {
            cached_entries
                .into_iter()
                .map(|entry| PasteIndex::from(&entry))
                .collect()
        } else {
            compute_and_save_thread_roots(&entries, &uucp_dir, index_len)
        }
    } else {
        compute_and_save_thread_roots(&entries, &uucp_dir, index_len)
    };

    roots.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));

    let page = page.max(1);
    let limit = limit.clamp(1, 50);
    let total_pages = roots.len().div_ceil(limit).max(1);
    let page = page.min(total_pages);
    let start = (page - 1) * limit;
    let end = (start + limit).min(roots.len());
    let page_roots = &roots[start..end];

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(view::render_threads_page(
            &base_path,
            page,
            total_pages,
            roots.len(),
            page_roots,
        )))
}

/// GET /browse - List pastes
pub async fn goap_tiles_page() -> ActixResult<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let entries = read_index_entries(&uucp_dir);

    let goap_items: String = entries
        .iter()
        .filter_map(|e| {
            let content = read_paste_content(&e.uucp_path)?;
            if goap::is_goap_config(&content) {
                let tile_html = goap::render_tile_html(&e.id, &base_path);
                Some(format!(
                    r#"<div class="goap-tile-summary" style="background:#16213e;border:1px solid #ff8800;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace"><h3 style="color:#ffcc00;margin:0 0 6px 0">🎯 GOAP: {id}</h3>{tile}</div>"#,
                    id = html_escape(&e.id),
                    tile = tile_html
                ))
            } else {
                None
            }
        })
        .collect();

    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="UTF-8">
<title>GOAP Tileserver</title>
<style>
  body {{ font-family: monospace; max-width: 900px; margin: 20px auto; padding: 20px; background: #0a0a0a; color: #0f0; }}
  h1 {{ color: #ff8800; border-bottom: 2px solid #ff8800; padding-bottom: 10px; }}
  .nav {{ background: #111; padding: 10px; margin: 10px 0; border: 1px solid #0f0; }}
  .nav a {{ color: #0ff; margin-right: 15px; text-decoration: none; }}
  .goap-tile-summary {{ background: #1a1a2e; border: 1px solid #ff8800; border-radius: 8px; padding: 15px; margin: 15px 0; font-family: monospace; }}
  .goap-tile-summary h3 {{ color: #ffcc00; margin: 0 0 6px 0; font-size: 14px; }}
  a {{ color: #0ff; text-decoration: none; }}
</style>
</head>
<body>
<div class="nav">
  <a href="{base_path}/">🏠 Home</a>
  <a href="{base_path}/browse">📚 Browse</a>
  <a href="{base_path}/tiles/goap">🔙 GOAP Tileserver</a>
</div>
<h1>🎯 GOAP Planner Tileserver</h1>
<p>Pastes detected as GOAP planner configurations.</p>
{goap_items}
<div style="margin-top:40px;">
  <a href="{base_path}/browse?q=goap" style="background:#0f0;color:#000;padding:8px 16px;border-radius:4px;text-decoration:none">Browse all pastes with "goap"</a>
</div>
</body>"#,
        base_path = base_path,
        goap_items = goap_items,
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(body))
}

pub async fn gui2proof_tiles_page() -> ActixResult<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let entries = read_index_entries(&uucp_dir);

    let gui2proof_items: String = entries
        .iter()
        .filter_map(|e| {
            let content = read_paste_content(&e.uucp_path)?;
            if plugins::gui2proof::is_gui2proof_config(&content) {
                let tile_html = plugins::gui2proof::render_tile_html(&e.id, &base_path);
                Some(format!(
                    r#"<div class="gui2proof-tile-summary" style="background:#16213e;border:1px solid #00cc88;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace"><h3 style="color:#00ffaa;margin:0 0 6px 0;font-size:14px;">🔐 Gui2Proof: {id}</h3>{tile}</div>"#,
                    id = html_escape(&e.id),
                    tile = tile_html
                ))
            } else {
                None
            }
        })
        .collect();

    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="UTF-8">
<title>Gui2Proof Tileserver</title>
<style>
  body {{ font-family: monospace; max-width: 900px; margin: 20px auto; padding: 20px; background: #0a0a0a; color: #0f0; }}
  h1 {{ color: #00cc88; border-bottom: 2px solid #00cc88; padding-bottom: 10px; }}
  .nav {{ background: #111; padding: 10px; margin: 10px 0; border: 1px solid #0f0; }}
  .nav a {{ color: #0ff; margin-right: 15px; text-decoration: none; }}
  .gui2proof-tile-summary {{ background: #1a1a2e; border: 1px solid #00cc88; border-radius: 8px; padding: 15px; margin: 15px 0; font-family: monospace; }}
  .gui2proof-tile-summary h3 {{ color: #00ffaa; margin: 0 0 6px 0; font-size: 14px; }}
  a {{ color: #0ff; text-decoration: none; }}
</style>
</head>
<body>
<div class="nav">
  <a href="{base_path}/">🏠 Home</a>
  <a href="{base_path}/browse">📚 Browse</a>
  <a href="{base_path}/tiles/gui2proof">🔙 Gui2Proof Tileserver</a>
</div>
<h1>🔐 Gui2Proof — GoLive Launch Dialog Proof</h1>
<p>Pastes detected as Gui2Proof / GoLive launch-dialog security checks.</p>
{gui2proof_items}
<div style="margin-top:40px;">
  <a href="{base_path}/browse?q=gui2proof" style="background:#0f0;color:#000;padding:8px 16px;border-radius:4px;text-decoration:none">Browse all pastes with "gui2proof"</a>
</div>
</body>"#,
        base_path = base_path,
        gui2proof_items = gui2proof_items,
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(body))
}

pub fn read_index_entries(uucp_dir: &str) -> Vec<PasteIndex> {
    let index_file = format!("{}/index.jsonl", uucp_dir);
    fs::read_to_string(&index_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect()
}

fn read_paste_header_fields(content: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    headers
}

fn entry_reply_to(entry: &PasteIndex, uucp_dir: &str) -> Option<String> {
    entry
        .reply_to
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| entry.root.clone().filter(|v| !v.trim().is_empty()))
        .or_else(|| {
            read_paste_content(&entry.uucp_path)
                .map(|content| read_paste_header_fields(&content))
                .and_then(|headers| {
                    headers
                        .get("Reply-To")
                        .cloned()
                        .filter(|v| !v.trim().is_empty())
                })
                .or_else(|| {
                    fs::read_to_string(format!("{}/{}.txt", uucp_dir, entry.id))
                        .ok()
                        .map(|content| read_paste_header_fields(&content))
                        .and_then(|headers| {
                            headers
                                .get("Reply-To")
                                .cloned()
                                .filter(|v| !v.trim().is_empty())
                        })
                })
        })
}

fn paste_excerpt(uucp_path: &str, max_chars: usize) -> String {
    read_paste_content(uucp_path)
        .unwrap_or_default()
        .chars()
        .take(max_chars)
        .collect()
}

fn collect_thread_ids(
    parent_id: &str,
    children_by_parent: &HashMap<String, Vec<String>>,
    entries_by_id: &HashMap<String, PasteIndex>,
    visited: &mut std::collections::HashSet<String>,
) -> Vec<String> {
    let mut ids = Vec::new();
    if !entries_by_id.contains_key(parent_id) {
        return ids;
    }
    if !visited.insert(parent_id.to_string()) {
        return ids;
    }
    ids.push(parent_id.to_string());
    let mut children = children_by_parent
        .get(parent_id)
        .cloned()
        .unwrap_or_default();
    children.sort();
    for child_id in children {
        ids.extend(collect_thread_ids(
            &child_id,
            children_by_parent,
            entries_by_id,
            visited,
        ));
    }
    ids
}

fn thread_depths(
    parent_id: &str,
    children_by_parent: &HashMap<String, Vec<String>>,
    depths: &mut HashMap<String, usize>,
) {
    depths.insert(parent_id.to_string(), 0);
    let mut children = children_by_parent
        .get(parent_id)
        .cloned()
        .unwrap_or_default();
    children.sort();
    for child_id in children {
        if !depths.contains_key(&child_id) {
            depths.insert(child_id.clone(), depths[parent_id] + 1);
            thread_depths(&child_id, children_by_parent, depths);
        }
    }
}

fn build_thread_posts(uucp_dir: &str, parent_id: &str) -> Vec<ThreadPost> {
    let entries = read_index_entries(uucp_dir);
    let index_len = entries.len();

    if let Some((cached_posts, cached_len)) = read_thread_posts_cache_with_meta(uucp_dir, parent_id) {
        if cached_len == index_len {
            let mut posts: Vec<ThreadPost> = cached_posts.into_iter().map(|p| ThreadPost::from(&p)).collect();
            for post in &mut posts {
                post.content_excerpt =
                    paste_excerpt(&format!("{}/{}.txt", uucp_dir, post.id), 240);
            }
            return posts;
        }
    }

    let posts = build_thread_posts_inner(&entries, uucp_dir, parent_id);
    let cache_entries: Vec<ThreadCachePostEntry> = posts.iter().map(|p| p.into()).collect();
    write_thread_posts_cache_with_meta(uucp_dir, parent_id, &cache_entries, index_len);
    posts
}

fn build_thread_posts_inner(
    entries: &[PasteIndex],
    uucp_dir: &str,
    parent_id: &str,
) -> Vec<ThreadPost> {
    let entries_by_id: HashMap<String, PasteIndex> = entries
        .iter()
        .map(|entry| (entry.id.clone(), entry.clone()))
        .collect();
    let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();

    for entry in entries {
        if entry.id == parent_id {
            continue;
        }
        if let Some(parent) = entry_reply_to(entry, uucp_dir) {
            children_by_parent
                .entry(parent)
                .or_default()
                .push(entry.id.clone());
        }
    }

    let mut visited = std::collections::HashSet::new();
    let ids = collect_thread_ids(
        parent_id,
        &children_by_parent,
        &entries_by_id,
        &mut visited,
    );
    let mut depths = HashMap::new();
    thread_depths(parent_id, &children_by_parent, &mut depths);

    ids.into_iter()
        .filter_map(|id| {
            let entry = entries_by_id.get(&id)?;
            let reply_to = entry_reply_to(entry, uucp_dir);
            let title = if entry.title.is_empty() || entry.title == "untitled" {
                entry.description.clone().unwrap_or_else(|| id.clone())
            } else {
                entry.title.clone()
            };
            Some(ThreadPost {
                id: entry.id.clone(),
                title,
                description: entry.description.clone(),
                reply_to,
                timestamp: entry.timestamp.clone(),
                size: entry.size,
                url: format!("/paste/{}", entry.id),
                depth: depths.get(&id).copied().unwrap_or(0),
                content_excerpt: paste_excerpt(&entry.uucp_path, 240),
            })
        })
        .collect()
}

fn paged_thread_posts(
    posts: &[ThreadPost],
    page: usize,
    limit: usize,
) -> (&[ThreadPost], usize, usize) {
    let page = page.max(1);
    let limit = limit.clamp(1, 50);
    let total_pages = posts.len().div_ceil(limit).max(1);
    let page = page.min(total_pages);
    let start = (page - 1) * limit;
    let end = (start + limit).min(posts.len());
    (&posts[start..end], total_pages, page)
}

fn safe_thread_export_filename(id: &str) -> String {
    let slug: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    slug.trim_matches('-').to_string()
}

fn build_thread_export(uucp_dir: &str, parent_id: &str) -> Option<(Vec<ThreadPost>, String)> {
    let posts = build_thread_posts(uucp_dir, parent_id);
    if posts.is_empty() {
        return None;
    }

    let mut exported = String::new();
    exported.push_str(&format!(
        "Thread: {}\nGenerated: {}\nPosts: {}\n\n",
        parent_id,
        Utc::now().to_rfc3339(),
        posts.len()
    ));

    for post in &posts {
        exported.push_str(&format!(
            "--- Paste: {} ---\nTitle: {}\nTimestamp: {}\nReply-To: {}\nURL: /paste/{}\nSize: {} bytes\nDepth: {}\n\n",
            post.id,
            post.title,
            post.timestamp,
            post.reply_to.as_deref().unwrap_or(""),
            post.id,
            post.size,
            post.depth
        ));
        if let Some(description) = &post.description {
            exported.push_str(&format!("Description: {}\n\n", description));
        }
        let content = read_paste_content(&format!("{}/{}.txt", uucp_dir, post.id))
            .or_else(|| {
                read_paste_content(&format!(
                    "{}/{}.txt",
                    uucp_dir,
                    post.url.trim_start_matches("/paste/")
                ))
            })
            .unwrap_or_default();
        exported.push_str(&content);
        if !exported.ends_with('\n') {
            exported.push('\n');
        }
        exported.push_str("\n\n");
    }

    Some((posts, exported))
}

fn split_export_text(thread_id: &str, content: &str, max_bytes: usize) -> Vec<(String, String)> {
    let base = safe_thread_export_filename(thread_id);
    let max_bytes = max_bytes.max(1);
    let mut parts = Vec::new();
    let mut current = String::new();

    for line in content.split_inclusive('\n') {
        if !current.is_empty() && current.len() + line.len() > max_bytes {
            parts.push((
                format!("thread-{}-part-{:03}.txt", base, parts.len() + 1),
                std::mem::take(&mut current),
            ));
            current.clear();
        }
        current.push_str(line);
    }

    if !current.is_empty() {
        parts.push((
            format!("thread-{}-part-{:03}.txt", base, parts.len() + 1),
            current,
        ));
    }

    parts
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ThreadCacheMeta {
    #[serde(rename = "indexLen")]
    pub index_len: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ThreadCacheRootEntry {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub timestamp: String,
    pub size: usize,
    #[serde(rename = "replyCount")]
    pub reply_count: usize,
    #[serde(rename = "lastTimestamp")]
    pub last_timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ThreadCachePostEntry {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    #[serde(rename = "replyTo")]
    pub reply_to: Option<String>,
    pub timestamp: String,
    pub size: usize,
    pub depth: usize,
}

impl From<&ThreadPost> for ThreadCachePostEntry {
    fn from(v: &ThreadPost) -> Self {
        ThreadCachePostEntry {
            id: v.id.clone(),
            title: v.title.clone(),
            description: v.description.clone(),
            reply_to: v.reply_to.clone(),
            timestamp: v.timestamp.clone(),
            size: v.size,
            depth: v.depth,
        }
    }
}

impl From<&ThreadCachePostEntry> for ThreadPost {
    fn from(v: &ThreadCachePostEntry) -> Self {
        ThreadPost {
            id: v.id.clone(),
            title: v.title.clone(),
            description: v.description.clone(),
            reply_to: v.reply_to.clone(),
            timestamp: v.timestamp.clone(),
            size: v.size,
            url: format!("/paste/{}", v.id),
            depth: v.depth,
            content_excerpt: String::new(),
        }
    }
}

impl From<&ThreadCacheRootEntry> for PasteIndex {
    fn from(v: &ThreadCacheRootEntry) -> Self {
        PasteIndex {
        author: String::new(),
            id: v.id.clone(),
            title: v.title.clone(),
            description: v.description.clone(),
            timestamp: v.last_timestamp.clone(),
            size: v.size,
            ..Default::default()
        }
    }
}

#[allow(dead_code)]
fn thread_cache_dir(uucp_dir: &str) -> String {
    format!("{}/.thread-cache", uucp_dir)
}

#[allow(dead_code)]
fn threads_cache_path(uucp_dir: &str) -> String {
    format!("{}/threads.jsonl", thread_cache_dir(uucp_dir))
}

#[allow(dead_code)]
fn thread_posts_cache_path(uucp_dir: &str, thread_id: &str) -> String {
    format!("{}/thread-{}.jsonl", thread_cache_dir(uucp_dir), thread_id)
}

#[allow(dead_code)]
fn write_threads_cache(
    entries: &[ThreadCacheRootEntry],
    uucp_dir: &str,
    index_len: usize,
) {
    let path = threads_cache_path(uucp_dir);
    let _ = fs::create_dir_all(thread_cache_dir(uucp_dir));
    let mut file = match fs::File::create(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let _ = writeln!(
        file,
        "{}",
        serde_json::to_string(&ThreadCacheMeta { index_len }).unwrap()
    );
    for entry in entries {
        let _ = writeln!(file, "{}", serde_json::to_string(entry).unwrap());
    }
}

#[allow(dead_code)]
fn read_threads_cache(
    uucp_dir: &str,
) -> Option<(Vec<ThreadCacheRootEntry>, usize)> {
    let path = threads_cache_path(uucp_dir);
    let content = fs::read_to_string(&path).ok()?;
    let mut lines = content.lines();
    let meta: ThreadCacheMeta = serde_json::from_str(lines.next()?).ok()?;
    let mut entries = Vec::new();
    for line in lines {
        if let Ok(entry) = serde_json::from_str::<ThreadCacheRootEntry>(line) {
            entries.push(entry);
        }
    }
    Some((entries, meta.index_len))
}

#[allow(dead_code)]
fn read_thread_posts_cache(
    uucp_dir: &str,
    thread_id: &str,
) -> Option<Vec<ThreadCachePostEntry>> {
    let path = thread_posts_cache_path(uucp_dir, thread_id);
    let content = fs::read_to_string(&path).ok()?;
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<ThreadCachePostEntry>(line).ok())
        .collect::<Vec<_>>()
        .into()
}

#[allow(dead_code)]
fn write_thread_posts_cache(
    uucp_dir: &str,
    thread_id: &str,
    posts: &[ThreadCachePostEntry],
) {
    let path = thread_posts_cache_path(uucp_dir, thread_id);
    let _ = fs::create_dir_all(thread_cache_dir(uucp_dir));
    let mut file = match fs::File::create(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    for entry in posts {
        let _ = writeln!(file, "{}", serde_json::to_string(entry).unwrap());
    }
}

#[allow(dead_code)]
fn append_thread_posts_cache(
    uucp_dir: &str,
    thread_id: &str,
    posts: &[ThreadCachePostEntry],
) {
    let path = thread_posts_cache_path(uucp_dir, thread_id);
    let _ = fs::create_dir_all(thread_cache_dir(uucp_dir));
    let mut file = match fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    for entry in posts {
        let _ = writeln!(file, "{}", serde_json::to_string(entry).unwrap());
    }
}

#[allow(dead_code)]
fn read_thread_posts_cache_with_meta(
    uucp_dir: &str,
    thread_id: &str,
) -> Option<(Vec<ThreadCachePostEntry>, usize)> {
    let path = thread_posts_cache_path(uucp_dir, thread_id);
    let content = fs::read_to_string(&path).ok()?;
    let mut lines = content.lines();
    let meta_line = lines.next()?;
    let meta: ThreadCacheMeta = serde_json::from_str(meta_line).ok()?;
    let posts = lines
        .filter_map(|line| serde_json::from_str::<ThreadCachePostEntry>(line).ok())
        .collect();
    Some((posts, meta.index_len))
}

#[allow(dead_code)]
fn write_thread_posts_cache_with_meta(
    uucp_dir: &str,
    thread_id: &str,
    posts: &[ThreadCachePostEntry],
    index_len: usize,
) {
    let path = thread_posts_cache_path(uucp_dir, thread_id);
    let _ = fs::create_dir_all(thread_cache_dir(uucp_dir));
    let mut file = match fs::File::create(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let _ = writeln!(
        file,
        "{}",
        serde_json::to_string(&ThreadCacheMeta { index_len }).unwrap()
    );
    for entry in posts {
        let _ = writeln!(file, "{}", serde_json::to_string(entry).unwrap());
    }
}

#[allow(dead_code)]
fn compute_and_save_thread_roots(
    entries: &[PasteIndex],
    uucp_dir: &str,
    index_len: usize,
) -> Vec<PasteIndex> {
    let info = compute_thread_root_info(entries, uucp_dir);
    write_threads_cache(&info, uucp_dir, index_len);
    info.iter().map(|entry| PasteIndex::from(entry)).collect()
}

#[allow(dead_code)]
fn compute_thread_root_info(entries: &[PasteIndex], uucp_dir: &str) -> Vec<ThreadCacheRootEntry> {
    let entries_by_id: HashMap<String, PasteIndex> = entries
        .iter()
        .map(|entry| (entry.id.clone(), entry.clone()))
        .collect();
    let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();

    for entry in entries {
        if let Some(parent) = entry_reply_to(entry, uucp_dir) {
            children_by_parent
                .entry(parent)
                .or_default()
                .push(entry.id.clone());
        }
    }

    let roots: Vec<String> = entries
        .iter()
        .filter(|e| {
            if let Some(parent) = entry_reply_to(e, uucp_dir) {
                entries_by_id.contains_key(&parent)
            } else {
                true
            }
        })
        .map(|e| e.id.clone())
        .collect();

    let mut visited = std::collections::HashSet::new();
    let mut root_sizes: HashMap<String, usize> = HashMap::new();
    let mut root_max_times: HashMap<String, String> = HashMap::new();

    for root in &roots {
        if !visited.insert(root.clone()) {
            continue;
        }
        let mut stack = vec![root.clone()];
        let mut count = 0usize;
        let mut max_ts = String::new();
        while let Some(id) = stack.pop() {
            count += 1;
            if let Some(entry) = entries_by_id.get(&id) {
                if entry.timestamp > max_ts {
                    max_ts = entry.timestamp.clone();
                }
            }
            for child in children_by_parent.get(&id).into_iter().flatten() {
                if visited.insert(child.clone()) {
                    stack.push(child.clone());
                }
            }
        }
        root_sizes.insert(root.clone(), count);
        root_max_times.insert(root.clone(), max_ts);
    }

    roots
        .into_iter()
        .filter_map(|id| {
            let entry = entries_by_id.get(&id)?;
            Some(ThreadCacheRootEntry {
                id: entry.id.clone(),
                title: entry.title.clone(),
                description: entry.description.clone(),
                timestamp: entry.timestamp.clone(),
                size: entry.size,
                reply_count: *root_sizes.get(&id).unwrap_or(&1),
                last_timestamp: root_max_times
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| entry.timestamp.clone()),
            })
        })
        .collect()
}

/// A short icon for the arrival source. The log only tells us a label; the
/// icon just makes a row scannable at a glance, the label stays the truth.
fn client_icon(client: &str) -> &'static str {
    match client.trim().to_ascii_lowercase().as_str() {
        "browser" => "🌐",
        "curl" | "wget" | "httpie" => "⌨️",
        "python" | "python-urllib" | "python-requests" => "🐍",
        "node" | "node-fetch" | "axios" => "🟢",
        "pastebinit" => "📎",
        "" => "",
        _ => "📡",
    }
}

/// `via <client>` with the raw User-Agent on hover. Empty when the paste has no
/// log match, so unattributed rows stay quiet instead of guessing.
fn client_badge(client: &str, user_agent: &str) -> String {
    if client.trim().is_empty() {
        return String::new();
    }
    format!(
        r#" <span class="via" title="{}">{} via {}</span>"#,
        html_escape(user_agent),
        client_icon(client),
        html_escape(client)
    )
}

fn render_paste_entry(e: &PasteIndex, base_path: &str) -> String {
    let display_title = if e.title == "untitled" || e.title.is_empty() {
        e.description.as_deref().unwrap_or("untitled")
    } else {
        &e.title
    };
    let author = if e.author.trim().is_empty() {
        String::new()
    } else {
        format!(
            " <span style=\"color:#0a0\">✍️ {}</span>",
            html_escape(&e.author)
        )
    };
    let client = client_badge(&e.client, &e.user_agent);
    let tags = if !e.keywords.is_empty() {
        format!(
            " <span style=\"color:#666;font-size:11px\">[{}]</span>",
            e.keywords
                .iter()
                .map(|k| html_escape(k))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        String::new()
    };
    format!(
        r#"<div style="border-bottom:1px solid #333;padding:10px"><a href="{}/paste/{}">{}</a>{}{}{} <span style="color:#666">{}</span> <a href="{}/thread/{}" style="font-size:12px">Thread</a></div>"#,
        base_path,
        html_escape(&e.id),
        html_escape(display_title),
        author,
        client,
        tags,
        html_escape(&e.timestamp),
        base_path,
        html_escape(&e.id)
    )
}

fn render_search_result_entry(r: &SearchResult, base_path: &str) -> String {
    let display_title = if r.title.is_empty() {
        r.description.as_deref().unwrap_or(&r.id)
    } else {
        &r.title
    };
    let excerpt = if r.excerpt.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="excerpt">{}</div>"#, html_escape(&r.excerpt))
    };
    format!(
        r#"<div style="border-bottom:1px solid #333;padding:10px"><a href="{}/paste/{}">{}</a> <span style="color:#666">{} · {} · {}</span>{}</div>"#,
        base_path,
        html_escape(&r.id),
        html_escape(display_title),
        html_escape(&r.timestamp),
        format_size(r.size as u64),
        html_escape(&r.match_type),
        excerpt
    )
}

/// /browse takes a form, not a prompt: every filter is a query parameter, so a
/// narrowed view is a URL that can be linked, bookmarked and replayed.
#[derive(Debug, Default, serde::Deserialize)]
pub struct BrowseParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    tag: String,
    /// How the paste arrived: `browser`, `curl`, `python`, … (from the logs).
    #[serde(default)]
    client: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    per: Option<usize>,
    /// The old filter bar's `field:value|field:value` string. Still parsed, so a
    /// bookmark the old page made narrows the same way it did.
    #[serde(default)]
    filter: String,
}

/// The day part of a timestamp, digits only: `2026-12-01` and `20261201` are the
/// same day, and anything with no digits is no bound at all.
fn browse_digits(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(8)
        .collect()
}

fn browse_clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// `20261203_144557_rh_humans…` reads as `2026-12-03 14:45`.
fn browse_stamp(timestamp: &str) -> String {
    let digits = browse_digits(timestamp);
    if digits.len() != 8 {
        return timestamp.to_string();
    }
    let day = format!("{}-{}-{}", &digits[..4], &digits[4..6], &digits[6..8]);
    let time: String = timestamp
        .split_once('_')
        .map(|(_, rest)| rest.chars().take(4).collect())
        .unwrap_or_default();
    if time.len() == 4 && time.chars().all(|c| c.is_ascii_digit()) {
        format!("{day} {}:{}", &time[..2], &time[2..])
    } else {
        day
    }
}

/// A date input wants `YYYY-MM-DD`; the filter keeps digits.
fn browse_date_input(digits: &str) -> String {
    if digits.len() == 8 {
        format!("{}-{}-{}", &digits[..4], &digits[4..6], &digits[6..8])
    } else {
        String::new()
    }
}

/// The filters as the page applies them. Every field that is set has to match,
/// which is what lets the form's fields be combined: the old single `filter`
/// string was one field at a time, so nothing that used it gets wider.
#[derive(Debug, Default)]
struct BrowseFilter {
    q: String,
    author: String,
    client: String,
    name: String,
    tags: Vec<String>,
    date: String,
    from_digits: String,
    to_digits: String,
}

impl BrowseFilter {
    fn from_params(params: &BrowseParams) -> Self {
        let mut filter = BrowseFilter {
            q: params.q.trim().to_lowercase(),
            author: params.author.trim().to_string(),
            client: params.client.trim().to_string(),
            name: String::new(),
            tags: if params.tag.trim().is_empty() {
                Vec::new()
            } else {
                vec![params.tag.trim().to_lowercase()]
            },
            date: String::new(),
            from_digits: browse_digits(&params.from),
            to_digits: browse_digits(&params.to),
        };
        for part in params.filter.split('|') {
            let Some((field, value)) = part.split_once(':') else {
                continue;
            };
            let (field, value) = (field.trim().to_lowercase(), value.trim().to_lowercase());
            if value.is_empty() {
                continue;
            }
            match field.as_str() {
                "date" => filter.date = browse_digits(&value),
                "author" => filter.author = value,
                "name" => filter.name = value,
                "tags" | "kw" => filter.tags.push(value),
                _ => {}
            }
        }
        filter
    }

    fn matches(&self, e: &PasteIndex) -> bool {
        if !self.q.is_empty() {
            let hit = e.title.to_lowercase().contains(&self.q)
                || e.description
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&self.q)
                || e.keywords.join(" ").to_lowercase().contains(&self.q)
                || e.id.to_lowercase().contains(&self.q)
                || e.author.to_lowercase().contains(&self.q);
            if !hit {
                return false;
            }
        }
        if !self.author.is_empty() && !e.author.eq_ignore_ascii_case(&self.author) {
            return false;
        }
        if !self.client.is_empty() && !e.client.eq_ignore_ascii_case(&self.client) {
            return false;
        }
        if !self.name.is_empty()
            && !(e.title.to_lowercase().contains(&self.name)
                || e.filename.to_lowercase().contains(&self.name))
        {
            return false;
        }
        if !self.tags.is_empty() {
            let tags: Vec<String> = e.keywords.iter().map(|k| k.to_lowercase()).collect();
            let hit = self
                .tags
                .iter()
                .any(|want| tags.iter().any(|tag| tag.contains(want)));
            if !hit {
                return false;
            }
        }
        let date = browse_digits(&e.timestamp);
        if !self.date.is_empty() && !date.contains(&self.date) {
            return false;
        }
        if !self.from_digits.is_empty() && date.as_str() < self.from_digits.as_str() {
            return false;
        }
        if !self.to_digits.is_empty() && date.as_str() > self.to_digits.as_str() {
            return false;
        }
        true
    }
}

/// Values with counts, most common first: the facets are read off the spool, so
/// the page offers the authors and tags that exist rather than a guessed list.
fn browse_facets<I: Iterator<Item = String>>(values: I, limit: usize) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for value in values {
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        *counts.entry(value).or_insert(0) += 1;
    }
    let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    pairs.truncate(limit);
    pairs
}

/// The current parameters with some keys replaced (`""` removes a key), in a
/// stable order so a link is the same string every time it is rendered.
fn browse_query(params: &BrowseParams, overrides: &[(&str, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, value) in [
        ("q", &params.q),
        ("author", &params.author),
        ("tag", &params.tag),
        ("client", &params.client),
        ("from", &params.from),
        ("to", &params.to),
        ("sort", &params.sort),
        ("filter", &params.filter),
    ] {
        let value = value.trim();
        if !value.is_empty() {
            out.push((key.to_string(), value.to_string()));
        }
    }
    if let Some(per) = params.per {
        out.push(("per".to_string(), per.to_string()));
    }
    for (key, value) in overrides {
        out.retain(|(existing, _)| existing != key);
        if !value.is_empty() {
            out.push(((*key).to_string(), value.clone()));
        }
    }
    out
}

fn browse_url(base_path: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        return format!("{base_path}/browse");
    }
    let pairs: Vec<String> = query
        .iter()
        .map(|(key, value)| format!("{}={}", key, urlencoding::encode(value)))
        .collect();
    format!("{base_path}/browse?{}", pairs.join("&"))
}

fn browse_with(base_path: &str, params: &BrowseParams, key: &str, value: &str) -> String {
    browse_url(base_path, &browse_query(params, &[(key, value.to_string())]))
}

fn render_browse_row(e: &PasteIndex, base_path: &str, params: &BrowseParams) -> String {
    let fallback = e.description.as_deref().unwrap_or(&e.id);
    let raw_title = if e.title.trim().is_empty() || e.title == "untitled" {
        fallback
    } else {
        e.title.as_str()
    };
    let mut meta: Vec<String> = Vec::new();
    if !e.author.trim().is_empty() {
        meta.push(format!(
            "<a href=\"{}\">✍️ {}</a>",
            html_escape(&browse_with(base_path, params, "author", &e.author)),
            html_escape(&e.author)
        ));
    }
    if !e.client.trim().is_empty() {
        meta.push(format!(
            "<a class=\"via\" title=\"{}\" href=\"{}\">{} via {}</a>",
            html_escape(&e.user_agent),
            html_escape(&browse_with(base_path, params, "client", &e.client)),
            client_icon(&e.client),
            html_escape(&e.client)
        ));
    }
    meta.push(format!("<span>{}</span>", html_escape(&browse_stamp(&e.timestamp))));
    meta.push(format!("<span>{}</span>", format_size(e.size as u64)));
    let tags: String = e
        .keywords
        .iter()
        .take(6)
        .map(|tag| {
            format!(
                "<a class=\"tag\" href=\"{}\">#{}</a>",
                html_escape(&browse_with(base_path, params, "tag", tag)),
                html_escape(tag)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let description = e.description.as_deref().unwrap_or("").trim().to_string();
    let description_html = if description.is_empty() || description == raw_title {
        String::new()
    } else {
        format!(
            "<div class=\"desc\">{}</div>",
            html_escape(&browse_clip(&description, 220))
        )
    };
    format!(
        "<article class=\"row\"><h3><a href=\"{base}/paste/{id}\">{title}</a></h3>{description}<div class=\"meta\">{meta}</div><div class=\"rowend\">{tags}<span class=\"links\"><a href=\"{base}/thread/{id}\">thread</a><a href=\"{base}/raw/{id}\">raw</a></span></div></article>",
        base = base_path,
        id = html_escape(&e.id),
        title = html_escape(&browse_clip(raw_title, 120)),
        description = description_html,
        meta = meta.join(" "),
        tags = tags,
    )
}

fn render_browse_pager(
    base_path: &str,
    params: &BrowseParams,
    page: usize,
    pages: usize,
    first: usize,
    last: usize,
    filtered: usize,
) -> String {
    let mut html = String::from("<div class=\"pager\">");
    html.push_str(&format!(
        "<span class=\"range\">{}–{} of {filtered}</span>",
        first + 1,
        last
    ));
    if pages > 1 {
        let mut number = |label: &str, target: usize, current: bool| -> String {
            if current {
                format!("<span class=\"cur\">{label}</span>")
            } else {
                format!(
                    "<a href=\"{}\">{label}</a>",
                    html_escape(&browse_with(base_path, params, "page", &target.to_string()))
                )
            }
        };
        if page > 1 {
            html.push_str(&number("← prev", page - 1, false));
        }
        let from = page.saturating_sub(2).max(1);
        let to = (page + 2).min(pages);
        if from > 1 {
            html.push_str(&number("1", 1, page == 1));
            if from > 2 {
                html.push_str("<span class=\"gap\">…</span>");
            }
        }
        for target in from..=to {
            let label = target.to_string();
            html.push_str(&number(&label, target, target == page));
        }
        if to < pages {
            if to + 1 < pages {
                html.push_str("<span class=\"gap\">…</span>");
            }
            html.push_str(&number(&pages.to_string(), pages, page == pages));
        }
        if page < pages {
            html.push_str(&number("next →", page + 1, false));
        }
    }
    html.push_str("</div>");
    html
}

const BROWSE_CSS: &str = r#"
body{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;max-width:1180px;margin:0 auto;padding:22px;background:#0a0a0a;color:#c8c8d2}
a{color:#5fd7ff;text-decoration:none}a:hover{text-decoration:underline}
nav a{margin-right:12px}
h1{margin:14px 0 6px;font-size:20px;color:#0f0}
form.bar{background:#111;border:1px solid #1f4d1f;border-radius:8px;padding:12px;display:flex;flex-wrap:wrap;gap:10px;align-items:flex-end;margin:12px 0}
form.bar label{display:flex;flex-direction:column;gap:4px;font-size:11px;color:#7a7a88}
input,select{background:#0a0a0a;color:#e8e8ea;border:1px solid #2a2a31;border-radius:4px;padding:6px;font:inherit}
input[name=q]{min-width:260px}
button{background:#0f0;color:#000;border:none;border-radius:4px;padding:7px 14px;font-weight:bold;cursor:pointer}
.reset{align-self:center;font-size:12px;color:#7a7a88}
.count{color:#7a7a88;font-size:12px;margin:10px 0}
.cols{display:grid;grid-template-columns:230px 1fr;gap:20px;align-items:start}
@media (max-width:900px){.cols{grid-template-columns:1fr}}
aside section{margin-bottom:18px}
aside h2{font-size:11px;letter-spacing:.08em;text-transform:uppercase;color:#6f6f7c;margin:0 0 6px}
.chip{display:inline-flex;gap:6px;align-items:center;background:#141418;border:1px solid #2a2a31;border-radius:999px;padding:3px 9px;margin:0 4px 6px 0;font-size:11.5px;color:#b9b9c6}
.chip b{color:#6f6f7c;font-weight:normal}
.tag{display:inline-block;background:#111a11;border:1px solid #1f4d1f;border-radius:3px;padding:1px 6px;margin:2px 4px 0 0;font-size:11px;color:#7ad17a}
.row{border-bottom:1px solid #1c1c22;padding:12px 2px}
.row h3{margin:0 0 3px;font-size:14.5px;font-weight:600;line-height:1.35}
.row h3 a{color:#e8e8ea}
.desc{color:#8d8d99;font-size:12.5px;margin:2px 0 5px}
.meta{color:#6f6f7c;font-size:11.5px}
.meta a{color:#7ad17a}
.meta .via{color:#b58cff}
.meta .via:hover{color:#5fd7ff}
.rowend{display:flex;justify-content:space-between;gap:10px;align-items:baseline;margin-top:6px;flex-wrap:wrap}
.links a{color:#4f4f5c;font-size:11px;margin-left:10px}
.links a:hover{color:#5fd7ff}
.pager{display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin:20px 0;font-size:12px}
.pager .range{color:#6f6f7c;margin-right:8px}
.pager a,.pager .cur,.pager .gap{padding:3px 8px;border:1px solid #2a2a31;border-radius:4px}
.pager .cur{background:#0f0;color:#000;border-color:#0f0;font-weight:bold}
.pager .gap{border-color:transparent}
.empty{color:#8d8d99;padding:24px 0}
"#;

struct BrowsePage<'a> {
    base_path: &'a str,
    params: &'a BrowseParams,
    filter: &'a BrowseFilter,
    rows: String,
    note: String,
    authors: &'a [(String, usize)],
    tags: &'a [(String, usize)],
    /// How pastes arrived, counted from the nginx log enrichment.
    clients: &'a [(String, usize)],
    page: usize,
    pages: usize,
    per: usize,
    first: usize,
    last: usize,
    filtered: usize,
}

fn render_browse_page(view: &BrowsePage) -> String {
    let base_path = view.base_path;
    let params = view.params;
    let mut facets = String::new();
    for (title, key, list) in [
        ("Authors", "author", view.authors),
        ("Tags", "tag", view.tags),
    ] {
        facets.push_str(&format!("<section><h2>{title}</h2>"));
        if list.is_empty() {
            facets.push_str("<span class=\"count\">none</span>");
        }
        for (name, count) in list {
            facets.push_str(&format!(
                "<a class=\"chip\" href=\"{}\">{} <b>{count}</b></a>",
                html_escape(&browse_with(base_path, params, key, name)),
                html_escape(name)
            ));
        }
        facets.push_str("</section>");
    }
    facets.push_str("<section><h2>Arrived via</h2>");
    if view.clients.is_empty() {
        facets.push_str("<span class=\"count\">none yet</span>");
    }
    for (name, count) in view.clients {
        facets.push_str(&format!(
            "<a class=\"chip\" href=\"{}\">{} {} <b>{count}</b></a>",
            html_escape(&browse_with(base_path, params, "client", name)),
            client_icon(name),
            html_escape(name)
        ));
    }
    facets.push_str("</section>");

    let sort = match params.sort.trim() {
        "" => "newest",
        other => other,
    };
    let mut sort_options = String::new();
    for (value, label) in [
        ("newest", "newest first"),
        ("oldest", "oldest first"),
        ("title", "title A→Z"),
        ("size", "largest first"),
        ("tags", "most tags"),
    ] {
        sort_options.push_str(&format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == sort { " selected" } else { "" }
        ));
    }
    let mut per_options = String::new();
    for value in [25usize, 50, 100, 200] {
        per_options.push_str(&format!(
            "<option value=\"{value}\"{}>{value}</option>",
            if value == view.per { " selected" } else { "" }
        ));
    }

    let mut author_list = String::new();
    for (name, _) in view.authors {
        author_list.push_str(&format!("<option value=\"{}\">", html_escape(name)));
    }
    let mut tag_list = String::new();
    for (name, _) in view.tags {
        tag_list.push_str(&format!("<option value=\"{}\">", html_escape(name)));
    }
    let mut client_options = String::from("<option value=\"\">any</option>");
    for (name, _) in view.clients {
        client_options.push_str(&format!(
            "<option value=\"{}\"{}>{} {}</option>",
            html_escape(name),
            if name.eq_ignore_ascii_case(params.client.trim()) {
                " selected"
            } else {
                ""
            },
            client_icon(name),
            html_escape(name)
        ));
    }

    let results = if view.rows.is_empty() {
        format!(
            "<p class=\"empty\">Nothing in the spool matches this. <a href=\"{base_path}/browse\">Clear the filters</a>.</p>"
        )
    } else {
        view.rows.clone()
    };
    let pager = render_browse_pager(
        base_path,
        params,
        view.page,
        view.pages,
        view.first,
        view.last,
        view.filtered,
    );

    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Browse pastes</title><style>{css}</style></head><body>
<nav><a href="{base}/">🏠 home</a><a href="{base}/search">🔍 search</a><a href="{base}/tiles">🧩 tiles</a><a href="{base}/threads">🧵 threads</a><a href="{base}/priority">📋 queue</a><a href="{base}/vaicu">🧭 vaicu desk</a></nav>
<h1>Browse pastes</h1>
<form class="bar" method="get" action="{base}/browse">
  <label>Search<input name="q" value="{q}" placeholder="title, description, tag, id or author"></label>
  <label>Author<input name="author" value="{author}" list="browse-authors" placeholder="any"><datalist id="browse-authors">{author_list}</datalist></label>
  <label>Tag<input name="tag" value="{tag}" list="browse-tags" placeholder="any"><datalist id="browse-tags">{tag_list}</datalist></label>
  <label>Arrived via<select name="client">{client_options}</select></label>
  <label>From<input type="date" name="from" value="{from}"></label>
  <label>To<input type="date" name="to" value="{to}"></label>
  <label>Sort<select name="sort">{sort_options}</select></label>
  <label>Per page<select name="per">{per_options}</select></label>
  <button type="submit">Apply</button>
  <a class="reset" href="{base}/browse">reset</a>
</form>
<div class="count">{note}</div>
<div class="cols">
  <aside>{facets}</aside>
  <main>{results}{pager}</main>
</div>
</body></html>"#,
        css = BROWSE_CSS,
        base = base_path,
        q = html_escape(&params.q),
        author = html_escape(&params.author),
        tag = html_escape(&params.tag),
        from = browse_date_input(&view.filter.from_digits),
        to = browse_date_input(&view.filter.to_digits),
        author_list = author_list,
        tag_list = tag_list,
        client_options = client_options,
        sort_options = sort_options,
        per_options = per_options,
        note = html_escape(&view.note),
        facets = facets,
        results = results,
        pager = pager,
    )
}

/// GET /browse — the post browser.
#[utoipa::path(
    get,
    path = concat!(env!("BASE_PATH"), "/browse"),
    params(
        ("q" = Option<String>, Query, description = "Text in title, description, tags, id or author"),
        ("author" = Option<String>, Query, description = "Author, exactly"),
        ("tag" = Option<String>, Query, description = "A keyword the paste carries"),
        ("client" = Option<String>, Query, description = "How it arrived: browser | curl | python | …"),
        ("from" = Option<String>, Query, description = "Earliest day, YYYY-MM-DD"),
        ("to" = Option<String>, Query, description = "Latest day, YYYY-MM-DD"),
        ("sort" = Option<String>, Query, description = "newest | oldest | title | size | tags"),
        ("page" = Option<usize>, Query, description = "1-based page"),
        ("per" = Option<usize>, Query, description = "Pastes per page, 10..200"),
        ("filter" = Option<String>, Query, description = "The old field:value|field:value string"),
    ),
    responses((status = 200, description = "Browse HTML"))
)]
pub async fn browse(query: web::Query<BrowseParams>) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let uucp_dir = env::var("UUCP_SPOOL")
        .unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let mut entries = read_index_entries(&uucp_dir);
    let total = entries.len();

    // Facets come from the whole spool, not from the filtered set: a list that
    // only offers what already matches cannot be used to widen a search.
    let authors = browse_facets(entries.iter().map(|e| e.author.clone()), 14);
    let tags = browse_facets(entries.iter().flat_map(|e| e.keywords.iter().cloned()), 28);
    let clients = browse_facets(entries.iter().map(|e| e.client.clone()), 8);

    let filter = BrowseFilter::from_params(&query);
    entries.retain(|e| filter.matches(e));
    let filtered = entries.len();

    match query.sort.trim() {
        "oldest" => entries.sort_by(|a, b| a.timestamp.cmp(&b.timestamp)),
        "title" => entries.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| b.timestamp.cmp(&a.timestamp))
        }),
        "size" => entries.sort_by(|a, b| b.size.cmp(&a.size)),
        "tags" => entries.sort_by(|a, b| b.keywords.len().cmp(&a.keywords.len())),
        _ => entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp)),
    }

    let per = query.per.unwrap_or(50).clamp(10, 200);
    let pages = filtered.div_ceil(per).max(1);
    let page = query.page.unwrap_or(1).clamp(1, pages);
    let first = ((page - 1) * per).min(filtered);
    let last = (first + per).min(filtered);
    let rows: String = entries[first..last]
        .iter()
        .map(|entry| render_browse_row(entry, &base_path, &query))
        .collect();

    let mut note = if filtered == total {
        format!("{total} {}", if total == 1 { "paste" } else { "pastes" })
    } else {
        format!("{filtered} of {total} pastes")
    };
    let mut narrowed: Vec<String> = Vec::new();
    if !filter.q.is_empty() {
        narrowed.push(format!("text \"{}\"", filter.q));
    }
    if !filter.author.is_empty() {
        narrowed.push(format!("author {}", filter.author));
    }
    if !filter.client.is_empty() {
        narrowed.push(format!("arrived via {}", filter.client));
    }
    if !filter.tags.is_empty() {
        narrowed.push(format!("tag {}", filter.tags.join(", ")));
    }
    if !filter.name.is_empty() {
        narrowed.push(format!("name {}", filter.name));
    }
    if !filter.date.is_empty() {
        narrowed.push(format!("day {}", filter.date));
    }
    if !filter.from_digits.is_empty() || !filter.to_digits.is_empty() {
        let from = if filter.from_digits.is_empty() {
            "any".to_string()
        } else {
            browse_date_input(&filter.from_digits)
        };
        let to = if filter.to_digits.is_empty() {
            "any".to_string()
        } else {
            browse_date_input(&filter.to_digits)
        };
        narrowed.push(format!("{from} → {to}"));
    }
    if !narrowed.is_empty() {
        note.push_str(&format!(" — {}", narrowed.join(" · ")));
    }

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(render_browse_page(&BrowsePage {
            base_path: &base_path,
            params: &query,
            filter: &filter,
            rows,
            note,
            authors: &authors,
            tags: &tags,
            clients: &clients,
            page,
            pages,
            per,
            first,
            last,
            filtered,
        })))
}

/// Helper: extract raw paste content from a stored paste file
/// The stored format wraps content with metadata headers and sheaf RDFa.
fn read_paste_content_by_id(paste_id: &str) -> Option<String> {
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    // A CID permalink (bafk...) names a stored paste by its filename token.
    let resolved = resolve_cid_alias(&uucp_dir, paste_id);
    read_index_entries(&uucp_dir)
        .into_iter()
        .find(|e| e.id == resolved)
        .and_then(|e| read_paste_content(&e.uucp_path))
        .or_else(|| read_paste_content(&format!("{}/{}.txt", uucp_dir, resolved)))
}

/// The paste a CID permalink names.
///
/// The stored filename carries the CID's token, so the paste is found by
/// looking at names; only pastes written before that existed still need a
/// `<cid>.cid` sidecar to answer.
fn resolve_cid_alias(uucp_dir: &str, paste_id: &str) -> String {
    if let Some(id) = crate::ipfs::paste_id_for_cid(Path::new(uucp_dir), paste_id) {
        return id;
    }
    match std::fs::read_to_string(format!("{}/{}.cid", uucp_dir, paste_id)) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => paste_id.to_string(),
    }
}

fn resolve_split_content(body: &serde_json::Value) -> std::result::Result<String, HttpResponse> {
    let paste_id = body
        .get("paste_id")
        .and_then(|v| v.as_str())
        .or_else(|| body.get("id").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(paste_id) = paste_id {
        return read_paste_content_by_id(paste_id).ok_or_else(|| {
            HttpResponse::BadRequest().json(serde_json::json!({
                "error": format!("paste content unavailable for id: {}", paste_id)
            }))
        });
    }

    body.get("content")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HttpResponse::BadRequest()
                .json(serde_json::json!({"error": "missing content or paste_id"}))
        })
}

pub(crate) fn read_paste_content(uucp_path: &str) -> Option<String> {
    let raw = fs::read_to_string(uucp_path).ok()?;
    // The format is:
    // --- id ---\n
    // Title: ...\n
    // Keywords: ...\n
    // CID: ...\n
    // Witness: ...\n
    // IPFS: ...\n
    // DASL: ...\n
    // Reply-To: ...\n
    // {sheaf_header}\n\n
    // {content}\n\n
    // {sheaf_rdfa}\n
    if let Some(body_start) = raw.find("\n\n") {
        let header = &raw[..body_start];
        if let Some(sheaf_rel) = header.find("Sheaf:") {
            let sheaf_start = sheaf_rel;
            let mut content_start = raw[sheaf_start..]
                .find('\n')
                .map(|line_end| sheaf_start + line_end + 1)
                .unwrap_or(raw.len());
            if raw[content_start..].starts_with('\n') {
                content_start += 1;
            }
            // The footer is the sheaf's RDFa, stored HTML-escaped
            // (Section::to_rdfa writes &lt;div typeof="erdfa:SheafSection...).
            // Cut at that, not at a bare "<div": a paste's own text may
            // contain HTML without being the footer.
            if let Some(rdfa_start) = raw[content_start..].find("&lt;div typeof=\"erdfa:SheafSection") {
                return Some(
                    raw[content_start..content_start + rdfa_start]
                        .trim()
                        .to_string(),
                );
            }
            return Some(raw[content_start..].trim().to_string());
        }

        if let Some(body_start2) = raw[body_start + 2..].find("\n\n") {
            let content_start = body_start + 2 + body_start2 + 2;
            if let Some(rdfa_start) = raw[content_start..].find("&lt;div typeof=\"erdfa:SheafSection") {
                return Some(
                    raw[content_start..content_start + rdfa_start]
                        .trim()
                        .to_string(),
                );
            }
            return Some(raw[content_start..].trim().to_string());
        }
        return Some(raw[body_start + 2..].trim().to_string());
    }

    Some(raw.trim().to_string())
}

// The hit type lives in `search_core` (no actix, no fs) so the same struct
// serialises from the server, the Tantivy and Postgres backends and the wasm
// build. Re-exported here because every existing call site says `handlers::`.
pub use crate::search_core::SearchResult;

/// GET /api/search?q=... - JSON search API, searches both metadata and paste content
/// CLI usage: curl 'http://localhost:8090/api/search?q=CL(15,0,0)'
/// Optional: &content=0 to skip content search (metadata only, faster)
/// Optional: &limit=N to control result count (default: 50)
/// Parse query string manually from the raw URI (handles `(`, `)`, etc.)
/// Parse query string manually from the raw URI (handles `(`, `)`, etc.)
fn parse_query_param(uri: &str, key: &str) -> Option<String> {
    let uri = if let Some(idx) = uri.find('?') {
        &uri[idx + 1..]
    } else {
        uri
    };
    for pair in uri.split('&') {
        let mut parts = pair.splitn(2, '=');
        let k = parts.next().unwrap_or("").trim();
        if k == key {
            let v = parts.next().unwrap_or("").trim().to_string();
            if v.contains('%') || v.contains('+') {
                return Some(percent_decode(&v));
            }
            return Some(v);
        }
    }
    None
}

/// Decode an application/x-www-form-urlencoded value: `+` is a space,
/// `%HH` is the byte 0xHH.  Invalid escapes are left as they are, so a
/// stray percent sign cannot lose data.  (The old fixed replacement
/// table missed %3A and every escape it did not know, which made
/// /api/search unable to find text containing colons or any other
/// unlisted character.)
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// Term splitting, matching and excerpting are shared with the wasm build.
use crate::search_core::{best_excerpt, search_terms, terms_match, Mode};


/// Which sources a query reads. All four by default; `sources=` names them
/// and `dirs=0` (what the MCP server sends) switches the document source off
/// for a caller that wants pastes alone.
#[derive(Debug, Clone, Copy, Default)]
struct Sources {
    paste: bool,
    doc: bool,
    git: bool,
    chat: bool,
}

impl Sources {
    fn parse(uri: &str) -> Self {
        let mut sources = match parse_query_param(uri, "sources") {
            Some(list) => {
                let mut sources = Sources::default();
                for name in list.split(',').map(str::trim) {
                    match name {
                        "paste" | "pastes" | "post" | "posts" => sources.paste = true,
                        "doc" | "docs" => sources.doc = true,
                        "git" | "repos" => sources.git = true,
                        "chat" | "chats" | "logs" => sources.chat = true,
                        _ => {}
                    }
                }
                sources
            }
            None => Sources {
                paste: true,
                doc: true,
                git: true,
                chat: true,
            },
        };
        // `dirs=` is what the MCP server sends. Before the other three
        // sources existed it meant "the archive, plus documents if `1`", so
        // that is what it still means here: a legacy caller gets the answer it
        // got, and `sources=` is how a caller asks for more.
        if let Some(dirs) = parse_query_param(uri, "dirs") {
            if parse_query_param(uri, "sources").is_none() {
                sources.git = false;
                sources.chat = false;
            }
            sources.doc = dirs != "0";
        }
        sources
    }
}

/// GET /api/search?q=... - JSON search API, searches both metadata and paste content
/// CLI usage: curl 'http://localhost:8090/api/search?q=CL(15,0,0)'
/// Optional: &mode=phrase|all|any
/// Optional: &scope=all|metadata|content
/// Optional: &sources=paste,doc,git,chat — the default, with `limit` each
/// Optional: &dirs=0|1 — legacy switch for the document source
/// Optional: &limit=N to control result count per source (default: 50)
pub async fn api_search(
    req: HttpRequest,
    pool: web::Data<deadpool_postgres::Pool>,
) -> Result<HttpResponse> {
    let uri = req.uri().to_string();
    let q = parse_query_param(&uri, "q").unwrap_or_default();
    if q.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "Missing query parameter: q",
            "usage": "curl 'http://localhost:8090/api/search?q=<query>'"
        })));
    }

    let limit = parse_query_param(&uri, "limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let mode = Mode::parse(&parse_query_param(&uri, "mode").unwrap_or_else(|| "phrase".to_string()));
    let scope =
        crate::search_core::Scope::parse(&parse_query_param(&uri, "scope").unwrap_or_else(|| "all".to_string()));
    let sources = Sources::parse(&uri);

    // No external search service and no database are needed: the spool answers
    // by default, and `SEARCH_BACKEND=tantivy|postgres` opts into an index that
    // still degrades to the spool if it cannot answer.
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let query = crate::search_core::Query {
        text: q.clone(),
        mode,
        scope,
        limit,
    };
    let outcome = if sources.paste {
        crate::search::run(&uucp_dir, &query, pool.get_ref()).await
    } else {
        crate::search::Outcome {
            results: Vec::new(),
            backend: "none",
            fallback: None,
            bodies_scanned: 0,
            truncated: false,
        }
    };

    // The other three sources read files on disk, so their work runs off the
    // reactor: a git walk must not hold an actix worker while it reads.
    let config = crate::search_config::load();
    let asked = q.clone();
    let extra = web::block(move || {
        let mut results: Vec<crate::search_core::SearchResult> = Vec::new();
        let mut counts = serde_json::Map::new();
        let mut truncated = false;
        let mut git_indexed = 0usize;

        if sources.doc {
            let answer = crate::search_sources::docs(
                &config.docs,
                &asked,
                mode,
                scope,
                limit,
                &config.budgets,
            );
            truncated |= answer.truncated;
            counts.insert("doc".into(), answer.results.len().into());
            results.extend(answer.results);
        }
        if sources.chat {
            let answer = crate::search_sources::chats(
                &config.chats,
                &asked,
                mode,
                scope,
                limit,
                &config.budgets,
            );
            truncated |= answer.truncated;
            counts.insert("chat".into(), answer.results.len().into());
            results.extend(answer.results);
        }
        if sources.git {
            let (answer, cut, indexed) =
                crate::search_sources::git(&asked, mode, scope, limit, &config.budgets);
            truncated |= cut;
            git_indexed = indexed;
            counts.insert("git".into(), answer.len().into());
            results.extend(answer);
        }
        (results, counts, truncated, git_indexed)
    })
    .await
    .map_err(|error| actix_web::error::ErrorInternalServerError(format!("search sources: {error}")))?;

    let (extra_results, mut counts, extra_truncated, git_indexed) = extra;
    counts.insert("paste".into(), outcome.results.len().into());

    let mut results = outcome.results;
    results.extend(extra_results);

    let mut sources_json: Vec<&str> = Vec::new();
    if sources.paste {
        sources_json.push("paste");
    }
    if sources.doc {
        sources_json.push("doc");
    }
    if sources.chat {
        sources_json.push("chat");
    }
    if sources.git {
        sources_json.push("git");
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": &q,
        "mode": mode.as_str(),
        "scope": scope.as_str(),
        "sources": sources_json,
        "counts": serde_json::Value::Object(counts),
        "git_indexed": git_indexed,
        "backend": outcome.backend,
        "fallback": outcome.fallback,
        // The spool backend scans paste bodies; these say how much it read and
        // whether the budget stopped it short.
        "bodies_scanned": outcome.bodies_scanned,
        "truncated": outcome.truncated || extra_truncated,
        "total": results.len(),
        "limit": limit,
        "results": results,
    })))
}

fn paste_search_results(
    req: &HttpRequest,
    default_limit: usize,
    require_q: bool,
) -> Result<Option<(String, String, String, usize, Vec<SearchResult>)>> {
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let uri = req.uri().to_string();
    let Some((raw_query, mode, scope, limit)) = parse_search_query(&uri, default_limit, require_q)
    else {
        return Ok(None);
    };
    let search_q = raw_query.to_lowercase();
    let terms = search_terms(&search_q);
    let mode_kind = Mode::parse(&mode);
    let entries = read_index_entries(&uucp_dir);
    let mut results: Vec<SearchResult> = Vec::new();

    for entry in entries.iter().rev() {
        if results.len() >= limit {
            break;
        }
        let metadata = format!(
            "{} {} {}",
            entry.title,
            entry.description.as_deref().unwrap_or(""),
            entry.keywords.join(" ")
        )
        .to_lowercase();
        let metadata_match = terms_match(&metadata, &terms, mode_kind);
        if scope == "metadata" && metadata_match {
            results.push(SearchResult {
                id: entry.id.clone(),
                title: entry.title.clone(),
                description: entry.description.clone(),
                keywords: entry.keywords.clone(),
                match_type: "metadata".to_string(),
                excerpt: String::new(),
                url: format!("/paste/{}", entry.id),
                timestamp: entry.timestamp.clone(),
                size: entry.size,
                source: Some("paste".to_string()),
                file_path: None,
            });
            continue;
        }
        if scope == "metadata" {
            continue;
        }
        if let Some(content) = read_paste_content(&entry.uucp_path) {
            let lower_content = content.to_lowercase();
            let content_match = terms_match(&lower_content, &terms, mode_kind);
            if metadata_match || content_match {
                let excerpt = if content_match {
                    best_excerpt(&content, &terms, 80)
                } else {
                    String::new()
                };
                results.push(SearchResult {
                    id: entry.id.clone(),
                    title: entry.title.clone(),
                    description: entry.description.clone(),
                    keywords: entry.keywords.clone(),
                    match_type: if metadata_match && content_match {
                        "metadata+content".to_string()
                    } else if metadata_match {
                        "metadata".to_string()
                    } else {
                        "content".to_string()
                    },
                    excerpt,
                    url: format!("/paste/{}", entry.id),
                    timestamp: entry.timestamp.clone(),
                    size: entry.size,
                    source: Some("paste".to_string()),
                    file_path: None,
                });
            }
        }
    }

    Ok(Some((search_q, mode, scope, limit, results)))
}

fn parse_search_query(
    uri: &str,
    default_limit: usize,
    require_q: bool,
) -> Option<(String, String, String, usize)> {
    let raw_query = parse_query_param(uri, "q").unwrap_or_default();
    if require_q && raw_query.is_empty() {
        return None;
    }
    let mode = parse_query_param(uri, "mode").unwrap_or_else(|| "phrase".to_string());
    let scope = parse_query_param(uri, "scope").unwrap_or_else(|| "all".to_string());
    let limit = parse_query_param(uri, "limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_limit)
        .min(200);
    Some((raw_query, mode, scope, limit))
}

pub async fn search_page() -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(crate::view::render_search(&base_path)))
}

/// GET /api/search-doc?path=<path> - View a doc file returned by search
/// CLI: curl 'http://localhost:8090/api/search-doc?path=/home/mdupont/DOCS/search/README.md'
pub async fn search_doc(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let uri = req.uri().to_string();
    let path = match parse_query_param(&uri, "path") {
        Some(p) if !p.is_empty() => p,
        _ => {
            return Ok(HttpResponse::BadRequest().json(serde_json::json!({
                "error": "Missing path parameter",
                "usage": "curl 'http://localhost:8090/api/search-doc?path=<filepath>'"
            })))
        }
    };

    // This route is what a doc or chat result's link points at, so it reads
    // exactly the files a search was configured to read — a result cannot be
    // edited into a read of anything else on the host.
    if !crate::search_config::under_roots(
        std::path::Path::new(&path),
        &crate::search_config::readable_roots(),
    ) {
        return Ok(HttpResponse::Forbidden().json(serde_json::json!({
            "error": "not under a configured search root",
            "path": path,
            "configure": format!("{}/search-config", base_path),
        })));
    }

    match fs::read_to_string(&path) {
        Ok(content) => {
            let ext = std::path::Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("txt")
                .to_string();
            let fname = std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("doc")
                .to_string();
            let html = format!(
                r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{} — Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:900px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;border-bottom:1px solid #333}}
pre{{background:#111;padding:15px;border:1px solid #333;overflow-x:auto;white-space:pre-wrap;word-wrap:break-word}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
code{{font-family:monospace}}
.meta{{color:#888;font-size:0.9em}}
</style></head><body>
<div class="nav"><a href="{base_path}/">🏠 Home</a> <a href="{base_path}/browse">📚 Browse</a> <a href="{base_path}/runner">🚀 Runner</a> <a href="{base_path}/api/search">🔍 Search</a> <a href="{base_path}/search-config">⚙️ Sources</a> <a href="{base_path}/tile/ipfs">📦 IPFS</a> <a href="{base_path}/tile/task-attachments">📋 Tasks</a> <a href="{base_path}/tile/sparql-query">🔍 SPARQL</a> <a href="{base_path}/tile/ipld-query">🔗 IPLD</a>
<a href="{base_path}/tile/nginx-fronts">🌐 Fronts</a></div>
<h1>📄 {}</h1>
<p class="meta">📁 {} <span style="float:right">{}</span></p>
<hr><pre><code>{}</code></pre>
</body></html>"#,
                // `{base_path}` is captured implicitly; only the positional
                // placeholders take arguments, in string order.
                fname, fname, path, ext, content
            );
            Ok(HttpResponse::Ok()
                .content_type("text/html; charset=utf-8")
                .body(html))
        }
        Err(e) => Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("Cannot read file: {}", e),
            "path": path,
        }))),
    }
}

#[derive(serde::Serialize)]
struct SimilarResult {
    id: String,
    title: String,
    description: Option<String>,
    keywords: Vec<String>,
    match_type: String,
    excerpt: String,
    url: String,
    timestamp: String,
    size: usize,
    score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_path: Option<String>,
}

fn similarity_terms(content: &str) -> Vec<String> {
    let mut terms = content
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() >= 4)
        .collect::<Vec<_>>();
    terms.sort();
    terms.dedup();
    terms
}

fn similarity_score(
    source_terms: &[String],
    source_keywords: &[String],
    source_ngrams: &[(String, usize)],
    entry: &PasteIndex,
    entry_content: Option<&str>,
) -> f64 {
    let entry_terms = similarity_terms(&format!(
        "{} {} {}",
        entry.title,
        entry.description.as_deref().unwrap_or(""),
        entry.keywords.join(" ")
    ));
    let entry_keywords_lc = entry
        .keywords
        .iter()
        .map(|k| k.to_lowercase())
        .collect::<Vec<_>>();
    let source_keywords_lc = source_keywords
        .iter()
        .map(|k| k.to_lowercase())
        .collect::<Vec<_>>();

    let keyword_score = source_keywords_lc
        .iter()
        .filter(|k| entry_keywords_lc.contains(k))
        .count() as f64
        * 3.0;
    let metadata_score = source_terms
        .iter()
        .filter(|term| entry_terms.contains(term))
        .count() as f64
        * 2.0;

    let source_ngram_counts: HashMap<String, usize> = source_ngrams
        .iter()
        .map(|(term, count)| (term.to_lowercase(), *count))
        .collect();
    let mut ngram_score = 0.0;
    for (term, count) in source_ngram_counts {
        if let Some((_, entry_count)) = entry.ngrams.iter().find(|(t, _)| t == &term) {
            ngram_score += (*entry_count).min(count).min(3) as f64;
        }
    }

    let mut content_score = 0.0;
    if let Some(content) = entry_content {
        let lower_content = content.to_lowercase();
        for term in source_terms.iter().take(120) {
            if lower_content.contains(term) {
                content_score += 1.0;
                if content_score >= 25.0 {
                    break;
                }
            }
        }
    }

    keyword_score + metadata_score + ngram_score + content_score
}

/// GET /api/similar/{id} - Find similar pastes by searching the content of the given paste
/// CLI: curl 'http://localhost:8090/api/similar/20260514_143739'
pub async fn api_similar(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let id = path.into_inner();
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let index_file = format!("{}/index.jsonl", uucp_dir);
    let limit: usize = query
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(10)
        .min(50);

    let entries: Vec<PasteIndex> = fs::read_to_string(&index_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect();
    let Some(source) = entries.iter().find(|entry| entry.id == id) else {
        return Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("Paste {} not found", id)
        })));
    };

    let source_content = read_paste_content(&source.uucp_path)
        .or_else(|| read_paste_content(&format!("{}/{}.txt", uucp_dir, id)))
        .unwrap_or_default();
    let source_terms = similarity_terms(&format!(
        "{} {} {}",
        source.title,
        source.description.as_deref().unwrap_or(""),
        source_content
    ));
    let source_ngrams = tagging::extract_ngrams(&source_content, 3, 20);
    let mut results: Vec<SimilarResult> = Vec::new();

    for entry in entries.iter().rev() {
        if entry.id == id {
            continue;
        }
        let entry_content = read_paste_content(&entry.uucp_path)
            .or_else(|| read_paste_content(&format!("{}/{}.txt", uucp_dir, &entry.id)));
        let score = similarity_score(
            &source_terms,
            &source.keywords,
            &source_ngrams,
            entry,
            entry_content.as_deref(),
        );
        if score <= 0.0 {
            continue;
        }

        let best_term = source_terms
            .iter()
            .find(|term| {
                let metadata = format!(
                    "{} {} {}",
                    entry.title,
                    entry.description.as_deref().unwrap_or(""),
                    entry.keywords.join(" ")
                )
                .to_lowercase();
                metadata.contains(*term)
            })
            .cloned()
            .or_else(|| source_terms.first().cloned())
            .unwrap_or_default();
        let excerpt = entry_content
            .as_deref()
            .map(|content| best_excerpt(content, &[best_term.clone()], 80))
            .unwrap_or_default();

        results.push(SimilarResult {
            id: entry.id.clone(),
            title: entry.title.clone(),
            description: entry.description.clone(),
            keywords: entry.keywords.clone(),
            match_type: "similarity".to_string(),
            excerpt,
            url: format!("/paste/{}", entry.id),
            timestamp: entry.timestamp.clone(),
            size: entry.size,
            score,
            source: Some("paste".to_string()),
            file_path: None,
        });
    }

    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
    });
    results.truncate(limit);

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "source_id": &id,
        "total": results.len(),
        "results": results,
    })))
}

/// POST /api/bundle - Create a DAG-CBOR bundle from selected pastes
/// Body: {"pastes": ["id1","id2",...]}
/// CLI: curl -X POST http://localhost:8090/api/bundle -d '{"pastes":["id1","id2"]}' -H 'Content-Type: application/json'
pub async fn api_bundle(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let pastes = match body.get("pastes").and_then(|v| v.as_array()) {
        Some(arr) => arr,
        None => {
            return Ok(HttpResponse::BadRequest().json(serde_json::json!({
                "error": "Missing 'pastes' array",
                "usage": "curl -X POST ... -d '{\"pastes\":[\"id1\",\"id2\"]}'"
            })))
        }
    };

    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());

    // Collect all paste data
    let mut nodes: Vec<serde_json::Value> = Vec::new();
    for paste_id in pastes {
        let pid = paste_id.as_str().unwrap_or("");
        if pid.is_empty() {
            continue;
        }

        // Read from index
        let index_file = format!("{}/index.jsonl", uucp_dir);
        let entry: Option<PasteIndex> = fs::read_to_string(&index_file).ok().and_then(|s| {
            s.lines()
                .filter_map(|l| serde_json::from_str::<PasteIndex>(l).ok())
                .find(|e: &PasteIndex| e.id == pid)
        });

        // Read content
        let content = read_paste_content(&format!("{}/{}.txt", uucp_dir, pid));

        let node = serde_json::json!({
            "id": pid,
            "title": entry.as_ref().map(|e| e.title.as_str()).unwrap_or(""),
            "description": entry.as_ref().and_then(|e| e.description.as_deref()),
            "keywords": entry.as_ref().map(|e| e.keywords.clone()).unwrap_or_default(),
            "cid": entry.as_ref().map(|e| e.cid.as_str()).unwrap_or(""),
            "witness": entry.as_ref().map(|e| e.witness.as_str()).unwrap_or(""),
            "timestamp": entry.as_ref().map(|e| e.timestamp.as_str()).unwrap_or(""),
            "content": content.unwrap_or_default(),
            "url": format!("/paste/{}", pid),
        });
        nodes.push(node);
    }

    // Build the bundle as a graph
    let graph = serde_json::json!({
        "version": "1",
        "type": "dag-bundle",
        "created": Utc::now().format("%Y%m%d_%H%M%S").to_string(),
        "total_nodes": nodes.len(),
        "nodes": nodes,
    });

    // Serialize as CBOR
    let mut cbor_bytes = Vec::new();
    ciborium::ser::into_writer(&graph, &mut cbor_bytes)
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("CBOR error: {}", e)))?;

    // Also keep JSON version
    let json_str = serde_json::to_string_pretty(&graph)
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("JSON error: {}", e)))?;

    // Store the bundle as a new paste
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let pastes_str: String = pastes
        .iter()
        .filter_map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join("_");
    let title = format!(
        "dag-bundle-{}",
        &pastes_str.chars().take(40).collect::<String>()
    );
    let filename = format!(
        "{}_{}.cbor",
        ts,
        title
            .clone()
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            })
            .collect::<String>()
    );
    let id = filename.trim_end_matches(".cbor").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    let mut hasher = Sha256::new();
    hasher.update(&json_str.as_bytes());
    let hash = hasher.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let witness = hex::encode(&hash);

    // Write the CBOR file
    fs::write(&uucp, &cbor_bytes).ok();

    // Write a JSON sidecar (human-readable)
    let json_path = format!("{}/{}.json", uucp_dir, id);
    fs::write(&json_path, &json_str).ok();

    // Also write the JSON as a .txt for viewing in the pastebin
    let txt_uucp = format!("{}/{}.txt", uucp_dir, id);
    let txt_content = format!(
        "--- {} ---\nTitle: {}\nKeywords: dag-bundle, cbor, graph\nCID: {}\nWitness: {}\nSize: {}\n\n{}",
        id, title, local_cid, witness, cbor_bytes.len(),
        json_str
    );
    fs::write(&txt_uucp, &txt_content).ok();

    // Write index entry
    let keywords = vec![
        "dag-bundle".to_string(),
        "cbor".to_string(),
        "graph".to_string(),
    ];
    let ngrams = tagging::extract_ngrams(&format!("{} {}", title, "dag-bundle cbor graph"), 3, 10);
    let index_entry = PasteIndex {
        author: String::new(),
        client: String::new(),
        user_agent: String::new(),
        id: id.clone(),
        title,
        description: Some(format!(
            "DAG-CBOR bundle of {} pastes: {}",
            nodes.len(),
            pastes_str
        )),
        keywords,
        cid: local_cid.clone(),
        witness: witness.clone(),
        timestamp: ts,
        filename: filename.clone(),
        ngrams,
        ipfs_cid: None,
        reply_to: None,
        size: cbor_bytes.len(),
        uucp_path: uucp.clone(),
        root: None,
    };
    let index_file = format!("{}/index.jsonl", uucp_dir);
    let index_line = format!("{}\n", serde_json::to_string(&index_entry).unwrap());
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&index_file)
        .and_then(|mut f| std::io::Write::write_all(&mut f, index_line.as_bytes()))
        .ok();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": id,
        "title": index_entry.title,
        "cid": local_cid,
        "witness": witness,
        "total_nodes": nodes.len(),
        "format": "dag-cbor",
        "cbor_size": cbor_bytes.len(),
        "url": format!("/paste/{}", id),
        "download_url": format!("/file/{}", id),
    })))
}

pub async fn api_search_results_bundle(
    body: web::Json<serde_json::Value>,
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    let Some(agent) = current_agent(&req, &sessions) else {
        return Ok(login_required());
    };
    let ids: Vec<String> = body
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.get("id")
                        .and_then(|id| id.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    if ids.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "Missing or empty 'results' array"
        })));
    }

    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let index_file = format!("{}/index.jsonl", uucp_dir);
    let entries: Vec<PasteIndex> = fs::read_to_string(&index_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<PasteIndex>(line).ok())
        .collect();

    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("search results bundle")
        .to_string();

    let mut bundle = String::new();
    bundle.push_str(&format!(
        "=== Search Results Bundle ===\nTitle: {}\nCreated: {}\nTotal results: {}\n\n",
        title,
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
        ids.len()
    ));

    for (idx, pid) in ids.iter().enumerate() {
        let entry = entries.iter().find(|e| e.id == *pid);
        let uucp_path = entry
            .map(|e| e.uucp_path.clone())
            .unwrap_or_else(|| format!("{}/{}.txt", uucp_dir, pid));
        let content =
            read_paste_content(&uucp_path).unwrap_or_else(|| "[content unavailable]".to_string());
        bundle.push_str(&format!(
            "\n\n===== Result {}/{} =====\nID: {}\nTitle: {}\nTimestamp: {}\nKeywords: {}\nURL: /paste/{}\n\n{}\n",
            idx + 1,
            ids.len(),
            pid,
            entry.map(|e| e.title.as_str()).unwrap_or(pid),
            entry.map(|e| e.timestamp.as_str()).unwrap_or(""),
            entry.map(|e| e.keywords.join(", ")).unwrap_or_default(),
            pid,
            content
        ));
    }

    let paste = Paste {
        title: Some(title.clone()),
        description: Some(format!("Search results bundle from {} entries", title)),
        content: Some(bundle),
        keywords: Some(vec![
            "search".to_string(),
            "bundle".to_string(),
            "results".to_string(),
        ]),
        cid: None,
        reply_to: None,
    };
    create_paste_as(paste, &spool_dir(), Some(&agent)).await
}

struct StoredChunkPaste {
    id: String,
    url: String,
    sha256: String,
    byte_len: usize,
}

async fn create_chunked_paste(
    title: &str,
    content: String,
    keywords: Vec<String>,
) -> Result<StoredChunkPaste> {
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let trimmed = content.trim();
    let html_title = tagging::extract_html_title(&content);
    let auto_desc = tagging::auto_describe(&content);
    let title_owned = if title.is_empty() {
        html_title.unwrap_or_else(|| {
            let auto_tags = tagging::auto_tag(&content);
            if !auto_tags.is_empty() {
                auto_desc
            } else {
                "untitled".to_string()
            }
        })
    } else {
        title.to_string()
    };
    let slug_title = tagging::bounded_slug(&tagging::slugify(&title_owned));
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let filename = crate::ipfs::stamp_cid_token(&format!("{}_{}.txt", ts, slug_title), &local_cid);
    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);
    let witness = hex::encode(hash);
    let dasl_cid = crate::dasl::dasl_cid(content.as_bytes());
    let section =
        crate::sheaf::Section::new(content.as_bytes(), crate::sheaf::Encoding::Raw);
    let paste_content = format!(
        "--- {} ---\nTitle: {}\nKeywords: {}\nCID: {}\nWitness: {}\nIPFS: {}\nDASL: {}\nReply-To: \n{}\n\n{}\n\n{}\n",
        id,
        title_owned,
        keywords.join(", "),
        local_cid,
        witness,
        "",
        dasl_cid,
        crate::sheaf::sheaf_header(&section),
        content,
        section.to_rdfa()
    );
    if let Err(e) = store_spool_file(&uucp, paste_content.as_bytes()) {
        error!(
            "[create_chunked_paste] failed to write paste {}: {}",
            uucp, e
        );
        return Err(actix_web::error::ErrorInternalServerError(
            "failed to persist paste",
        ));
    }
    let index_entry = PasteIndex {
        author: String::new(),
        client: String::new(),
        user_agent: String::new(),
        id: id.clone(),
        title: if title_owned == "untitled" {
            tagging::auto_describe(&content)
        } else {
            title_owned
        },
        description: Some(tagging::auto_describe(&content)),
        keywords: keywords.clone(),
        cid: local_cid.clone(),
        witness: witness.clone(),
        timestamp: ts,
        filename: filename.clone(),
        ngrams: tagging::extract_ngrams(trimmed, 3, 10),
        ipfs_cid: None,
        reply_to: None,
        size: content.len(),
        uucp_path: uucp.clone(),
        root: None,
    };
    let index_line = format!("{}\n", serde_json::to_string(&index_entry).unwrap());
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{}/index.jsonl", uucp_dir))
        .and_then(|mut f| std::io::Write::write_all(&mut f, index_line.as_bytes()))
        .ok();

    Ok(StoredChunkPaste {
        id: index_entry.id.clone(),
        url: with_base_url(&format!("/paste/{}", index_entry.id)),
        sha256: sha256_hex(content.as_bytes()),
        byte_len: content.len(),
    })
}

pub async fn api_search_results_chunks(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let ids: Vec<String> = body
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.get("id")
                        .and_then(|id| id.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    if ids.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "Missing or empty 'results' array"
        })));
    }

    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let entries: Vec<PasteIndex> = read_index_entries(&uucp_dir);
    let entry_map: HashMap<String, PasteIndex> =
        entries.into_iter().map(|e| (e.id.clone(), e)).collect();
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("search results chunked export")
        .to_string();
    let chunk_size = body
        .get("chunk_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(250_000)
        .clamp(8_000, 4_000_000) as usize;
    let overlap = body
        .get("overlap")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min((chunk_size / 8).max(1) as u64) as usize;

    let mut all_lines: Vec<String> = Vec::new();
    for pid in &ids {
        let content = entry_map
            .get(pid)
            .and_then(|e| read_paste_content(&e.uucp_path))
            .or_else(|| read_paste_content(&format!("{}/{}.txt", uucp_dir, pid)))
            .unwrap_or_else(|| "[content unavailable]".to_string());
        all_lines.extend(content.lines().map(|line| line.to_string()));
    }

    let total_lines = all_lines.len();
    let mut unique_lines: Vec<String> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in all_lines {
        if !seen.contains_key(&line) {
            seen.insert(line.clone(), unique_lines.len());
            unique_lines.push(line);
        }
    }

    let line_store = create_chunk_line_store(&title, &unique_lines).await?;
    let chunks = build_line_chunks(&unique_lines, chunk_size, overlap);
    let mut chunk_infos: Vec<serde_json::Value> = Vec::new();

    for (idx, chunk) in chunks.iter().enumerate() {
        let text = chunk_text(&unique_lines, chunk);
        let stored = create_chunked_paste(
            &format!("{} chunk {}/{}", title, idx + 1, chunks.len()),
            render_chunk_json(idx, chunk, &text),
            vec![
                "chunked".to_string(),
                "dedup".to_string(),
                "search".to_string(),
            ],
        )
        .await?;
        chunk_infos.push(serde_json::json!({
            "index": idx,
            "paste_id": stored.id,
            "start_line": chunk.start_line,
            "end_line": chunk.end_line,
            "line_count": chunk.line_ids.len(),
            "byte_len": stored.byte_len,
            "sha256": stored.sha256,
            "url": stored.url,
        }));
    }

    let manifest = serde_json::json!({
        "version": 1,
        "type": "chunked-line-dedup",
        "title": title,
        "created": Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        "source_ids": ids,
        "window": {
            "chunk_size": chunk_size,
            "overlap": overlap,
            "unit": "bytes"
        },
        "total_lines": total_lines,
        "unique_lines": unique_lines.len(),
        "dedup_ratio": if total_lines == 0 { 1.0 } else { unique_lines.len() as f64 / total_lines as f64 },
        "line_store": {
            "id": line_store.id.clone(),
            "url": line_store.url.clone(),
            "sha256": line_store.sha256.clone(),
            "byte_len": line_store.byte_len,
        },
        "chunks": chunk_infos,
    });
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("JSON error: {}", e)))?;
    let manifest = create_chunked_paste(
        &format!("{} manifest", title),
        manifest_json,
        vec![
            "chunked".to_string(),
            "manifest".to_string(),
            "dedup".to_string(),
            "search".to_string(),
        ],
    )
    .await?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": manifest.id,
        "title": format!("{} manifest", title),
        "format": "chunked-line-dedup",
        "total_lines": total_lines,
        "unique_lines": unique_lines.len(),
        "chunk_count": chunk_infos.len(),
        "chunk_size": chunk_size,
        "overlap": overlap,
        "url": manifest.url,
        "line_store": {
            "id": line_store.id,
            "url": line_store.url,
        },
        "chunks": chunk_infos,
    })))
}

fn with_base_url(url: &str) -> String {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    if base_path.is_empty() || !url.starts_with("/paste/") {
        url.to_string()
    } else {
        format!(
            "{}/{}",
            base_path.trim_end_matches('/'),
            url.trim_start_matches('/')
        )
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

struct LineChunk {
    start_line: usize,
    end_line: usize,
    line_ids: Vec<usize>,
}

fn build_line_chunks(lines: &[String], chunk_size: usize, overlap: usize) -> Vec<LineChunk> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<LineChunk> = Vec::new();
    let mut start = 0usize;
    while start < lines.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < lines.len() {
            let next = bytes + lines[end].len() + 1;
            if end > start && next > chunk_size {
                break;
            }
            bytes = next;
            end += 1;
        }
        if end == start {
            end = start + 1;
        }
        let line_ids: Vec<usize> = (start..end).collect();
        chunks.push(LineChunk {
            start_line: start,
            end_line: end,
            line_ids,
        });
        if end == lines.len() {
            break;
        }
        start = end.saturating_sub(overlap);
    }
    chunks
}

fn chunk_text(lines: &[String], chunk: &LineChunk) -> String {
    chunk
        .line_ids
        .iter()
        .map(|idx| lines[*idx].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_chunk_json(index: usize, chunk: &LineChunk, text: &str) -> String {
    serde_json::json!({
        "version": 1,
        "type": "chunked-export-chunk",
        "chunk_index": index,
        "start_line": chunk.start_line,
        "end_line": chunk.end_line,
        "line_count": chunk.line_ids.len(),
        "byte_len": text.len(),
        "sha256": sha256_hex(text.as_bytes()),
        "line_ids": chunk.line_ids,
        "text": text,
    })
    .to_string()
}

async fn create_chunk_line_store(title: &str, lines: &[String]) -> Result<StoredChunkPaste> {
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let obj = serde_json::json!({
            "id": idx,
            "sha256": sha256_hex(line.as_bytes()),
            "text": line,
        });
        content.push_str(&obj.to_string());
        content.push('\n');
    }
    create_chunked_paste(
        &format!("{} line store", title),
        content,
        vec![
            "chunked".to_string(),
            "line-store".to_string(),
            "dedup".to_string(),
        ],
    )
    .await
}

/// GET /ipfs/{cid} - Proxy IPFS content (local flatfs only, no shell-out)
/// Read `?q=` (aliases `name`, `cid`), `?limit=` and `?offset=` for the IPFS
/// index. `offset` exists so a client can page through every reference: the
/// CI/CD export has to walk all of them, and `limit` alone truncates.
fn ipfs_index_params(req: &HttpRequest) -> (String, usize, usize) {
    let mut q = String::new();
    let mut limit = 100usize;
    let mut offset = 0usize;
    for pair in req.query_string().split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = urlencoding::decode(value)
            .unwrap_or_else(|_| value.into())
            .to_string();
        match key {
            "q" | "name" | "cid" => q = value,
            "limit" => limit = value.parse().unwrap_or(100),
            "offset" => offset = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    (q, offset, limit.clamp(1, 500))
}

/// GET /ipfs — pastes that carry an IPFS CID, with local block availability.
///
/// The Postgres-backed `/api/search/ipfs` returns 500 on a host without a
/// database; this page answers from the spool (`index.jsonl` or the `.meta`
/// sidecars) and resolves each CID against the local flatfs repo.
pub async fn ipfs_index_page(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    let (q, _, limit) = ipfs_index_params(&req);
    let index = ipfs_index::load(&spool, &q, limit);
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(view::render_ipfs_index(&index, &base_path, &q)))
}

/// GET /api/ipfs-index?q={query}&limit={n}&offset={n} — JSON form of `/ipfs`.
pub async fn api_ipfs_index(req: HttpRequest) -> Result<HttpResponse> {
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    let (q, offset, limit) = ipfs_index_params(&req);
    let index = ipfs_index::load_page(&spool, &q, offset, limit);
    let results: Vec<serde_json::Value> = index
        .posts
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "title": p.title,
                "ipfs_cid": p.ipfs_cid,
                "cid": p.cid,
                "timestamp": p.timestamp,
                "size": p.size,
                "available": p.available,
                "block_bytes": p.block_bytes,
                "url": format!("{}/paste/{}", env::var("BASE_PATH").unwrap_or_default(), p.id),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": q,
        "source": index.source,
        "scanned": index.scanned,
        "matched": index.matched,
        "available": index.available,
        "offset": index.offset,
        "limit": limit,
        "count": results.len(),
        "results": results,
    })))
}

/// GET /api/cid/refs/{id} — the pastes a paste (or a CID) references.
///
/// `id` may be a paste id, a `<cid>.cid` alias, or an IPFS CID from the
/// catalogue, so one URL answers "what is this" and "what does it point at".
pub async fn api_cid_refs(path: web::Path<String>) -> Result<HttpResponse> {
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    let needle = path.into_inner();
    match crate::cid_collection::resolve(&spool, &needle) {
        Some(resolution) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "paste_id": resolution.paste_id,
            "ipfs_cid": resolution.ipfs_cid,
            "count": resolution.refs.len(),
            "linked": resolution.linked,
            "available": resolution.available,
            "refs": resolution
                .refs
                .iter()
                .map(|reference| serde_json::json!({
                    "cid": reference.cid,
                    "paste_id": reference.paste_id,
                    "title": reference.title,
                    "available": reference.available,
                    "url": reference
                        .paste_id
                        .as_ref()
                        .map(|id| format!("/paste/{id}")),
                }))
                .collect::<Vec<_>>(),
        }))),
        None => Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("no paste or CID in spool: {needle}"),
        }))),
    }
}

/// POST /api/cid/collection — store one paste whose body lists many CIDs.
///
/// Body: `{ "cids": ["Qm...", "bafkrei..."], "title": "...", "description": "..." }`.
/// The response names the paste and the refs URL that resolves it.
pub async fn api_cid_collection(body: web::Json<BatchImportRequest>) -> Result<HttpResponse> {
    let request = body.into_inner();
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    match crate::cid_collection::create_collection(
        &spool,
        request.cids,
        request.title,
        request.description,
    )
    .await
    {
        Ok(created) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "id": created.id,
            "url": created.url,
            "ipfs_cid": created.ipfs_cid,
            "cids": created.cids,
            "refs": format!("/api/cid/refs/{}", created.id),
        }))),
        Err(error) => Ok(HttpResponse::BadRequest().json(serde_json::json!({ "error": error }))),
    }
}

/// GET /cids?q={query}&f={category} — the last batch scan of every paste body
/// for CIDs.
///
/// The page renders what `kant-pastebin cids scan` wrote; it does not scan, so
/// it stays instant on a spool with thousands of pastes. `q` filters the
/// reference table and the unlinked list by paste id, CID or title; `f` narrows
/// to a summary category (`linked`, `local`, `unlinked`).
pub async fn cid_scan_page(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    let q = cid_scan_query(&req);
    let filter = cid_scan_filter(&req);
    let snapshot = crate::cid_collection::load_scan(&spool);
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(crate::cid_collection::render_scan_page(
            &spool,
            snapshot.as_ref(),
            &base_path,
            &q,
            filter,
        )))
}

/// GET /api/cid/scan?q={query} — JSON form of `/cids`.
pub async fn api_cid_scan(req: HttpRequest) -> Result<HttpResponse> {
    let spool = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into());
    let q = cid_scan_query(&req).to_lowercase();
    let Some(snapshot) = crate::cid_collection::load_scan(&spool) else {
        return Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("no scan for {spool}: run `kant-pastebin cids scan`"),
        })));
    };
    // Only pastes that reference something: the report already counts the
    // rest, and a row per silent paste would be 8k rows of nothing.
    let rows: Vec<&crate::cid_collection::ScannedPaste> = snapshot
        .rows
        .iter()
        .filter(|row| !row.refs.is_empty())
        .filter(|row| {
            q.is_empty()
                || row.paste_id.to_lowercase().contains(&q)
                || row.refs.iter().any(|reference| {
                    reference.cid.to_lowercase().contains(&q)
                        || reference
                            .paste_id
                            .as_deref()
                            .map(|id| id.to_lowercase().contains(&q))
                            .unwrap_or(false)
                        || reference
                            .title
                            .as_deref()
                            .map(|title| title.to_lowercase().contains(&q))
                            .unwrap_or(false)
                })
        })
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "generated": snapshot.record.generated,
        "spool": snapshot.record.spool,
        "rows_path": snapshot.record.rows_path,
        "report": snapshot.record.report,
        "pastes": rows.len(),
        "rows": rows,
    })))
}

/// The `?f=` category, defaulting to the whole scan.
fn cid_scan_filter(req: &HttpRequest) -> crate::cid_collection::ScanFilter {
    for pair in req.query_string().split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "f" || key == "filter" {
            return crate::cid_collection::ScanFilter::parse(
                &urlencoding::decode(value).unwrap_or_else(|_| value.into()),
            );
        }
    }
    crate::cid_collection::ScanFilter::All
}

fn cid_scan_query(req: &HttpRequest) -> String {
    for pair in req.query_string().split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "q" || key == "cid" || key == "name" {
            return urlencoding::decode(value)
                .unwrap_or_else(|_| value.into())
                .to_string();
        }
    }
    String::new()
}

/// GET /ipfs/download — background IPFS download jobs and their progress.
///
/// `?cid=` prefills the start form; the job list itself is read live from
/// `/api/ipfs/download` by the page's script.
pub async fn ipfs_download_page(req: HttpRequest) -> Result<HttpResponse> {
    let base = env::var("BASE_PATH").unwrap_or_default();
    let mut cid = String::new();
    for pair in req.query_string().split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if matches!(key, "cid" | "root" | "id") {
            let spaced = value.replace('+', " ");
            let decoded = urlencoding::decode(&spaced)
                .map(|c| c.into_owned())
                .unwrap_or(spaced);
            cid = decoded.trim().to_string();
        }
    }
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(crate::ipfs_download::render_page(&base, &cid, None)))
}

/// POST /ipfs/download — start a job from the page form, then redirect back
/// to the status page. A bad CID is shown on the page, not as plain text.
pub async fn ipfs_download_start_form(body: web::Bytes) -> Result<HttpResponse> {
    let base = env::var("BASE_PATH").unwrap_or_default();
    let cid = crate::ipfs_download::cid_from_body(&body);
    match crate::ipfs_download::start(&cid).await {
        Ok(_) => Ok(HttpResponse::SeeOther()
            .insert_header((
                "Location",
                format!("{}/ipfs/download?cid={}", base, urlencoding::encode(&cid)),
            ))
            .finish()),
        Err(error) => Ok(HttpResponse::BadRequest()
            .content_type("text/html; charset=utf-8")
            .body(crate::ipfs_download::render_page(&base, &cid, Some(&error)))),
    }
}

/// GET /api/ipfs/download — every download job as JSON.
pub async fn api_ipfs_download_status() -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(crate::ipfs_download::jobs_json()))
}

/// POST /api/ipfs/download — start a download job. The body is JSON
/// `{"cid": "..."}` or a form `cid=...`; the answer is the job record.
pub async fn api_ipfs_download_start(body: web::Bytes) -> Result<HttpResponse> {
    let cid = crate::ipfs_download::cid_from_body(&body);
    match crate::ipfs_download::start(&cid).await {
        Ok(job) => Ok(HttpResponse::Ok().json(job)),
        Err(error) => Ok(HttpResponse::BadRequest()
            .json(serde_json::json!({ "error": error }))),
    }
}

/// GET /ipfs-downloaded/{root}/{name} — a finished background download,
/// streamed from disk so a large file is not read into memory.
pub async fn ipfs_downloaded_file(
    req: HttpRequest,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse> {
    let (root, name) = path.into_inner();
    match crate::ipfs_download::saved_path(&root, &name) {
        Some(file) => match actix_files::NamedFile::open_async(file).await {
            Ok(named) => Ok(named.into_response(&req)),
            Err(e) => Ok(HttpResponse::NotFound().body(format!("cannot open saved file: {e}"))),
        },
        None => Ok(HttpResponse::NotFound().body("not downloaded")),
    }
}

pub async fn ipfs_proxy(path: web::Path<String>) -> Result<HttpResponse> {
    serve_ipfs(path.into_inner(), Vec::new()).await
}

/// `GET /ipfs/{cid}/{path}` — a file inside the directory `cid` names.
///
/// The path is walked one segment at a time through the DAG, so a link from a
/// directory listing keeps working for the child without the reader having to
/// know the child's own CID.
pub async fn ipfs_proxy_path(path: web::Path<(String, String)>) -> Result<HttpResponse> {
    let (cid, tail) = path.into_inner();
    let segments: Vec<String> = tail
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    serve_ipfs(cid, segments).await
}

/// One answer for both `/ipfs/{cid}` and `/ipfs/{cid}/{path}`.
///
/// A block this node does not hold is fetched before any 404 is printed
/// ([`ipfs_get`]): the internal kubo node on loopback first, the configured
/// gateways last. A verified block is cached, so the second request for a CID
/// never leaves the host.
async fn serve_ipfs(cid: String, segments: Vec<String>) -> Result<HttpResponse> {
    let (resolved, bytes, source) = if segments.is_empty() {
        match ipfs_get::block(&cid).await {
            Ok(block) => (block.cid.clone(), block.bytes, block.source),
            Err(e) => return Ok(ipfs_missing(&cid, &e)),
        }
    } else {
        match ipfs_get::resolve_path(&cid, &segments).await {
            Ok((resolved, bytes)) => (resolved, bytes, ipfs_get::Source::Store),
            Err(e) => return Ok(ipfs_missing(&cid, &e)),
        }
    };

    // A directory is listed, not dumped: its dag-pb bytes are structure, and
    // serving them as octet-stream is an answer nobody can read.
    let entries = ipfs_get::entries(&bytes);
    let is_dir = !entries.is_empty()
        || matches!(
            ipfs_get::describe_block(&bytes),
            rust_unixfs::dir::NodeDescription::Directory { .. }
                | rust_unixfs::dir::NodeDescription::HamtShard { .. }
        );
    if is_dir {
        let html = ipfs_get::render_listing(&resolved, &segments, &entries, source);
        // This HTML is ours, not a block's: no sandbox, so a reader can open
        // the entries it links.
        return Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .insert_header(("X-Content-Type-Options", "nosniff"))
            .body(html));
    }

    let (body, source) = match ipfs_get::file_bytes(&resolved).await {
        Ok((bytes, source)) => (bytes, source),
        Err(e) => return Ok(ipfs_missing(&cid, &e)),
    };

    {
        let ct = ipfs_get::content_type(&segments, &body);
        let mut response = HttpResponse::Ok();
        response.content_type(ct);
        // Block bytes are attacker-controlled paste content. Served from this
        // origin, an HTML block would otherwise run with the pastebin's
        // cookies and fetch API; the CSP sandbox gives it an opaque origin.
        response.insert_header(("X-Content-Type-Options", "nosniff"));
        response.insert_header(("X-Ipfs-Source", source.as_str()));
        if ct.starts_with("text/html") {
            response.insert_header((
                "Content-Security-Policy",
                "sandbox; default-src 'none'; img-src data: blob:; style-src 'unsafe-inline'",
            ));
        }
        return Ok(response.body(body));
    }
}

/// What `/api/ipfs/archive/{cid}` may be asked for.
#[derive(Deserialize)]
pub struct ArchiveQuery {
    /// `?manifest=1` describes the root instead of building the tar.
    #[serde(default)]
    manifest: Option<String>,
}

/// `GET /api/ipfs/archive/{cid}` — the IPFS tree `cid` names as a tar.
///
/// A paste that links a directory had nothing to hand a build: the listing is
/// readable but the files were only reachable one at a time. This answers the
/// whole tree as one archive, assembled from blocks read through
/// [`ipfs_get::block`] (store, then node, then gateways; every fetched block
/// verified). `?manifest=1` answers the root description as JSON so the tile
/// can say what it would download before the download.
pub async fn api_ipfs_archive(
    path: web::Path<String>,
    query: web::Query<ArchiveQuery>,
) -> Result<HttpResponse> {
    let cid = path.into_inner();
    if !ipfs_get::valid_cid(&cid) {
        return Ok(HttpResponse::BadRequest()
            .json(serde_json::json!({ "error": format!("{} is not a CID", cid) })));
    }
    if query.manifest.is_some() {
        return match ipfs_archive::root_info(&cid).await {
            Ok(info) => Ok(HttpResponse::Ok().json(info)),
            Err(e) => Ok(HttpResponse::NotFound()
                .json(serde_json::json!({ "cid": cid, "error": e }))),
        };
    }
    match ipfs_archive::build(&cid).await {
        Ok(archive) => Ok(HttpResponse::Ok()
            .content_type("application/x-tar")
            // The browser saves the tree under the name the CID names, so two
            // downloads from one page cannot overwrite each other's meaning.
            .insert_header((
                "Content-Disposition",
                format!("attachment; filename=\"{}.tar\"", cid),
            ))
            .insert_header(("X-Archive-Files", archive.files.to_string()))
            .insert_header(("X-Archive-Bytes", archive.bytes.to_string()))
            .insert_header(("X-Archive-Blocks", archive.blocks.to_string()))
            .insert_header(("X-Content-Type-Options", "nosniff"))
            .body(archive.tar)),
        Err(e) => Ok(HttpResponse::NotFound()
            .json(serde_json::json!({ "cid": cid, "error": e }))),
    }
}

/// The 404, with the reason it is a 404 — "not in the store" is a different
/// fact from "the node and every gateway were asked and none had it".
///
/// One row per attempted source, so a reader sees what was tried and what each
/// said. The details arrive already flattened and bounded by `ipfs_get`; a
/// gateway's HTML error page is never copied into this body.
fn ipfs_missing(cid: &str, detail: &str) -> HttpResponse {
    let base = env::var("BASE_PATH").unwrap_or_default();
    let attempts: Vec<&str> = detail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != cid)
        .collect();
    let rows = if attempts.is_empty() {
        "<li><code>no source was tried</code></li>".to_string()
    } else {
        attempts
            .iter()
            .map(|line| format!("<li><code>{}</code></li>", view::html_escape(line)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    // A plain-text transcript, so a reader can paste the whole failure into a
    // chat or an issue without retyping the CID and every source's answer.
    // Kept adjacent to the HTML rows: same facts, one of them selectable.
    let base_url = env::var("BASE_URL").unwrap_or_default();
    let public = format!(
        "{}{}/ipfs/{}",
        base_url.trim_end_matches('/'),
        base,
        cid
    );
    let report = format!(
        "kant-pastebin: CID not served\ncid: {cid}\nurl: {public}\nchecked: {checked}\nverdict: no source returned bytes matching this CID\n\nsources tried:\n{sources}",
        cid = cid,
        public = public,
        checked = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        sources = if attempts.is_empty() {
            "  (none)".to_string()
        } else {
            attempts
                .iter()
                .map(|line| format!("  {}", line))
                .collect::<Vec<_>>()
                .join("\n")
        },
    );
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{cid} — not served</title>
<style>
:root{{color-scheme:dark}}
body{{margin:0;padding:2rem 1.25rem;background:#0e1116;color:#d7dde5;
  font:15px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace}}
main{{max-width:60rem;margin:0 auto}}
h1{{font-size:1rem;font-weight:600;color:#9fb3c8;margin:0 0 .25rem}}
h2{{font-size:.85rem;font-weight:600;color:#9fb3c8;margin:1.4rem 0 .3rem}}
p.cid{{color:#6f8296;word-break:break-all;margin:0 0 1.2rem}}
p{{margin:.6rem 0}}
ul{{margin:.4rem 0 1rem;padding-left:1.2rem;color:#8a9bb0}}
code{{font-size:.8rem;word-break:break-all}}
a{{color:#7cc4ff;text-decoration:none}}a:hover{{text-decoration:underline}}
pre{{margin:.4rem 0;padding:.75rem;background:#151a21;border:1px solid #232b35;
  border-radius:4px;color:#c3cedb;white-space:pre-wrap;word-break:break-all;
  user-select:all;font-size:.8rem}}
button{{font:inherit;font-size:.8rem;color:#d7dde5;background:#1d242d;
  border:1px solid #2f3a46;border-radius:4px;padding:.3rem .7rem;cursor:pointer}}
button:hover{{background:#243040}}
</style></head><body><main>
<h1>This block is not available here</h1>
<p class="cid">{cid}</p>
<p>The pastebin's own store does not hold it, and its IPFS node could not
retrieve it from the network. Each source that was tried said:</p>
<ul>
{rows}
</ul>
<p>If this CID was published somewhere it may simply not be announced yet;
retrying later can succeed once a provider is online.</p>
<h2>Status report</h2>
<p>Copy this and share it:</p>
<pre id="report">{report}</pre>
<p><button id="copy" type="button">Copy report</button></p>
<p><a href="{retry}">Retry</a> ·
<a href="{bp}/search?q={cid}">Search pastes for this CID</a> ·
<a href="{bp}/ipfs">IPFS index</a> ·
<a href="{bp}/cids">CID references</a></p>
<script>
document.getElementById('copy').addEventListener('click', async function () {{
  var text = document.getElementById('report').textContent;
  try {{
    await navigator.clipboard.writeText(text);
    this.textContent = 'Copied';
  }} catch (e) {{
    var range = document.createRange();
    range.selectNodeContents(document.getElementById('report'));
    var sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
    this.textContent = 'Press Ctrl+C';
  }}
  var button = this;
  setTimeout(function () {{ button.textContent = 'Copy report'; }}, 2000);
}});
</script>
</main></body></html>"#,
        cid = view::html_escape(cid),
        rows = rows,
        report = view::html_escape(&report),
        retry = view::html_escape(&format!("{}/ipfs/{}", base.trim_end_matches('/'), cid)),
        bp = view::html_escape(&base),
    );
    HttpResponse::NotFound()
        .content_type("text/html; charset=utf-8")
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("Cache-Control", "no-store"))
        .body(html)
}

/// GET /gallery - NFT gallery from enriched directory
pub async fn gallery_image(path: web::Path<String>) -> Result<HttpResponse> {
    let qid = path.into_inner();
    if qid.contains('/') || qid.contains('\\') || qid.contains("..") {
        return Ok(HttpResponse::BadRequest().body("bad image id"));
    }
    let nft_dir = env::var("NFT_DIR")
        .unwrap_or_else(|_| "/mnt/data1/time-2026/03-march/13/nft_enriched".to_string());
    let data = fs::read(format!("{}/{}/source.jpg", nft_dir, qid))
        .or_else(|_| fs::read(format!("{}/{}/source.png", nft_dir, qid)));
    match data {
        Ok(data) => {
            let ct = if data.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                "image/png"
            } else {
                "image/jpeg"
            };
            Ok(HttpResponse::Ok().content_type(ct).body(data))
        }
        Err(_) => Ok(HttpResponse::NotFound().body("Image not found")),
    }
}

/// The ERDFa NFT card for a minted stego image. The image is embedded so the
/// page stays self-contained when served from IPFS or the local gallery.
fn mint_nft_page(
    title: &str,
    description: &str,
    creator: &str,
    witness: &str,
    created: &str,
    source_cid: &str,
    image: &[u8],
    mime: &str,
) -> String {
    use base64::Engine as _;
    let escape = view::html_escape;
    let image_b64 = base64::engine::general_purpose::STANDARD.encode(image);
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\" prefix=\"schema: http://schema.org/ erdfa: https://erdfa.org/ns/\">\n\
         <head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} — eRDFa NFT</title>\
         <style>body{{margin:0;font-family:system-ui,sans-serif;background:#0a0a0a;color:#e8e8e8}}\
\
         .card{{max-width:560px;margin:2rem auto;border:1px solid #333;border-radius:12px;overflow:hidden;background:#111}}\
\
         .card img{{width:100%;display:block}}\
\
         .info{{padding:1.2rem}}h1{{font-size:1.3rem;margin:0 0 .5rem;color:#0ff}}\
\
         .meta{{font-size:.8rem;color:#888;line-height:1.6;word-break:break-all}}\
\
         .badge{{display:inline-block;background:#1a3a1a;color:#4f8;padding:2px 8px;border-radius:4px;font-size:.75rem;margin-top:.5rem}}\
\
         a{{color:#6cf}}</style></head>\n\
         <body typeof=\"schema:VisualArtwork\" resource=\"#nft\">\n\
         <div class=\"card\" typeof=\"schema:VisualArtwork\">\n\
         <img src=\"data:{mime};base64,{image_b64}\" alt=\"{title}\" property=\"schema:image\">\n\
         <div class=\"info\">\n\
         <h1 property=\"schema:name\">{title}</h1>\n\
         <p property=\"schema:description\">{description}</p>\n\
         <div class=\"meta\">\
         <div property=\"schema:creator\">{creator}</div>\
         <div>Created: {created}</div>\
         <div>Source CID: <code>{source_cid}</code></div>\
         <div>Witness: <code>{witness}</code></div>\
         </div>\n\
         <div><span class=\"badge\">eRDFa Stego NFT</span></div>\n\
         </div></div></body></html>\n",
        title = escape(title),
        description = escape(description),
        creator = escape(creator),
        created = escape(created),
        source_cid = escape(source_cid),
        witness = escape(witness),
        mime = mime,
        image_b64 = image_b64,
    )
}

/// Split a multipart/form-data body into (headers, data) parts. Kept local to
/// the handler crate so the library build does not depend on the binary's
/// upload module.
fn mint_multipart_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<(&'a [u8], &'a [u8])> {
    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || haystack.len() < needle.len() {
            return None;
        }
        haystack.windows(needle.len()).position(|w| w == needle)
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let first = format!("--{boundary}").into_bytes();
    let delim = format!("\r\n--{boundary}").into_bytes();
    let mut pending = if body.starts_with(&first) {
        Some(first.len())
    } else {
        None
    };
    let mut at = 0;
    while let Some(found) = find(&body[at..], &delim) {
        let delimiter = at + found;
        if let Some(start) = pending {
            spans.push((start, delimiter));
        }
        at = delimiter + delim.len();
        pending = Some(at);
    }
    if let Some(start) = pending {
        spans.push((start, body.len()));
    }
    let mut parts = Vec::new();
    for (start, end) in spans {
        let part = &body[start..end];
        if part.starts_with(b"--") {
            break;
        }
        let part = part.strip_prefix(b"\r\n").unwrap_or(part);
        if let Some(sep) = find(part, b"\r\n\r\n") {
            parts.push((&part[..sep], &part[sep + 4..]));
        }
    }
    parts
}

/// POST /gallery/mint — accept a stego PNG from the eRDFa Pad and write an
/// ERDFa NFT enrichment (`source.png`, `index.html`, `metadata.rdfa`) into
/// `NFT_DIR`, publishing the page and metadata to the local IPFS store.
pub async fn gallery_mint(req: HttpRequest, body: web::Bytes) -> Result<HttpResponse> {
    let ct = req
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !ct.starts_with("multipart/form-data") {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "expected multipart/form-data"
        })));
    }
    let boundary = ct
        .split(';')
        .filter_map(|p| p.trim().strip_prefix("boundary=").map(|s| s.trim().trim_matches('"').to_string()))
        .next();
    let Some(boundary) = boundary else {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "missing multipart boundary"
        })));
    };

    let mut title = String::new();
    let mut description = String::new();
    let mut creator = String::new();
    let mut source_cid = String::new();
    let mut file_data: Vec<u8> = Vec::new();
    for (hdr_bytes, dat) in mint_multipart_parts(&body, &boundary) {
        let hdr = String::from_utf8_lossy(hdr_bytes);
        let disp = hdr
            .lines()
            .find(|l| l.to_lowercase().contains("content-disposition"))
            .unwrap_or("");
        let field = disp
            .split(';')
            .filter_map(|s| {
                s.trim()
                    .strip_prefix("name=\"")
                    .and_then(|s| s.strip_suffix('"'))
            })
            .next()
            .unwrap_or("");
        match field {
            "file" => file_data = dat.to_vec(),
            "title" => title = clean_field(&String::from_utf8_lossy(dat)),
            "description" => description = clean_field(&String::from_utf8_lossy(dat)),
            "creator" => creator = clean_field(&String::from_utf8_lossy(dat)),
            "source_cid" => source_cid = clean_field(&String::from_utf8_lossy(dat)),
            _ => {}
        }
    }
    if file_data.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "no image file"
        })));
    }
    let (ext, mime) = if file_data.starts_with(&[0x89, b'P', b'N', b'G']) {
        ("png", "image/png")
    } else if file_data.starts_with(&[0xFF, 0xD8]) {
        ("jpg", "image/jpeg")
    } else {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": "mint expects a PNG or JPEG image"
        })));
    };
    if title.is_empty() {
        title = "eRDFa Stego NFT".to_string();
    }
    let created = Utc::now().to_rfc3339();
    let mut img_hash = Sha256::new();
    img_hash.update(&file_data);
    let image_sha256 = hex::encode(img_hash.finalize());
    let nft_dir = env::var("NFT_DIR")
        .unwrap_or_else(|_| "/mnt/data1/time-2026/03-march/13/nft_enriched".to_string());
    let id = format!(
        "mint_{}_{}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        &image_sha256[..12]
    );
    let dir = Path::new(&nft_dir).join(&id);
    if let Err(error) = fs::create_dir_all(&dir) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("mint dir {}: {error}", dir.display())
        })));
    }
    if let Err(error) = fs::write(dir.join(format!("source.{ext}")), &file_data) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("mint image: {error}")
        })));
    }

    let mut metadata = format!(
        "name={title}\ndescription={description}\ncreator={creator}\ncreated={created}\nsource_cid={source_cid}\nimage_sha256={image_sha256}\n",
    );
    let mut witness_hasher = Sha256::new();
    witness_hasher.update(metadata.as_bytes());
    let witness = hex::encode(witness_hasher.finalize());
    metadata.push_str(&format!("witness={witness}\n"));

    let page = mint_nft_page(
        &title, &description, &creator, &witness, &created, &source_cid, &file_data, mime,
    );
    if let Err(error) = fs::write(dir.join("index.html"), &page) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("mint page: {error}")
        })));
    }
    let html_cid = ipfs::ipfs_add(&page);
    if let Some(cid) = &html_cid {
        metadata.push_str(&format!("ipfs_html_cid={cid}\n"));
    }
    let metadata_for_nft = metadata.clone();
    let nft_cid = ipfs::ipfs_add(&metadata_for_nft);
    if let Some(cid) = &nft_cid {
        metadata.push_str(&format!("ipfs_nft_cid={cid}\n"));
    }
    if let Some(cid) = ipfs::ipfs_add_bytes(&file_data) {
        metadata.push_str(&format!("ipfs_image_cid={cid}\n"));
    }
    if let Err(error) = fs::write(dir.join("metadata.rdfa"), &metadata) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("mint metadata: {error}")
        })));
    }

    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let url = html_cid
        .as_ref()
        .map(|cid| format!("{}/ipfs/{}", base_path, cid))
        .unwrap_or_else(|| format!("{}/gallery/img/{}", base_path, id));
    log::info!("minted eRDFa NFT {id} ({title}) witness {}", &witness[..16]);
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": id,
        "title": title,
        "witness": witness,
        "ipfs_html_cid": html_cid,
        "ipfs_nft_cid": nft_cid,
        "url": url,
        "gallery_url": format!("{}/gallery", base_path),
    })))
}

/// One enriched Wikidata record — the fields `metadata.rdfa` and the paste carry.
struct QidRecord {
    qid: String,
    label: String,
    description: String,
    born: String,
    died: String,
    lat: Option<f64>,
    lon: Option<f64>,
    commons_category: String,
    /// The Commons file name (P18), empty when the item has no image.
    image: String,
}

/// The `datavalue.value` of the first statement for `property`.
fn claim_value<'a>(
    entity: &'a serde_json::Value,
    property: &str,
) -> Option<&'a serde_json::Value> {
    entity
        .get("claims")?
        .get(property)?
        .as_array()?
        .first()?
        .get("mainsnak")?
        .get("datavalue")?
        .get("value")
}

/// A label or description, preferring English, then the language-neutral
/// (`mul`) value newer items carry, then whatever language the item does have.
fn qid_text(entity: &serde_json::Value, property: &str) -> String {
    let Some(map) = entity.get(property).and_then(|v| v.as_object()) else {
        return String::new();
    };
    for language in ["en", "mul"] {
        if let Some(value) = map
            .get(language)
            .and_then(|entry| entry.get("value"))
            .and_then(|value| value.as_str())
        {
            return value.to_string();
        }
    }
    map.values()
        .find_map(|entry| entry.get("value").and_then(|value| value.as_str()))
        .unwrap_or_default()
        .to_string()
}

fn qid_string(entity: &serde_json::Value, property: &str) -> String {
    claim_value(entity, property)
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string()
}

/// A Wikidata time (`+1952-03-11T00:00:00Z`) as `1952-03-11`.
fn qid_time(entity: &serde_json::Value, property: &str) -> String {
    claim_value(entity, property)
        .and_then(|value| value.get("time"))
        .and_then(|time| time.as_str())
        .map(|time| {
            time.get(..11)
                .unwrap_or(time)
                .trim_start_matches('+')
                .to_string()
        })
        .unwrap_or_default()
}

fn qid_coord(entity: &serde_json::Value) -> Option<(f64, f64)> {
    let value = claim_value(entity, "P625")?;
    Some((
        value.get("latitude")?.as_f64()?,
        value.get("longitude")?.as_f64()?,
    ))
}

/// Read a record out of a `wbgetentities` entity object.
fn qid_record_from_entity(entity: &serde_json::Value, qid: &str) -> QidRecord {
    let (lat, lon) = match qid_coord(entity) {
        Some((lat, lon)) => (Some(lat), Some(lon)),
        None => (None, None),
    };
    QidRecord {
        qid: qid.to_string(),
        label: qid_text(entity, "labels"),
        description: qid_text(entity, "descriptions"),
        born: qid_time(entity, "P569"),
        died: qid_time(entity, "P570"),
        lat,
        lon,
        commons_category: qid_string(entity, "P373"),
        image: qid_string(entity, "P18"),
    }
}

/// Fetch one entity from Wikidata. One request carries the labels, the
/// descriptions and every claim the record reads.
async fn fetch_qid_record(
    client: &reqwest::Client,
    qid: &str,
) -> Result<QidRecord, String> {
    let body: serde_json::Value = client
        .get("https://www.wikidata.org/w/api.php")
        .query(&[
            ("action", "wbgetentities"),
            ("ids", qid),
            ("props", "labels|descriptions|claims"),
            ("languages", "en|mul"),
            ("format", "json"),
        ])
        .send()
        .await
        .map_err(|error| format!("wikidata: {error}"))?
        .error_for_status()
        .map_err(|error| format!("wikidata: {error}"))?
        .json()
        .await
        .map_err(|error| format!("wikidata json: {error}"))?;

    let entity = body
        .get("entities")
        .and_then(|entities| entities.get(qid))
        .ok_or_else(|| format!("wikidata: no entity for {qid}"))?;
    if entity.get("missing").is_some() {
        return Err(format!("wikidata: {qid} does not exist"));
    }
    Ok(qid_record_from_entity(entity, qid))
}

/// Download a Commons image, refusing anything that is not really an image
/// (Special:FilePath answers HTML for a file it cannot find).
async fn fetch_commons_image(
    client: &reqwest::Client,
    file: &str,
) -> Option<(Vec<u8>, &'static str)> {
    if file.trim().is_empty() {
        return None;
    }
    let url = format!(
        "https://commons.wikimedia.org/wiki/Special:FilePath/{}?width=640&download",
        urlencoding::encode(file)
    );
    let bytes = client
        .get(url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .bytes()
        .await
        .ok()?;
    let mime = if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else {
        return None;
    };
    Some((bytes.to_vec(), mime))
}

/// The enriched page for one QID, written beside its metadata and handed to
/// IPFS. The image is embedded so the page survives without the local file.
fn qid_page(record: &QidRecord, witness: &str, image: Option<(&[u8], &str)>) -> String {
    use base64::Engine as _;
    let escape = view::html_escape;
    let mut page = String::from(
        "<!DOCTYPE html>\n<html lang=\"en\" prefix=\"schema: http://schema.org/\">\n\
         <head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">",
    );
    page.push_str(&format!("<title>{}</title>", escape(&record.label)));
    page.push_str(
        "<style>*{margin:0;padding:0;box-sizing:border-box}\n\
         body{font-family:system-ui,sans-serif;background:#111;color:#eee;max-width:900px;margin:0 auto;padding:20px}\n\
         img.hero{width:100%;max-height:500px;object-fit:contain;border-radius:8px;margin:10px 0}\n\
         h1{color:#0ff;margin:10px 0}\n\
         table{width:100%;border-collapse:collapse;margin:10px 0}\n\
         td{padding:6px 10px;border-bottom:1px solid #333}\n\
         td:first-child{color:#0f0;width:30%;font-weight:bold}\n\
         .footer{text-align:center;color:#666;margin-top:20px;font-size:12px}\n\
         a{color:#0ff}</style></head>\n\
         <body typeof=\"schema:CreativeWork\">\n",
    );
    page.push_str(&format!(
        "<h1 property=\"schema:name\">{}</h1>\n<p property=\"schema:description\">{}</p>\n",
        escape(&record.label),
        escape(&record.description)
    ));
    if let Some((bytes, mime)) = image {
        page.push_str(&format!(
            "<img class=\"hero\" src=\"data:{};base64,{}\" alt=\"{}\"/>\n",
            mime,
            base64::engine::general_purpose::STANDARD.encode(bytes),
            escape(&record.label)
        ));
    }
    if let (Some(lat), Some(lon)) = (record.lat, record.lon) {
        page.push_str(&format!(
            "<iframe width=\"100%\" height=\"300\" frameborder=\"0\" src=\"https://www.openstreetmap.org/export/embed.html?bbox={a},{b},{c},{d}&amp;layer=mapnik&amp;marker={lat}%2C{lon}\"></iframe>\n",
            a = lon - 0.005,
            b = lat - 0.005,
            c = lon + 0.005,
            d = lat + 0.005,
            lat = lat,
            lon = lon
        ));
    }
    page.push_str("<table>");
    page.push_str(&format!(
        "<tr><td>Wikidata</td><td><a href=\"https://www.wikidata.org/wiki/{qid}\">{qid}</a></td></tr>",
        qid = escape(&record.qid)
    ));
    page.push_str(&format!("<tr><td>Born</td><td>{}</td></tr>", escape(&record.born)));
    page.push_str(&format!("<tr><td>Died</td><td>{}</td></tr>", escape(&record.died)));
    page.push_str(&format!(
        "<tr><td>Coordinates</td><td>{}, {}</td></tr>",
        record.lat.map(|v| v.to_string()).unwrap_or_default(),
        record.lon.map(|v| v.to_string()).unwrap_or_default()
    ));
    if !record.commons_category.is_empty() {
        page.push_str(&format!(
            "<tr><td>Commons</td><td><a href=\"https://commons.wikimedia.org/wiki/Category:{cat}\">{cat}</a></td></tr>",
            cat = escape(&record.commons_category)
        ));
    }
    page.push_str(&format!(
        "<tr><td>Witness</td><td><code>{}</code></td></tr></table>\n",
        escape(witness)
    ));
    page.push_str(
        "<div class=\"footer\">NFT Data Layer &bull; zkTLS Witnessed</div>\n</body></html>\n",
    );
    page
}

/// Enrich a bare Wikidata QID into a stored record: fetch the entity, download
/// its image, write `NFT_DIR/<QID>/` (metadata, page, image) and store the
/// paste that links it.
///
/// This is the pipeline that used to shell out to `enrich-qid.sh`; it now runs
/// in-process over HTTP, so it needs no subprocess, no Python and no `ipfs`
/// binary. IPFS is optional: `ipfs::ipfs_add` writes the page into the local
/// block store, and the record simply omits the CID when no repo is configured.
async fn enrich_qid(qid: &str) -> Result<HttpResponse> {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("kant-pastebin/0.2 (enrichment)")
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
                "error": format!("enrichment client: {error}"),
            })))
        }
    };

    let record = match fetch_qid_record(&client, qid).await {
        Ok(record) => record,
        Err(error) => {
            warn!("enrich {qid}: {error}");
            return Ok(HttpResponse::BadGateway().json(serde_json::json!({"error": error})));
        }
    };
    let image = fetch_commons_image(&client, &record.image).await;

    let nft_dir = env::var("NFT_DIR")
        .unwrap_or_else(|_| "/mnt/data1/time-2026/03-march/13/nft_enriched".to_string());
    let dir = Path::new(&nft_dir).join(qid);
    if let Err(error) = fs::create_dir_all(&dir) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("enrichment dir {}: {error}", dir.display()),
        })));
    }
    if let Some((bytes, _)) = &image {
        let _ = fs::write(dir.join("source.jpg"), bytes);
    }

    let lat = record.lat.map(|v| v.to_string()).unwrap_or_default();
    let lon = record.lon.map(|v| v.to_string()).unwrap_or_default();
    let mut metadata = format!(
        "name={}\ndescription={}\nwikidata={}\nborn={}\ndied={}\nlat={}\nlon={}\ncommons_category={}\nimage={}\n",
        record.label,
        record.description,
        record.qid,
        record.born,
        record.died,
        lat,
        lon,
        record.commons_category,
        record.image,
    );
    // The witness is the digest of the data before the witness is added, so it
    // covers exactly the fields a reader can re-hash from the record.
    let mut hasher = Sha256::new();
    hasher.update(metadata.as_bytes());
    let witness = hex::encode(hasher.finalize());
    metadata.push_str(&format!("witness={witness}\n"));

    let page = qid_page(&record, &witness, image.as_ref().map(|(b, m)| (b.as_slice(), *m)));
    if let Err(error) = fs::write(dir.join("index.html"), &page) {
        warn!("enrich {qid}: index.html: {error}");
    }
    if let Some(cid) = ipfs::ipfs_add(&page) {
        metadata.push_str(&format!("ipfs_html_cid={cid}\n"));
    }
    if let Err(error) = fs::write(dir.join("metadata.rdfa"), &metadata) {
        return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("enrichment metadata {}: {error}", dir.display()),
        })));
    }

    let label = if record.label.is_empty() {
        record.qid.clone()
    } else {
        record.label.clone()
    };
    let mut content = format!(
        "# {label} ({qid})\n\n{}\n\n## Data\n{metadata}\n## Links\n- Wikidata: https://www.wikidata.org/wiki/{qid}\n",
        record.description
    );
    if !record.commons_category.is_empty() {
        content.push_str(&format!(
            "- Commons: https://commons.wikimedia.org/wiki/Category:{}\n",
            record.commons_category
        ));
    }
    if let Some(cid) = metadata
        .lines()
        .find_map(|line| line.strip_prefix("ipfs_html_cid="))
    {
        content.push_str(&format!("- HTML (IPFS): https://ipfs.io/ipfs/{cid}\n"));
    }
    info_enriched(qid, &witness, &dir);

    let paste = Paste {
        content: Some(content),
        cid: None,
        title: Some(format!("{label} ({qid})")),
        description: Some(record.description.clone()),
        keywords: Some(vec![
            "wikidata".to_string(),
            qid.to_string(),
            "enrichment".to_string(),
        ]),
        reply_to: None,
    };
    // Boxed: `create_paste_in` calls back into this function for a bare QID, so
    // the future would otherwise contain itself and have no size.
    Box::pin(create_paste_inner(paste)).await
}

fn info_enriched(qid: &str, witness: &str, dir: &Path) {
    log::info!(
        "enriched {qid}: witness {} dir {}",
        &witness[..witness.len().min(16)],
        dir.display()
    );
}

/// GET /plugins - List available plugins
pub async fn list_plugins(
    registry: web::Data<std::sync::Mutex<plugin::PluginRegistry>>,
) -> Result<HttpResponse> {
    let reg = registry.lock().unwrap();
    let plugins: Vec<_> = reg
        .list()
        .iter()
        .map(|(n, v, d)| serde_json::json!({"name": n, "version": v, "description": d}))
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({"plugins": plugins})))
}

/// POST /plugin/{name}/{id} - Run plugin on a paste
pub async fn run_plugin(
    path: web::Path<(String, String)>,
    req: actix_web::HttpRequest,
    registry: web::Data<std::sync::Mutex<plugin::PluginRegistry>>,
    body: web::Json<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let (plugin_name, paste_id) = path.into_inner();
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let base_url = normalized_base_url(&req, &base_path);
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());

    // Load paste content
    let content = storage::load_content(&paste_id).unwrap_or_default();
    let url = format!("{}/paste/{}", base_url, paste_id);

    let mut extra = body.into_inner();
    extra.insert("base_path".into(), base_path.clone());
    let input = plugin::PluginInput {
        id: paste_id.clone(),
        content: content.into_bytes(),
        mime: "text/plain".into(),
        url,
        extra,
    };

    let reg = registry.lock().unwrap();
    match reg.execute(&plugin_name, &input) {
        Ok(result) => Ok(HttpResponse::Ok().json(result)),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// POST /plugin/{name}/{id} answers the result map. A tile cannot POST its way
/// into a page, so the card itself needs a GET: this is the fragment route the
/// paste page's splice and a `kant-tile/1` mount both read.
pub async fn plugin_fragment(
    path: web::Path<(String, String)>,
) -> Result<HttpResponse> {
    let (name, paste_id) = path.into_inner();
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    // The page reads the paste's *content*, header stripped. Reading the spool
    // file whole would hand a card the paste's Description line too, which is
    // how a repo-onboard document stopped being findable: it starts at the first
    // `{`, and the header's own Description is where the JSON was quoted.
    let body = read_paste_content_by_id(&paste_id).unwrap_or_default();

    if !crate::plugin_fragment::PORTED.contains(&name.as_str()) {
        return Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("plugin '{name}' is not ported to the fragment route"),
            "ported": crate::plugin_fragment::PORTED,
        })));
    }

    match crate::plugin_fragment::card(&name, &paste_id, &base_path, &body) {
        Some(html) => Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .insert_header(("cache-control", "no-store"))
            .body(html)),
        None => Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": "this paste does not ask for that card",
            "plugin": name,
            "paste": paste_id,
            "hint": "the card is content-triggered: its marker has to be in the paste",
        }))),
    }
}

/// GET /plugin — what a mount may name, and the URL shape to name it with.
pub async fn plugin_catalog() -> Result<HttpResponse> {
    let cards: Vec<_> = crate::plugin_fragment::catalog()
        .into_iter()
        .map(|(name, route)| serde_json::json!({"name": name, "route": route}))
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "cards": cards,
        "mount": "plugin",
        "note": "a mount at /plugin composes any of these with <kant-tile name=\"plugin\" path=\"/<name>/<paste-id>\">",
    })))
}

// ═════════════════════════════════════════════════════════════════════
// Archive Upload + Viewer
// ═════════════════════════════════════════════════════════════════════

static ARCHIVE_STORE: once_cell::sync::Lazy<Mutex<HashMap<String, crate::archive::ArchiveResult>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(HashMap::new()));

/// POST /upload-archive — upload a .tar.gz/.zip/etc., extract, return listing
pub async fn upload_archive(mut payload: actix_multipart::Multipart) -> Result<HttpResponse> {
    use actix_web::web::BytesMut;
    use futures_util::StreamExt as _;
    use sha2::{Digest, Sha256};

    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let mut file_data: Vec<u8> = Vec::new();
    let mut orig_name = String::new();
    let mut title = String::new();
    let mut description = String::new();

    while let Some(item) = payload.next().await {
        let mut field = item.map_err(|e| actix_web::error::ErrorBadRequest(e))?;
        let field_name = field.name().unwrap_or("").to_string();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = field.next().await {
            let data = chunk.map_err(|e| actix_web::error::ErrorBadRequest(e))?;
            buf.extend_from_slice(&data);
        }
        match field_name.as_str() {
            "file" => {
                orig_name = field
                    .content_disposition()
                    .and_then(|cd| cd.get_filename().map(|s| s.to_string()))
                    .unwrap_or_else(|| "archive.tar.gz".to_string());
                file_data = buf;
            }
            "title" => {
                title = clean_field(&String::from_utf8_lossy(&buf));
            }
            "description" => {
                description = clean_field(&String::from_utf8_lossy(&buf));
            }
            _ => {}
        }
    }

    if file_data.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": "no file"})));
    }

    // Extract the archive
    let mut result = match crate::archive::extract(&file_data, &orig_name) {
        Ok(r) => r,
        Err(e) => return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": e}))),
    };
    if title.is_empty() {
        title = result.title.clone();
    }
    if description.is_empty() {
        description =
            archive_name_description(&title, &orig_name, result.entry_count, file_data.len());
    }
    result.title = title.clone();
    result.description = description.clone();

    // Generate a session ID
    let mut hasher = Sha256::new();
    hasher.update(&file_data);
    hasher.update(ts.as_bytes());
    let session_id = hex::encode(&hasher.finalize())[..16].to_string();

    let entry_count = result.entries.len();

    // ── Register the archive file itself in the spool + index ──────────
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let mut hasher2 = Sha256::new();
    hasher2.update(&file_data);
    let hash = hasher2.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add_bytes(&file_data);
    let slug = tagging::slugify(&title);
    let ext = orig_name.rsplit('.').next().unwrap_or("bin");
    let filename = crate::ipfs::stamp_cid_token(&format!("{}_{}.{}", ts, slug, ext), &local_cid);
    let steam_id = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&filename)
        .to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    // Metadata sidecar
    let meta = format!("--- {} ---\nTitle: {}\nDescription: {}\nMime: application/octet-stream\nCID: {}\nWitness: {}\nIPFS: {}\nSize: {}\nEntries: {}\n",
        steam_id, title, description, local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), file_data.len(), entry_count);
    // Write the raw archive file and its sidecar to spool. The archive is
    // served through the sidecar, so both must be stored.
    let stored = store_spool_file(&uucp, &file_data)
        .and_then(|_| store_spool_file(&format!("{}.meta", uucp), meta.as_bytes()));
    if let Err(e) = stored {
        error!("[upload_archive] failed to write archive {}: {}", uucp, e);
        return Ok(HttpResponse::InternalServerError()
            .json(serde_json::json!({"error": "failed to persist archive"})));
    }
    // Store for later access, in memory and on disk: the in-memory map alone
    // lost every browsable archive on restart. A failed write must not fail
    // the upload -- the archive file and its sidecar are already stored.
    ARCHIVE_STORE
        .lock()
        .unwrap()
        .insert(session_id.clone(), result.clone());
    if let Err(e) = crate::archive_store::save_session(&uucp_dir, &session_id, &result) {
        error!("[upload_archive] failed to persist session {}: {}", session_id, e);
    }
    // Index entry
    write_index_entry(
        &uucp_dir,
        &steam_id,
        &title,
        Some(&description),
        vec!["archive".to_string(), ext.to_string()],
        &local_cid,
        &witness,
        &filename,
        file_data.len(),
        ipfs_cid,
        None,
        Some(session_id.clone()),
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "session_id": session_id,
        "filename": orig_name,
        "title": title,
        "description": description,
        "entry_count": entry_count,
        "id": steam_id,
        "cid": local_cid,
        "url": format!("/browse-archive/{}", session_id),
        "paste_url": format!("/paste/{}", steam_id),
    })))
}

/// Helper: load archive session from in-memory cache or disk (persistent across restarts).
pub fn get_archive_session(session_id: &str) -> Option<crate::archive::ArchiveResult> {
    // Try in-memory cache first
    {
        let store = ARCHIVE_STORE.lock().unwrap();
        if let Some(r) = store.get(session_id) {
            return Some(r.clone());
        }
    }
    // Fall back to disk
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    crate::archive_store::load_session(&uucp_dir, session_id)
}

/// Initialize in-memory cache by loading all sessions from disk at startup.
pub fn load_archive_sessions() {
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let sessions = crate::archive_store::load_all_sessions(&uucp_dir);
    if !sessions.is_empty() {
        let mut store = ARCHIVE_STORE.lock().unwrap();
        for (id, result) in sessions {
            store.insert(id, result);
        }
        log::info!("Loaded {} archive sessions from disk", store.len());
    }
}

/// GET /archive-viewer/{session_id} — HTML view of extracted files with checkboxes
pub async fn archive_viewer(path: web::Path<String>) -> Result<HttpResponse> {
    let session_id = path.into_inner();
    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => return Ok(HttpResponse::NotFound().body("Archive session not found or expired")),
    };

    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let mut file_rows = String::new();
    let mut total_size = 0u64;

    for (i, entry) in result.entries.iter().enumerate() {
        if entry.is_dir {
            file_rows.push_str(&format!(
                r#"<tr style="color:#666"><td><input type="checkbox" disabled></td><td>📁 {}</td><td>—</td><td>dir</td></tr>"#,
                html_escape(&entry.path)
            ));
        } else {
            total_size += entry.size;
            let size_str = if entry.size > 1024 * 1024 {
                format!("{:.1} MB", entry.size as f64 / (1024.0 * 1024.0))
            } else if entry.size > 1024 {
                format!("{:.1} KB", entry.size as f64 / 1024.0)
            } else {
                format!("{} B", entry.size)
            };
            let has_preview = entry.content.is_some();
            let preview_btn = if has_preview {
                format!(
                    r#"<button class="preview-btn" onclick="previewFile({},'{}')">👁️</button>"#,
                    i,
                    html_escape(&entry.path)
                )
            } else {
                String::new()
            };
            let post_btn = if has_preview {
                format!(
                    r#"<button class="post-btn" onclick="postFile({},'{}')">📤</button>"#,
                    i,
                    html_escape(&entry.path)
                )
            } else {
                String::new()
            };
            file_rows.push_str(&format!(
                r#"<tr>
                  <td><input type="checkbox" class="file-select" value="{}" data-idx="{}" onchange="updateSelectAll()"></td>
                  <td>📄 {} {} {}</td>
                  <td>{}</td>
                  <td>{}</td>
                </tr>"#,
                html_escape(&entry.path),
                i,
                html_escape(&entry.path),
                preview_btn,
                post_btn,
                size_str,
                if entry.content.is_some() { "text" } else { "binary" },
            ));
        }
    }

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="UTF-8">
<title>Archive Viewer — {}</title>
<style>
body{{font-family:monospace;max-width:900px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.nav a{{margin-right:15px}}
table{{width:100%;border-collapse:collapse;margin:10px 0}}
th,td{{text-align:left;padding:8px;border-bottom:1px solid #333}}
th{{color:#0ff}}
.file-select{{cursor:pointer}}
.actions{{background:#111;padding:15px;margin:15px 0;border:1px solid #0f0}}
.actions button{{background:#0f0;color:#000;border:none;padding:10px 20px;cursor:pointer;font-weight:bold;margin-right:10px}}
.actions button:disabled{{background:#333;color:#666;cursor:not-allowed}}
.post-btn,.preview-btn{{background:transparent;border:1px solid #0f0;color:#0f0;cursor:pointer;padding:2px 6px;margin-left:4px;font-size:12px;border-radius:3px}}
.post-btn:hover,.preview-btn:hover{{background:#0f0;color:#000}}
input[type="checkbox"]{{accent-color:#0f0}}
.preview-modal{{display:none;position:fixed;top:0;left:0;width:100%;height:100%;background:#0a0a0a;z-index:1000;overflow:auto;padding:40px;box-sizing:border-box}}
.preview-modal pre{{background:#111;padding:20px;border:1px solid #0f0;white-space:pre-wrap;word-wrap:break-word;max-height:80vh;overflow:auto}}
.summary{{color:#999;font-size:12px;margin-bottom:10px}}
</style>
</head><body>
<div class="nav">
<a href="{}/">🏠 Home</a>
<a href="{}/browse">📚 Browse</a>
<a href="{}/gallery">🖼️ Gallery</a>
<a href="{}/splitter/">✂️ Splitter</a>
</div>
<h1>📦 Archive: {}</h1>
<p class="summary">{} files · {} total · {} entries</p>

<div class="actions">
  <label><input type="checkbox" id="selectAll" onchange="toggleAll()"> Select All</label>
  <button id="generateBtn" onclick="generateAllm()">📝 Generate allm.txt</button>
  <button id="splitBtn" onclick="splitSelected()">✂️ Split Selected</button>
</div>

<div class="actions">
  <input id="patternInput" type="text" size="26" placeholder="src/**/*.rs · *.md · docs/ · lean" style="background:#000;color:#0f0;border:1px solid #0f0;padding:8px">
  <button id="patternBtn" onclick="selectByPattern()">🎯 Select matching</button>
  <button id="shareBtn" onclick="sharePattern()">🔗 Share pattern</button>
  <div class="summary" id="patternStatus" style="margin-top:8px">Match files by pattern, then Split or Generate the same selection.</div>
</div>

<table>
<thead><tr><th style="width:30px"></th><th>File</th><th>Size</th><th>Type</th></tr></thead>
<tbody>
<tr style="color:#666"><td></td><td>📁 / (root)</td><td>{}</td><td>dir</td></tr>
{}
</tbody>
</table>

<div id="previewModal" class="preview-modal">
  <button onclick="closePreview()" style="position:sticky;top:10px;float:right;background:#f00;color:#fff;border:none;padding:5px 15px;cursor:pointer">✕ Close</button>
  <h3 id="previewTitle"></h3>
  <pre id="previewContent"></pre>
</div>

<script>
const files = {{}};
const base_path = '{}';
const session_id = '{}';

function toggleAll() {{
  const checked = document.getElementById('selectAll').checked;
  document.querySelectorAll('.file-select').forEach(cb => cb.checked = checked);
}}

function updateSelectAll() {{
  const all = document.querySelectorAll('.file-select');
  const checked = document.querySelectorAll('.file-select:checked');
  document.getElementById('selectAll').checked = all.length === checked.length;
}}

async function generateAllm() {{
  const checked = Array.from(document.querySelectorAll('.file-select:checked')).map(cb => cb.value);
  if (checked.length === 0) {{ alert('Select at least one file.'); return; }}
  const btn = document.getElementById('generateBtn');
  btn.disabled = true; btn.textContent = '⏳ Generating...';
  try {{
    const res = await fetch(base_path + '/archive-generate/' + session_id, {{
      method: 'POST',
      headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify({{ files: checked }})
    }});
    const data = await res.json();
    if (data.error) {{ alert('Error: ' + data.error); return; }}
    // Navigate to the generated paste
    window.location = base_path + data.url;
  }} catch(e) {{ alert('Error: ' + e.message); }}
  finally {{ btn.disabled = false; btn.textContent = '📝 Generate allm.txt'; }}
}}

async function splitSelected() {{
  const checked = Array.from(document.querySelectorAll('.file-select:checked')).map(cb => cb.value);
  if (checked.length === 0) {{ alert('Select at least one file.'); return; }}
  const btn = document.getElementById('splitBtn');
  btn.disabled = true; btn.textContent = '⏳ Splitting...';
  try {{
    const res = await fetch(base_path + '/archive-split/' + session_id, {{
      method: 'POST',
      headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify({{ files: checked }})
    }});
    const data = await res.json();
    if (data.error) {{ alert('Error: ' + data.error); return; }}
    window.location = base_path + data.url;
  }} catch(e) {{ alert('Error: ' + e.message); }}
  finally {{ btn.disabled = false; btn.textContent = '✂️ Split Selected'; }}
}}

// ── pattern selection: the selection Split/Generate act on, shareable as a link ──
const patternInput = document.getElementById('patternInput');
const patternStatus = document.getElementById('patternStatus');

function setSelection(paths) {{
  const want = new Set(paths);
  let selected = 0;
  document.querySelectorAll('.file-select').forEach(cb => {{
    cb.checked = want.has(cb.value);
    if (cb.checked) selected++;
  }});
  updateSelectAll();
  return selected;
}}

async function selectByPattern() {{
  const pattern = patternInput.value.trim();
  if (!pattern) {{ patternStatus.textContent = 'Enter a pattern first.'; return; }}
  const btn = document.getElementById('patternBtn');
  btn.disabled = true; btn.textContent = '⏳ Selecting...';
  try {{
    const res = await fetch(base_path + '/archive-pattern/' + session_id, {{
      method: 'POST',
      headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify({{pattern}})
    }});
    const data = await res.json();
    if (data.error) {{ patternStatus.textContent = 'Error: ' + data.error; return; }}
    const selected = setSelection(data.matches || []);
    patternStatus.textContent = selected + ' of ' + data.total + ' files match “' + data.pattern + '”';
  }} catch(e) {{ patternStatus.textContent = 'Error: ' + e.message; }}
  finally {{ btn.disabled = false; btn.textContent = '🎯 Select matching'; }}
}}

function sharePattern() {{
  const pattern = patternInput.value.trim();
  if (!pattern) {{ patternStatus.textContent = 'Enter a pattern first.'; return; }}
  const encoded = encodeURIComponent(pattern);
  const url = location.origin + base_path + '/browse-archive/' + session_id + '?pattern=' + encoded;
  history.replaceState(null, '', '?pattern=' + encoded);
  const shown = () => {{ patternStatus.textContent = 'Pattern link: ' + url; }};
  if (navigator.clipboard && navigator.clipboard.writeText) {{
    navigator.clipboard.writeText(url).then(shown, () => prompt('Copy this pattern link', url));
  }} else {{
    prompt('Copy this pattern link', url);
  }}
}}

const initialPattern = new URLSearchParams(location.search).get('pattern');
if (initialPattern) {{
  patternInput.value = initialPattern;
  selectByPattern();
}}

function previewFile(idx, name) {{
  fetch(base_path + '/archive-preview/' + session_id + '/' + idx)
    .then(r => r.json())
    .then(data => {{
      document.getElementById('previewTitle').textContent = name;
      document.getElementById('previewContent').textContent = data.content || '(binary file — no preview)';
      document.getElementById('previewModal').style.display = 'block';
    }});
}}

function closePreview() {{
  document.getElementById('previewModal').style.display = 'none';
}}

async function postFile(idx, name) {{
  if (!confirm('Post "' + name + '" as a new paste?')) return;
  try {{
    const res = await fetch(base_path + '/archive-post-file/' + session_id + '/' + idx, {{ method: 'POST' }});
    const data = await res.json();
    if (data.error) {{ alert('Error: ' + data.error); return; }}
    window.location = base_path + data.url;
  }} catch(e) {{ alert('Error: ' + e.message); }}
}}
</script>
</body></html>"#,
        result.filename,
        base_path,
        base_path,
        base_path,
        base_path,
        result.filename,
        result.entry_count,
        format_size(result.total_size),
        result.entries.len(),
        format_size(total_size),
        file_rows,
        base_path,
        session_id,
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// POST /archive-generate/{session_id} — concatenate selected files into a paste
pub async fn archive_generate(
    path: web::Path<String>,
    body: web::Json<HashMap<String, Vec<String>>>,
) -> Result<HttpResponse> {
    let session_id = path.into_inner();
    let files = body.into_inner().remove("files").unwrap_or_default();

    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Session expired"}))
            )
        }
    };

    let post_title = if result.title.trim().is_empty() {
        archive_name_title(&result.filename)
    } else {
        result.title.clone()
    };
    let post_description = if result.description.trim().is_empty() {
        archive_name_description(
            &post_title,
            &result.filename,
            result.entry_count,
            result.total_size as usize,
        )
    } else {
        result.description.clone()
    };

    // Build a table of contents
    let mut allm = String::new();
    allm.push_str(&format!("=== {}.TXT ===\n", post_title.to_uppercase()));
    allm.push_str(&format!("Source archive: {}\n", result.filename));
    allm.push_str(&format!(
        "Generated: {}\n",
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ));
    allm.push_str(&format!("Selected files: {}\n\n", files.join(", ")));

    for file_path in &files {
        // Find the entry by path
        if let Some(entry) = result.entries.iter().find(|e| e.path == *file_path) {
            allm.push_str(&format!(
                "\n───── {} ({}) ─────\n",
                entry.path,
                format_size(entry.size)
            ));
            if let Some(ref content) = entry.content {
                allm.push_str(content);
                if !content.ends_with('\n') {
                    allm.push_str("\n");
                }
            } else {
                allm.push_str("[binary file — omitted]\n");
            }
        }
    }

    // Save as a paste
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let slug_title = if post_title.trim().is_empty() {
        "all".to_string()
    } else {
        tagging::bounded_slug(&tagging::slugify(&post_title))
    };

    // Generate hash and CID
    let mut hasher = Sha256::new();
    hasher.update(allm.as_bytes());
    let hash = hasher.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let filename = crate::ipfs::stamp_cid_token(&format!("{}_all_{}.txt", ts, slug_title), &local_cid);
    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add(&allm);

    let paste_content = format!("--- {} ---\nTitle: {}\nDescription: {}\nKeywords: allm, archive, {}\nCID: {}\nWitness: {}\nIPFS: {}\n\n{}\n",
        id, post_title, post_description, result.filename, local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), allm);

    if let Err(e) = store_spool_file(&uucp, paste_content.as_bytes()) {
        error!("[archive_generate] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }
    // Index entry so the allm appears in browse
    write_index_entry(
        &uucp_dir,
        &id,
        &post_title,
        Some(&post_description),
        vec!["allm".to_string(), "archive".to_string()],
        &local_cid,
        &witness,
        &filename,
        allm.len(),
        ipfs_cid,
        None,
        None,
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": id,
        "title": post_title,
        "description": post_description,
        "cid": local_cid,
        "witness": witness,
        "url": format!("/paste/{}", id),
        "size": allm.len(),
        "files": files.len(),
    })))
}

/// POST /archive-split/{session_id} — split selected files into chunks
pub async fn archive_split(
    path: web::Path<String>,
    body: web::Json<HashMap<String, Vec<String>>>,
) -> Result<HttpResponse> {
    let session_id = path.into_inner();
    let files = body.into_inner().remove("files").unwrap_or_default();

    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Session expired"}))
            )
        }
    };

    // Collect text from selected files
    let mut all_text = String::new();
    for file_path in &files {
        if let Some(entry) = result.entries.iter().find(|e| e.path == *file_path) {
            if let Some(ref content) = entry.content {
                all_text.push_str(&format!("\n───── {} ─────\n", entry.path));
                all_text.push_str(content);
                if !content.ends_with('\n') {
                    all_text.push_str("\n");
                }
            }
        }
    }

    if all_text.is_empty() {
        return Ok(HttpResponse::BadRequest()
            .json(serde_json::json!({"error": "No text content in selected files"})));
    }

    // Split into chunks of ~100KB
    let chunk_size: usize = 100 * 1024;
    let chunks = crate::splitter::split_text(
        &all_text,
        chunk_size,
        crate::model::SplitUnit::Byte,
        crate::model::SplitMode::Word,
    );

    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let mut chunk_ids = Vec::new();

    for (i, chunk) in chunks.iter().enumerate() {
        let chunk_name = format!("split_{}_part{:04}", ts, i);
        let filename = format!("{}.txt", chunk_name);
        let uucp = format!("{}/{}", uucp_dir, filename);

        let mut hasher = Sha256::new();
        hasher.update(chunk.as_bytes());
        let hash = hasher.finalize();
        let local_cid = crate::ipfs::cid_from_digest(&hash);
        let witness = hex::encode(&hash);

        let paste_content = format!("--- {} ---\nTitle: {} (chunk {}/{})\nKeywords: split, chunk\nCID: {}\nWitness: {}\n\n{}\n",
            chunk_name, result.filename, i + 1, chunks.len(), local_cid, witness, chunk);

        fs::write(&uucp, &paste_content).ok();
        chunk_ids.push(chunk_name);
    }

    // Create an index paste linking all chunks
    let index_content = format!(
        "=== Split Index ===\nSource: {}\nDate: {}\nTotal chunks: {}\nFiles: {}\n\n",
        result.filename,
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
        chunks.len(),
        files.join(", ")
    );
    let index_content = index_content
        + &chunk_ids
            .iter()
            .enumerate()
            .map(|(i, id)| format!("Chunk {:04}: /paste/{}\n", i, id))
            .collect::<String>();

    let index_id = format!("split_index_{}", ts);
    let idx_filename = format!("{}.txt", index_id);
    let idx_uucp = format!("{}/{}", uucp_dir, idx_filename);
    fs::write(&idx_uucp, &index_content).ok();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "chunks": chunks.len(),
        "chunk_ids": chunk_ids,
        "total_size": all_text.len(),
        "url": format!("/paste/{}", index_id),
    })))
}

/// POST /archive-pattern/{session_id} — select archive files by pattern.
///
/// The pattern is a glob (`src/**/*.rs`, `*.md`, `docs/`) or plain text. The
/// selection is exactly what the viewer's Split button then acts on, and the
/// viewer keeps it in the URL so a pattern can be shared as a link.
pub async fn archive_pattern(
    path: web::Path<String>,
    body: web::Json<HashMap<String, String>>,
) -> Result<HttpResponse> {
    let session_id = path.into_inner();
    let pattern = body.get("pattern").cloned().unwrap_or_default();
    if pattern.trim().is_empty() {
        return Ok(
            HttpResponse::BadRequest().json(serde_json::json!({"error": "no pattern given"}))
        );
    }

    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Session expired"}))
            )
        }
    };

    let store = crate::archive_utils::PatternStore::from_archive_entries(&result.entries);
    let matches: Vec<String> = store
        .select(&pattern)
        .into_iter()
        .map(|p| p.path)
        .collect();
    let count = matches.len();
    let total = store.all_patterns.len();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "pattern": pattern.trim(),
        "matches": matches,
        "count": count,
        "total": total,
    })))
}

/// GET /archive-preview/{session_id}/{index} — JSON preview of a single file
pub async fn archive_preview(path: web::Path<(String, usize)>) -> Result<HttpResponse> {
    let (session_id, idx) = path.into_inner();
    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Session expired"}))
            )
        }
    };

    match result.entries.get(idx) {
        Some(entry) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "path": entry.path,
            "size": entry.size,
            "content": entry.content.as_deref().unwrap_or(""),
            "is_text": entry.is_text(),
        }))),
        None => {
            Ok(HttpResponse::NotFound().json(serde_json::json!({"error": "Index out of range"})))
        }
    }
}

/// POST /archive-post-file/{session_id}/{idx} — post a single file from archive as a paste
pub async fn archive_post_file(path: web::Path<(String, usize)>) -> Result<HttpResponse> {
    let (session_id, idx) = path.into_inner();
    let result = match get_archive_session(&session_id) {
        Some(r) => r,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Session expired"}))
            )
        }
    };

    let entry = match result.entries.get(idx) {
        Some(e) => e,
        None => {
            return Ok(
                HttpResponse::NotFound().json(serde_json::json!({"error": "Index out of range"}))
            )
        }
    };

    let content = match entry.content {
        Some(ref c) => c,
        None => {
            return Ok(HttpResponse::BadRequest()
                .json(serde_json::json!({"error": "Binary file — cannot post as paste"})))
        }
    };

    // Build paste content
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let slug_title = tagging::bounded_slug(&tagging::slugify(&entry.path));

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let local_cid = crate::ipfs::cid_from_digest(&hash);
    let filename = crate::ipfs::stamp_cid_token(&format!("{}_{}.txt", ts, slug_title), &local_cid);
    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add(content);

    let post_description = format!("From archive: {}", result.title);
    let paste_content = format!("--- {} ---\nTitle: {}\nDescription: {}\nKeywords: archive, {}\nCID: {}\nWitness: {}\nIPFS: {}\n\n--- From archive: {} ---\n\n{}\n",
        id, entry.path, post_description, result.title, local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), result.filename, content);

    if let Err(e) = store_spool_file(&uucp, paste_content.as_bytes()) {
        error!("[archive_post_file] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }

    // Index entry
    write_index_entry(
        &uucp_dir,
        &id,
        &entry.path,
        Some(&post_description),
        vec!["archive".to_string(), "paste".to_string()],
        &local_cid,
        &witness,
        &filename,
        content.len(),
        ipfs_cid,
        None,
        None,
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": id,
        "cid": local_cid,
        "witness": witness,
        "url": format!("/paste/{}", id),
        "size": content.len(),
    })))
}

/// GET /splitter/ — text splitter page
pub async fn splitter_page(query: web::Query<HashMap<String, String>>) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let prefill = query
        .get("text")
        .map(|s| html_escape(s))
        .unwrap_or_default();

    let html = format!(
        r#"<!DOCTYPE html>
<meta charset="UTF-8">
<title>✂️ Text Splitter</title>
<style>
body{{font-family:monospace;max-width:800px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.nav a{{margin-right:15px}}
textarea{{width:100%;height:300px;background:#111;color:#0f0;border:1px solid #0f0;padding:10px;font-family:monospace}}
input,select{{background:#111;color:#0f0;border:1px solid #0f0;padding:5px}}
button{{background:#0f0;color:#000;border:none;padding:10px 20px;cursor:pointer;font-weight:bold;margin:5px}}
button:disabled{{background:#333;color:#666;cursor:not-allowed}}
.result{{background:#111;padding:15px;margin:10px 0;border:1px solid #0f0;max-height:400px;overflow:auto}}
.result pre{{margin:5px 0;padding:10px;background:#0a0a0a;border-left:3px solid #0ff;white-space:pre-wrap;word-wrap:break-word}}
.chunk-label{{color:#0ff;font-weight:bold;margin-top:10px}}
.settings{{background:#111;padding:15px;margin:15px 0;border:1px solid #0f0}}
.profile-card{{display:inline-block;background:#1a1a2e;border:1px solid #0f0;border-radius:4px;padding:8px 12px;margin:4px;cursor:pointer;font-size:13px}}
.profile-card:hover{{background:#2a2a4e}}
.profile-card.active{{background:#0f0;color:#000;font-weight:bold}}
.profile-info{{font-size:11px;color:#888;margin-top:2px}}
</style>
</head><body>
<div class="nav">
<a href="{bp}/">🏠 Home</a>
<a href="{bp}/browse">📚 Browse</a>
<a href="{bp}/gallery">🖼️ Gallery</a>
</div>
<h1>✂️ Text Splitter</h1>
<p>Paste text below, pick a platform profile, and split into LLM-ready chunks.</p>

<div class="settings">
  <label>Platform profile: </label><br>
  <div id="profileCards" style="margin:8px 0"></div>
    <div style="margin-top:10px">
      <label>Chunk size: </label>
      <input id="chunkSize" type="number" value="100000" style="width:100px"> <span id="chunkUnit">words</span>
      <label style="margin-left:15px">Overlap: </label>
      <input id="overlap" type="number" value="0" style="width:80px"> <span id="overlapUnit">words</span>
      <label style="margin-left:15px">Split at: </label>
      <select id="splitMode">
        <option value="line">Newline</option>
        <option value="word" selected>Word boundary</option>
        <option value="exact">Exact</option>
      </select>
    </div>
    <p id="profileDesc" style="font-size:12px;color:#888;margin:5px 0"></p>
</div>

<textarea id="textInput" placeholder="Paste text to split here...">{prefill}</textarea><br>
  <button onclick="splitText(event)">✂️ Split</button>
  <button onclick="pasteFromClipboard()">📋 Paste from Clipboard</button>
  <button onclick="clearText()">🗑️ Clear</button>
  <button onclick="downloadAllChunks(event)">💾 Download ZIP</button>

<div id="result" style="display:none">
  <h3>Results</h3>
  <p id="summary"></p>
  <div id="chunks"></div>
  <button onclick="uploadAllChunks(event)">📤 Upload All as Pastes</button>
  <button onclick="downloadAllChunks(event)">💾 Download ZIP</button>
</div>

<script>
let profiles = [];
let activeProfile = null;

function unitLabel(unit) {{
  if (unit === 'word' || unit === 'words') return 'words';
  if (unit === 'token' || unit === 'tokens') return 'estimated tokens';
  return 'bytes';
}}

function formatNumber(n) {{
  return new Intl.NumberFormat().format(n || 0);
}}

function formatUnitValue(value, unit) {{
  const label = unitLabel(unit);
  if (label === 'bytes') {{
    if (value >= 1048576) return (value / 1048576).toFixed(value >= 104857600 ? 0 : 2) + ' MB';
    if (value >= 1024) return (value / 1024).toFixed(value >= 1048576 ? 0 : 1) + ' KB';
    return value + ' B';
  }}
  return formatNumber(value) + ' ' + label;
}}

function getProfile(name) {{
  return profiles.find(p => p.name === name) || null;
}}

async function loadProfiles() {{
  try {{
    const res = await fetch('{bp}/api/split-profiles');
    const data = await res.json();
    profiles = data.profiles || [];
    renderProfileCards();
    const defaultName = profiles.some(p => p.name === 'notebooklm') ? 'notebooklm' : (profiles.some(p => p.name === 'openai') ? 'openai' : (profiles[0] ? profiles[0].name : 'custom'));
    setTimeout(() => selectProfile(defaultName), 300);
  }} catch(e) {{
    console.error('Failed to load profiles:', e);
  }}
}}

function renderProfileCards() {{
  const container = document.getElementById('profileCards');
  container.innerHTML = '';
  profiles.forEach(p => {{
    const card = document.createElement('div');
    card.className = 'profile-card';
    card.dataset.name = p.name;
    const size = formatUnitValue(p.chunk_size, p.unit);
    const overlap = formatUnitValue(p.overlap, p.unit);
    const context = formatUnitValue(p.context_window, p.unit);
    card.innerHTML = p.label + '<div class="profile-info">' + size + ' chunks · ' + overlap + ' overlap · ' + context + ' context · ' + p.max_output_tokens + ' out</div>';
    card.onclick = () => selectProfile(p.name);
    container.appendChild(card);
  }});
  const custom = document.createElement('div');
  custom.className = 'profile-card';
  custom.dataset.name = 'custom';
  custom.innerHTML = '⚙️ Custom<div class="profile-info">Set your own chunk size</div>';
  custom.onclick = () => selectProfile('custom');
  container.appendChild(custom);
}}

function updateUnitLabels(unit) {{
  document.getElementById('chunkUnit').textContent = unitLabel(unit);
  document.getElementById('overlapUnit').textContent = unitLabel(unit);
}}

function selectProfile(name) {{
  activeProfile = name;
  document.querySelectorAll('.profile-card').forEach(c => c.classList.remove('active'));
  document.querySelector('.profile-card[data-name="'+name+'"]')?.classList.add('active');
  if (name === 'custom') {{
    document.getElementById('profileDesc').textContent = 'Custom — adjust chunk size, overlap, unit, and split mode manually';
    return;
  }}
  const p = getProfile(name);
  if (p) {{
    document.getElementById('chunkSize').value = p.chunk_size;
    document.getElementById('overlap').value = p.overlap;
    document.getElementById('splitMode').value = p.split_mode;
    updateUnitLabels(p.unit);
    document.getElementById('profileDesc').textContent = p.description || (p.label + ': ' + formatUnitValue(p.chunk_size, p.unit) + ' chunks, ' + formatUnitValue(p.overlap, p.unit) + ' overlap, ' + formatUnitValue(p.context_window, p.unit) + ' context, ' + p.max_output_tokens + ' output tokens');
  }}
}}

function splitBody() {{
  const chunkSize = parseInt(document.getElementById('chunkSize').value);
  const overlap = parseInt(document.getElementById('overlap').value) || 0;
  const splitMode = document.getElementById('splitMode').value;
  const unit = activeProfile && activeProfile !== 'custom' ? (getProfile(activeProfile)?.unit || 'word') : 'byte';
  const body = {{ content: document.getElementById('textInput').value, chunk_size: chunkSize, overlap: overlap, unit: unit, split_mode: splitMode }};
  if (activeProfile && activeProfile !== 'custom') body.profile = activeProfile;
  return body;
}}

async function splitText(event) {{
  const text = document.getElementById('textInput').value;
  if (!text.trim()) {{ alert('No text to split.'); return; }}
  const res = await fetch('{bp}/api/split', {{
    method: 'POST',
    headers: {{'Content-Type': 'application/json'}},
    body: JSON.stringify(splitBody())
  }});
  const data = await res.json();
  if (data.error) {{ alert('Error: ' + data.error); return; }}
  document.getElementById('result').style.display = 'block';
  const profileLabel = activeProfile && activeProfile !== 'custom' ? ' [' + activeProfile + ']' : '';
  const unit = data.unit || splitBody().unit;
  document.getElementById('summary').textContent = formatNumber(text.length) + ' bytes / ' + formatNumber(data.word_count) + ' words / ' + formatNumber(data.estimated_tokens) + ' estimated tokens → ' + data.chunks + ' chunks (' + formatUnitValue(data.chunk_size, unit) + ' chunks, ' + formatUnitValue(data.overlap, unit) + ' overlap)' + profileLabel;
  const chunksDiv = document.getElementById('chunks');
  chunksDiv.innerHTML = '';
  data.contents.forEach((c, i) => {{
    const div = document.createElement('div');
    div.innerHTML = '<div class="chunk-label">Chunk ' + (i+1) + '/' + data.chunks + ' (' + formatNumber(c.length) + ' chars)</div>'
      + '<pre>' + escHtml(c.slice(0,1000)) + (c.length > 1000 ? '<span style="color:#666">… (truncated)</span>' : '') + '</pre>';
    chunksDiv.appendChild(div);
  }});
}}

function escHtml(s) {{ return s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); }}

async function pasteFromClipboard() {{
  try {{ document.getElementById('textInput').value = await navigator.clipboard.readText(); }}
  catch(e) {{ alert('Cannot read clipboard: ' + e.message); }}
}}

function clearText() {{
  document.getElementById('textInput').value = '';
  document.getElementById('result').style.display = 'none';
}}

async function uploadAllChunks(event) {{
  const btn = event.target; btn.disabled = true; btn.textContent = '⏳ Uploading...';
  try {{
    const body = splitBody();
    body.title = 'splitter_upload';
    const res = await fetch('{bp}/api/split-upload', {{
      method: 'POST',
      headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify(body)
    }});
    const data = await res.json();
    if (data.error) {{ alert('Error: ' + data.error); return; }}
    window.location = '{bp}/paste/' + data.index_id;
  }} catch(e) {{ alert('Error: ' + e.message); }}
  finally {{ btn.disabled = false; btn.textContent = '📤 Upload All as Pastes'; }}
}}

async function downloadAllChunks(event) {{
  const btn = event.target;
  const text = document.getElementById('textInput').value;
  if (!text.trim()) {{ alert('No text to split.'); return; }}
  btn.disabled = true;
  btn.textContent = '⏳ Preparing ZIP...';
  const res = await fetch('{bp}/api/split-download', {{
    method: 'POST',
    headers: {{'Content-Type': 'application/json'}},
    body: JSON.stringify(splitBody())
  }});
  if (!res.ok) {{ alert('Error: ' + await res.text()); btn.disabled = false; btn.textContent = '💾 Download ZIP'; return; }}
  const blob = await res.blob();
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = 'split_chunks.zip';
  a.click();
  URL.revokeObjectURL(a.href);
  btn.disabled = false;
  btn.textContent = '💾 Download ZIP';
}}

const savedText = localStorage.getItem('splitter-text') || '';
if (savedText && !document.getElementById('textInput').value.trim()) {{
  document.getElementById('textInput').value = savedText;
}}

loadProfiles();
</script>
</body></html>"#,
        bp = base_path,
        prefill = prefill
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// POST /api/split — split text into chunks (JSON API)
pub async fn api_split(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let content = body.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let split_options = match resolve_split_request(&body) {
        Ok(options) => options,
        Err(response) => return Ok(response),
    };
    let (
        effective_chunk_size,
        effective_overlap,
        effective_unit,
        effective_split_mode,
        profile_name,
    ) = split_options;

    if content.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": "empty content"})));
    }

    let chunks = crate::splitter::split_text(
        content,
        effective_chunk_size,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );
    let overlapped = crate::splitter::apply_overlap(
        chunks,
        effective_overlap,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "chunks": overlapped.len(),
        "chunk_size": effective_chunk_size,
        "overlap": effective_overlap,
        "unit": serde_json::to_value(&effective_unit).unwrap_or(serde_json::Value::String("byte".into())),
        "split_mode": serde_json::to_value(&effective_split_mode).unwrap_or(serde_json::Value::String("word".into())),
        "profile": profile_name,
        "total_size": content.len(),
        "word_count": crate::splitter::count_words(content),
        "estimated_tokens": crate::splitter::estimate_tokens(content),
        "contents": overlapped,
    })))
}

/// POST /api/split-paste — split a stored paste without returning all chunk bodies
pub async fn api_split_paste(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let content = match resolve_split_content(&body) {
        Ok(content) => content,
        Err(response) => return Ok(response),
    };
    let split_options = match resolve_split_request(&body) {
        Ok(options) => options,
        Err(response) => return Ok(response),
    };
    let (
        effective_chunk_size,
        effective_overlap,
        effective_unit,
        effective_split_mode,
        profile_name,
    ) = split_options;

    let chunks = crate::splitter::split_text(
        &content,
        effective_chunk_size,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );
    let overlapped = crate::splitter::apply_overlap(
        chunks,
        effective_overlap,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );
    let preview_limit: usize = body
        .get("preview_chars")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let preview_chunks: usize = body
        .get("preview_chunks")
        .and_then(|v| v.as_u64())
        .unwrap_or(3) as usize;
    let preview = overlapped
        .iter()
        .enumerate()
        .take(preview_chunks)
        .map(|(index, chunk)| {
            let text = if preview_limit == 0 {
                String::new()
            } else {
                chunk.chars().take(preview_limit).collect()
            };
            serde_json::json!({
                "index": index,
                "byte_len": chunk.len(),
                "text": text,
            })
        })
        .collect::<Vec<_>>();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "chunks": overlapped.len(),
        "chunk_size": effective_chunk_size,
        "overlap": effective_overlap,
        "unit": serde_json::to_value(&effective_unit).unwrap_or(serde_json::Value::String("byte".into())),
        "split_mode": serde_json::to_value(&effective_split_mode).unwrap_or(serde_json::Value::String("word".into())),
        "profile": profile_name,
        "total_size": content.len(),
        "word_count": crate::splitter::count_words(&content),
        "estimated_tokens": crate::splitter::estimate_tokens(&content),
        "preview_chunks": preview,
    })))
}

/// POST /api/split-download — download split chunks as a zip of plain .txt files
pub async fn api_split_download(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let content = match resolve_split_content(&body) {
        Ok(content) => content,
        Err(response) => return Ok(response),
    };
    let split_options = match resolve_split_request(&body) {
        Ok(options) => options,
        Err(response) => return Ok(response),
    };
    let (effective_chunk_size, effective_overlap, effective_unit, effective_split_mode, _) =
        split_options;

    if content.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": "empty content"})));
    }

    let chunks = crate::splitter::split_text(
        &content,
        effective_chunk_size,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );
    let overlapped = crate::splitter::apply_overlap(
        chunks,
        effective_overlap,
        effective_unit,
        effective_split_mode,
    );
    let zip_bytes = match create_split_zip(&overlapped) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Ok(HttpResponse::InternalServerError().json(serde_json::json!({
                "error": format!("failed to create zip: {}", e)
            })))
        }
    };
    let filename = format!("split_chunks_{}.zip", Utc::now().format("%Y%m%d_%H%M%S"));

    Ok(HttpResponse::Ok()
        .content_type("application/zip")
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", filename),
        ))
        .body(zip_bytes))
}

fn create_split_zip(chunks: &[String]) -> std::io::Result<Vec<u8>> {
    use std::io::{Cursor, Write};
    use zip::{write::FileOptions, CompressionMethod, ZipWriter};

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = FileOptions::<'_, ()>::default().compression_method(CompressionMethod::Deflated);

    for (i, chunk) in chunks.iter().enumerate() {
        let filename = format!("part_{:04}.txt", i + 1);
        zip.start_file(filename, options)?;
        zip.write_all(chunk.as_bytes())?;
    }

    Ok(zip.finish()?.into_inner())
}

/// POST /api/split-upload — split text and upload all chunks as pastes
pub async fn api_split_upload(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    use sha2::{Digest, Sha256};

    let content = match resolve_split_content(&body) {
        Ok(content) => content,
        Err(response) => return Ok(response),
    };
    let paste_id = body
        .get("paste_id")
        .and_then(|v| v.as_str())
        .or_else(|| body.get("id").and_then(|v| v.as_str()))
        .unwrap_or("paste");
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("split_{}", paste_id));
    let split_options = match resolve_split_request(&body) {
        Ok(options) => options,
        Err(response) => return Ok(response),
    };
    let (
        effective_chunk_size,
        effective_overlap,
        effective_unit,
        effective_split_mode,
        profile_name,
    ) = split_options;

    if content.is_empty() {
        return Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": "empty content"})));
    }

    let chunks = crate::splitter::split_text(
        &content,
        effective_chunk_size,
        effective_unit.clone(),
        effective_split_mode.clone(),
    );
    let overlapped = crate::splitter::apply_overlap(
        chunks,
        effective_overlap,
        effective_unit,
        effective_split_mode,
    );

    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let mut chunk_ids = Vec::new();

    for (i, chunk) in overlapped.iter().enumerate() {
        let id = format!("{}_{}_part{:04}", ts, title, i);
        let filename = format!("{}.txt", id);
        let uucp = format!("{}/{}", uucp_dir, filename);

        let mut hasher = Sha256::new();
        hasher.update(chunk.as_bytes());
        let hash = hasher.finalize();
        let local_cid = crate::ipfs::cid_from_digest(&hash);
        let witness = hex::encode(&hash);

        let paste_content = format!("--- {} ---\nTitle: {} (chunk {}/{})\nKeywords: split, chunk\nCID: {}\nWitness: {}\n\n{}\n",
            id, title, i + 1, overlapped.len(), local_cid, witness, chunk);

        fs::write(&uucp, &paste_content).ok();
        chunk_ids.push(id);
    }

    // Index paste
    let index_id = format!("{}_{}_index", ts, title);
    let index_filename = format!("{}.txt", index_id);
    let index_uucp = format!("{}/{}", uucp_dir, index_filename);
    let index_content = format!(
        "=== Split Index ===\nTitle: {}\nDate: {}\nTotal chunks: {}\nProfile: {}\n\n{}\n",
        title,
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
        overlapped.len(),
        profile_name.unwrap_or_else(|| "custom".to_string()),
        chunk_ids
            .iter()
            .enumerate()
            .map(|(i, id)| format!("Chunk {:04}: /paste/{}\n", i, id))
            .collect::<String>()
    );
    fs::write(&index_uucp, &index_content).ok();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "chunks": overlapped.len(),
        "chunk_ids": chunk_ids,
        "index_id": index_id,
        "url": format!("/paste/{}", index_id),
        "total_size": content.len(),
        "word_count": crate::splitter::count_words(&content),
        "estimated_tokens": crate::splitter::estimate_tokens(&content),
    })))
}

fn resolve_split_request(
    body: &serde_json::Value,
) -> std::result::Result<(usize, usize, SplitUnit, SplitMode, Option<String>), HttpResponse> {
    let chunk_size = body
        .get("chunk_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(102400) as usize;
    let overlap = body.get("overlap").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let profile_name = body
        .get("profile")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    if let Some(name) = profile_name.as_deref() {
        if let Some(profile) = SplitProfile::find_preset(name) {
            return Ok((
                profile.chunk_size,
                profile.overlap,
                profile.unit,
                profile.split_mode,
                Some(name.to_string()),
            ));
        }

        return Err(HttpResponse::BadRequest().json(serde_json::json!({
            "error": format!("unknown profile: {}", name),
            "available": SplitProfile::presets().iter().map(|p| p.name.clone()).collect::<Vec<_>>()
        })));
    }

    let unit = match body.get("unit").and_then(|v| v.as_str()) {
        Some(value) => parse_split_unit(value)
            .map_err(|e| HttpResponse::BadRequest().json(serde_json::json!({"error": e})))?,
        None => SplitUnit::Byte,
    };
    let split_mode = match body.get("split_mode").and_then(|v| v.as_str()) {
        Some(value) => parse_split_mode(value)
            .map_err(|e| HttpResponse::BadRequest().json(serde_json::json!({"error": e})))?,
        None => SplitMode::Word,
    };

    Ok((chunk_size, overlap, unit, split_mode, None))
}

fn parse_split_unit(value: &str) -> std::result::Result<SplitUnit, String> {
    match value.to_ascii_lowercase().as_str() {
        "byte" | "bytes" | "b" => Ok(SplitUnit::Byte),
        "word" | "words" | "w" => Ok(SplitUnit::Word),
        "token" | "tokens" | "tok" => Ok(SplitUnit::Token),
        _ => Err(format!("unknown unit: {}", value)),
    }
}

fn parse_split_mode(value: &str) -> std::result::Result<SplitMode, String> {
    match value.to_ascii_lowercase().as_str() {
        "line" | "newline" => Ok(SplitMode::Line),
        "word" | "word-boundary" => Ok(SplitMode::Word),
        "exact" => Ok(SplitMode::Exact),
        _ => Err(format!("unknown split_mode: {}", value)),
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn html_escape(s: &str) -> String {
    view::html_escape(s)
}

/// A JS string literal escaped for a double-quoted HTML attribute, for
/// `onclick="copy(<literal>)"`. The literal's own quotes must be entity-encoded
/// or they would end the attribute before the browser decodes it.
fn js_attr(s: &str) -> String {
    html_escape(&view::js_string(s))
}

fn format_size(size: u64) -> String {
    if size > 1024 * 1024 * 1024 {
        format!("{:.2} GiB", size as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if size > 1024 * 1024 {
        format!("{:.2} MiB", size as f64 / (1024.0 * 1024.0))
    } else if size > 1024 {
        format!("{:.2} KiB", size as f64 / 1024.0)
    } else {
        format!("{} B", size)
    }
}

// ─── Nix Skill Handlers ────────────────────────────────────────────────

/// POST /api/nix-skill/analyze — Analyze a flake.nix file
/// Body: {"path": "/path/to/flake.nix"}
pub async fn nix_skill_analyze(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let path = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => {
            return Ok(HttpResponse::BadRequest().json(serde_json::json!({
                "error": "Missing 'path' parameter"
            })))
        }
    };

    match crate::nix_skill::analyze_flake(&path) {
        Ok(analysis) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "status": "ok",
            "analysis": analysis,
        }))),
        Err(e) => Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": e,
            "path": path,
        }))),
    }
}

/// POST /api/nix-skill/find — Find and analyze all flake.nix files in a directory
/// Body: {"directory": "~/dasl", "max_depth": 4}
pub async fn nix_skill_find(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
    let directory = body
        .get("directory")
        .and_then(|v| v.as_str())
        .unwrap_or("~/dasl")
        .to_string();
    let max_depth: usize = body.get("max_depth").and_then(|v| v.as_i64()).unwrap_or(4) as usize;

    let dir = directory.replace(
        "~",
        &env::var("HOME").unwrap_or_else(|_| "/home/mdupont".to_string()),
    );

    // Find all flake.nix files up to max_depth
    let mut paths = Vec::new();
    let mut dirs_to_check = vec![(dir.clone(), 0)];

    while let Some((current_dir, depth)) = dirs_to_check.pop() {
        if depth > max_depth {
            continue;
        }
        let entries = match std::fs::read_dir(&current_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() && depth < max_depth {
                dirs_to_check.push((entry_path.display().to_string(), depth + 1));
            } else if entry_path.is_file()
                && entry_path.file_name().map_or(false, |n| n == "flake.nix")
            {
                paths.push(entry_path.display().to_string());
            }
        }
    }

    let analyses = crate::nix_skill::analyze_flakes(&paths);

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "directory": directory,
        "max_depth": max_depth,
        "total_flakes": analyses.len(),
        "flakes": analyses,
    })))
}

// ─── Split Profile API ────────────────────────────────────────────────

/// GET /api/split-profiles — list all split profiles (built-in + custom)
pub async fn list_split_profiles() -> Result<HttpResponse> {
    let presets = SplitProfile::presets();
    // TODO: load custom profiles from a config file
    let custom: Vec<SplitProfile> = Vec::new();
    let all: Vec<&SplitProfile> = presets.iter().chain(custom.iter()).collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "profiles": all,
    })))
}

/// GET /api/split-profiles/{name} — get a specific profile
pub async fn get_split_profile(path: web::Path<String>) -> Result<HttpResponse> {
    let name = path.into_inner();
    if let Some(profile) = SplitProfile::find_preset(&name) {
        Ok(HttpResponse::Ok().json(profile))
    } else {
        Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("profile '{}' not found", name),
            "available": SplitProfile::presets().iter().map(|p| p.name.clone()).collect::<Vec<_>>()
        })))
    }
}

/// POST /api/split-profiles — create a custom profile
pub async fn create_split_profile(body: web::Json<SplitProfileRequest>) -> Result<HttpResponse> {
    // Don't allow overwriting built-in profiles
    if SplitProfile::find_preset(&body.name).is_some() {
        return Ok(HttpResponse::Conflict().json(serde_json::json!({
            "error": format!("cannot overwrite built-in profile '{}'", body.name)
        })));
    }

    let profile = SplitProfile {
        name: body.name.clone(),
        label: body.label.clone().unwrap_or_else(|| body.name.clone()),
        context_window: body.context_window.unwrap_or(body.chunk_size * 2),
        chunk_size: body.chunk_size,
        unit: body.unit.clone().unwrap_or(SplitUnit::Byte),
        overlap: body.overlap.unwrap_or(0),
        max_output_tokens: body.max_output_tokens.unwrap_or(4096),
        split_mode: body.split_mode.clone().unwrap_or(SplitMode::Word),
        builtin: false,
        description: body.description.clone(),
    };

    // TODO: persist custom profiles to a config file
    Ok(HttpResponse::Created().json(profile))
}

// ─── Git Mount Handlers ──────────────────────────────────────────────

/// GET /git-browse — list all mounted git repos
pub async fn git_browse() -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let mut cache = crate::git_mount::get_cache();

    let mount_cards: String = cache.mounts.values().map(|m| {
        let commit_short = m.head_commit.as_deref()
            .map(|c| &c[..7.min(c.len())])
            .unwrap_or("n/a");
        let branch = m.branch.as_deref().unwrap_or("detached");

        format!(r#"<div class="mount-card" style="background:#111;border:1px solid #0f0;border-radius:8px;padding:15px;margin:10px 0">
<h3><a href="{}/git-browse/{}">📁 {}</a></h3>
<p style="color:#666;font-size:12px">🔀 {} · {}</p>
</div>"#, base_path, m.id, m.name, branch, commit_short)
    }).collect();

    let stats = cache.stats();

    let html = format!(
        r##"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Git Mounts — Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:900px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;border-bottom:1px solid #333}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.mount-card:hover{{border-color:#0ff}}
</style>
</head><body>
<div class="nav"><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/git-browse">📁 Git</a></div>
<h1>📁 Git Mounts</h1>
<p style="color:#888">Mounted git repositories — demand-cached, LRU-evicted</p>
<p style="color:#666;font-size:12px">Cache: {} files · {} dirs · {} total accesses</p>
<div>{}</div>
</body></html>"##,
        base_path,
        base_path,
        base_path,
        stats["cached_files"],
        stats["cached_dirs"],
        stats["total_accesses"],
        mount_cards
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// GET /git-browse/{mount_id} — browse a mounted repo
pub async fn git_browse_mount(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let mount_id = path.into_inner();
    let sub_path = query.get("path").map(|s| s.as_str()).unwrap_or("");

    let (entries, mount_name, commit_short, branch) = {
        let mut cache = crate::git_mount::get_cache();
        let entries = cache.list_dir(&mount_id, sub_path);

        if entries.is_empty() && !sub_path.is_empty() {
            // Maybe it's a file, not a directory — read and return view
            if let Some(content) = cache.read_file(&mount_id, sub_path) {
                // Drop lock before calling git_view_file_content (which acquires it)
                drop(cache);
                return git_view_file_content(&mount_id, sub_path, &content, &base_path);
            }
        }

        let mount_info = cache.mounts.get(&mount_id);
        let mount_name = mount_info
            .map(|m| m.name.clone())
            .unwrap_or_else(|| mount_id.clone());
        let commit_short = mount_info
            .and_then(|m| m.head_commit.as_deref())
            .map(|c| c[..7.min(c.len())].to_string())
            .unwrap_or_else(|| "n/a".to_string());
        let branch = mount_info
            .and_then(|m| m.branch.clone())
            .unwrap_or_else(|| "detached".to_string());

        (entries, mount_name, commit_short, branch)
    };

    // Breadcrumb
    let mut breadcrumb = format!(
        r#"<a href="{}/git-browse">📁 Mounts</a> / <a href="{}/git-browse/{}">{}</a>"#,
        base_path, base_path, mount_id, mount_name
    );
    if !sub_path.is_empty() {
        let parts: Vec<&str> = sub_path.split('/').filter(|s| !s.is_empty()).collect();
        let mut accumulated = String::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                accumulated.push('/');
            }
            accumulated.push_str(part);
            if i < parts.len() - 1 {
                breadcrumb.push_str(&format!(
                    r#" / <a href="{}/git-browse/{}?path={}">{}</a>"#,
                    base_path, mount_id, accumulated, part
                ));
            } else {
                breadcrumb.push_str(&format!(" / {}", part));
            }
        }
    }

    let items: String = entries.iter().map(|e| {
        let icon = if e.is_submodule { "🔗" } else if e.is_dir { "📁" } else { "📄" };
        let link = if e.is_dir {
            format!(r#"<a href="{}/git-browse/{}?path={}">{} {}</a>"#, base_path, mount_id, e.rel_path, icon, e.name)
        } else {
            format!(r#"<a href="{}/git-view/{}/{}">{} {}</a>"#, base_path, mount_id, e.rel_path, icon, e.name)
        };
        let size_str = if e.size > 0 {
            if e.size > 1_000_000 { format!("{:.1}M", e.size as f64 / 1_000_000.0) }
            else if e.size > 1_000 { format!("{:.0}K", e.size as f64 / 1_000.0) }
            else { format!("{}B", e.size) }
        } else { String::new() };
        let badge = if e.is_submodule { r#"<span style="color:#f90;font-size:11px">submodule</span>"# } else { "" };
        format!(r#"<div style="border-bottom:1px solid #222;padding:6px 0">{} {} <span style="color:#666;font-size:12px">{}</span></div>"#, link, badge, size_str)
    }).collect();

    let html = format!(
        r##"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{} — Git Browse</title>
<style>
body{{font-family:monospace;max-width:900px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;border-bottom:1px solid #333}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.breadcrumb{{color:#888;font-size:13px;margin-bottom:10px}}
</style>
</head><body>
<div class="nav"><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/git-browse">📁 Git</a></div>
<div class="breadcrumb">{}</div>
<h1>📁 {}</h1>
<p style="color:#666;font-size:12px">🔀 {} · {}</p>
<div style="margin-top:15px">{}</div>
</body></html>"##,
        mount_name,
        base_path,
        base_path,
        base_path,
        breadcrumb,
        mount_name,
        branch,
        commit_short,
        items
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// GET /git-view/{mount_id}/{path:.*} — view a file from a git mount
pub async fn git_view_file(path: web::Path<(String, String)>) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let (mount_id, sub_path) = path.into_inner();

    let content = {
        let mut cache = crate::git_mount::get_cache();
        match cache.read_file(&mount_id, &sub_path) {
            Some(c) => c,
            None => return Ok(HttpResponse::NotFound().body("File not found")),
        }
    };

    git_view_file_content(&mount_id, &sub_path, &content, &base_path)
}

/// Render a file view page (shared between browse and direct view).
fn git_view_file_content(
    mount_id: &str,
    sub_path: &str,
    content: &str,
    base_path: &str,
) -> Result<HttpResponse> {
    let mount_name = {
        let cache = crate::git_mount::get_cache();
        cache
            .mounts
            .get(mount_id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| mount_id.to_string())
    };

    let ext = Path::new(sub_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("txt")
        .to_string();

    let fname = Path::new(sub_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    let commit_short = {
        let cache = crate::git_mount::get_cache();
        cache
            .get_file_entry(mount_id, sub_path)
            .and_then(|f| {
                f.head_commit
                    .as_deref()
                    .map(|c| c[..7.min(c.len())].to_string())
            })
            .unwrap_or_else(|| "n/a".to_string())
    };

    // Breadcrumb
    let parts: Vec<&str> = sub_path.split('/').filter(|s| !s.is_empty()).collect();
    let mut breadcrumb = format!(
        r#"<a href="{}/git-browse">📁 Mounts</a> / <a href="{}/git-browse/{}">{}</a>"#,
        base_path, base_path, mount_id, mount_name
    );
    let mut accumulated = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            accumulated.push('/');
        }
        accumulated.push_str(part);
        if i < parts.len() - 1 {
            breadcrumb.push_str(&format!(
                r#" / <a href="{}/git-browse/{}?path={}">{}</a>"#,
                base_path, mount_id, accumulated, part
            ));
        } else {
            breadcrumb.push_str(&format!(" / {}", part));
        }
    }

    // Syntax class for common languages
    let lang_class = match ext.as_str() {
        "rs" => "language-rust",
        "py" => "language-python",
        "js" | "ts" => "language-javascript",
        "go" => "language-go",
        "java" => "language-java",
        "c" | "h" => "language-c",
        "cpp" | "hpp" => "language-cpp",
        "html" => "language-html",
        "css" => "language-css",
        "json" => "language-json",
        "toml" | "nix" => "language-toml",
        "yaml" | "yml" => "language-yaml",
        "md" => "language-markdown",
        "sh" | "bash" => "language-bash",
        "org" => "language-org",
        "lean" => "language-lean",
        _ => "",
    };

    // Escape HTML in content
    let escaped = html_escape(content);

    let html = format!(
        r##"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>{} — Git View</title>
<style>
body{{font-family:monospace;max-width:1100px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;border-bottom:1px solid #333}}
pre{{background:#111;padding:20px;border:1px solid #333;overflow-x:auto;white-space:pre;tab-size:4}}
.nav{{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}}
.breadcrumb{{color:#888;font-size:13px;margin-bottom:10px}}
.meta{{color:#888;font-size:0.9em}}
.line-numbers{{color:#555;text-align:right;padding-right:10px;border-right:1px solid #333;user-select:none}}
code{{font-family:monospace;font-size:13px}}
</style>
</head><body>
<div class="nav"><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/git-browse">📁 Git</a></div>
<div class="breadcrumb">{}</div>
<h1>📄 {}</h1>
<p class="meta">📁 {} · {} · 🔀 {}</p>
<hr>
<pre><code class="{}">{}</code></pre>
</body></html>"##,
        fname,
        base_path,
        base_path,
        base_path,
        breadcrumb,
        fname,
        sub_path,
        ext,
        commit_short,
        lang_class,
        escaped
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// GET /api/git-search?q=... — search git-mounted files
///
/// Reads the whole index (`/search-config`'s roots, walked by
/// [`crate::git_mount::GitMountCache::index_all`]) rather than only the rows
/// browsing has touched, and bounds the content scan by files and bytes.
pub async fn api_git_search(req: HttpRequest) -> Result<HttpResponse> {
    let uri = req.uri().to_string();
    let query = match parse_query_param(&uri, "q") {
        Some(q) if !q.is_empty() => q,
        _ => {
            return Ok(HttpResponse::BadRequest().json(serde_json::json!({
                "error": "Missing query parameter: q",
                "usage": "curl 'http://localhost:8090/api/git-search?q=cbor'"
            })))
        }
    };

    let limit: usize = parse_query_param(&uri, "limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    let search_content = parse_query_param(&uri, "content")
        .map(|s| s != "0")
        .unwrap_or(true);
    let mode = crate::search_core::Mode::parse(
        &parse_query_param(&uri, "mode").unwrap_or_else(|| "phrase".to_string()),
    );
    let config = crate::search_config::load();
    let mounts = config.git.clone();
    let asked = query.clone();

    let answer = web::block(move || {
        let cache = crate::git_mount::get_cache();
        let indexed = cache.files.len();

        // Filename/path matches
        let names = cache.search_names_indexed(&asked, limit);
        let mut skip = std::collections::HashSet::new();
        let file_results: Vec<serde_json::Value> = names
            .iter()
            .map(|e| {
                skip.insert(format!("{}:{}", e.mount_id, e.rel_path));
                serde_json::json!({
                    "type": "file",
                    "mount_id": e.mount_id,
                    "path": e.rel_path,
                    "name": e.name,
                    "ext": e.ext,
                    "size": e.size,
                    "url": format!("/git-view/{}/{}", e.mount_id, e.rel_path),
                    "is_submodule": e.is_submodule,
                    "head_commit": e.head_commit,
                })
            })
            .collect();

        let mut results = file_results;
        let mut truncated = false;

        // Content matches
        if search_content && results.len() < limit {
            let remaining = limit - results.len();
            let (hits, cut) = cache.search_content_bounded(
                &asked,
                remaining,
                mode,
                config.budgets.git_content_files,
                config.budgets.git_content_bytes,
                &skip,
            );
            truncated = cut;
            for (entry, excerpt) in hits {
                results.push(serde_json::json!({
                    "type": "content",
                    "mount_id": entry.mount_id,
                    "path": entry.rel_path,
                    "name": entry.name,
                    "ext": entry.ext,
                    "size": entry.size,
                    "url": format!("/git-view/{}/{}", entry.mount_id, entry.rel_path),
                    "excerpt": excerpt,
                    "is_submodule": entry.is_submodule,
                    "head_commit": entry.head_commit,
                }));
            }
        }

        (results, indexed, truncated)
    })
    .await
    .map_err(|error| actix_web::error::ErrorInternalServerError(format!("git search: {error}")))?;

    let (results, indexed, truncated) = answer;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": query,
        "total": results.len(),
        "results": results,
        "indexed": indexed,
        "truncated": truncated,
        "mounts": mounts,
    })))
}

/// GET /api/git-index — return cache info
pub async fn api_git_index() -> Result<HttpResponse> {
    let mut cache = crate::git_mount::get_cache();
    let mounts: Vec<serde_json::Value> = cache
        .mounts
        .values()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "root": m.root,
                "name": m.name,
                "head_commit": m.head_commit,
                "branch": m.branch,
            })
        })
        .collect();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "mounts": mounts,
        "stats": cache.stats(),
    })))
}

/// POST /api/mesh/ping — Receive a ping from another relay
pub async fn receive_mesh_ping(
    state: web::Data<Arc<MeshState>>,
    msg: web::Json<MeshMessage>,
) -> ActixResult<HttpResponse> {
    state.handle_message(msg.into_inner()).await.map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(HttpResponse::Ok().json(serde_json::json!({"ok": true})))
}

/// POST /api/mesh/announce — Announce this relay's identity
pub async fn announce_identity(
    state: web::Data<Arc<MeshState>>,
    identity: web::Json<Identity>,
) -> ActixResult<HttpResponse> {
    let identity = identity.into_inner();
    state.save_identity(&identity).await.map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(HttpResponse::Ok().json(serde_json::json!({"ok": true})))
}

/// POST /api/git-reindex — flush cache to disk
pub async fn api_git_reindex() -> Result<HttpResponse> {
    let mut cache = crate::git_mount::get_cache();
    cache.flush_to_disk();

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "stats": cache.stats(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    // `actix_web::test` is both a module and a `#[test]`-shaped proc macro, and
    // a plain `use actix_web::test;` imports both. Then a bare `#[test]`
    // resolves to the macro, which requires an async fn, and every sync test in
    // this module fails to compile with "the async keyword is missing".
    // Import the module under a name that cannot shadow the attribute.
    use actix_web::test as web_test;
    use std::sync::OnceLock;

    /// Serialises the tests that read or write process environment.
    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    struct EnvVarGuard {
        name: &'static str,
        original: Option<String>,
    }

    impl EnvVarGuard {
        fn set(name: &'static str, value: Option<&str>) -> Self {
            let original = env::var(name).ok();
            match value {
                Some(value) => env::set_var(name, value),
                None => env::remove_var(name),
            }
            Self { name, original }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => env::set_var(self.name, value),
                None => env::remove_var(self.name),
            }
        }
    }

    /// A CID no source has is answered with a page, one row per source, and
    /// links that keep the mount path — not a dump of a gateway's HTML.
    #[actix_web::test]
    async fn a_missing_block_report_names_each_source_and_links_back() {
        let _guard = env_lock().lock().unwrap();
        let _base = EnvVarGuard::set("BASE_PATH", Some("/pastebin"));
        let _url = EnvVarGuard::set("BASE_URL", Some("https://example.test"));
        let cid = "bafkreiabc";
        let detail = format!(
            "{cid}\nnode store http://127.0.0.1:5001: block was not found locally\n\
             node network http://127.0.0.1:5001: context deadline exceeded"
        );

        let response = ipfs_missing(cid, &detail);
        assert_eq!(response.status(), actix_web::http::StatusCode::NOT_FOUND);
        let body = actix_web::body::to_bytes(response.into_body()).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();

        assert!(html.contains("node store"));
        assert!(html.contains("node network"));
        assert!(html.contains("href=\"/pastebin/ipfs/bafkreiabc\""));
        assert!(html.contains("href=\"/pastebin/search?q=bafkreiabc\""));
        // The CID leads the detail; it is the heading, not a source row.
        assert!(!html.contains("<li><code>bafkreiabc</code></li>"));

        // The copy-and-paste block: absolute URL, every attempt, one per line.
        assert!(html.contains("<pre id=\"report\">"));
        assert!(html.contains("Copy report"));
        assert!(html.contains("url: https://example.test/pastebin/ipfs/bafkreiabc"));
        assert!(html.contains("sources tried:\n  node store"));
        assert!(html.contains("\n  node network"));
    }

    /// A paste served through a proxy must advertise the public origin in its
    /// access commands, not the loopback address the process binds.
    #[actix_web::test]
    async fn access_commands_use_the_forwarded_origin() {
        let _guard = env_lock().lock().unwrap();
        let _base_url_env = EnvVarGuard::set("BASE_URL", None);

        let req = web_test::TestRequest::default()
            .insert_header(("Host", "pastebin.xware.online"))
            .insert_header(("X-Forwarded-Host", "pastebin.xware.online"))
            .insert_header(("X-Forwarded-Proto", "https"))
            .to_http_request();

        let base_url = normalized_base_url(&req, "");
        assert_eq!(base_url, "https://pastebin.xware.online");

        let ipfs_cid = "QmdckCoPuhEtiNzREtqpYn8dBgY8ifcG82Q4eyEdGCLEiu";
        let id = "20260317_211812_untitled";
        let commands = access_commands(&base_url, id, Some(ipfs_cid));

        assert_eq!(commands.raw, format!("curl https://pastebin.xware.online/raw/{}", id));
        assert_eq!(
            commands.ipfs,
            format!("curl https://pastebin.xware.online/ipfs/{}", ipfs_cid)
        );
        assert!(commands.reply.contains("https://pastebin.xware.online/paste"));
        assert!(!commands.raw.contains("localhost"));
    }

    /// A paste id in a plugin URL is advertised under the same public origin.
    #[actix_web::test]
    async fn plugin_url_uses_the_forwarded_origin() {
        let _guard = env_lock().lock().unwrap();
        let _base_url_env = EnvVarGuard::set("BASE_URL", None);

        let req = web_test::TestRequest::default()
            .insert_header(("Host", "pastebin.xware.online"))
            .insert_header(("X-Forwarded-Proto", "https"))
            .to_http_request();

        assert_eq!(
            normalized_base_url(&req, "/pastebin"),
            "https://pastebin.xware.online/pastebin"
        );
    }

    /// An explicit BASE_URL wins over whatever the request claims.
    #[actix_web::test]
    async fn base_url_override_wins_over_the_request() {
        let _guard = env_lock().lock().unwrap();
        let _base_url_env = EnvVarGuard::set("BASE_URL", Some("https://public.example"));

        let req = web_test::TestRequest::default()
            .insert_header(("Host", "internal.local"))
            .to_http_request();

        assert_eq!(normalized_base_url(&req, ""), "https://public.example");
        assert_eq!(
            normalized_base_url(&req, "/pastebin"),
            "https://public.example/pastebin"
        );
        assert_eq!(
            normalized_base_url(&req, "pastebin"),
            "https://public.example/pastebin"
        );
    }

    /// Posting the same content twice reuses the stored paste, and the only
    /// file written is the paste itself: its CID is in its name, so no
    /// `<cid>.cid` sidecar is created to remember the mapping.
    #[actix_web::test]
    async fn identical_content_reuses_the_paste_without_a_cid_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().to_str().unwrap().to_string();
        let paste = || Paste {
            content: Some("the same bytes".to_string()),
            cid: None,
            title: Some("same".to_string()),
            description: None,
            keywords: None,
            reply_to: None,
        };

        let mut ids = Vec::new();
        let mut body = serde_json::Value::Null;
        for _ in 0..2 {
            let response = create_paste_in(paste(), &spool).await.unwrap();
            let bytes = actix_web::body::to_bytes(response.into_body()).await.unwrap();
            body = serde_json::from_slice(&bytes).unwrap();
            ids.push(body["id"].as_str().unwrap().to_string());
        }
        assert_eq!(ids[0], ids[1], "identical content must reuse the paste");

        let cid = body["cid"].as_str().unwrap();
        let token = crate::ipfs::cid_token(cid).unwrap();
        assert!(
            ids[0].ends_with(&token),
            "id {} should end with the CID token {}",
            ids[0],
            token
        );
        assert_eq!(
            crate::ipfs::paste_id_for_cid(dir.path(), cid).as_deref(),
            Some(ids[0].as_str()),
            "the CID permalink must resolve through the filename alone"
        );

        let files: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !files.iter().any(|name| name.ends_with(".cid")),
            "a CID sidecar was written: {:?}",
            files
        );
        assert_eq!(
            files.iter().filter(|name| name.ends_with(".txt")).count(),
            1,
            "{:?}",
            files
        );
    }

    #[test]
    fn similarity_score_prefers_shared_keywords_and_content_terms() {
        let source_terms = vec!["rust".to_string(), "nix".to_string(), "flake".to_string()];
        let source_keywords = vec!["rust".to_string(), "nix".to_string()];
        let source_ngrams = vec![("nix rust flake".to_string(), 2)];

        let shared = PasteIndex {
        author: String::new(),
            id: "shared".to_string(),
            title: "Rust Nix Flake".to_string(),
            description: Some("nix rust flake notes".to_string()),
            keywords: vec!["rust".to_string(), "nix".to_string()],
            ngrams: vec![("nix rust flake".to_string(), 2)],
            timestamp: "2".to_string(),
            ..PasteIndex::default()
        };
        let unrelated = PasteIndex {
        author: String::new(),
            id: "unrelated".to_string(),
            title: "Unrelated Paste".to_string(),
            description: Some("different topic".to_string()),
            keywords: vec!["other".to_string()],
            ngrams: vec![("other topic".to_string(), 2)],
            timestamp: "1".to_string(),
            ..PasteIndex::default()
        };

        let shared_score = similarity_score(
            &source_terms,
            &source_keywords,
            &source_ngrams,
            &shared,
            Some("this paste also discusses nix rust flake"),
        );
        let unrelated_score = similarity_score(
            &source_terms,
            &source_keywords,
            &source_ngrams,
            &unrelated,
            Some("this paste discusses unrelated topics"),
        );

        assert!(shared_score > unrelated_score);
    }

    #[test]
    fn split_export_text_respects_max_bytes_on_line_boundaries() {
        let content = "alpha\nbeta\ngamma\n";
        let parts = split_export_text("abc/123", content, 8);

        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].0, "thread-abc-123-part-001.txt");
        assert_eq!(parts[0].1, "alpha\n");
        assert_eq!(parts[1].1, "beta\n");
        assert_eq!(parts[2].1, "gamma\n");
    }

    #[test]
    fn percent_decode_handles_plus_and_all_escapes() {
        // the old fixed table missed these
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("11%3A14%3A16"), "11:14:16");
        assert_eq!(percent_decode("%28x%29"), "(x)");
        assert_eq!(percent_decode("%2C%20%2F"), ", /");
        // invalid escapes are kept, not dropped
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("a%ZZb"), "a%ZZb");
        // utf-8 bytes survive
        assert_eq!(percent_decode("caf%C3%A9"), "café");
    }

    #[test]
    fn parse_query_param_decodes_colons_and_plus() {
        let uri = "/api/search?q=2026-09-10T11%3A14%3A16&limit=5";
        assert_eq!(parse_query_param(uri, "q").as_deref(), Some("2026-09-10T11:14:16"));
        assert_eq!(parse_query_param(uri, "limit").as_deref(), Some("5"));
        let plus = "/api/search?q=kant+invite";
        assert_eq!(parse_query_param(plus, "q").as_deref(), Some("kant invite"));
    }

    #[test]
    fn read_paste_content_strips_escaped_rdfa_footer_and_keeps_html_content() {
        let dir = std::env::temp_dir().join("kant-paste-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("paste_with_html.txt");
        // a paste whose own text contains a bare <div>, followed by the
        // escaped sheaf footer the server writes
        let stored = "--- id ---\nTitle: t\nKeywords: k\nCID: bafk1\nWitness: w\nIPFS: \n\
                      DASL: d\nReply-To: \nSheaf: 1,2,3 raw p=1\n\n\
                      <div>user content here</div>\n\n\
                      &lt;div typeof=\"erdfa:SheafSection dasl:Type5\" about=\"#bafk1\"&gt;\n\
                      &lt;/div&gt;\n";
        std::fs::write(&path, stored).unwrap();
        let got = read_paste_content(path.to_str().unwrap()).unwrap();
        assert_eq!(got, "<div>user content here</div>");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn qid_record_reads_mul_label_and_claims() {
        // `languages=en` no longer returns a label for many items; the value
        // lives under `mul`, so the record must fall through to it.
        let entity = serde_json::json!({
            "labels": {"mul": {"language": "mul", "value": "Douglas Adams"}},
            "descriptions": {"en": {"language": "en", "value": "British writer"}},
            "claims": {
                "P18": [{"mainsnak": {"datavalue": {"value": "Douglas Adams.jpg", "type": "string"}}}],
                "P373": [{"mainsnak": {"datavalue": {"value": "Douglas Adams", "type": "string"}}}],
                "P569": [{"mainsnak": {"datavalue": {"value": {"time": "+1952-03-11T00:00:00Z"}, "type": "time"}}}],
                "P570": [{"mainsnak": {"datavalue": {"value": {"time": "+2001-05-11T00:00:00Z"}, "type": "time"}}}],
                "P625": [{"mainsnak": {"datavalue": {"value": {"latitude": 51.5, "longitude": -0.1}, "type": "globecoordinate"}}}]
            }
        });
        let record = qid_record_from_entity(&entity, "Q42");
        assert_eq!(record.label, "Douglas Adams");
        assert_eq!(record.description, "British writer");
        assert_eq!(record.born, "1952-03-11");
        assert_eq!(record.died, "2001-05-11");
        assert_eq!(record.commons_category, "Douglas Adams");
        assert_eq!(record.image, "Douglas Adams.jpg");
        assert_eq!(record.lat, Some(51.5));
        assert_eq!(record.lon, Some(-0.1));
    }

    #[test]
    fn qid_record_tolerates_an_item_with_no_claims() {
        let entity = serde_json::json!({"labels": {}, "descriptions": {}, "claims": {}});
        let record = qid_record_from_entity(&entity, "Q1");
        assert_eq!(record.label, "");
        assert_eq!(record.born, "");
        assert_eq!(record.lat, None);
    }

    #[test]
    fn bound_filename_leaves_short_names_alone() {
        assert_eq!(bound_filename("20261003_120000_probe.txt".to_string()), "20261003_120000_probe.txt");
    }

    #[test]
    fn bound_filename_keeps_the_title_prefix_when_keywords_blow_up() {
        // Regression: auto_tag emits a repo:... tag per line mentioning github.com, so a
        // real 40MB paste produced a 1412-byte slug. That overran ext4's 255-byte
        // NAME_MAX, the write failed, and — because the write was `.ok()` — the API
        // answered 200 with an id that 404'd forever.
        let keywords = (0..200)
            .map(|i| format!("repo_leanprover_community_mathlib4_{i}"))
            .collect::<Vec<_>>()
            .join("_");
        let bounded = bound_filename(format!("20261003_120000_my_title_{keywords}.txt"));

        assert!(bounded.len() <= 240, "filename must fit a path component: {}", bounded.len());
        assert!(bounded.ends_with(".txt"));
        assert!(bounded.starts_with("20261003_120000_my_title_"), "title prefix preserved");
    }

    #[test]
    fn bound_filename_never_splits_a_multibyte_char() {
        // slugify keeps alphanumeric Unicode letters, so the cut point can land mid-char.
        let bounded = bound_filename(format!("20261003_120000_{}.txt", "\u{4e2d}".repeat(200)));
        assert!(bounded.len() <= 240);
        assert!(bounded.ends_with(".txt"));
        // valid UTF-8 with no replacement/panic means we cut on a char boundary
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
    }

    #[test]
    fn bounded_filename_survives_a_real_filesystem_write() {
        let dir = std::env::temp_dir().join("kant-paste-test-bound");
        let _ = std::fs::create_dir_all(&dir);
        let keywords = (0..300).map(|i| format!("repo_{i}")).collect::<Vec<_>>().join("_");
        let filename = bound_filename(format!("20261003_120000_title_{keywords}.txt"));
        let path = dir.join(&filename);

        std::fs::write(&path, b"x").expect("bounded filename must be writable");
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }
}

/// POST /api/identities — Create a new identity
pub async fn create_identity(
    state: web::Data<Arc<Storage>>,
    ident: web::Json<Identity>,
) -> ActixResult<HttpResponse> {
    let identity = ident.into_inner();
    state.save_identity(&identity).await.map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(HttpResponse::Created().json(identity))
}

/// GET /api/avatars/{owner} — List avatars for a specific owner
pub async fn list_avatars(
    path: web::Path<String>,
    state: web::Data<Arc<Storage>>,
) -> ActixResult<HttpResponse> {
    let owner = path.into_inner();
    let avatars = state.list_avatars(&owner).await;
    Ok(HttpResponse::Ok().json(avatars))
}

/// POST /api/avatars — Upload a new avatar
pub async fn upload_avatar(
    state: web::Data<Arc<Storage>>,
    avatar: web::Json<Avatar>,
) -> ActixResult<HttpResponse> {
    let avatar = avatar.into_inner();
    state.save_avatar(&avatar).await.map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(HttpResponse::Created().json(avatar))
}

/// GET /api/avatars/{id} — Get a specific avatar
pub async fn get_avatar(
    path: web::Path<String>,
    state: web::Data<Arc<Storage>>,
) -> ActixResult<HttpResponse> {
    let id = path.into_inner();
    let avatar = state.load_avatar(&id).await;
    match avatar {
        Some(avatar) => Ok(HttpResponse::Ok().json(avatar)),
        None => Ok(HttpResponse::Ok().json(serde_json::json!({"error": "avatar not found"})))
    }
}

// ========== Plugin handlers (already defined elsewhere) ==========

/// POST /plugins — List plugins
pub async fn list_plugins_handler() -> ActixResult<HttpResponse> {
    Ok(HttpResponse::Ok().body("plugins endpoint"))
}

/// POST /plugin/{name}/{id} — Run a plugin
pub async fn run_plugin_handler(path: web::Path<(String, String)>) -> ActixResult<HttpResponse> {
    let (name, id) = path.into_inner();
    Ok(HttpResponse::Ok().json(serde_json::json!({"name": name, "id": id, "result": "ok"})))
}

/// GET /tile/ipfs — IPFS tile HTML
pub async fn ipfs_tile() -> ActixResult<HttpResponse> {
    let html = crate::ipfs_tile::render_tile();
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

/// GET /tile/ipfs/status — IPFS daemon status JSON
pub async fn ipfs_tile_status() -> ActixResult<HttpResponse> {
    let status = crate::ipfs_tile::status_json();
    Ok(HttpResponse::Ok().json(status))
}

/// GET /tile/ipfs/start — Start IPFS daemon
pub async fn ipfs_tile_start() -> ActixResult<HttpResponse> {
    match crate::ipfs_daemon::start_daemon() {
        Ok(started) => Ok(HttpResponse::Ok().json(serde_json::json!({"started": started}))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/stop — Stop IPFS daemon
pub async fn ipfs_tile_stop() -> ActixResult<HttpResponse> {
    match crate::ipfs_daemon::stop_daemon() {
        Ok(stopped) => Ok(HttpResponse::Ok().json(serde_json::json!({"stopped": stopped}))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/restart — Restart IPFS daemon
pub async fn ipfs_tile_restart() -> ActixResult<HttpResponse> {
    match crate::ipfs_daemon::restart_daemon() {
        Ok(restarted) => Ok(HttpResponse::Ok().json(serde_json::json!({"restarted": restarted}))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/pin/{cid} — Pin a CID
pub async fn ipfs_tile_pin(path: web::Path<String>) -> ActixResult<HttpResponse> {
    let cid = path.into_inner();
    match crate::ipfs_daemon::pin_cid(&cid) {
        Ok(pinned) => Ok(HttpResponse::Ok().json(serde_json::json!({"pinned": pinned}))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/unpin/{cid} — Unpin a CID
///
/// The pin list lives in this process now, so unpin is a real operation. It
/// drops the retention record only; the block stays until someone removes it.
pub async fn ipfs_tile_unpin(path: web::Path<String>) -> ActixResult<HttpResponse> {
    let cid = path.into_inner();
    match crate::ipfs_daemon::unpin_cid(&cid) {
        Ok(true) => Ok(HttpResponse::Ok().json(serde_json::json!({"unpinned": true, "cid": cid}))),
        Ok(false) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "unpinned": false,
            "note": "that CID was not pinned"
        }))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/peers — List connected IPFS peers
pub async fn ipfs_tile_peers() -> ActixResult<HttpResponse> {
    match crate::ipfs_daemon::list_peers() {
        Ok(peers) => Ok(HttpResponse::Ok().json(serde_json::json!({"peers": peers}))),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

/// GET /tile/ipfs/peer/{peer_id} — Get peer reputation
pub async fn ipfs_tile_peer_reputation(path: web::Path<String>) -> ActixResult<HttpResponse> {
    let peer_id = path.into_inner();
    let reputation = crate::ipfs_daemon::get_peer_reputation(&peer_id);
    Ok(HttpResponse::Ok().json(serde_json::json!({"peer_id": peer_id, "reputation": reputation})))
}

/// GET /tile/task-attachments — Task attachments tile HTML
pub async fn task_attachments_tile() -> ActixResult<HttpResponse> {
    let html = crate::task_attachments::render_tile();
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

/// GET /tile/task-attachments/status — Task attachments JSON
pub async fn task_attachments_tile_status() -> ActixResult<HttpResponse> {
    let status = crate::task_attachments::attachments_json();
    Ok(HttpResponse::Ok().json(status))
}

/// POST /tile/task-attachments/add — Add a task attachment
/// Request body for adding a task attachment
#[derive(Deserialize)]
pub struct TaskAttachmentRequest {
    task_id: String,
    paste_id: Option<String>,
    cid: Option<String>,
    ipfs_cid: Option<String>,
    title: String,
    description: Option<String>,
    tags: Vec<String>,
}

/// Create a task attachment from the request body and add it to the store.
pub async fn task_attachments_add(
    req: web::Json<TaskAttachmentRequest>,
) -> ActixResult<HttpResponse> {
    let raw = req.into_inner();
    let attribution = crate::task_attachments::TaskAttachment {
        task_id: raw.task_id,
        paste_id: raw.paste_id,
        cid: raw.cid,
        ipfs_cid: raw.ipfs_cid,
        title: raw.title,
        description: raw.description,
        tags: raw.tags,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    crate::task_attachments::add_attachment(attribution).await;
    Ok(HttpResponse::Ok().json(serde_json::json!({"added": true})))
}

/// GET /api/cid-search?q={cid} — Search pastes by CID
pub async fn cid_search(pool: web::Data<deadpool_postgres::Pool>, req: actix_web::HttpRequest) -> ActixResult<HttpResponse> {
    let query = req.query_string();
    let q = query.split('=').nth(1).unwrap_or("").to_string();

    if q.is_empty() {
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "query": q,
            "count": 0,
            "results": Vec::<serde_json::Value>::new(),
        })));
    }

    let spool =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let client = match pool.get().await {
        Ok(c) => c,
        // No database configured: answer from the spool catalogue rather than
        // failing the query. Postgres is an accelerator, not a requirement.
        Err(e) => {
            let results = crate::search::cid_search_spool(&spool, &q, 100);
            return Ok(HttpResponse::Ok().json(serde_json::json!({
                "query": q,
                "backend": "spool",
                "fallback": format!("postgres: {}", e),
                "count": results.len(),
                "results": results,
            })));
        }
    };

    // Search by CID (cid_v0, cid_v1, ipfs_cid) or title/description match
    let rows = match client
        .query(
            r#"
            SELECT id, title, description, cid_v0, cid_v1, witness, ipfs_cid,
                   timestamp, size, uucp_path
            FROM pastes
            WHERE cid_v0 ILIKE $1 OR cid_v1 ILIKE $1 OR ipfs_cid ILIKE $1
               OR title ILIKE $2 OR description ILIKE $2
            ORDER BY timestamp DESC
            LIMIT 100
            "#,
            &[&format!("%{}%", q), &format!("%{}%", q)],
        )
        .await
        {
            Ok(r) => r,
            Err(e) => return Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e.to_string()}))),
        };

    let mut results: Vec<serde_json::Value> = Vec::new();
    for row in rows {
        results.push(serde_json::json!({
            "id": row.get::<_, Option<String>>(0).unwrap_or_default(),
            "title": row.get::<_, Option<String>>(1).unwrap_or_default(),
            "description": row.get::<_, Option<String>>(2).unwrap_or_default(),
            "cid": row.get::<_, Option<String>>(3).unwrap_or_default(),
            "cid_v1": row.get::<_, Option<String>>(4).unwrap_or_default(),
            "witness": row.get::<_, Option<String>>(5).unwrap_or_default(),
            "ipfs_cid": row.get::<_, Option<String>>(6).unwrap_or_default(),
            "timestamp": row.get::<_, Option<String>>(7).unwrap_or_default(),
            "size": row.get::<_, Option<i64>>(8).unwrap_or_default(),
            "uucp_path": row.get::<_, Option<String>>(9).unwrap_or_default(),
        }));
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": q,
        "backend": "postgres",
        "count": results.len(),
        "results": results,
    })))
}

/// GET /api/search/ipfs?name=<name>&cid=<cid> — Search pastes by author/name with IPFS CID
/// Supports searching pastes by author name (in title/description) that contain IPFS CIDs
pub async fn search_ipfs_by_name(pool: web::Data<deadpool_postgres::Pool>, req: actix_web::HttpRequest) -> ActixResult<HttpResponse> {
    let query = req.query_string();
    let q = query.split('=').nth(1).unwrap_or("").to_string();

    // Extract name and cid parameters from query string
    let mut name = String::new();
    let mut cid = String::new();
    
    for param in query.split('&') {
        if let Some((key, value)) = param.split_once('=') {
            match key {
                "name" => name = urlencoding::decode(value).unwrap_or_else(|_| value.into()).to_string(),
                "cid" => cid = urlencoding::decode(value).unwrap_or_else(|_| value.into()).to_string(),
                _ => {}
            }
        }
    }

    if name.is_empty() && cid.is_empty() {
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "query": q,
            "count": 0,
            "results": Vec::<serde_json::Value>::new(),
            "message": "Please provide either 'name' or 'cid' parameter (or both)",
        })));
    }

    let spool =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let client = match pool.get().await {
        Ok(c) => c,
        Err(e) => {
            let results = crate::search::ipfs_name_search_spool(&spool, &name, &cid, 100);
            return Ok(HttpResponse::Ok().json(serde_json::json!({
                "query": q,
                "backend": "spool",
                "fallback": format!("postgres: {}", e),
                "count": results.len(),
                "results": results,
            })));
        }
    };

    // Search by name in title/description AND optionally by IPFS CID
    let mut query_string = String::new();
    // Owned values, not `&str`: the LIKE patterns are built in the loop, and a
    // borrow of those temporaries would end before the query runs. The refs
    // tokio-postgres wants are taken once, just below.
    let mut params: Vec<String> = Vec::new();

    if !name.is_empty() && !cid.is_empty() {
        query_string = r#"
            SELECT id, title, description, cid_v0, cid_v1, witness, ipfs_cid,
                   timestamp, size, uucp_path
            FROM pastes
            WHERE (title ILIKE $1 OR description ILIKE $1)
              AND ipfs_cid = $2
            ORDER BY timestamp DESC
            LIMIT 100
            "#.to_string();
        params.push(format!("%{}%", name));
        params.push(cid.to_string());
    } else if !name.is_empty() {
        query_string = r#"
            SELECT id, title, description, cid_v0, cid_v1, witness, ipfs_cid,
                   timestamp, size, uucp_path
            FROM pastes
            WHERE (title ILIKE $1 OR description ILIKE $1)
              AND ipfs_cid IS NOT NULL AND ipfs_cid != ''
            ORDER BY timestamp DESC
            LIMIT 100
            "#.to_string();
        params.push(format!("%{}%", name));
    } else if !cid.is_empty() {
        query_string = r#"
            SELECT id, title, description, cid_v0, cid_v1, witness, ipfs_cid,
                   timestamp, size, uucp_path
            FROM pastes
            WHERE ipfs_cid = $1
            ORDER BY timestamp DESC
            LIMIT 100
            "#.to_string();
        params.push(cid.to_string());
    }

    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
        .iter()
        .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let rows = match client
        .query(&query_string, &param_refs)
        .await
    {
        Ok(r) => r,
        Err(e) => return Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e.to_string()}))),
    };

    let mut results: Vec<serde_json::Value> = Vec::new();
    for row in rows {
        results.push(serde_json::json!({
            "id": row.get::<_, Option<String>>(0).unwrap_or_default(),
            "title": row.get::<_, Option<String>>(1).unwrap_or_default(),
            "description": row.get::<_, Option<String>>(2).unwrap_or_default(),
            "cid": row.get::<_, Option<String>>(3).unwrap_or_default(),
            "cid_v1": row.get::<_, Option<String>>(4).unwrap_or_default(),
            "witness": row.get::<_, Option<String>>(5).unwrap_or_default(),
            "ipfs_cid": row.get::<_, Option<String>>(6).unwrap_or_default(),
            "timestamp": row.get::<_, Option<String>>(7).unwrap_or_default(),
            "size": row.get::<_, Option<i64>>(8).unwrap_or_default(),
            "uucp_path": row.get::<_, Option<String>>(9).unwrap_or_default(),
        }));
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": q,
        "name": name,
        "cid": cid,
        "backend": "postgres",
        "count": results.len(),
        "results": results,
    })))
}

/// GET /api/ipld/cid/{cid} — Query IPLD CID metadata
pub async fn ipld_cid(path: actix_web::web::Path<String>) -> ActixResult<HttpResponse> {
    let cid = path.into_inner();
    let uucp_dir = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let paste_id = resolve_cid_alias(&uucp_dir, &cid);
    let paste_path = format!("{}/{}.txt", uucp_dir, paste_id);
    if let Ok(content) = std::fs::read_to_string(&paste_path) {
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "cid": cid,
            "paste_id": paste_id,
            "content_length": content.len(),
            "content": content.get(..500).unwrap_or(&content),
        })));
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "cid": cid,
        "found": false,
    })))
}

/// GET /api/ipld/resolve/{cid} — Recursively resolve IPLD CID
pub async fn ipld_resolve(path: actix_web::web::Path<String>) -> ActixResult<HttpResponse> {
    let cid = path.into_inner();
    let mut chain = Vec::new();
    let mut current = cid.clone();

    for _ in 0..10 {
        chain.push(current.clone());
        let uucp_dir = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
        // Follow the stored record the CID names: its filename carries the CID
        // token, and older records answer through a `<cid>.cid` sidecar. A CID
        // that names nothing ends the chain.
        let paste_id = resolve_cid_alias(&uucp_dir, &current);
        if paste_id == current {
            break;
        }
        let paste_path = format!("{}/{}.txt", uucp_dir, paste_id);
        let Ok(content) = std::fs::read_to_string(&paste_path) else {
            break;
        };
        // Look for CIDs referenced in this paste content
        let found: Vec<&str> = content
            .split_whitespace()
            .filter(|w| w.starts_with("bafk") || w.starts_with("Qm"))
            .collect();
        match found.first() {
            Some(next) => current = next.to_string(),
            None => break,
        }
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "start_cid": cid,
        "chain": chain,
        "resolved": chain.len(),
    })))
}

/// GET /tile/sparql-query — SPARQL query tile HTML
pub async fn sparql_query_tile() -> ActixResult<HttpResponse> {
    let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>SPARQL CID Query</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }}
  .query-box {{ background: #16213e; border-radius: 8px; padding: 15px; margin: 15px 0; }}
  textarea {{ width: 100%; height: 200px; font-family: monospace; background: #0a0a0a; color: #0f0; border: 1px solid #0f0; padding: 10px; box-sizing: border-box; }}
  input[type="text"] {{ width: 70%; padding: 8px; margin: 10px 0; font-family: monospace; background: #0a0a0a; color: #0f0; border: 1px solid #0f0; }}
  button {{ padding: 10px 20px; background: #4cc9f0; color: #000; border: none; border-radius: 4px; cursor: pointer; margin: 5px; }}
  button:hover {{ background: #3aa8d0; }}
  button.secondary {{ background: #6c757d; color: #fff; }}
  #results {{ background: #111; padding: 15px; margin: 15px 0; border-radius: 8px; max-height: 500px; overflow: auto; font-family: monospace; font-size: 0.9em; white-space: pre-wrap; }}
  .cid-result {{ margin: 8px 0; padding: 8px; background: #16213e; border-radius: 4px; border-left: 3px solid #4cc9f0; }}
  .cid-link {{ color: #4cc9f0; text-decoration: none; }}
  .cid-link:hover {{ text-decoration: underline; }}
  .empty {{ text-align: center; color: #6c757d; padding: 40px; }}
</style>
</head>
<body>
  <h1>🔍 SPARQL CID Search</h1>
  <p>Search recent pastes by CID or content. Results show paste metadata with links to full content.</p>

  <div class="query-box">
    <h3>CID / Content Search</h3>
    <input type="text" id="cid-input" placeholder="Enter CID (bafk..., Qm...) or keyword" />
    <button onclick="searchCID()">Search</button>
    <button class="secondary" onclick="clearResults()">Clear</button>
  </div>

  <div id="results"></div>

  <script>
  async function searchCID() {{
    const q = document.getElementById('cid-input').value.trim();
    if (!q) return;
    const res = await fetch('/api/cid-search?q=' + encodeURIComponent(q));
    const data = await res.json();
    const results = document.getElementById('results');
    if (data.results && data.results.length > 0) {{
      results.innerHTML = '<strong>' + data.count + ' results for "' + data.query + '":</strong><br><br>' +
        data.results.map(r => `
          <div class="cid-result">
            <strong>ID:</strong> <span style="font-family:monospace">${{r.id}}</span><br>
            <strong>CID:</strong> <a class="cid-link" href="/ipfs/${{r.cid}}" target="_blank">${{r.cid}}</a><br>
            ${{r.ipfs_cid ? '<strong>IPFS CID:</strong> <a class="cid-link" href="/ipfs/${{r.ipfs_cid}}" target="_blank">${{r.ipfs_cid}}</a><br>' : ''}}
            <strong>Title:</strong> ${{r.title}}<br>
            <strong>Description:</strong> ${{r.description}}<br>
            <strong><a href="/paste/${{r.id}}" target="_blank">View Paste</a></strong>
          </div>
        `).join('');
    }} else {{
      results.innerHTML = '<div class="empty">No results found for "' + q + '"</div>';
    }}
  }}

  function clearResults() {{
    document.getElementById('cid-input').value = '';
    document.getElementById('results').innerHTML = '';
  }}

  document.getElementById('cid-input').addEventListener('keypress', function(e) {{
    if (e.key === 'Enter') searchCID();
  }});
  </script>
</body>
</html>"#;
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

/// GET /tile/ipld-query — IPLD query tile HTML
pub async fn ipld_query_tile() -> ActixResult<HttpResponse> {
    let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>IPLD CID Query</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }}
  .query-box {{ background: #16213e; border-radius: 8px; padding: 15px; margin: 15px 0; }}
  input[type="text"] {{ width: 70%; padding: 8px; margin: 10px 0; font-family: monospace; background: #0a0a0a; color: #0f0; border: 1px solid #0f0; }}
  button {{ padding: 10px 20px; background: #4cc9f0; color: #000; border: none; border-radius: 4px; cursor: pointer; margin: 5px; }}
  button:hover {{ background: #3aa8d0; }}
  button.secondary {{ background: #6c757d; color: #fff; }}
  #results {{ background: #111; padding: 15px; margin: 15px 0; border-radius: 8px; max-height: 500px; overflow: auto; font-family: monospace; font-size: 0.9em; white-space: pre-wrap; }}
  .chain-step {{ margin: 8px 0; padding: 8px; background: #16213e; border-radius: 4px; }}
  .chain-link {{ color: #4cc9f0; text-decoration: none; }}
  .chain-link:hover {{ text-decoration: underline; }}
  .empty {{ text-align: center; color: #6c757d; padding: 40px; }}
</style>
</head>
<body>
  <h1>🔗 IPLD CID Query</h1>
  <p>Query IPFS CIDs from the IPLD CAR store with recursive resolution and metadata.</p>

  <div class="query-box">
    <h3>CID Query</h3>
    <input type="text" id="cid-input" placeholder="Enter CID (bafk..., Qm...)" value="bafk26ced9e439f678632689aeae842da24c" />
    <button onclick="queryCID()">Query CID</button>
    <button onclick="resolveRecursive()">Resolve Recursive</button>
    <button class="secondary" onclick="clearResults()">Clear</button>
  </div>

  <div id="results"></div>

  <script>
  async function queryCID() {{
    const cid = document.getElementById('cid-input').value.trim();
    if (!cid) return;
    const res = await fetch('/api/ipld/cid/' + encodeURIComponent(cid));
    const data = await res.json();
    const results = document.getElementById('results');
    if (data.found === false) {{
      results.innerHTML = '<div class="empty">CID not found: ' + cid + '</div>';
    }} else {{
      results.innerHTML = '<strong>CID:</strong> ' + data.cid + '<br>' +
        '<strong>Paste ID:</strong> ' + data.paste_id + '<br>' +
        '<strong>Content Length:</strong> ' + data.content_length + '<br>' +
        '<strong>Content Preview:</strong><br>' + data.content;
    }}
  }}

  async function resolveRecursive() {{
    const cid = document.getElementById('cid-input').value.trim();
    if (!cid) return;
    const res = await fetch('/api/ipld/resolve/' + encodeURIComponent(cid));
    const data = await res.json();
    const results = document.getElementById('results');
    results.innerHTML = '<strong>Start CID:</strong> ' + data.start_cid + '<br>' +
      '<strong>Resolved Chain (' + data.resolved + ' steps):</strong><br><br>' +
      data.chain.map((c, i) => `
        <div class="chain-step">
          Step ${{i + 1}}: <a class="chain-link" href="/ipfs/${{c}}" target="_blank">${{c}}</a><br>
          <a href="/paste/${{c}}" target="_blank">View as Paste</a>
        </div>
      `).join('');
  }}

  function clearResults() {{
    document.getElementById('cid-input').value = '';
    document.getElementById('results').innerHTML = '';
  }}

  document.getElementById('cid-input').addEventListener('keypress', function(e) {{
    if (e.key === 'Enter') queryCID();
  }});
  </script>
</body>
</html>"#;
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

/// Fetch a text resource from the nginx-fronts service, `None` on any failure.
async fn nginx_fronts_get(client: &reqwest::Client, url: &str) -> Option<String> {
    let response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    response.text().await.ok()
}

/// Last path segment, for the config-file grouping below.
fn config_basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// GET /tile/nginx-fronts — every live nginx front, from nginx-fronts.service.
///
/// The model lives in `planning/nginx-fronts` of the task-runner repo: one RDF
/// graph of every proxying `location` in the *live* merged nginx tree, with a
/// probe state per front, a SPARQL endpoint, and two SVG graphs. Everything here
/// is fetched server-side, so the tile shows real counts and a real graph with
/// JavaScript disabled. It is a window, not a second copy: nothing is cached and
/// there is no second inventory to resynchronise.
pub async fn nginx_fronts_tile() -> ActixResult<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let source = env::var("NGINX_FRONTS_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18161".to_string())
        .trim_end_matches('/')
        .to_string();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(actix_web::error::ErrorInternalServerError)?;

    let inventory_text = nginx_fronts_get(&client, &format!("{source}/fronts.json")).await;
    let topology_svg = nginx_fronts_get(&client, &format!("{source}/fronts.svg")).await;
    let health_svg = nginx_fronts_get(&client, &format!("{source}/health.svg")).await;

    let inventory: Option<serde_json::Value> = inventory_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok());

    let page_style = r#"
  body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }
  h1 { color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }
  h3 { color: #4cc9f0; margin-top: 1.6rem; }
  a { color: #4cc9f0; text-decoration: none; }
  a:hover { text-decoration: underline; }
  .stats { display: flex; gap: .8rem; flex-wrap: wrap; margin: 1rem 0; }
  .stat { background: #16213e; border-radius: 8px; padding: .8rem 1.1rem; min-width: 8rem; }
  .stat b { display: block; font-size: 1.6rem; }
  .stat span { color: #94a3b8; font-size: .8rem; }
  .up b { color: #22c55e; } .tcp b { color: #f59e0b; } .down b { color: #ef4444; } .total b { color: #4cc9f0; }
  .links { margin: .6rem 0 1rem; } .links a { margin-right: 1rem; }
  table { border-collapse: collapse; font-size: .85rem; }
  th, td { text-align: left; padding: .25rem .9rem .25rem 0; border-bottom: 1px solid #23304a; }
  th { color: #94a3b8; font-weight: 500; }
  .graph { max-height: 520px; overflow: auto; background: #0f172a; border: 1px solid #23304a; border-radius: 8px; padding: 8px; }
  .graph svg { max-width: 100%; height: auto; display: block; }
  .panel { background: #16213e; border-radius: 8px; padding: 1rem 1.25rem; margin: 1rem 0; }
  .muted { color: #94a3b8; font-size: .85rem; }
  code { color: #bfdbfe; }"#;

    let mut body = String::new();
    body.push_str(&format!(
        "<div class=\"links\"><a href=\"{base_path}/\">🏠 Home</a>
         <a href=\"/nginx-fronts/\">inventory index</a>
         <a href=\"/nginx-fronts/fronts.svg\">topology.svg</a>
         <a href=\"/nginx-fronts/fronts.svg?state=down\">down only</a>
         <a href=\"/nginx-fronts/health.svg\">health.svg</a>
         <a href=\"/nginx-fronts/sparql\">SPARQL</a></div>"
    ));

    match inventory.as_ref() {
        Some(doc) => {
            let meta = doc.get("meta").cloned().unwrap_or_default();
            let fronts = doc["fronts"].as_array().cloned().unwrap_or_default();
            let health = meta.get("health").cloned().unwrap_or_default();
            let count = |key: &str| health.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
            let total = fronts.len();
            let scanned = meta.get("scanned_at").and_then(|v| v.as_str()).unwrap_or("");
            let upstreams = meta.get("upstreams").and_then(|v| v.as_u64()).unwrap_or(0);
            let triples = meta.get("triples").and_then(|v| v.as_u64()).unwrap_or(0);

            body.push_str(&format!(
                "<div class=\"stats\">
                   <div class=\"stat total\"><b>{total}</b><span>fronts</span></div>
                   <div class=\"stat up\"><b>{}</b><span>up</span></div>
                   <div class=\"stat tcp\"><b>{}</b><span>tcp only</span></div>
                   <div class=\"stat down\"><b>{}</b><span>down</span></div>
                   <div class=\"stat\"><b>{upstreams}</b><span>upstreams</span></div>
                 </div>
                 <p class=\"muted\">scanned {scanned} · {triples} triples · model: <code>{source}</code></p>",
                count("up"),
                count("tcp"),
                count("down"),
                scanned = html_escape(scanned),
                source = html_escape(&source),
            ));

            // Dead fronts grouped by the config file that owns them: the view that
            // turns dozens of red rows into the handful of files worth editing.
            let mut dead: HashMap<String, usize> = HashMap::new();
            for front in &fronts {
                if front.get("state").and_then(|v| v.as_str()) != Some("down") {
                    continue;
                }
                let file = front
                    .get("config_file")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                *dead.entry(config_basename(file)).or_insert(0) += 1;
            }
            let mut dead_rows: Vec<(String, usize)> = dead.into_iter().collect();
            dead_rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            dead_rows.truncate(12);

            if dead_rows.is_empty() {
                body.push_str(
                    "<h3>Down, grouped by config file</h3><p class=\"muted\">every upstream answered</p>",
                );
            } else {
                body.push_str("<h3>Down, grouped by config file</h3><table><thead><tr><th>config file</th><th>dead fronts</th><th>graph</th></tr></thead><tbody>");
                for (file, n) in &dead_rows {
                    body.push_str(&format!(
                        "<tr><td><code>{}</code></td><td>{}</td><td><a href=\"/nginx-fronts/fronts.svg?config={}\">graph</a></td></tr>",
                        html_escape(file),
                        n,
                        html_escape(file),
                    ));
                }
                body.push_str("</tbody></table>");
            }

            body.push_str("<h3>Topology</h3><p class=\"muted\">server_name → location → upstream, edge colour = probe state</p>");
            body.push_str(&format!(
                "<div class=\"graph\">{}</div>",
                topology_svg
                    .as_deref()
                    .unwrap_or("<p class=\"muted\">topology graph unavailable</p>")
            ));
            body.push_str("<h3>Health by config file</h3>");
            body.push_str(&format!(
                "<div class=\"graph\">{}</div>",
                health_svg
                    .as_deref()
                    .unwrap_or("<p class=\"muted\">health graph unavailable</p>")
            ));
        }
        None => {
            body.push_str(&format!(
                "<div class=\"panel\"><h3>nginx-fronts service not reachable</h3>
                 <p>Could not read <code>{}/fronts.json</code>.</p>
                 <p class=\"muted\">Start it with <code>systemctl start nginx-fronts.service</code>
                 (code: <code>planning/nginx-fronts</code> in the task-runner repo).
                 Override the address with <code>NGINX_FRONTS_URL</code>.</p></div>",
                html_escape(&source)
            ));
        }
    }

    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"UTF-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">
<title>nginx fronts</title><style>{page_style}</style></head><body>
<h1>🌐 nginx fronts</h1>
<p>Every proxying <code>location</code> in the live nginx tree, as one RDF model:
 probe state, owning config line, one tile per front.</p>
{body}
</body></html>"
    );
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}


/// GET /runner — the pastebin runner page: launch and watch task-runner tasks,
/// pipelight pipelines, and gui2proof proof captures from one place.
///
/// Browser-calls-API only (the pipelight tile's rule): the page fetches
///   - `<base>/runner-api/…`  → NOC Task Manager (tmux + asciinema capture),
///   - `<base>/pipeline-api/…` → pipelight job API,
///   - `<base>/gui2proof-api/…` → gui2proof run/status/artifacts (the
///     webm/gif recording system).
/// The web tier serves this HTML and spawns nothing.
const RUNNER_PAGE_HTML: &str = r##"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Runner — Kant Pastebin</title>
<style>
body{font-family:monospace;max-width:1100px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}
a{color:#0ff;text-decoration:none}
.nav{background:#111;padding:10px;margin-bottom:20px;border:1px solid #0f0}
.nav a{margin-right:15px}
section{border:1px solid #333;background:#111;padding:15px;margin-bottom:20px;border-radius:8px}
h2{color:#0ff;margin:0 0 10px 0;font-size:1.1em}
h3{color:#8f8;margin:14px 0 6px 0;font-size:.95em}
button{background:#0f0;color:#000;border:none;padding:5px 12px;cursor:pointer;font-weight:bold;font-family:monospace;margin-right:6px}
button:disabled{opacity:.4;cursor:not-allowed}
button.secondary{background:#333;color:#0f0}
input[type=text],input:not([type]){background:#000;color:#0f0;border:1px solid #0f0;padding:5px;font-family:monospace}
#task-filter{width:260px}
table{width:100%;border-collapse:collapse}
th,td{border-bottom:1px solid #333;padding:5px 8px;text-align:left;vertical-align:middle}
th{color:#0ff}
.small{color:#888;font-size:.85em}
pre{background:#000;border:1px solid #333;padding:10px;overflow:auto;max-height:340px;color:#8f8;white-space:pre-wrap;word-break:break-all}
.msg{color:#888;font-size:.9em;margin:6px 0}
.st{color:#888;font-size:.85em}
.st-done,.st-running{color:#0f0}
.st-failed{color:#f55}
.st-blocked{color:#fa0}
.pl-row{padding:6px 0;border-bottom:1px solid #222}
.arts{display:flex;gap:18px;flex-wrap:wrap;margin-top:10px}
.arts div{background:#000;border:1px solid #333;padding:8px}
.err{color:#f55}
</style></head><body>
<div class="nav">
<a href="__BASE__/">🏠 Home</a>
<a href="__BASE__/browse">📚 Browse</a>
<a href="__BASE__/runner">🚀 Runner</a>
<a href="__BASE__/gallery">🖼️ Gallery</a>
<a href="__BASE__/tile/task-attachments">📋 Tasks</a>
</div>
<h1>🚀 Runner</h1>
<p class="msg">Launch tasks, pipelines and proof captures — every button calls an
API; nothing runs in the web tier. Task runs are wrapped in tmux + asciinema
(the pane below is the live view).</p>

<section>
<h2>🗓 Plan <button id="plan-refresh">↻ schedule</button>
<button id="plan-consult" title="task-runner planner --dry-run — consults the oracle, changes nothing">🧭 Consult planner</button>
<button id="plan-pipeline" title="pipelight planner: sync-task-graph → oracle-status → planner-dry-run">▶ Planner pipeline</button>
<button id="plan-step" title="pipelight planner-step: execute the planner's chosen step with an agent">⚡ Live step</button></h2>
<div class="msg" id="plan-msg">loading schedule…</div>
<div class="msg" id="plan-next"></div>
<table id="plan-table"><thead><tr><th>#</th><th>task</th><th>priority</th><th>actions</th></tr></thead><tbody></tbody></table>
<pre id="plan-out">(planner output appears here)</pre>
</section>

<section>
<h2>📋 Tasks <button id="tasks-refresh">↻ refresh</button>
<input type="text" id="task-filter" placeholder="filter tasks…"></h2>
<div class="msg" id="tasks-msg">loading…</div>
<table id="tasks-table"><thead><tr><th>task</th><th>status</th><th>last run</th><th>actions</th></tr></thead><tbody></tbody></table>
<h3>🎬 Live capture <button class="secondary" id="watch-close">⏹ close</button></h3>
<pre id="watch-pane">(watch — press 👁 on a task)</pre>
<h3>📡 Telemetry <button class="secondary" id="telemetry-btn">↻ reload</button></h3>
<pre id="telemetry-pane">(no events yet)</pre>
</section>

<section>
<h2>🔷 Pipelines <button id="pl-refresh">↻ refresh</button></h2>
<div class="msg" id="pl-rows">loading…</div>
<pre id="pl-out">(pipeline output appears here)</pre>
</section>

<section>
<h2>🎬 GUI2Proof <button id="proof-run">▶ Run proof capture</button>
<button class="secondary" id="proof-refresh">↻ status</button></h2>
<div class="msg">spec path (resolved by the gui2proof service):</div>
<input type="text" id="proof-spec" style="width:100%;background:#000;color:#0f0;border:1px solid #0f0;padding:5px;font-family:monospace" value="/mnt/data1/kant/pastebin/scripts/p2p-chat-gui.spec.json">
<div class="msg" id="proof-msg"></div>
<div id="proof-artifacts"></div>
<pre id="proof-status">(status)</pre>
</section>

<script>
(function(){
var bp = '__BASE__'.replace(/\/$/,'');
var runnerApi = bp + '/runner-api';
var pipeApi = bp + '/pipeline-api';
var proofApi = bp + '/gui2proof-api';
function $(id){return document.getElementById(id);}
function esc(s){var d=document.createElement('div'); d.textContent = (s===null||s===undefined)?'':String(s); return d.innerHTML;}
function post(url, body){ return fetch(url, {method:'POST', headers:{'content-type':'application/json'}, body: JSON.stringify(body||{})}); }

/* ---------- tasks ---------- */
var tasksData = [];
function taskRow(t){
  var last = (t.runs && t.runs.length) ? t.runs[0] : null;
  var lastTxt = last ? (last.run_id + ' · ' + (last.capture_status||'')) : '—';
  var st = t.status || 'open';
  return '<tr data-name="'+esc(t.name)+'">'
    + '<td>'+esc(t.name)+'</td>'
    + '<td><span class="st st-'+esc(st)+'">'+esc(st)+'</span></td>'
    + '<td class="small">'+esc(lastTxt)+'</td>'
    + '<td>'
    + '<button data-act="start" title="task-runner run --mode oneshot">▶ Run</button>'
    + '<button data-act="dry" title="task-runner run --dry-run">🧪 Dry</button>'
    + '<button data-act="stop" title="kill tmux session + capture">⏹</button>'
    + '<button data-act="watch" title="live tmux pane (SSE)">👁</button>'
    + '</td></tr>';
}
function renderTasks(){
  var q = ($('task-filter').value||'').toLowerCase();
  var rows = tasksData.filter(function(t){ return !q || t.name.toLowerCase().indexOf(q)>=0; });
  var html = rows.map(taskRow).join('');
  $('tasks-table').querySelector('tbody').innerHTML = html || '<tr><td colspan="4">(no match)</td></tr>';
  $('tasks-msg').textContent = tasksData.length + ' tasks' + (q ? (' · showing ' + rows.length) : '');
}
function loadTasks(){
  fetch(runnerApi+'/api/tasks').then(function(r){return r.text();}).then(function(t){
    var d; try{ d=JSON.parse(t); }catch(e){ throw new Error('not JSON: '+t.slice(0,150)); }
    if (d.error) { $('tasks-msg').innerHTML = '<span class="err">❌ '+esc(d.error)+'</span>'; return; }
    tasksData = d; renderTasks();
  }).catch(function(e){ $('tasks-msg').innerHTML = '<span class="err">❌ '+esc(e.message)+' — runner-api unreachable (nginx /pastebin/runner-api/ + noc-task-manager.service)</span>'; });
}
$('tasks-refresh').onclick = loadTasks;
$('task-filter').oninput = renderTasks;
var es = null;
function watchTask(name){
  if (es) es.close();
  $('watch-pane').textContent = '👁 watching '+name+' …';
  es = new EventSource(runnerApi+'/api/task/'+encodeURIComponent(name)+'/watch');
  es.onmessage = function(e){ $('watch-pane').textContent = e.data; };
  es.onerror = function(){ $('watch-pane').textContent += '\n(watch disconnected or session ended)'; };
}
$('watch-close').onclick = function(){ if (es) { es.close(); es=null; } $('watch-pane').textContent='(closed)'; };
$('tasks-table').addEventListener('click', function(ev){
  var b = ev.target.closest ? ev.target.closest('button') : null; if(!b) return;
  var tr = b.closest('tr'); if(!tr) return;
  var name = tr.getAttribute('data-name');
  var act = b.getAttribute('data-act');
  if (act==='watch'){ watchTask(name); return; }
  if (act==='stop'){
    post(runnerApi+'/api/stop',{name:name}).then(function(r){return r.text();}).then(function(t){ $('watch-pane').textContent=t; loadTasks(); })
      .catch(function(e){ $('watch-pane').textContent='❌ '+e.message; });
    return;
  }
  var dry = (act==='dry');
  b.disabled = true;
  post(runnerApi+'/api/start',{name:name, dry_run:dry})
    .then(function(r){ return r.text().then(function(t){ if(!r.ok) throw new Error('HTTP '+r.status+' — '+t); return t; }); })
    .then(function(t){
      $('watch-pane').textContent = t;
      var d; try{ d=JSON.parse(t);}catch(e){}
      if (d && d.run_id) watchTask(name);
      loadTasks();
    })
    .catch(function(e){ $('watch-pane').innerHTML = '<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ b.disabled=false; });
});
$('telemetry-btn').onclick = function(){
  fetch(runnerApi+'/api/telemetry').then(function(r){return r.text();}).then(function(t){ $('telemetry-pane').textContent=t; })
    .catch(function(e){ $('telemetry-pane').textContent='❌ '+e.message; });
};

/* ---------- pipelines ---------- */
function plRow(p){
  var runBtn = p.allowed
    ? '<button data-pl="run" data-name="'+esc(p.name)+'">▶ Run</button>'
    : '<button disabled title="pipeline is not in PIPELIGHT_API_ALLOW">▶ Run</button>';
  return '<div class="pl-row"><code>'+esc(p.name)+'</code> '
    + '<span class="st">'+esc(p.state||'')+'</span> '
    + (p.allowed ? '' : '<span class="st st-blocked">not allowed</span> ')
    + runBtn
    + ' <button class="secondary" data-pl="logs" data-name="'+esc(p.name)+'">📜 Logs</button></div>';
}
function loadPipelines(){
  fetch(pipeApi+'/pipelines').then(function(r){return r.text();}).then(function(t){
    if (t.charAt(0)!=='{') throw new Error('not JSON: '+t.slice(0,150));
    var d=JSON.parse(t);
    $('pl-rows').innerHTML = (d.pipelines||[]).map(plRow).join('') || '(no pipelines)';
  }).catch(function(e){ $('pl-rows').innerHTML = '<span class="err">❌ '+esc(e.message)+' — pipeline-api unreachable (nginx /pastebin/pipeline-api/ + pipelight-api.service)</span>'; });
}
$('pl-refresh').onclick = loadPipelines;
function plPoll(name,n){
  if(n>90){ $('pl-out').textContent += '\n\n(stopped polling after 3 minutes — 📜 Logs shows the rest)'; return; }
  setTimeout(function(){
    fetch(pipeApi+'/pipelines/'+encodeURIComponent(name)+'/logs')
      .then(function(r){return r.text();}).then(function(t){
        var d; try{ d=JSON.parse(t); }catch(e){ throw new Error('not JSON: '+t.slice(0,150)); }
        var head = name+' — '+(d.state||'')+(d.exit===undefined||d.exit===null?'':' (exit '+d.exit+')');
        $('pl-out').textContent = head+'\n\n'+(d.output||'(no output yet)')
          + (d.artifact ? '\n\n--- artifact ---\n'+d.artifact : '');
        if (d.state==='running') plPoll(name,n+1);
      }).catch(function(e){ $('pl-out').textContent += '\n❌ poll '+name+': '+e.message; });
  },2000);
}
$('pl-rows').addEventListener('click', function(ev){
  var b = ev.target.closest ? ev.target.closest('button') : null;
  if(!b || b.disabled) return;
  var name=b.getAttribute('data-name'); var act=b.getAttribute('data-pl');
  if (!name) return;
  if (act==='logs'){ $('pl-out').textContent='…'; plPoll(name,0); return; }
  b.disabled=true;
  fetch(pipeApi+'/pipelines/'+encodeURIComponent(name)+'/run',{method:'POST'})
    .then(function(r){return r.text().then(function(t){ if(!r.ok) throw new Error('HTTP '+r.status+' — '+t.trim()); return t; });})
    .then(function(){ $('pl-out').textContent='started '+name+' …'; plPoll(name,0); })
    .catch(function(e){ $('pl-out').innerHTML='<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ b.disabled=false; });
});

/* ---------- gui2proof (the recording system) ---------- */
function proofArtifacts(latest){
  if(!latest) { $('proof-artifacts').innerHTML=''; return; }
  var run = latest.run||''; var arts = latest.artifacts||{};
  var keys = Object.keys(arts);
  if (!keys.length){ $('proof-artifacts').innerHTML=''; return; }
  var html = '<div class="arts">';
  keys.forEach(function(fn){
    var url = proofApi+'/artifacts/'+encodeURIComponent(run)+'/'+encodeURIComponent(fn);
    if (/\.(webm|mp4)$/.test(fn)) html += '<div><b>'+esc(fn)+'</b><br><video controls width="420" src="'+url+'"></video></div>';
    else if (/\.gif$/.test(fn)) html += '<div><b>'+esc(fn)+'</b><br><a href="'+url+'" target="_blank"><img src="'+url+'" style="max-width:420px" alt="'+esc(fn)+'"></a></div>';
    else html += '<div><a href="'+url+'" target="_blank">'+esc(fn)+'</a></div>';
  });
  html += '</div>';
  $('proof-artifacts').innerHTML = html;
}
function loadProof(){
  return fetch(proofApi+'/api/status').then(function(r){return r.text();}).then(function(t){
    $('proof-status').textContent = t;
    try { var d=JSON.parse(t); proofArtifacts(d.latest); } catch(e){}
  }).catch(function(e){ $('proof-status').innerHTML='<span class="err">❌ '+esc(e.message)+' — gui2proof-api unreachable (nginx /pastebin/gui2proof-api/ + gui2proof :9890)</span>'; });
}
var proofTimer=null;
function proofPoll(n){
  loadProof();
  if(n>150) return;
  proofTimer=setTimeout(function(){ proofPoll(n+1); },2000);
}
$('proof-run').onclick=function(){
  var b=this; b.disabled=true;
  var spec = ($('proof-spec').value||'').trim();
  var body = spec ? JSON.stringify({spec: spec}) : '';
  fetch(proofApi+'/api/run',{method:'POST', headers:{'content-type':'application/json'}, body: body})
    .then(function(r){return r.text().then(function(t){ return {ok:r.ok,status:r.status,text:t}; });})
    .then(function(res){
      $('proof-msg').textContent = res.ok ? '🎬 capture started — polling status…' : ('ℹ️ HTTP '+res.status+' — '+res.text);
      clearTimeout(proofTimer); proofPoll(0);
    })
    .catch(function(e){ $('proof-msg').innerHTML='<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ b.disabled=false; });
};
$('proof-refresh').onclick=loadProof;

/* ---------- plan (task-runner schedule + planner) ---------- */
var planData = [];
function loadPlan(){
  fetch(runnerApi+'/api/schedule?limit=25').then(function(r){return r.text();}).then(function(t){
    var d; try{ d=JSON.parse(t); }catch(e){ throw new Error('not JSON: '+t.slice(0,150)); }
    if (d.error){ $('plan-msg').innerHTML='<span class="err">❌ '+esc(d.error)+'</span>'; return; }
    planData = d.schedule||[];
    $('plan-table').querySelector('tbody').innerHTML = planData.map(function(p){
      return '<tr data-name="'+esc(p.name)+'"><td>'+esc(p.order)+'</td><td>'+esc(p.name)+'</td><td>'+esc(p.priority||'')+'</td>'
        + '<td><button data-pact="start">▶ Run</button> <button data-pact="dry">🧪 Dry</button> <button data-pact="watch">👁</button></td></tr>';
    }).join('') || '<tr><td colspan="4">(empty schedule)</td></tr>';
    $('plan-msg').textContent = 'top ' + planData.length + ' by task-runner schedule (priority × dependencies)';
  }).catch(function(e){ $('plan-msg').innerHTML='<span class="err">❌ '+esc(e.message)+' — runner-api unreachable (nginx /pastebin/runner-api/ + noc-task-manager.service)</span>'; });
}
$('plan-refresh').onclick = loadPlan;
function startNamed(name, dry, b){
  if (b) b.disabled = true;
  post(runnerApi+'/api/start',{name:name, dry_run:!!dry})
    .then(function(r){ return r.text().then(function(t){ if(!r.ok) throw new Error('HTTP '+r.status+' — '+t); return t; }); })
    .then(function(t){
      $('watch-pane').textContent = t;
      var d; try{ d=JSON.parse(t); }catch(e){}
      if (d && d.run_id) watchTask(name);
      loadTasks();
    })
    .catch(function(e){ $('watch-pane').innerHTML = '<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ if (b) b.disabled = false; });
}
$('plan-table').addEventListener('click', function(ev){
  var b = ev.target.closest ? ev.target.closest('button') : null; if(!b||b.disabled) return;
  var tr = b.closest('tr'); if(!tr) return;
  var act = b.getAttribute('data-pact');
  if (act==='watch'){ watchTask(tr.getAttribute('data-name')); return; }
  startNamed(tr.getAttribute('data-name'), act==='dry', b);
});
$('plan-consult').onclick = function(){
  var b=this; b.disabled=true; $('plan-out').textContent='🧭 consulting the oracle… (task-runner planner --dry-run)';
  fetch(runnerApi+'/api/planner/dry-run').then(function(r){return r.text();}).then(function(t){
    var d; try{ d=JSON.parse(t); }catch(e){ throw new Error('not JSON: '+t.slice(0,150)); }
    if (d.error){ $('plan-out').innerHTML='<span class="err">❌ '+esc(d.error)+'</span>'; return; }
    $('plan-out').textContent = d.output || '(no output)';
    if (d.next_task){
      var known = planData.some(function(p){ return p.name===d.next_task; });
      $('plan-next').innerHTML = known
        ? '🎯 planner picks <b>'+esc(d.next_task)+'</b> — <button data-next="'+esc(d.next_task)+'">▶ Run it</button>'
        : '🎯 planner picks <b>'+esc(d.next_task)+'</b> — not in this tasks dir (planner reads dasl-planning\'s graph)';
    } else { $('plan-next').textContent=''; }
  }).catch(function(e){ $('plan-out').innerHTML='<span class="err">❌ '+esc(e.message)+' — runner-api unreachable</span>'; })
    .then(function(){ b.disabled=false; });
};
$('plan-next').addEventListener('click', function(ev){
  var b = ev.target.closest ? ev.target.closest('button[data-next]') : null; if(!b||b.disabled) return;
  startNamed(b.getAttribute('data-next'), false, b);
});
$('plan-pipeline').onclick = function(){
  var b=this; b.disabled=true;
  fetch(pipeApi+'/pipelines/planner/run',{method:'POST'})
    .then(function(r){return r.text().then(function(t){ if(!r.ok) throw new Error('HTTP '+r.status+' — '+t.trim()); return t; });})
    .then(function(){ $('pl-out').textContent='started planner …'; plPoll('planner',0); $('pl-out').scrollIntoView({behavior:'smooth'}); })
    .catch(function(e){ $('pl-out').innerHTML='<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ b.disabled=false; });
};
$('plan-step').onclick = function(){
  var b=this; b.disabled=true;
  fetch(pipeApi+'/pipelines/planner-step/run',{method:'POST'})
    .then(function(r){return r.text().then(function(t){ if(!r.ok) throw new Error('HTTP '+r.status+' — '+t.trim()); return t; });})
    .then(function(){ $('pl-out').textContent='started planner-step (agent executes the chosen step) …'; plPoll('planner-step',0); $('pl-out').scrollIntoView({behavior:'smooth'}); })
    .catch(function(e){ $('pl-out').innerHTML='<span class="err">❌ '+esc(e.message)+'</span>'; })
    .then(function(){ b.disabled=false; });
};

loadTasks(); loadPipelines(); loadProof(); loadPlan();
})();
</script>
</body></html>
"##;

/// GET /runner — runner page (see RUNNER_PAGE_HTML for the API contract).
pub async fn runner_page() -> ActixResult<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let html = RUNNER_PAGE_HTML.replace("__BASE__", &base_path);
    Ok(HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html))
}

// ═════════════════════════════════════════════════════════════════════
// Priority queue — pastes that carry GitHub / IPFS code links
// ═════════════════════════════════════════════════════════════════════

/// The spool the queue scans. Same variable the rest of the handlers use, and
/// resolved per request so a unit that sets `UUCP_SPOOL` moves the queue with
/// the spool it belongs to.
fn priority_spool() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".into())
}

fn priority_param(req: &HttpRequest, key: &str) -> String {
    for pair in req.query_string().split('&').filter(|p| !p.is_empty()) {
        let (k, value) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return urlencoding::decode(value)
                .unwrap_or_else(|_| value.into())
                .to_string();
        }
    }
    String::new()
}

/// GET /priority?kind=github|ipfs&state=…
///
/// The first visit scans the spool, because a queue page that says "nothing
/// here" on a spool full of github links is worse than a page that takes two
/// seconds to answer. The scan is cached in the state directory and reused
/// until `index.jsonl` changes.
pub async fn priority_page(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let spool = priority_spool();
    let kind = priority_param(&req, "kind");
    let state = priority_param(&req, "state");
    let repo = priority_param(&req, "repo");

    let mut summary = None;
    if priority::scan_is_stale(&spool) {
        let spool2 = spool.clone();
        if let Ok(Ok(scanned)) = web::block(move || priority::scan(&spool2)).await {
            summary = Some(scanned);
        }
    }
    let items = priority::items(&spool);
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 1000)
        .unwrap_or(200);
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(priority::render_page(
            &base_path,
            &items,
            &kind,
            &state,
            &repo,
            summary.as_ref(),
            limit,
        )))
}

/// GET /api/priority?kind=&state=&limit= — the same queue as JSON.
pub async fn api_priority(req: HttpRequest) -> Result<HttpResponse> {
    let spool = priority_spool();
    let kind = priority_param(&req, "kind");
    let state = priority_param(&req, "state");
    let repo = priority_param(&req, "repo")
        .trim()
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 2000)
        .unwrap_or(200);

    let items: Vec<priority::Item> = priority::items(&spool)
        .into_iter()
        .filter(|item| match kind.as_str() {
            "github" => !item.links.github.is_empty(),
            "ipfs" => !item.links.ipfs.is_empty(),
            "tile" => !item.links.tiles.is_empty(),
            _ => true,
        })
        .filter(|item| state.is_empty() || item.state == state)
        .filter(|item| {
            repo.is_empty()
                || item.links.github.iter().any(|gh| {
                    let linked = gh.repo.trim_end_matches('/').to_ascii_lowercase();
                    linked == repo || linked.ends_with(&format!("/{repo}"))
                })
        })
        .take(limit)
        .collect();
    let counts = serde_json::json!({
        "total": priority::items(&spool).len(),
        "returned": items.len(),
    });
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "spool": spool,
        "state_dir": priority::state_dir(&spool).to_string_lossy(),
        "counts": counts,
        "items": items,
    })))
}

/// GET /api/priority/{id} — one queue entry, with the tail of its build log.
pub async fn api_priority_item(path: web::Path<String>) -> Result<HttpResponse> {
    let spool = priority_spool();
    let id = path.into_inner();
    // `item_fresh`: the queue is a cached scan, and reading one paste should
    // not report a buildable paste as missing because nobody has rescanned.
    match priority::item_fresh(&spool, &id) {
        Some(item) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "id": item.id,
            "state": item.state,
            "links": item.links,
            "priority": item.priority,
            "reviewer": item.reviewer,
            "note": item.note,
            "decided_at": item.decided_at,
            "runs": item.runs,
            "last_run": item.last_run,
            "log_tail": priority::log_tail(&spool, &id, 64 * 1024),
        }))),
        None => Ok(HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("{} is not in the priority queue", id),
        }))),
    }
}

/// POST /api/priority/{id}/decide — `{decision: approve|reject, reviewer, note}`.
///
/// Approval is what starts a build: the worker takes every approved item with
/// no run recorded after the decision. There is no separate "run" call, because
/// a queue where approve does not mean "do it" is a queue of suggestions.
pub async fn api_priority_decide(
    path: web::Path<String>,
    body: web::Json<serde_json::Value>,
) -> Result<HttpResponse> {
    let spool = priority_spool();
    let id = path.into_inner();
    let decision = body
        .get("decision")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    let reviewer = body
        .get("reviewer")
        .and_then(|r| r.as_str())
        .filter(|r| !r.trim().is_empty())
        .unwrap_or("web")
        .to_string();
    let note = body
        .get("note")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .chars()
        .take(500)
        .collect::<String>();

    match priority::decide(&spool, &id, &decision, &reviewer, &note) {
        Ok(item) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "id": item.id,
            "state": item.state,
            "reviewer": item.reviewer,
            "decided_at": item.decided_at,
            "last_run": item.last_run,
        }))),
        Err(error) => Ok(HttpResponse::BadRequest().json(serde_json::json!({
            "error": error,
        }))),
    }
}

/// POST /api/priority/scan — rebuild the cached candidate list.
pub async fn api_priority_scan() -> Result<HttpResponse> {
    let spool = priority_spool();
    let spool2 = spool.clone();
    match web::block(move || priority::scan(&spool2)).await {
        Ok(Ok(summary)) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "scanned": summary.scanned,
            "candidates": summary.candidates,
            "scanned_at": summary.scanned_at,
            "spool": summary.spool,
        }))),
        Ok(Err(error)) => Ok(HttpResponse::InternalServerError()
            .json(serde_json::json!({"error": error}))),
        Err(error) => Ok(HttpResponse::InternalServerError()
            .json(serde_json::json!({"error": error.to_string()}))),
    }
}

/// GET /api/priority/{id}/log — the worker's full log for the last run.
pub async fn api_priority_log(path: web::Path<String>) -> Result<HttpResponse> {
    let spool = priority_spool();
    let id = path.into_inner();
    match priority::log_tail(&spool, &id, 256 * 1024) {
        Some(text) => Ok(HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .body(text)),
        None => Ok(HttpResponse::NotFound()
            .content_type("text/plain; charset=utf-8")
            .body(format!("no build log for {}\n", id))),
    }
}

/// GET /tasks?q=&limit= — the chain from a task doc to the approval that lets
/// the code it names move: doc → capture logs → worktree branch → PR → decision.
pub async fn tasks_page(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let q = priority_param(&req, "q");
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 500)
        .unwrap_or(80);
    let spool = priority_spool();
    match web::block(move || crate::surface::build(&spool, &q, limit)).await {
        Ok(view) => Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .body(crate::surface::render_page(&base_path, &view))),
        Err(error) => {
            warn!("task view failed: {error}");
            Ok(HttpResponse::InternalServerError()
                .content_type("text/plain; charset=utf-8")
                .body(format!("task view failed: {error}\n")))
        }
    }
}

/// GET /api/tasks?q=&limit= — the same rows as `/tasks`, for anything that
/// would rather read JSON than a table.
pub async fn api_tasks(req: HttpRequest) -> Result<HttpResponse> {
    let q = priority_param(&req, "q");
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 500)
        .unwrap_or(80);
    let spool = priority_spool();
    match web::block(move || crate::surface::build(&spool, &q, limit)).await {
        Ok(view) => Ok(HttpResponse::Ok().json(view)),
        Err(error) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": error.to_string(),
        }))),
    }
}

/// GET /xref?q=&project=&limit= — the cross reference: every task with the
/// posts, repos, pull requests, commits, CIDs and chats joined to it, plus the
/// references no task claims.
pub async fn xref_page(req: HttpRequest) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let q = priority_param(&req, "q");
    let project = priority_param(&req, "project");
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 500)
        .unwrap_or(120);
    let spool = priority_spool();
    let plot = spool.clone();
    match web::block(move || {
        let graph = crate::xref::build(&plot, &q, &project, limit);
        // Writing the plan here is what keeps it current: a page nobody opens
        // is a plan nobody reads, but the file is also what a cron or a planner
        // picks up. The plan covers every task, so a page that shows fewer
        // builds a second, complete graph rather than writing a partial plan.
        if graph.counts.tasks > graph.tasks.len() {
            let full = crate::xref::build(&plot, &q, &project, 500);
            crate::xref::write_plan(&full, &plot);
        } else {
            crate::xref::write_plan(&graph, &plot);
        }
        graph
    })
    .await
    {
        Ok(graph) => Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .body(crate::xref::render_page(&base_path, &graph))),
        Err(error) => {
            warn!("xref view failed: {error}");
            Ok(HttpResponse::InternalServerError()
                .content_type("text/plain; charset=utf-8")
                .body(format!("xref view failed: {error}\n")))
        }
    }
}

/// GET /api/xref?q=&project=&limit= — the same graph as JSON, plan included.
pub async fn api_xref(req: HttpRequest) -> Result<HttpResponse> {
    let q = priority_param(&req, "q");
    let project = priority_param(&req, "project");
    let limit: usize = priority_param(&req, "limit")
        .parse()
        .ok()
        .filter(|n| *n > 0 && *n <= 500)
        .unwrap_or(120);
    let spool = priority_spool();
    match web::block(move || {
        let graph = crate::xref::build(&spool, &q, &project, limit);
        crate::xref::graph_json(&graph)
    })
    .await
    {
        Ok(value) => Ok(HttpResponse::Ok().json(value)),
        Err(error) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": error.to_string(),
        }))),
    }
}

/// GET /xref/plan?project= — the plan as Markdown, the same text written to
/// `<spool>/.priority/xref-plan.md`.
pub async fn xref_plan(req: HttpRequest) -> Result<HttpResponse> {
    let project = priority_param(&req, "project");
    let spool = priority_spool();
    match web::block(move || {
        let graph = crate::xref::build(&spool, "", &project, 500);
        crate::xref::plan(&graph)
    })
    .await
    {
        Ok(text) => Ok(HttpResponse::Ok()
            .content_type("text/markdown; charset=utf-8")
            .body(text)),
        Err(error) => Ok(HttpResponse::InternalServerError()
            .content_type("text/plain; charset=utf-8")
            .body(format!("plan failed: {error}\n"))),
    }
}

/// GET /surface/file?path= — the task doc, capture.txt or run recording a
/// `/tasks` row links. Only the task and capture directories are readable, and
/// both sides of the check are canonical paths.
pub async fn surface_file(req: HttpRequest) -> Result<HttpResponse> {
    let raw = priority_param(&req, "path");
    if raw.trim().is_empty() {
        return Ok(HttpResponse::BadRequest()
            .content_type("text/plain; charset=utf-8")
            .body("?path= is required\n"));
    }
    let read = web::block(move || crate::surface::read_allowed(&raw, crate::surface::FILE_LIMIT)).await;
    let Ok(read) = read else {
        return Ok(HttpResponse::InternalServerError()
            .content_type("text/plain; charset=utf-8")
            .body("read failed\n"));
    };
    Ok(match read {
        Ok((_path, text)) => HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .body(text),
        Err(error) => HttpResponse::NotFound()
            .content_type("text/plain; charset=utf-8")
            .body(format!("{error}\n")),
    })
}

// ─── Accounts, login, authorship ─────────────────────────────────────────────
//
// A paste says who wrote it, so posting requires an identity. Browsers get a
// session cookie; agents and scripts get a bearer token, because a curl that
// posts a chunk has no cookie jar.

#[derive(Deserialize)]
pub struct LoginForm {
    pub name: String,
    pub password: String,
}

fn account_cookie(token: &str) -> String {
    // Path=/ because the pastebin is served under BASE_PATH (/pastebin) and the
    // login page must also work when hit directly on 127.0.0.1:8090.
    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        crate::accounts::SESSION_COOKIE,
        token,
        7 * 24 * 3600
    )
}

const CLEAR_COOKIE: &str =
    "kant_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0";

fn auth_page(base_path: &str, title: &str, body: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8"><title>{title} — Kant Pastebin</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
body{{font-family:monospace;max-width:640px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff}} h1{{color:#0ff}} .nav{{background:#111;padding:10px;border:1px solid #0f0;margin-bottom:20px}}
.nav a{{margin-right:15px;text-decoration:none}}
label{{display:block;margin:14px 0 4px;color:#888}}
input{{width:100%;background:#111;color:#0f0;border:1px solid #0f0;padding:8px;font-family:monospace;box-sizing:border-box}}
button{{background:#0f0;color:#000;border:none;padding:10px 20px;cursor:pointer;font-weight:bold;margin-top:16px}}
.note{{background:#111;border-left:3px solid #ff0;padding:10px;margin:16px 0;color:#cc0}}
.err{{background:#200;border-left:3px solid #f44;padding:10px;margin:16px 0;color:#f88}}
code{{color:#0ff}}
</style></head><body>
<div class="nav"><a href="{bp}/">🏠 Home</a><a href="{bp}/browse">📚 Browse</a><a href="{bp}/agents">👥 Agents</a><a href="{bp}/login">🔑 Login</a><a href="{bp}/account">➕ Create account</a></div>
<h1>{title}</h1>
{body}
</body></html>"#,
        bp = html_escape(base_path)
    )
}

fn login_page_html(base_path: &str, msg: &str, err: &str) -> String {
    let note = if msg.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="note">{}</div>"#, html_escape(msg))
    };
    let err_html = if err.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="err">{}</div>"#, html_escape(err))
    };
    let body = format!(
        r#"{note}{err_html}
<form method="post" action="{bp}/login">
  <label for="name">agent name</label>
  <input id="name" name="name" autocomplete="username" required>
  <label for="password">password</label>
  <input id="password" name="password" type="password" autocomplete="current-password" required>
  <button type="submit">🔑 Login</button>
</form>
<p>No account yet? <a href="{bp}/account">Create one</a>.</p>
<p style="color:#666;font-size:12px">Scripts: <code>POST {bp}/api/login</code> with
<code>{{"name":…,"password":…}}</code> returns a bearer token; send it as
<code>Authorization: Bearer &lt;token&gt;</code> when posting.</p>"#,
        bp = html_escape(base_path)
    );
    auth_page(base_path, "🔑 Login", &body)
}

fn account_page_html(base_path: &str, msg: &str, err: &str) -> String {
    let note = if msg.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="note">{}</div>"#, html_escape(msg))
    };
    let err_html = if err.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="err">{}</div>"#, html_escape(err))
    };
    let body = format!(
        r#"{note}{err_html}
<form method="post" action="{bp}/account">
  <label for="name">agent name (a-z, 0-9, '-', '_', '.')</label>
  <input id="name" name="name" autocomplete="username" required>
  <label for="password">password (at least 8 characters)</label>
  <input id="password" name="password" type="password" autocomplete="new-password" required>
  <button type="submit">➕ Create account</button>
</form>
<p style="color:#666;font-size:12px">Every paste you post after logging in records this name as
its <code>Author:</code>. Agent tokens are shown once, at creation:
<code>POST {bp}/api/account</code> returns <code>{{"name":…,"token":…}}</code>.</p>"#,
        bp = html_escape(base_path)
    );
    auth_page(base_path, "➕ Create account", &body)
}

/// GET /login
pub async fn login_page(
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let msg = query.get("msg").cloned().unwrap_or_default();
    let err = query.get("err").cloned().unwrap_or_default();
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(login_page_html(&base_path, &msg, &err)))
}

fn redirect_to(path: &str) -> HttpResponse {
    HttpResponse::SeeOther()
        .insert_header(("Location", path.to_string()))
        .finish()
}

/// POST /login (form) — for the login page.
pub async fn login_submit(
    form: web::Form<LoginForm>,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    if !crate::accounts::verify(&form.name, &form.password) {
        return Ok(redirect_to(&format!(
            "{}/login?err=wrong%20name%20or%20password",
            base_path
        )));
    }
    let agent = crate::accounts::canonical(&form.name);
    let token = sessions.issue(&agent);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("{}/", base_path)))
        .insert_header(("Set-Cookie", account_cookie(&token)))
        .finish())
}

/// POST /api/login (JSON) — for agents: returns a bearer token so the caller
/// never has to keep the password. Issuing a token retires the previous one.
pub async fn api_login(form: web::Json<LoginForm>) -> Result<HttpResponse> {
    if !crate::accounts::verify(&form.name, &form.password) {
        return Ok(HttpResponse::Unauthorized()
            .json(serde_json::json!({"error": "wrong name or password"})));
    }
    let agent = crate::accounts::canonical(&form.name);
    match crate::accounts::rotate_token(&agent) {
        Ok(token) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "agent": agent,
            "token": token,
            "header": "Authorization: Bearer <token>",
        }))),
        Err(e) => Ok(HttpResponse::InternalServerError()
            .json(serde_json::json!({"error": e}))),
    }
}

/// POST /logout
pub async fn logout(
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    if let Some(cookie) = req
        .headers()
        .get(actix_web::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = crate::accounts::session_token(cookie) {
            sessions.revoke(&token);
        }
    }
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("{}/", base_path)))
        .insert_header(("Set-Cookie", CLEAR_COOKIE))
        .finish())
}

/// GET /account
pub async fn account_page(
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let msg = query.get("msg").cloned().unwrap_or_default();
    let err = query.get("err").cloned().unwrap_or_default();
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(account_page_html(&base_path, &msg, &err)))
}

/// POST /account (form)
pub async fn account_create(form: web::Form<LoginForm>) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    match crate::accounts::create(&form.name, &form.password) {
        Ok(created) => Ok(redirect_to(&format!(
            "{}/login?msg={}",
            base_path,
            urlencoding::encode(&format!("account '{}' created — log in", created.name))
        ))),
        Err(e) => Ok(redirect_to(&format!(
            "{}/account?err={}",
            base_path,
            urlencoding::encode(&e)
        ))),
    }
}

/// POST /api/account (JSON) — creates an account and returns its one-time
/// bearer token.
pub async fn api_account(form: web::Json<LoginForm>) -> Result<HttpResponse> {
    match crate::accounts::create(&form.name, &form.password) {
        Ok(created) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "name": created.name,
            "token": created.token,
            "note": "this token is shown once; send it as Authorization: Bearer <token>",
            "login": env::var("BASE_PATH").unwrap_or_default() + "/login",
        }))),
        Err(e) => Ok(HttpResponse::BadRequest().json(serde_json::json!({"error": e}))),
    }
}

/// GET /api/whoami
pub async fn whoami(
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
) -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "agent": current_agent(&req, &sessions),
    })))
}

/// GET /agents — the accounts, with how many pastes each has posted. Names and
/// counts only: the store holds no digest this page could leak.
pub async fn agents_page() -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let entries = read_index_entries(&uucp_dir);
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in &entries {
        if !e.author.trim().is_empty() {
            *counts.entry(e.author.clone()).or_default() += 1;
        }
    }
    let unattributed = entries.iter().filter(|e| e.author.trim().is_empty()).count();

    let mut rows = String::new();
    for account in crate::accounts::list_public() {
        let n = counts.get(&account.name).copied().unwrap_or(0);
        rows.push_str(&format!(
            r#"<div class="row"><a href="{bp}/browse?filter=author:{name}">✍️ {name}</a> <span class="dim">{n} paste{plural} · since {created}</span></div>"#,
            bp = html_escape(&base_path),
            name = html_escape(&account.name),
            n = n,
            plural = if n == 1 { "" } else { "s" },
            created = html_escape(&account.created),
        ));
    }
    if rows.is_empty() {
        rows.push_str(r#"<p class="dim">No accounts yet.</p>"#);
    }
    if unattributed > 0 {
        rows.push_str(&format!(
            r#"<p class="dim">{unattributed} paste{plural} in the spool predate accounts and carry no <code>Author:</code>.</p>"#,
            plural = if unattributed == 1 { "" } else { "s" }
        ));
    }
    let body = format!(
        r#"<style>
.row{{border-bottom:1px solid #222;padding:10px}} .dim{{color:#666}} a{{color:#0ff;text-decoration:none}}
</style>
<p><a href="{bp}/account">➕ Create account</a> · <a href="{bp}/login">🔑 Login</a></p>
{rows}"#,
        bp = html_escape(&base_path)
    );
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(auth_page(&base_path, "👥 Agents", &body)))
}
