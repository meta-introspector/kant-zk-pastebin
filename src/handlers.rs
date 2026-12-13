// Handlers - Request handlers for kant-pastebin microservice
use crate::archive::*;
use crate::archive_utils::*;
use crate::mesh::MeshState;
use crate::model::{
    Avatar, Identity, MeshMessage, MeshMessageKind, MeshPeer, Paste, PasteIndex, Response,
    BatchImportRequest, ReportBug, SplitMode, SplitProfile, SplitProfileRequest, SplitUnit, ThreadPost,
};
use crate::plugins;
use crate::plugins::pipelight;
use crate::storage::Storage;
use crate::{ipfs, ipfs_daemon, ipfs_index, plugin, storage, tagging, task_attachments, view, zos};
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
<a href="{base_path}/runner">🚀 Runner</a>
<a href="{base_path}/ipfs">🧩 IPFS Index</a>
<a href="{base_path}/threads">🧵 Threads</a>
<a href="{base_path}/gallery">🖼️ Gallery</a>
<a href="{base_path}/git-browse">📁 Git</a>
<a href="{base_path}/splitter/">✂️ Splitter</a>
<a href="{base_path}/tiles">🧱 Tiles</a>
<a href="{base_path}/door">🖥 Door</a>
<a href="{base_path}/openapi.json">📖 API</a>
<a href="{base_path}/tile/ipfs">📦 IPFS</a>
<a href="{base_path}/tile/task-attachments">📋 Tasks</a>
<a href="{base_path}/tile/sparql-query">🔍 SPARQL</a>
<a href="{base_path}/tile/ipld-query">🔗 IPLD</a>
<a href="{base_path}/tile/nginx-fronts">🌐 Fronts</a>
</div>
<h1>📋 Kant Pastebin</h1>
<p>UUCP + zkTLS + IPFS</p>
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
<div style="margin:10px 0"><a href="{base_path}/report-bug" style="background:#0088ff;color:#fff;padding:8px 16px;border-radius:4px;text-decoration:none">🐞 Report a Bug</a></div>
<div id="result"></div>
<br><a href="{base_path}/browse">📚 Browse</a> | <a href="{base_path}/openapi.json">📖 API</a> | <a href="{base_path}/swagger-ui/">🔧 Swagger</a>
<div style="margin-top:20px;padding-top:10px;border-top:1px solid #0f0;font-size:0.8em;color:#080">kant-pastebin v{version} git:{git_commit} built:{build_time}</div>
<script>
const basePath = '{base_path}';
const form = document.getElementById('form');
const content = document.getElementById('content');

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
    
    if (!res.ok) throw new Error('Failed: ' + res.status);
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
pub async fn create_paste(data: web::Json<Paste>) -> Result<HttpResponse> {
    create_paste_inner(data.into_inner()).await
}

/// POST /paste - Create paste (URL-encoded form body)
pub async fn create_paste_form(form: web::Form<Paste>) -> Result<HttpResponse> {
    create_paste_inner(form.into_inner()).await
}

/// Largest paste accepted, applied per field while streaming so an oversized body is
/// rejected mid-upload instead of after being buffered whole.
pub const MAX_PASTE_BYTES: usize = 256 * 1024 * 1024;

/// POST /paste - Create paste (multipart form body — e.g. curl -F)
pub async fn create_paste_multipart(mut payload: actix_multipart::Multipart) -> Result<HttpResponse> {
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
    create_paste_inner(paste).await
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

/// Whether the current request created the CID alias or found one in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AliasClaim {
    Created,
    Existing,
}

/// Publish the CID alias `cid_file -> id` only if no alias exists yet.
/// An existing alias (valid, dangling, or created concurrently by another
/// paste or upload) is never overwritten.
fn claim_cid_alias(cid_file: &str, id: &str) -> std::io::Result<AliasClaim> {
    match write_new_file(cid_file, id.as_bytes()) {
        Ok(()) => Ok(AliasClaim::Created),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(AliasClaim::Existing),
        Err(e) => Err(e),
    }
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

/// Publish `cid_file -> id` for a record that is already stored, with the
/// rule of `create_paste_inner`: an existing alias is never overwritten.
fn publish_cid_alias(ctx: &str, cid_file: &str, id: &str) {
    match claim_cid_alias(cid_file, id) {
        Ok(AliasClaim::Created) => {}
        Ok(AliasClaim::Existing) => {
            warn!(
                "[{}] CID alias {} already exists; left unchanged",
                ctx, cid_file
            )
        }
        Err(e) => error!(
            "[{}] {} stored, but CID alias {} not created: {}",
            ctx, id, cid_file, e
        ),
    }
}

async fn create_paste_inner(paste: Paste) -> Result<HttpResponse> {
    let content = paste.content.as_deref().unwrap_or("");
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
    let description = paste
        .description
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| auto_desc.clone());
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
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
    let witness = hex::encode(&hash);

    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let cid_file = format!("{}/{}.cid", uucp_dir, local_cid);

    // Reuse an existing CID alias only if it names a paste that is actually
    // stored; a dangling or unreadable alias is ignored (but not overwritten).
    let existing_id = fs::read_to_string(&cid_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| alias_target_exists(&uucp_dir, s));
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

    let slug_title = tagging::slugify(title);
    let slug_keywords = keywords
        .iter()
        .map(|k| tagging::slugify(k))
        .collect::<Vec<_>>()
        .join("_");
    let filename = if slug_keywords.is_empty() {
        format!("{}_{}.txt", ts, slug_title)
    } else {
        format!("{}_{}_{}.txt", ts, slug_title, slug_keywords)
    };
    let filename = bound_filename(filename);

    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    // Push to IPFS
    let ipfs_cid = ipfs::ipfs_add(content);
    let dasl_cid = crate::dasl::dasl_cid(content.as_bytes());

    let reply_to_str = paste.reply_to.as_deref().unwrap_or("");
    let section =
        crate::sheaf::Section::new(content.as_bytes(), crate::sheaf::Encoding::Raw);
    let paste_content = format!("--- {} ---\nTitle: {}\nDescription: {}\nKeywords: {}\nCID: {}\nWitness: {}\nIPFS: {}\nDASL: {}\nReply-To: {}\n{}\n\n{}\n",
        id, title, description, keywords.join(", "), local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), dasl_cid, reply_to_str,
        crate::sheaf::sheaf_header(&section),
        content);
    // Persist the paste first. `create_new` refuses to overwrite another
    // paste with the same filename (same-second collision).
    if let Err(e) = write_new_file(&uucp, paste_content.as_bytes()) {
        error!("[create_paste] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }

    let ngrams = tagging::extract_ngrams(content, 3, 10);

    let index_entry = PasteIndex {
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
    // Publish the CID alias last, once the paste is stored and indexed, and
    // only if no alias exists. No alias is ever overwritten or rolled back.
    match claim_cid_alias(&cid_file, &id) {
        Ok(AliasClaim::Created) => {}
        Ok(AliasClaim::Existing) => {
            warn!("[create_paste] CID alias {} already exists; left unchanged", cid_file)
        }
        Err(e) => error!(
            "[create_paste] paste {} stored and indexed, but CID alias {} not created: {}",
            id, cid_file, e
        ),
    }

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
fn is_safe_paste_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 251
        && !id.starts_with('.')
        && !id.chars().any(|c| c == '/' || c == '\\' || c.is_control())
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
    registry: web::Data<plugin::PluginRegistry>,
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
    let content = fs::read_to_string(std::path::Path::new(&uucp_dir).join(format!("{}.txt", id))).ok();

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

            // A paste is a composition in its own escaped RDFa: its graph says
            // `owl:imports <tile URL>` once per tile, an `inlist` whose order is
            // the order of import. `?tiles=a,b` overrides the graph so a
            // composition can be previewed on any paste without editing it, and
            // the older `Tiles:` header still names tiles for pastes written
            // before the graph existed. The tiles see the body, not the graph
            // that named them.
            let override_spec = req
                .query_string()
                .split('&')
                .find_map(|pair| pair.strip_prefix("tiles=").map(|v| v.to_string()))
                .map(|v| {
                    urlencoding::decode(&v)
                        .map(|c| c.into_owned())
                        .unwrap_or(v)
                })
                .filter(|v| !v.trim().is_empty());
            // A paste can also be a circuit: a DAG-CBOR document that names its
            // nodes and the edges between them, so the order to render in is the
            // graph's rather than the document's. It is a composition with names,
            // so it wins over an RDFa graph the same paste may still carry.
            let composed = body_without_graph(body);
            let tiles_html = match crate::circuit::Circuit::from_paste(&composed) {
                Some(Ok(circuit)) => {
                    let paste_url = format!("{}/paste/{}", base_url, encode(&id));
                    let meta = plugin::PasteMeta::from_paste(&id, &paste_url, &content);
                    tile_circuit(
                        registry.as_ref(),
                        &base_path,
                        &id,
                        &composed,
                        &meta,
                        &paste_url,
                        &circuit,
                    )
                }
                Some(Err(e)) => circuit_error(&base_path, &id, &e),
                None => {
                    let refs = match override_spec {
                        Some(spec) => tile_refs_from_names(&tile_names(&spec)),
                        None => {
                            let mut refs = rdfa_composition(&content);
                            if refs.is_empty() {
                                refs = tile_refs_from_names(
                                    &headers
                                        .get("Tiles")
                                        .map(|s| tile_names(s))
                                        .unwrap_or_default(),
                                );
                            }
                            refs
                        }
                    };
                    if refs.is_empty() {
                        String::new()
                    } else {
                        let paste_url = format!("{}/paste/{}", base_url, encode(&id));
                        let meta = plugin::PasteMeta::from_paste(&id, &paste_url, &content);
                        tile_composition(
                            registry.as_ref(),
                            &base_path,
                            &base_url,
                            &id,
                            composed.as_bytes(),
                            &meta,
                            &paste_url,
                            &refs,
                        )
                    }
                }
            };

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

            // An approval paste is the question; the answer lives in the pipeline
            // API, which is also what a run consults. Rendering here keeps the
            // web tier a data server: these buttons call out, nothing runs here.
            let approval_tile = match plugins::approval::parse(body) {
                Some(req) => plugins::approval::render_tile_html(&id, &base_path, &req),
                None => String::new(),
            };

            let git2nora_tile = if plugins::git2nora::is_publishable_crate(body) {
                plugins::git2nora::render_git2nora_tile_html(&id, &base_path)
            } else {
                String::new()
            };

            struct Page {
                bp: String,
                id: String,
                title: String,
                prev_link: String,
                next_link: String,
                ipfs_cmd: String,
                file_cmd: String,
                curl_cmd: String,
                reply_cmd: String,
                body: String,
                pipelight_tile: String,
                approval_tile: String,
                git2nora_tile: String,
                tiles_html: String,
                related_html: String,
                ipfs_cid: String,
                ipfs_link: String,
                share_menu: String,
                share_script: String,
            }

            let page = Page {
                bp: base_path,
                id: id.to_string(),
                title: title.to_string(),
                prev_link: prev_link.clone(),
                next_link: next_link.clone(),
                ipfs_cmd: ipfs_cmd.to_string(),
                file_cmd: file_cmd.to_string(),
                curl_cmd: curl_cmd.to_string(),
                reply_cmd: reply_cmd.to_string(),
                body: body.to_string(),
                pipelight_tile: pipelight_tile.to_string(),
                approval_tile: approval_tile.to_string(),
                git2nora_tile: git2nora_tile.to_string(),
                tiles_html,
                related_html: related_html.to_string(),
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
                r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="UTF-8">
<title>{title}</title>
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
.tiles-section{{margin:15px 0;background:#0b0b0b;border:1px solid #0f0;border-radius:8px;padding:15px}}
.tiles-section h3{{margin-top:0}}
.tile-card{{margin:15px 0;padding-top:10px;border-top:1px solid #123}}
.tile-card:first-of-type{{border-top:none;padding-top:0}}
.tile-head{{font-size:12px;color:#888;margin-bottom:8px}}
.tile-head a{{color:#0ff}}
.tile-actions{{float:right}}
.tile-action{{background:#123;color:#0ff;border:1px solid #2a3a5e;border-radius:3px;padding:1px 7px;margin-left:6px;cursor:pointer;font-size:11px}}
.tile-action:hover{{background:#1a2a4a}}
.tile-note{{font-size:12px;color:#888;font-weight:normal}}
.tile-err{{color:#f55;background:#1a0000;border-left:3px solid #f55;padding:8px}}
.tile-nested{{border-left:3px solid #2a3a5e;padding-left:14px;background:#0b1220}}
.tile-nested .tile-card{{border-top-color:#1a2740}}
</style>
</head><body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/ipfs">🧩 IPFS Index</a> <a href="{bp}/threads">🧵 Threads</a> <a href="{bp}/thread/{id}">Thread</a> <a href="{bp}/raw/{id}">📄 Raw</a> | {prev_link} {next_link}</div>
<h1>{title}</h1>
<a class="reply-btn" href="{bp}/?reply_to={id}">Reply</a>
<button class="reply-btn" onclick="navigator.clipboard.writeText(document.querySelector('pre').textContent);this.textContent='Copied'">Copy</button>
{share_menu}
<button class="reply-btn" onclick="showQR()">QR Code</button>
<button class="reply-btn" onclick="shareRDFa()">RDFa URL</button>
<button class="reply-btn" onclick="showPreview()">Preview</button>
{ipfs_link}
<a class="reply-btn" href="{bp}/paste/{id}/split">Split</a>

<h3>Access Commands:</h3>
<div class="cmd" onclick="navigator.clipboard.writeText({ipfs_cmd_attr});this.style.borderColor='#0f0'">$ {ipfs_cmd}</div>
<div class="cmd" onclick="navigator.clipboard.writeText({file_cmd_attr});this.style.borderColor='#0f0'">$ {file_cmd}</div>
<div class="cmd" onclick="navigator.clipboard.writeText({curl_cmd_attr});this.style.borderColor='#0f0'">$ {curl_cmd}</div>
<div class="cmd" onclick="navigator.clipboard.writeText({reply_cmd_attr});this.style.borderColor='#0f0'">$ {reply_cmd}</div>

<h3>Content:</h3>
<pre id="content" onclick="navigator.clipboard.writeText(this.textContent);this.style.borderColor='#0ff';setTimeout(()=>this.style.borderColor='#0f0',1500)" style="cursor:pointer">{body}</pre>
{approval_tile}
{pipelight_tile}
{git2nora_tile}
{tiles_html}
{related_html}
<div id="sidebar" class="sidebar">
  <h3>🔍 Similar Posts</h3>
  <div id="similarResults" class="sidebar-results"></div>
  <div class="sidebar-actions">
    <button class="reply-btn" onclick="bundleSelected()" style="width:100%">📦 Bundle Selected</button>
    <button class="reply-btn" onclick="toggleSidebar()" style="width:100%;margin-top:5px;background:#333;color:#0f0">✕ Close</button>
  </div>
</div>
<div id="qrModal" class="qr-modal">
  <h3>{title}</h3>
  <canvas id="qrcode"></canvas><br>
  <button onclick="document.getElementById('qrModal').style.display='none'">Close</button>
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
  modal.style.display = 'block';

  const close = document.createElement('button');
  close.textContent = '✕ Close';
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
</body></html>"#,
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
                pipelight_tile = page.pipelight_tile,
                approval_tile = page.approval_tile,
                git2nora_tile = page.git2nora_tile,
                tiles_html = page.tiles_html,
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

            Ok(HttpResponse::Ok()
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
        fs::read_to_string(std::path::Path::new(&uucp_dir).join(format!("{}.txt", id))).ok();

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
    let content = read_paste_content_by_id(&id).unwrap_or_else(|| "Paste not found".to_string());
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
#[utoipa::path(
    get,
    path = concat!(env!("BASE_PATH"), "/browse"),
    params(
        ("q" = Option<String>, Query, description = "Search query"),
        ("filter" = Option<String>, Query, description = "Filter by date/name/tags/kw"),
        ("sort" = Option<String>, Query, description = "Sort by date/name/tags/kw"),
    ),
    responses(
        (status = 200, description = "Browse HTML")
    )
)]pub async fn browse(
    req: HttpRequest,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_else(|_| "".to_string());
    let q = query.get("q").map(|s| s.as_str()).unwrap_or("");
    let filter = query.get("filter").map(|s| s.as_str()).unwrap_or("");
    let sort = query.get("sort").map(|s| s.as_str()).unwrap_or("");

    let uucp_dir = env::var("UUCP_SPOOL")
        .unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let mut entries = read_index_entries(&uucp_dir);

    // ── FILTER ──
    if !q.is_empty() {
        entries.retain(|e| {
            let title = e.title.to_lowercase();
            let desc = e.description.as_deref().unwrap_or("").to_lowercase();
            let keywords = e.keywords.join(" ").to_lowercase();
            let id = e.id.to_lowercase();
            title.contains(&q.to_lowercase())
                || desc.contains(&q.to_lowercase())
                || keywords.contains(&q.to_lowercase())
                || id.contains(&q.to_lowercase())
        });
    }

    if !filter.is_empty() {
        let parts: Vec<&str> = filter.split('|').collect();
        entries.retain(|e| {
            parts.iter().any(|p| {
                let kv: Vec<&str> = p.split(':').collect();
                if kv.len() != 2 {
                    return false;
                }
                let (field, val) = (kv[0].trim(), kv[1].trim());
                match field {
                    "date" => e.timestamp.contains(val),
                    "name" => e.title.contains(val) || e.filename.contains(val),
                    "tags" => e.keywords.iter().any(|t| t.contains(val)),
                    "kw" => e.keywords.iter().any(|t| t.contains(val))
                        || e.description.as_deref().unwrap_or("").contains(val),
                    _ => false,
                }
            })
        });
    }

    // ── SORT ──
    entries.sort_by(|a, b| match sort {
        "date" => b.timestamp.cmp(&a.timestamp),
        "name" => b.title.cmp(&a.title),
        "tags" => b.keywords.len().cmp(&a.keywords.len()),
        "kw" => b.keywords.join(" ").cmp(&a.keywords.join(" ")),
        _ => b.timestamp.cmp(&a.timestamp),
    });

    let items: String = entries
        .iter()
        .take(200)
        .map(|e| render_paste_entry(e, &base_path))
        .collect();

    let note = format!(
        "<p style=\"color:#666\">{} pastes — filter:{} sort:{} q:{}</p>",
        entries.len(),
        if filter.is_empty() { "none" } else { filter },
        if sort.is_empty() { "none" } else { sort },
        if q.is_empty() { "none" } else { q }
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(render_browse_page(&base_path, q, &items, &note, true)))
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

fn render_paste_entry(e: &PasteIndex, base_path: &str) -> String {
    let display_title = if e.title == "untitled" || e.title.is_empty() {
        e.description.as_deref().unwrap_or("untitled")
    } else {
        &e.title
    };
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
        r#"<div style="border-bottom:1px solid #333;padding:10px"><a href="{}/paste/{}">{}</a>{} <span style="color:#666">{}</span> <a href="{}/thread/{}" style="font-size:12px">Thread</a></div>"#,
        base_path,
        html_escape(&e.id),
        html_escape(display_title),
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

fn render_browse_page(
    base_path: &str,
    q: &str,
    items: &str,
    note: &str,
    export_visible: bool,
) -> String {
    let search_box = format!(
        r#"<form method="get"><input type="text" name="q" value="{}" placeholder="Search pastes..." style="padding:5px;width:300px"><button type="submit">🔍</button></form>"#,
        html_escape(q)
    );
    let title_json = serde_json::to_string(q).unwrap_or_else(|_| "\"browse results\"".to_string());
    let export_button = if export_visible {
        format!(
            r#"<button type="button" id="exportVisible" style="background:#0f0;color:#000;border:none;padding:8px 12px;cursor:pointer;margin:10px 5px 10px 0">📤 Export visible as paste</button><button type="button" id="exportChunkedVisible" style="background:#0f0;color:#000;border:none;padding:8px 12px;cursor:pointer;margin:10px 0">🧩 Export chunked</button>"#
        )
    } else {
        String::new()
    };
    let note = if note.is_empty() {
        String::new()
    } else {
        format!(r#"<p style="color:#666">{}</p>"#, html_escape(note))
    };
    let title = title_json.clone();
    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Browse Pastes</title>
<style>
body{{font-family:monospace;max-width:1400px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}.excerpt{{color:#0a0;white-space:pre-wrap}}
.filter-bar{{background:#111;padding:15px;margin-bottom:20px;border:1px solid #0f0;border-radius:8px}}
.filter-row{{margin-bottom:10px;display:flex;gap:10px;align-items:center;flex-wrap:wrap}}
.filter-label{{color:#0ff;font-weight:bold;min-width:100px}}
input[type="text"],select{{padding:6px;margin:0 5px;font-family:monospace;background:#0a0a0a;color:#0f0;border:1px solid #0f0}}
button{{background:#0f0;color:#000;border:none;padding:6px 14px;cursor:pointer;font-weight:bold}}
button.secondary{{background:#6c757d;color:#fff}}
button.sparql{{background:#4cc9f0;color:#000}}
button.ipld{{background:#ff6b6b;color:#fff}}
</style>
</head><body>
<div><a href="{base_path}/">🏠 Home</a> <a href="{base_path}/tile/ipfs">📦 IPFS</a> <a href="{base_path}/tile/task-attachments">📋 Tasks</a> <a href="{base_path}/tile/sparql-query">🔍 SPARQL</a> <a href="{base_path}/tile/ipld-query">🔗 IPLD</a>
<a href="{base_path}/tile/nginx-fronts">🌐 Fronts</a></div>
<h1>Browse Pastes</h1>
{search_box}
{}
{}

<div class="filter-bar">
<div class="filter-row">
<div class="filter-label">FILTER:</div>
<button type="button" onclick="setFilter('date:')">date:YYYYMMDD</button>
<button type="button" onclick="setFilter('name:')">name:</button>
<button type="button" onclick="setFilter('tags:')">tags:</button>
<button type="button" onclick="setFilter('kw:')">kw:</button>
<button type="button" onclick="clearFilter()">clear</button>
</div>
<div class="filter-row">
<div class="filter-label">SORT:</div>
<button type="button" onclick="setSort('date')">date ↓</button>
<button type="button" onclick="setSort('name')">name</button>
<button type="button" onclick="setSort('tags')">tags</button>
<button type="button" onclick="setSort('kw')">keyword</button>
</div>
</div>

<div class="filter-bar">
<h3>🔍 SPARQL CID Search</h3>
<div class="filter-row">
<input type="text" id="sparql-cid" placeholder="Enter CID (bafk..., Qm...)" style="width:300px" />
<button class="sparql" onclick="searchCID()">Search CID</button>
<button class="secondary" onclick="resolveRecursive()">Resolve Chain</button>
</div>
<div id="sparql-results" style="margin-top:10px"></div>

<h3>🔗 IPLD CID Query</h3>
<div class="filter-row">
<input type="text" id="ipld-cid" placeholder="Enter CID (bafk..., Qm...)" style="width:300px" />
<button class="ipld" onclick="queryIPLD()">Query IPLD</button>
</div>
<div id="ipld-results" style="margin-top:10px"></div>
</div>

<div id="exportStatus" style="color:#0f0;margin:10px 0"></div>
<div id="results" style="margin-top:20px">{}</div>
<script>
const basePath = '{base_path}';

function setFilter(field) {{
    const val = prompt('Enter {{field}} filter value:');
    if (val !== null) {{
        const params = new URLSearchParams(window.location.search);
        if (val === '') {{ params.delete('filter'); }} else {{ params.set('filter', field + val); }}
        window.location.search = params.toString();
    }}
}}

function clearFilter() {{
    const params = new URLSearchParams(window.location.search);
    params.delete('filter');
    params.delete('q');
    window.location.search = params.toString();
}}

function setSort(field) {{
    const params = new URLSearchParams(window.location.search);
    params.set('sort', field);
    window.location.search = params.toString();
}}

async function searchCID() {{
    const q = document.getElementById('sparql-cid').value.trim();
    if (!q) return;
    const res = await fetch(basePath + '/api/cid-search?q=' + encodeURIComponent(q));
    const data = await res.json();
    const el = document.getElementById('sparql-results');
    if (data.results && data.results.length > 0) {{
        el.innerHTML = '<strong>' + data.count + ' SPARQL results:</strong><br>' +
            data.results.map(r => `
                <div class="cid-result">
                    ID: <span style="font-family:monospace">${{r.id}}</span><br>
                    CID: <a href="{{basePath}}/ipfs/${{r.cid}}" target="_blank">${{r.cid}}</a><br>
                    ${{r.ipfs_cid ? '<br>IPFS CID: <a href="{{basePath}}/ipfs/${{r.ipfs_cid}}" target="_blank">${{r.ipfs_cid}}</a>' : ''}}
                    Title: ${{r.title}}<br>
                    <a href="{{basePath}}/paste/${{r.id}}" target="_blank">View Paste</a>
                </div>
            `).join('');
    }} else {{
        el.innerHTML = '<span style="color:#6c757d">No SPARQL results for "' + q + '"</span>';
    }}
}}

async function resolveRecursive() {{
    const q = document.getElementById('sparql-cid').value.trim();
    if (!q) return;
    const res = await fetch(basePath + '/api/ipld/resolve/' + encodeURIComponent(q));
    const data = await res.json();
    const el = document.getElementById('sparql-results');
    el.innerHTML = '<strong>Recursive chain (' + data.resolved + ' steps):</strong><br>' +
        data.chain.map((c, i) => `
            Step ${{i + 1}}: <a href="{{basePath}}/ipfs/${{c}}" target="_blank">${{c}}</a>
            <a href="{{basePath}}/paste/${{c}}" target="_blank">[Paste]</a><br>
        `).join('');
}}

async function queryIPLD() {{
    const cid = document.getElementById('ipld-cid').value.trim();
    if (!cid) return;
    const res = await fetch(basePath + '/api/ipld/cid/' + encodeURIComponent(cid));
    const data = await res.json();
    const el = document.getElementById('ipld-results');
    if (data.found === false) {{
        el.innerHTML = '<span style="color:#ff6b6b">IPLD CID not found: ' + cid + '</span>';
    }} else {{
        el.innerHTML = '<strong>IPLD:</strong> ' + data.cid + '<br>' +
            '<strong>Paste:</strong> ' + data.paste_id + '<br>' +
            '<strong>Length:</strong> ' + data.content_length + '<br>' +
            '<strong>Preview:</strong> ' + data.content;
    }}
}}

document.getElementById('sparql-cid').addEventListener('keypress', function(e) {{
    if (e.key === 'Enter') searchCID();
}});
document.getElementById('ipld-cid').addEventListener('keypress', function(e) {{
    if (e.key === 'Enter') queryIPLD();
}});
</script>
</body></html>"#,
        search_box,
        note,
        items
    )
}

/// Helper: extract raw paste content from a stored paste file
/// The stored format wraps content with metadata headers and sheaf RDFa.
fn read_paste_content_by_id(paste_id: &str) -> Option<String> {
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    // A CID permalink (bafk...) is an alias: the .cid file holds the real id.
    let resolved = resolve_cid_alias(&uucp_dir, paste_id);
    read_index_entries(&uucp_dir)
        .into_iter()
        .find(|e| e.id == resolved)
        .and_then(|e| read_paste_content(&e.uucp_path))
        .or_else(|| read_paste_content(&format!("{}/{}.txt", uucp_dir, resolved)))
}

/// A paste's CID permalink names a .cid file whose content is the paste id
/// it aliases (written by the dedup path of create_paste_inner).
fn resolve_cid_alias(uucp_dir: &str, paste_id: &str) -> String {
    let cid_file = format!("{}/{}.cid", uucp_dir, paste_id);
    match std::fs::read_to_string(&cid_file) {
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

/// Helper: create a content excerpt around a search match (byte-safe)
fn excerpt_around(content: &str, query: &str, context: usize) -> String {
    let lower = content.to_lowercase();
    let q = query.to_lowercase();
    if let Some(pos) = lower.find(&q) {
        // Find safe char boundaries around the match
        let chars: Vec<(usize, char)> = content.char_indices().collect();
        let mut start_char = 0;
        for (i, &(idx, _)) in chars.iter().enumerate() {
            if idx >= pos.saturating_sub(context * 4) {
                start_char = i.saturating_sub(5);
                break;
            }
        }
        // Find the match end in char indices
        let match_end_byte = pos + q.len();
        let mut end_char = chars.len() - 1;
        for (i, &(idx, _)) in chars.iter().enumerate() {
            if idx >= match_end_byte {
                end_char = (i + 5).min(chars.len() - 1);
                break;
            }
        }
        let byte_start = chars[start_char].0;
        let byte_end = chars[end_char].0 + chars[end_char].1.len_utf8();
        let prefix = if start_char > 0 { "…" } else { "" };
        let suffix = if end_char < chars.len() - 1 {
            "…"
        } else {
            ""
        };
        format!("{}{}{}", prefix, &content[byte_start..byte_end], suffix)
    } else {
        // No match — return first N characters (char-safe)
        content.chars().take(context * 2).collect()
    }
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


/// GET /api/search?q=... - JSON search API, searches both metadata and paste content
/// CLI usage: curl 'http://localhost:8090/api/search?q=CL(15,0,0)'
/// Optional: &mode=phrase|all|any
/// Optional: &scope=all|metadata|content
/// Optional: &limit=N to control result count (default: 50)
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
    let outcome = crate::search::run(&uucp_dir, &query, pool.get_ref()).await;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": &q,
        "mode": mode.as_str(),
        "scope": scope.as_str(),
        "backend": outcome.backend,
        "fallback": outcome.fallback,
        // The spool backend scans paste bodies; these say how much it read and
        // whether the budget stopped it short.
        "bodies_scanned": outcome.bodies_scanned,
        "truncated": outcome.truncated,
        "total": outcome.results.len(),
        "limit": limit,
        "results": outcome.results,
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

/// Search files in configured doc directories for matching content.
fn search_directories(query: &str, limit: usize, max_per_dir: usize) -> Vec<SearchResult> {
    let dirs = env::var("SEARCH_DIRS").unwrap_or_else(|_| {
        let home = env::var("HOME").unwrap_or_else(|_| "/home/mdupont".to_string());
        format!("{}/DOCS/search", home)
    });

    let q = query.to_lowercase();
    let mut results = Vec::new();

    for dir in dirs.split(':') {
        if results.len() >= limit {
            break;
        }
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }

        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        let mut dir_count = 0;
        for entry in entries.flatten() {
            if dir_count >= max_per_dir {
                break;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            // Check file name match first
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            if fname.contains(&q) {
                let title = format!("DOCS/search/{}", fname);
                let size = fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
                results.push(SearchResult {
                    id: dir_count.to_string(),
                    title,
                    description: Some(format!("File name match in {}", dir)),
                    keywords: vec![],
                    match_type: "doc".to_string(),
                    excerpt: String::new(),
                    url: format!("/api/search-doc?path={}", path.display()),
                    timestamp: String::new(),
                    size,
                    source: Some("doc".to_string()),
                    file_path: Some(path.display().to_string()),
                });
                dir_count += 1;
                if results.len() >= limit {
                    break;
                }
                continue;
            }

            // Try to read file content for text files
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            match ext {
                "md" | "txt" | "sh" | "org" | "json" | "yaml" | "yml" | "toml" | "nix" | "rs"
                | "py" | "js" | "ts" | "html" | "css" | "xml" | "rst" | "rb" | "go" | "java"
                | "c" | "h" => {}
                _ => continue,
            }

            let content = match fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };

            if content.to_lowercase().contains(&q) {
                let title = format!("DOCS/search/{}", path.display());
                let excerpt = excerpt_around(&content, query, 80);
                let size = fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
                results.push(SearchResult {
                    id: format!("doc-{}", dir_count),
                    title,
                    description: Some(format!("Content match in {}", dir)),
                    keywords: vec![],
                    match_type: "doc".to_string(),
                    excerpt,
                    url: format!("/api/search-doc?path={}", path.display()),
                    timestamp: String::new(),
                    size,
                    source: Some("doc".to_string()),
                    file_path: Some(path.display().to_string()),
                });
                dir_count += 1;
                if results.len() >= limit {
                    break;
                }
            }
        }
    }

    results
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
<div class="nav"><a href="{base_path}/">🏠 Home</a> <a href="{base_path}/browse">📚 Browse</a> <a href="{base_path}/runner">🚀 Runner</a> <a href="{base_path}/api/search">🔍 Search</a> <a href="{base_path}/tile/ipfs">📦 IPFS</a> <a href="{base_path}/tile/task-attachments">📋 Tasks</a> <a href="{base_path}/tile/sparql-query">🔍 SPARQL</a> <a href="{base_path}/tile/ipld-query">🔗 IPLD</a>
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
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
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

pub async fn api_search_results_bundle(body: web::Json<serde_json::Value>) -> Result<HttpResponse> {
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
    create_paste(web::Json(paste)).await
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
    let slug_title = tagging::slugify(&title_owned);
    let slug_keywords = keywords
        .iter()
        .map(|k| tagging::slugify(k))
        .collect::<Vec<_>>()
        .join("_");
    let filename = if slug_keywords.is_empty() {
        format!("{}_{}.txt", ts, slug_title)
    } else {
        format!("{}_{}_{}.txt", ts, slug_title, slug_keywords)
    };
    let id = filename.trim_end_matches(".txt").to_string();
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
    let uucp = format!("{}/{}", uucp_dir, filename);

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
    let witness = hex::encode(hash);
    let dasl_cid = crate::dasl::dasl_cid(content.as_bytes());
    let section =
        crate::sheaf::Section::new(content.as_bytes(), crate::sheaf::Encoding::Raw);
    let paste_content = format!(
        "--- {} ---\nTitle: {}\nKeywords: {}\nCID: {}\nWitness: {}\nIPFS: {}\nDASL: {}\nReply-To: \n{}\n\n{}\n",
        id,
        title_owned,
        keywords.join(", "),
        local_cid,
        witness,
        "",
        dasl_cid,
        crate::sheaf::sheaf_header(&section),
        content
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
    publish_cid_alias(
        "create_chunked_paste",
        &format!("{}/{}.cid", uucp_dir, local_cid),
        &id,
    );

    let index_entry = PasteIndex {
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

pub async fn ipfs_proxy(path: web::Path<String>) -> Result<HttpResponse> {
    let cid = path.into_inner();

    if let Some(block) = ipfs::ipfs_cat(&cid) {
        let ct = match &block[..4.min(block.len())] {
            [0x89, 0x50, 0x4E, 0x47] => "image/png",
            [0xFF, 0xD8, ..] => "image/jpeg",
            [0x3C, ..] => "text/html; charset=utf-8",
            [0x7B, ..] => "application/json",
            _ if block.starts_with(b"<!") || block.starts_with(b"<html") => {
                "text/html; charset=utf-8"
            }
            _ => "application/octet-stream",
        };
        let mut response = HttpResponse::Ok();
        response.content_type(ct);
        // Block bytes are attacker-controlled paste content. Served from this
        // origin, an HTML block would otherwise run with the pastebin's
        // cookies and fetch API; the CSP sandbox gives it an opaque origin.
        response.insert_header(("X-Content-Type-Options", "nosniff"));
        if ct.starts_with("text/html") {
            response.insert_header((
                "Content-Security-Policy",
                "sandbox; default-src 'none'; img-src data: blob:; style-src 'unsafe-inline'",
            ));
        }
        return Ok(response.body(block));
    }

    Ok(HttpResponse::NotFound()
        .content_type("text/plain; charset=utf-8")
        .body(format!("IPFS CID not found: {}", view::html_escape(&cid))))
}

/// GET /gallery - NFT gallery from enriched directory
pub async fn gallery_image(path: web::Path<String>) -> Result<HttpResponse> {
    let qid = path.into_inner();
    let nft_dir = env::var("NFT_DIR")
        .unwrap_or_else(|_| "/mnt/data1/time-2026/03-march/13/nft_enriched".to_string());
    let img_path = format!("{}/{}/source.jpg", nft_dir, qid);
    match fs::read(&img_path) {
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

/// Enrich a Wikidata QID — disabled, no shell-out allowed.
async fn enrich_qid(_qid: &str) -> Result<HttpResponse> {
    log::warn!("enrich_qid called but shell-out is disabled by requirements");
    Ok(HttpResponse::ServiceUnavailable().json(serde_json::json!({
        "error": "enrichment pipeline disabled: no shell-out allowed",
    })))
}

/// GET /plugins - List available plugins
/// The ZOS host this server runs, or an empty one to stand in for it.
///
/// `list_plugins` is also served by tests that build an app without the server's
/// startup, so the host is a default rather than a mandatory piece of state.
type ZosHost = web::Data<Arc<zos::Zos>>;

fn zos_of(host: Option<&ZosHost>) -> Option<&zos::Zos> {
    host.map(|host| host.as_ref().as_ref())
}

/// GET /plugins — every plugin this server has, compiled in and hosted.
///
/// The list is one list on purpose: a plugin discovery found and a plugin
/// compiled into the binary are the same kind of thing to a caller, and which
/// of the two it is belongs in a field, not in a second endpoint.
pub async fn list_plugins(
    registry: web::Data<plugin::PluginRegistry>,
    zos_host: Option<ZosHost>,
) -> Result<HttpResponse> {
    let reg = registry.as_ref();
    let mut plugins: Vec<_> = reg
        .list()
        .iter()
        .map(|(n, v, d)| serde_json::json!({"name": n, "version": v, "description": d, "host": "native"}))
        .collect();
    if let Some(host) = zos_of(zos_host.as_ref()) {
        for (name, version, description, path, operations) in host.list() {
            plugins.push(serde_json::json!({
                "name": name,
                "version": version,
                "description": description,
                "host": "zos",
                "operations": operations,
                "path": path.display().to_string(),
            }));
        }
    }
    plugins.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(HttpResponse::Ok().json(serde_json::json!({"plugins": plugins})))
}

/// GET /zos — the host's own view: what loaded, where from, what was refused.
pub async fn zos_host(host: ZosHost) -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(host.as_ref().as_ref().to_json()))
}

/// POST /zos/{plugin}/{operation} — the plugin's JSON in, its JSON out.
///
/// The answer goes back as the plugin wrote it. A world in which this reshaped
/// portd's registry into the pastebin's spelling of it would be two registries
/// that can disagree again.
pub async fn zos_invoke(
    path: web::Path<(String, String)>,
    body: web::Bytes,
    host: ZosHost,
) -> Result<HttpResponse> {
    let (plugin_name, operation) = path.into_inner();
    let args = String::from_utf8_lossy(&body).into_owned();
    match host.as_ref().as_ref().invoke(&plugin_name, &operation, &args) {
        Ok(answer) => {
            // A plugin that answers text rather than JSON is still an answer;
            // wrapping it would be inventing a shape the caller did not ask for.
            let value = serde_json::from_str(&answer)
                .unwrap_or(serde_json::Value::String(answer));
            Ok(HttpResponse::Ok().json(value))
        }
        Err(error) => Ok(HttpResponse::BadRequest()
            .json(serde_json::json!({"ok": false, "error": error}))),
    }
}

/// POST /plugin/{name}/{id} - Run plugin on a paste
pub async fn run_plugin(
    path: web::Path<(String, String)>,
    req: actix_web::HttpRequest,
    registry: web::Data<plugin::PluginRegistry>,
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
    let meta = plugin::PasteMeta::from_paste(&paste_id, &url, &content);
    let input = plugin::PluginInput {
        id: paste_id.clone(),
        content: content.into_bytes(),
        mime: "text/plain".into(),
        url,
        extra,
        meta,
    };

    match registry.execute(&plugin_name, &input) {
        Ok(result) => Ok(HttpResponse::Ok().json(result)),
        Err(e) => Ok(HttpResponse::InternalServerError().json(serde_json::json!({"error": e}))),
    }
}

// ═════════════════════════════════════════════════════════════════════
// Tiles — the .so plugins, served as pages
// ═════════════════════════════════════════════════════════════════════

/// Every registered tile as `(name, description)`, sorted by name.
fn registered_tiles(
    registry: &plugin::PluginRegistry,
) -> Vec<(String, String, Vec<crate::tiles::TileTarget>)> {
    let mut tiles: Vec<(String, String, Vec<crate::tiles::TileTarget>)> = registry
        .list()
        .into_iter()
        .filter(|(name, _, _)| registry.get(name).map(|p| p.is_tile()).unwrap_or(false))
        .map(|(name, _, desc)| {
            let targets = registry
                .get(name)
                .map(|p| p.targets())
                .unwrap_or_default();
            (name.to_string(), desc.to_string(), targets)
        })
        .collect();
    tiles.sort();
    tiles
}

/// The artifacts a tile exists as, each linking to that artifact on its own.
/// A plugin built into the server is not a file: it has one target and no link.
fn targets_cell(
    base_path: &str,
    name: &str,
    targets: &[crate::tiles::TileTarget],
) -> String {
    if targets.is_empty() {
        return "<span class=\"builtin\">built in</span>".to_string();
    }
    targets
        .iter()
        .map(|t| {
            format!(
                "<a href=\"{base}/tile/plugin/{name}?target={t}\">{t}</a>",
                base = html_escape(base_path),
                name = html_escape(name),
                t = t.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What a tile rendered: its HTML, plus every other key it returned as a
/// Escape a value for a single-quoted JS string inside a double-quoted
/// HTML attribute (the tile-action buttons' inline handlers).
fn js_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('"', "&quot;")
        .replace('\n', "\\n")
        .replace('\r', "")
}

/// The per-tile actions every tile card carries: **Copy log** puts the
/// card's rendered output (body + meta panel) on the clipboard, and
/// **Report bug** quotes the element as a paste — description prompt, the
/// tile's text, host paste id, URL, timestamp and UA — reply-linked to
/// the host paste, so the report lands in the same chain as the post it
/// describes. Pure inline JS: works on paste pages, circuit cards and
/// standalone tile pages with no shared script block to load.
fn tile_actions(base_path: &str, tile: &str, paste_id: &str) -> String {
    const TPL: &str = r#"<span class="tile-actions"><button type="button" class="tile-action" onclick="var c=this.closest('.tile-card');if(!c)return;var t=c.cloneNode(true);var a=t.querySelector('.tile-actions');if(a)a.remove();var tx=t.innerText||t.textContent;if(navigator.clipboard&&navigator.clipboard.writeText){navigator.clipboard.writeText(tx).then(()=>{this.textContent='Copied \u2713'},()=>prompt('Copy tile log:',tx));}else{prompt('Copy tile log:',tx);}">📋 Copy log</button><button type="button" class="tile-action" onclick="var d=prompt('Describe the bug (empty = quote the tile as-is):','');if(d===null)return;var c=this.closest('.tile-card');var t=c?c.cloneNode(true):document.body;var a=t.querySelector('.tile-actions');if(a)a.remove();var tx=t.innerText||t.textContent;var body='# Bug report: tile __TILE__\n\n## What happened\n'+(d||'(no description: quote-as-paste)')+'\n\n## Quoted tile\n> tile: __TILE__\n> paste: __PASTE__\n> url: '+location.href+'\n> when: '+new Date().toISOString()+'\n> user-agent: '+navigator.userAgent+'\n\n```\n'+tx+'\n```\n';var btn=this;btn.textContent='Posting\u2026';fetch('__BASE__/paste',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({title:'Bug report: tile __TILE__ on __PASTE__',description:d||'quote-as-paste bug report',content:body,reply_to:'__PASTE__'||undefined})}).then(r=>r.json()).then(j=>{btn.textContent='Reported \u2713';if(j.url)window.open('__BASE__'+j.url,'_blank');}).catch(e=>{btn.textContent='Report failed';prompt('Report failed: '+e.message,'');});">🐞 Report bug</button></span>"#;
    TPL.replace("__BASE__", &js_escape(base_path))
        .replace("__TILE__", &js_escape(tile))
        .replace("__PASTE__", &js_escape(paste_id))
}

/// `<details>` block (empty when it returned nothing but html).
struct TileRender {
    body: String,
    details: String,
}

/// Run one tile and split its result map into a body and its metadata.
fn render_tile(
    registry: &plugin::PluginRegistry,
    name: &str,
    input: &plugin::PluginInput,
) -> std::result::Result<TileRender, String> {
    let map = registry.execute(name, input)?;
    // Tiles answer in one of two spellings: `html` (portd) or `tile_html`
    // (task, git, nora, …) — both are the tile's body; the rest is meta.
    let mut meta: Vec<String> = map
        .iter()
        .filter(|(k, _)| k.as_str() != "html" && k.as_str() != "tile_html")
        .map(|(k, v)| format!("{}: {}", k, v))
        .collect();
    meta.sort();
    match map.get("html").or_else(|| map.get("tile_html")) {
        Some(html) => Ok(TileRender {
            body: html.clone(),
            details: if meta.is_empty() {
                String::new()
            } else {
                format!(
                    "<details><summary>meta</summary><pre>{}</pre></details>",
                    html_escape(&meta.join("\n"))
                )
            },
        }),
        None => Ok(TileRender {
            body: format!("<pre>{}</pre>", html_escape(&meta.join("\n"))),
            details: String::new(),
        }),
    }
}

/// Tile names from a `?tiles=` shorthand or the older `Tiles:` header: split
/// on commas and whitespace, first mention wins, order kept.
fn tile_names(spec: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in spec.split(|c: char| c == ',' || c.is_whitespace()) {
        if !part.is_empty() && !names.iter().any(|n| n == part) {
            names.push(part.to_string());
        }
    }
    names
}

/// The namespace escaped RDFa writes its own terms in.
const ERDFA_NS: &str = "https://escaped-rdfa.github.io/namespace/docs/1.0.html#";
/// The namespace `owl:imports` lives in — a tile is an ontology you import.
const OWL_NS: &str = "http://www.w3.org/2002/07/owl#";
/// The route this process serves a tile page on: the URL a composition names.
const TILE_ROUTE: &str = "/tile/plugin/";

/// One entry of a paste's composition: a tile is named by its URL, the way
/// RDF names any other resource.
#[derive(Debug, Clone, PartialEq)]
struct TileRef {
    /// The URL the paste wrote, exactly as written.
    url: String,
    /// The local tile that URL names, when this process serves it. `None`
    /// means the card stays a link rather than a render.
    name: Option<String>,
    /// The paste that URL names, when it names one: a paste is a tile, so
    /// importing one nests its composition inside this card.
    paste: Option<String>,
    /// Which artifact the paste asked for — `target=wasm` on the reference, or
    /// `data-target="wasm"` on the element. `None` is "whatever this process
    /// runs" (native), so a composition written before targets existed means
    /// what it meant then.
    target: Option<String>,
}

impl TileRef {
    fn new(url: String, name: Option<String>, target: Option<String>) -> Self {
        Self {
            url,
            name,
            paste: None,
            target,
        }
    }

    fn paste(url: String, id: String) -> Self {
        Self {
            url,
            name: None,
            paste: Some(id),
            target: None,
        }
    }
}

/// The paste a reference names, when it names one. A paste is a tile, so
/// `<link rel="owl:imports" href="/paste/<id>" />` imports another paste's
/// composition rather than a `.so`; this process reads it from its own spool and
/// fetches nothing. The route is matched with its `BASE_PATH` prefix, the way a
/// tile URL is, so a paste deployed under `/pastebin` writes the same graph.
fn paste_ref_from_url(url: &str) -> Option<String> {
    let path = url
        .trim()
        .split(|c| c == '?' || c == '#')
        .next()
        .unwrap_or(url);
    let raw = path.split("/paste/").nth(1)?.trim_end_matches('/');
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    let decoded = urlencoding::decode(raw)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| raw.to_string());
    let id = decoded.trim();
    if id.is_empty() || id.contains('/') {
        return None;
    }
    Some(id.to_string())
}

/// The `target=` a tile reference carries, as written. Validating it is the
/// tile's job, because only the tile knows which artifacts it has.
fn target_from_url(url: &str) -> Option<String> {
    // Accepts a whole reference and a bare query string, because a route's
    // `query_string()` is the latter.
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or(url);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("target"))
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty())
}

/// `org_tile@wasm` in a `Tiles:` header or `?tiles=` — the shorthand naming a
/// tile *and* its target, since there is no URL to hang a query on.
fn split_target(name: &str) -> (String, Option<String>) {
    match name.split_once('@') {
        Some((tile, target)) if !target.is_empty() => {
            (tile.to_string(), Some(target.to_string()))
        }
        _ => (name.to_string(), None),
    }
}

/// Does this `rel` token name the composition predicate? `owl:imports` is the
/// RDF one; `erdfa:composedOf` is the toolkit's spelling of the same
/// statement, and a full IRI of either is the same triple.
fn is_composition_rel(token: &str) -> bool {
    let t = token.trim();
    !t.is_empty()
        && (t.ends_with(":imports")
            || t.ends_with("#imports")
            || t.ends_with(":composedOf")
            || t.ends_with("#composedOf")
            || t == "composedOf")
}

/// The attributes of one tag, names lowercased, values unquoted. `inner` is
/// the tag's text with its `<` and `>` already gone.
fn tag_attrs(inner: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = inner.chars().collect();
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '/' {
        i += 1;
    }
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/') {
            i += 1;
        }
        if i >= chars.len() || chars[i] == '>' {
            break;
        }
        let name_start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' && chars[i] != '>' {
            i += 1;
        }
        let name: String = chars[name_start..i].iter().collect::<String>().to_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < chars.len() && chars[i] == '=' {
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                let quote = chars[i];
                i += 1;
                let value_start = i;
                while i < chars.len() && chars[i] != quote {
                    i += 1;
                }
                value = chars[value_start..i].iter().collect();
                i += 1;
            } else {
                let value_start = i;
                while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '>' {
                    i += 1;
                }
                value = chars[value_start..i].iter().collect();
            }
        }
        if !name.is_empty() {
            attrs.push((name, value));
        }
    }
    attrs
}

/// The tile a composition URL names, when it names one this process serves:
/// `/tile/plugin/<name>` under any base path, `tile:<name>`, or the bare name
/// the first cut of this feature accepted. Any other URL — another host, a
/// path this process does not serve — resolves to nothing.
fn tile_name_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let path = url.split(|c| c == '?' || c == '#').next().unwrap_or(url);
    let raw = if let Some(rest) = path.split(TILE_ROUTE).nth(1) {
        rest.split('/').next().unwrap_or("")
    } else {
        let bare = path.strip_prefix("tile:").unwrap_or(path);
        if bare.contains('/') || bare.contains(':') {
            return None;
        }
        bare
    };
    let decoded = urlencoding::decode(raw)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| raw.to_string());
    let name = decoded.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(name.to_string())
}

/// A paste stores its graph escaped (`&lt;link …&gt;`), so the text is
/// unescaped before matching. `&amp;` goes last, or `&amp;lt;` would become a tag
/// the paste never wrote.
fn unescape_rdfa(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// One tag as the paste wrote it, and where it sits in the paste's own text.
/// Escaped (`&lt;div&gt;`) and live (`<div>`) tags are the same tag: only the
/// depth at which the text holds it differs.
struct RawTag {
    /// Byte range of the whole tag in the paste.
    start: usize,
    end: usize,
    /// Lowercased element name.
    name: String,
    closing: bool,
    self_closing: bool,
    attrs: Vec<(String, String)>,
}

/// Every tag in the text, escaped or live, in document order, with the byte
/// range each one occupies. The text is scanned for tags *as written*: a graph
/// escaped twice (`&amp;lt;link … &amp;gt;`) is a value inside a value, so it never
/// matches and stays a value.
fn raw_tags(text: &str) -> Vec<RawTag> {
    let mut tags: Vec<RawTag> = Vec::new();
    let mut at = 0usize;
    while at < text.len() {
        let next = match (text[at..].find("&lt;"), text[at..].find('<')) {
            (Some(e), Some(l)) if e <= l => Some((at + e, true)),
            (_, Some(l)) => Some((at + l, false)),
            (Some(e), None) => Some((at + e, true)),
            (None, None) => None,
        };
        let Some((start, escaped)) = next else { break };
        let (open_len, close) = if escaped { (4usize, "&gt;") } else { (1usize, ">") };
        let inner_start = start + open_len;
        let Some(len) = text[inner_start..].find(close) else {
            break;
        };
        let inner = &text[inner_start..inner_start + len];
        let end = inner_start + len + close.len();

        let body = if escaped {
            unescape_rdfa(inner)
        } else {
            inner.to_string()
        };
        let trimmed = body.trim_start();
        // `a < b` is prose about an angle bracket, not a tag
        let looks_like_tag = trimmed
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '/' || c == '!')
            .unwrap_or(false);
        if !looks_like_tag {
            at = if escaped { end } else { start + 1 };
            continue;
        }
        let closing = trimmed.starts_with('/');
        let name: String = trimmed
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == ':' || *c == '-' || *c == '_')
            .collect::<String>()
            .to_lowercase();
        if !name.is_empty() {
            tags.push(RawTag {
                start,
                end,
                name,
                closing,
                self_closing: !closing && trimmed.trim_end().ends_with('/'),
                attrs: tag_attrs(&body),
            });
        }
        at = end;
    }
    tags
}

/// Does this element declare the namespaces a composition is written in?
fn declares_namespaces(tag: &RawTag) -> bool {
    tag.attrs.iter().any(|(k, v)| {
        if k == "prefix" {
            v.split_whitespace()
                .any(|p| p.trim_end_matches(':') == "owl" || p.trim_end_matches(':') == "erdfa")
        } else {
            k.strip_prefix("xmlns:")
                .map(|ns| ns == "owl" || ns == "erdfa")
                .unwrap_or(false)
        }
    })
}

/// Elements whose content is a value rather than markup: a graph written
/// inside one is text the paste is showing, so it is escaped there and is not
/// this paste's graph.
fn is_literal_text(name: &str) -> bool {
    matches!(name, "pre" | "code" | "textarea" | "script" | "style")
}

/// Where a paste's graph sits: the element that declares the composition's
/// namespaces together with everything nested inside it, matched by element
/// name so a nested element does not end the graph early.
struct GraphSpan {
    start: usize,
    end: usize,
}

/// The spans a paste's graph occupies. A graph is the element that declares the
/// namespaces it is written in, not whatever encloses that element, so the span
/// is found by matching that element's own closing tag rather than by cutting
/// the paste at its first tag: prose after the graph survives, and a graph in
/// the middle of a paste is removed from the middle.
fn graph_spans(tags: &[RawTag]) -> Vec<GraphSpan> {
    let mut spans: Vec<GraphSpan> = Vec::new();
    let mut literal = 0usize;
    let mut i = 0usize;
    while i < tags.len() {
        let tag = &tags[i];
        if is_literal_text(&tag.name) && !tag.self_closing {
            if tag.closing {
                literal = literal.saturating_sub(1);
            } else {
                literal += 1;
            }
            i += 1;
            continue;
        }
        // markup quoted inside `<pre>`/`<code>` is an escaped value
        if literal > 0 || tag.closing || !declares_namespaces(tag) {
            i += 1;
            continue;
        }
        if tag.self_closing {
            spans.push(GraphSpan {
                start: tag.start,
                end: tag.end,
            });
            i += 1;
            continue;
        }
        let mut depth = 1usize;
        let mut j = i + 1;
        while j < tags.len() {
            let t = &tags[j];
            if t.name == tag.name && !t.self_closing {
                if t.closing {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                } else {
                    depth += 1;
                }
            }
            j += 1;
        }
        let end = if j < tags.len() {
            tags[j].end
        } else {
            tags.last().map(|t| t.end).unwrap_or(tag.end)
        };
        spans.push(GraphSpan {
            start: tag.start,
            end,
        });
        i = j + 1;
    }
    spans
}

/// The composition a paste declares in its own escaped RDFa: every
/// `<link rel="owl:imports" …>` in the paste's graph, in document order — the
/// order `inlist` gives the `rdf:List` it builds. Escaped (`&lt;link`) and live
/// tags are the same graph, and a paste that declares no graph but writes bare
/// links still composes. A graph quoted inside `<pre>`/`<code>` is an escaped
/// value, not an import. RDF itself has no order, so document order is the
/// composition order; a URL written twice adds nothing a set did not have.
fn rdfa_composition(content: &str) -> Vec<TileRef> {
    let tags = raw_tags(content);
    let spans = graph_spans(&tags);
    let ranges: Vec<(usize, usize)> = if spans.is_empty() {
        vec![(0, tags.len())]
    } else {
        spans
            .iter()
            .map(|s| {
                let from = tags
                    .iter()
                    .position(|t| t.start >= s.start)
                    .unwrap_or(tags.len());
                let to = tags
                    .iter()
                    .position(|t| t.start >= s.end)
                    .unwrap_or(tags.len());
                (from, to)
            })
            .collect()
    };

    let mut refs: Vec<TileRef> = Vec::new();
    for (from, to) in ranges {
        let mut literal = 0usize;
        for tag in tags[from..to].iter() {
            if is_literal_text(&tag.name) && !tag.self_closing {
                if tag.closing {
                    literal = literal.saturating_sub(1);
                } else {
                    literal += 1;
                }
                continue;
            }
            if literal > 0 || tag.closing || (tag.name != "link" && tag.name != "a") {
                continue;
            }
            let imports = tag
                .attrs
                .iter()
                .any(|(k, v)| k == "rel" && v.split_whitespace().any(is_composition_rel));
            if !imports {
                continue;
            }
            let href = tag
                .attrs
                .iter()
                .find(|(k, _)| k == "href" || k == "resource")
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            let data_target = tag
                .attrs
                .iter()
                .find(|(k, _)| k == "data-target")
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty());
            if !href.is_empty() && !refs.iter().any(|r| r.url == href) {
                if let Some(id) = paste_ref_from_url(&href) {
                    refs.push(TileRef::paste(href, id));
                    continue;
                }
                let name = tile_name_from_url(&href);
                let target = data_target.or_else(|| target_from_url(&href));
                refs.push(TileRef::new(href, name, target));
            }
        }
    }
    refs
}

/// The `?tiles=` shorthand and the older `Tiles:` header name tiles directly,
/// with no graph around them; each still renders as the URL that would have
/// named it.
fn tile_refs_from_names(names: &[String]) -> Vec<TileRef> {
    names
        .iter()
        .map(|written| {
            let (name, target) = split_target(written);
            let url = match &target {
                Some(t) => format!("{}{}?target={}", TILE_ROUTE, name, t),
                None => format!("{}{}", TILE_ROUTE, name),
            };
            TileRef::new(url, Some(name), target)
        })
        .collect()
}

/// What a composition's tiles are fed: the paste without the RDFa graph that
/// declared them, since that graph is the statement about the composition
/// rather than content to render. The graph is cut out by its own span, so a
/// graph in the middle of a paste leaves the prose around it intact, and an
/// element enclosing the graph (a footer, a wrapper) stays where the paste put
/// it. Escaped values stay escaped: a graph quoted inside `<pre>` is not this
/// paste's graph, so it is left in the body as the text it is.
/// The body of a paste: what follows its header block. A header runs until the
/// first blank line after it, so a paste with no blank line is all body — the
/// same rule `get_paste` uses to show a paste. Tiles are fed this, never the
/// `Title:`/`Keywords:` lines that address the paste rather than its content.
fn paste_body(content: &str) -> &str {
    for (i, line) in content.lines().enumerate() {
        if i > 0 && line.is_empty() {
            let start: usize = content.lines().take(i + 1).map(|l| l.len() + 1).sum();
            return &content[start.min(content.len())..];
        }
    }
    content
}

fn body_without_graph(body: &str) -> String {
    let spans = graph_spans(&raw_tags(body));
    if spans.is_empty() {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len());
    let mut at = 0usize;
    for span in spans {
        if span.start >= at {
            out.push_str(&body[at..span.start]);
        }
        at = at.max(span.end);
    }
    if at < body.len() {
        out.push_str(&body[at..]);
    }
    out.trim().to_string()
}

/// Render a paste's tile composition: one card per tile, each fed the paste's
/// body. A URL that does not resolve to a tile this process serves gets a note
/// in its card instead of failing the page — a composition is partly
/// renderable. Each card is itself the triple it renders, so the page says the
/// same thing the paste said.
fn tile_composition(
    registry: &plugin::PluginRegistry,
    base_path: &str,
    base_url: &str,
    paste_id: &str,
    content: &[u8],
    meta: &plugin::PasteMeta,
    url: &str,
    refs: &[TileRef],
) -> String {
    tile_composition_inner(
        registry, base_path, base_url, paste_id, content, meta, url, refs, 0, &[],
    )
}

/// How deeply one composition may import another. A paste is a tile, so a paste
/// can import a paste; the limit keeps a page a page.
const NEST_LIMIT: usize = 3;

/// The same rendering, with the nesting it stands in: `depth` is how many
/// compositions deep this paste is, and `stack` is the pastes being imported
/// above it, so a paste that names a paste that names it back is refused where
/// the cycle appears rather than followed.
fn tile_composition_inner(
    registry: &plugin::PluginRegistry,
    base_path: &str,
    base_url: &str,
    paste_id: &str,
    content: &[u8],
    meta: &plugin::PasteMeta,
    url: &str,
    refs: &[TileRef],
    depth: usize,
    stack: &[String],
) -> String {
    if refs.is_empty() {
        return String::new();
    }

    let cards: String = refs
        .iter()
        .map(|r| {
            // The target is part of the reference, so two cards of the same
            // tile may be rendered through two artifacts of it.
            let mut input = plugin::PluginInput {
                id: paste_id.to_string(),
                content: content.to_vec(),
                mime: "text/plain".into(),
                url: url.to_string(),
                extra: HashMap::new(),
                meta: meta.clone(),
            };
            if let Some(target) = &r.target {
                input
                    .extra
                    .insert(crate::tiles::TARGET_KEY.to_string(), target.clone());
            }
            let body = match (&r.paste, &r.name) {
                (Some(pid), _) => nested_paste(
                    registry,
                    base_path,
                    base_url,
                    pid,
                    depth + 1,
                    stack,
                ),
                (None, Some(name)) if registry.get(name).map(|p| p.is_tile()).unwrap_or(false) => {
                    match render_tile(registry, name, &input) {
                        Ok(render) => format!("{}{}", render.body, render.details),
                        Err(e) => format!(
                            "<p class=\"tile-err\">tile error: {}</p>",
                            html_escape(&e)
                        ),
                    }
                }
                (None, Some(name)) => format!(
                    "<p class=\"tile-err\">no tile named <code>{}</code> is loaded — see <a href=\"{}/tiles\">all tiles</a></p>",
                    html_escape(name),
                    html_escape(base_path)
                ),
                (None, None) => format!(
                    "<p class=\"tile-err\">this process serves no tile at <code>{}</code> — the URL is kept as written rather than fetched</p>",
                    html_escape(&r.url)
                ),
            };
            let head = match (&r.paste, &r.name) {
                (Some(pid), _) => format!(
                    "<a href=\"{base}/paste/{id}\">{id}</a> <span class=\"tile-note\">paste imported into this composition</span>",
                    base = html_escape(base_path),
                    id = html_escape(&encode(pid))
                ),
                (None, Some(name)) => format!(
                    "<a href=\"{base}/tile/plugin/{name}/{id}{query}\">{name}{target}</a>",
                    base = html_escape(base_path),
                    name = html_escape(name),
                    id = html_escape(&encode(paste_id)),
                    query = match &r.target {
                        Some(t) => format!("?target={}", html_escape(t)),
                        None => String::new(),
                    },
                    target = match &r.target {
                        Some(t) => format!(" <span class=\"tile-target\">@</span>{}", html_escape(t)),
                        None => String::new(),
                    }
                ),
                (None, None) => format!("<code>{}</code>", html_escape(&r.url)),
            };
            let tile_label = match (&r.paste, &r.name) {
                (Some(pid), _) => format!("paste:{pid}"),
                (None, Some(name)) => name.clone(),
                (None, None) => r.url.clone(),
            };
            let actions = tile_actions(base_path, &tile_label, paste_id);
            format!(
                "<div class=\"tile-card{}\" rel=\"owl:imports\" resource=\"{res}\"><div class=\"tile-head\">{head}{actions}</div>{body}</div>",
                if r.paste.is_some() { " tile-nested" } else { "" },
                res = html_escape(&r.url),
                head = head,
                actions = actions,
                body = body
            )
        })
        .collect();

    format!(
        "<div class=\"tiles-section\" prefix=\"owl: {owl} erdfa: {erdfa}\"><h3>🧱 Tiles <span class=\"tile-note\">{n} imported into this paste's composition</span></h3>{cards}</div>",
        owl = OWL_NS,
        erdfa = ERDFA_NS,
        n = refs.len(),
        cards = cards
    )
}

/// Render the composition of a paste that another paste imported — what nesting
/// means here. Its own body is what its tiles are fed, never the body of the
/// paste that imported it, so a nested composition renders as the page it would
/// be on its own; only the card around it is the importer's. A circuit nested
/// this way renders as its DAG, artifacts and addresses included, because that
/// is what the paste is.
fn nested_paste(
    registry: &plugin::PluginRegistry,
    base_path: &str,
    base_url: &str,
    id: &str,
    depth: usize,
    stack: &[String],
) -> String {
    let alone = format!(
        "<a href=\"{base}/paste/{id}\">open it on its own</a>",
        base = html_escape(base_path),
        id = html_escape(&encode(id))
    );
    if depth > NEST_LIMIT {
        return format!(
            "<p class=\"tile-note\">{} compositions deep, which is the limit — {}</p>",
            NEST_LIMIT, alone
        );
    }
    if stack.iter().any(|s| s == id) {
        return format!(
            "<p class=\"tile-err\">cycle: paste <code>{}</code> is already being imported above this card</p>",
            html_escape(id)
        );
    }
    let Some(content) = storage::load_content(id) else {
        return format!(
            "<p class=\"tile-err\">no paste <code>{}</code> in the spool — {}</p>",
            html_escape(id),
            alone
        );
    };

    let url = format!("{}/paste/{}", base_url, encode(id));
    let meta = plugin::PasteMeta::from_paste(id, &url, &content);
    let composed = body_without_graph(paste_body(&content));
    let mut stack: Vec<String> = stack.to_vec();
    stack.push(id.to_string());

    match crate::circuit::Circuit::from_paste(&composed) {
        Some(Ok(circuit)) => {
            tile_circuit(registry, base_path, id, &composed, &meta, &url, &circuit)
        }
        Some(Err(e)) => circuit_error(base_path, id, &e),
        None => {
            let mut refs = rdfa_composition(&content);
            if refs.is_empty() {
                refs = tile_refs_from_names(&tiles_header(&content));
            }
            if refs.is_empty() {
                format!(
                    "<p class=\"tile-note\">paste <code>{}</code> composes no tiles of its own — {}</p>",
                    html_escape(id),
                    alone
                )
            } else {
                tile_composition_inner(
                    registry,
                    base_path,
                    base_url,
                    id,
                    composed.as_bytes(),
                    &meta,
                    &url,
                    &refs,
                    depth,
                    &stack,
                )
            }
        }
    }
}

/// The `Tiles:` header, for a paste written before its graph existed. A nested
/// paste is read the same way a page reads it, or the same paste would compose
/// differently depending on who imported it.
fn tiles_header(content: &str) -> Vec<String> {
    content
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .find_map(|line| {
            line.split_once(':').and_then(|(key, value)| {
                if key.trim().eq_ignore_ascii_case("Tiles") {
                    Some(tile_names(value))
                } else {
                    None
                }
            })
        })
        .unwrap_or_default()
}

/// Render a circuit: one card per node, in the order the edges allow rather
/// than the order the document wrote them. Each node is fed what it says it is
/// fed — its own `input`, its `input_from` node's result, the circuit's
/// `input`, or the paste body — and rendered through the artifact it names.
///
/// The edges are drawn as text above the cards as well as named in each card's
/// head: a DAG read card by card loses the shape the document spent the trouble
/// to write, and the shape is the part worth looking at.
fn tile_circuit(
    registry: &plugin::PluginRegistry,
    base_path: &str,
    paste_id: &str,
    body: &str,
    meta: &plugin::PasteMeta,
    url: &str,
    circuit: &crate::circuit::Circuit,
) -> String {
    let mut results: HashMap<String, String> = HashMap::new();
    let mut cards = String::new();
    let resolver = circuit
        .resolver
        .as_deref()
        .unwrap_or(crate::plugins::resolve::NAME);

    for node in circuit.order() {
        let content = if let Some(input) = &node.input {
            input.clone()
        } else if let Some(from) = &node.input_from {
            // A data edge carries the upstream tile's JSON fields, `html`
            // excluded: what a tile computed, not what it drew.
            results.get(from).cloned().unwrap_or_default()
        } else {
            circuit.input.clone().unwrap_or_else(|| body.to_string())
        };

        let mut input = plugin::PluginInput {
            id: paste_id.to_string(),
            content: content.into_bytes(),
            mime: "text/plain".into(),
            url: url.to_string(),
            extra: HashMap::new(),
            meta: meta.clone(),
        };
        if let Some(target) = &node.target {
            input
                .extra
                .insert(crate::tiles::TARGET_KEY.to_string(), target.clone());
        }

        let mut fields: serde_json::Map<String, serde_json::Value> =
            serde_json::Map::new();
        // What the tile's render function produced, kept apart from the meta
        // panel this page adds: the artifact is the tile's output, not our
        // presentation of it.
        let mut artifact: Option<String> = None;
        let card_body = match registry.execute(&node.tile, &input) {
            Ok(map) => {
                for (k, v) in &map {
                    if k != "html" {
                        fields.insert(
                            k.clone(),
                            serde_json::Value::String(v.clone()),
                        );
                    }
                }
                let mut body = match map.get("html") {
                    Some(html) => html.clone(),
                    None => format!(
                        "<p class=\"tile-err\">tile <code>{}</code> returned no html</p>",
                        html_escape(&node.tile)
                    ),
                };
                artifact = map.get("html").cloned();
                if !fields.is_empty() {
                    let mut pairs: Vec<String> = fields
                        .iter()
                        .map(|(k, v)| {
                            format!("{}: {}", k, v.as_str().unwrap_or_default())
                        })
                        .collect();
                    pairs.sort();
                    body.push_str(&format!(
                        "<details><summary>meta</summary><pre>{}</pre></details>",
                        html_escape(&pairs.join("\n"))
                    ));
                }
                body
            }
            Err(e) => format!(
                "<p class=\"tile-err\">tile error: {}</p>",
                html_escape(&e)
            ),
        };
        results.insert(
            node.id.clone(),
            serde_json::to_string(&fields).unwrap_or_else(|_| "{}".to_string()),
        );

        let query = node
            .target
            .as_ref()
            .map(|t| format!("?target={}", html_escape(t)))
            .unwrap_or_default();
        let chip = node
            .target
            .as_ref()
            .map(|t| format!(" <span class=\"tile-target\">@</span>{}", html_escape(t)))
            .unwrap_or_default();
        let parents = circuit.parents(&node.id);
        let from = if parents.is_empty() {
            String::new()
        } else {
            format!(
                " <span class=\"tile-note\">← {}</span>",
                html_escape(&parents.join(", "))
            )
        };
        let output = if circuit.output.as_deref() == Some(node.id.as_str()) {
            " <span class=\"tile-target\">output</span>"
        } else {
            ""
        };
        // An element is a composition of functions: render produced the bytes,
        // resolve addresses them. Both are calls into the plugin registry, so
        // either can be another plugin without this loop changing.
        let address = match &artifact {
            Some(html) => match address_artifact(registry, resolver, &node.tile, html) {
                Ok(cid) => format!(
                    " <span class=\"artifact-cid\" title=\"this node's artifact, addressed by plugin `{}`\">{}</span>",
                    html_escape(resolver),
                    html_escape(&cid)
                ),
                Err(e) => format!(
                    " <span class=\"tile-note\">unaddressed: {}</span>",
                    html_escape(&e)
                ),
            },
            None => String::new(),
        };
        let res = format!(
            "{}{}{}",
            TILE_ROUTE,
            html_escape(&node.tile),
            query
        );
        let head = format!(
            "<span class=\"node-id\">{id}</span> <a href=\"{base}/tile/plugin/{tile}/{paste}{query}\">{tile}{chip}</a>{from}{output}{address}",
            id = html_escape(&node.id),
            base = html_escape(base_path),
            tile = html_escape(&node.tile),
            paste = html_escape(&encode(paste_id)),
            query = query,
            chip = chip,
            from = from,
            output = output,
            address = address
        );
        let actions = tile_actions(base_path, &node.tile, paste_id);
        cards.push_str(&format!(
            "<div class=\"tile-card\" rel=\"owl:imports\" resource=\"{res}\"><div class=\"tile-head\">{head}{actions}</div>{body}</div>",
            res = html_escape(&res),
            head = head,
            actions = actions,
            body = card_body
        ));
    }

    let drawing = if circuit.edges.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = circuit
            .edges
            .iter()
            .map(|e| format!("{} → {}", e.from, e.to))
            .collect();
        format!(
            "<pre class=\"circuit-edges\">{}</pre>",
            html_escape(&lines.join("\n"))
        )
    };

    format!(
        "<div class=\"tiles-section circuit\"><h3>🔌 Circuit <span class=\"tile-note\">{nodes} nodes · {edges} edges · <code>{cid}</code> · artifacts addressed by <code>{resolver}</code> · drawn in topological order</span></h3>{drawing}{cards}</div>",
        nodes = circuit.nodes.len(),
        edges = circuit.edges.len(),
        cid = html_escape(&circuit.cid()),
        resolver = html_escape(resolver),
        drawing = drawing,
        cards = cards
    )
}

/// Address one node's artifact through the resolver plugin the circuit named.
///
/// A resolver is a plugin, so this is an ordinary registry call — the same one
/// `/plugin/{name}/{id}` makes. That is the whole point: replacing the resolver
/// is registering another plugin under that name, not teaching the renderer a
/// second way to resolve. A resolver that is missing or returns no address is
/// reported on the card, never filled in silently.
fn address_artifact(
    registry: &plugin::PluginRegistry,
    resolver: &str,
    tile: &str,
    html: &str,
) -> Result<String, String> {
    let mut extra: HashMap<String, String> = HashMap::new();
    extra.insert("mediaType".to_string(), "text/html".to_string());
    extra.insert("tile".to_string(), tile.to_string());
    let input = plugin::PluginInput {
        id: String::new(),
        content: html.as_bytes().to_vec(),
        mime: "text/html".into(),
        url: String::new(),
        extra,
        meta: plugin::PasteMeta::default(),
    };
    let out = registry.execute(resolver, &input)?;
    out.get("cid")
        .cloned()
        .ok_or_else(|| format!("resolver `{resolver}` returned no cid"))
}

/// A paste that says it is a circuit and is not: the page says which rule it
/// broke, because a circuit is a document a person is editing and "invalid" is
/// not an answer.
fn circuit_error(base_path: &str, paste_id: &str, err: &str) -> String {
    format!(
        "<div class=\"tiles-section circuit\"><h3>🔌 Circuit</h3><p class=\"tile-err\">circuit error: {err}</p><p class=\"tile-note\">paste <a href=\"{base}/paste/{paste}\">{paste}</a> claims to be a <code>{kind}</code>; the schema is in TILE_PLUGINS.md.</p></div>",
        err = html_escape(err),
        base = html_escape(base_path),
        paste = html_escape(paste_id),
        kind = crate::circuit::CIRCUIT_TYPE
    )
}

/// GET /paste/{id}/circuit.cbor — the canonical DAG-CBOR bytes of a paste's
/// circuit. The page shows the CID; this is what the CID is a hash of, so the
/// claim can be checked with `ipfs dag put --input-codec dag-cbor --store-codec
/// dag-cbor`.
pub async fn paste_circuit_cbor(path: web::Path<String>) -> ActixResult<HttpResponse> {
    let id = path.into_inner();
    let content = read_paste_content_by_id(&id)
        .ok_or_else(|| actix_web::error::ErrorNotFound("no such paste"))?;
    let body = paste_body(&content);
    let circuit = crate::circuit::Circuit::from_paste(body)
        .ok_or_else(|| {
            actix_web::error::ErrorBadRequest("this paste is not a tile circuit")
        })?
        .map_err(actix_web::error::ErrorBadRequest)?;
    Ok(HttpResponse::Ok()
        .content_type("application/cbor")
        .insert_header((
            "Content-Disposition",
            format!("inline; filename=\"{}.cbor\"", id.replace('"', "")),
        ))
        .body(circuit.to_dag_cbor()))
}

/// GET /tiles — the tiles this process loaded, each linking to its page.
pub async fn tiles_index(
    registry: web::Data<plugin::PluginRegistry>,
) -> ActixResult<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let tiles = registered_tiles(registry.as_ref());

    let rows = if tiles.is_empty() {
        "<tr><td colspan=\"3\" class=\"empty\">No tiles loaded — point TILES_DIR at a directory of tile artifacts (<code>lib&lt;name&gt;.so</code>, <code>&lt;name&gt;.wasm</code>).</td></tr>".to_string()
    } else {
        tiles
            .iter()
            .map(|(name, desc, targets)| {
                format!(
                    "<tr><td><a href=\"{base}/tile/plugin/{name}\">{name}</a></td><td>{targets}</td><td>{desc}</td></tr>",
                    base = base_path,
                    name = html_escape(name),
                    targets = targets_cell(&base_path, name, targets),
                    desc = html_escape(desc)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Tiles</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }}
  a {{ color: #4cc9f0; }}
  .nav {{ margin-bottom: 16px; }}
  .nav a {{ margin-right: 15px; }}
  table {{ border-collapse: collapse; width: 100%; }}
  td, th {{ text-align: left; padding: 8px 10px; border-bottom: 1px solid #2a3a5e; }}
  th {{ color: #4cc9f0; }}
  .empty {{ color: #6c757d; text-align: center; padding: 30px; }}
  .builtin {{ color: #6c757d; }}
  code {{ background: #0f1524; padding: 2px 5px; border-radius: 3px; }}
</style>
</head>
<body>
<div class="nav"><a href="{base_path}/">🏠 Home</a><a href="{base_path}/browse">📚 Browse</a><a href="{base_path}/door?url={base_path}/tiles">🖥 This page as a door</a></div>
<h1>🧱 Tiles</h1>
<p>{count} tile(s) loaded from <code>TILES_DIR</code>. Each renders a paste against its own meaning of the
paste's content; open one for its empty-input view, or with a paste id to see it fed that paste.</p>
<p>A paste composes tiles in its own escaped RDFa: one
<code>&lt;link rel="owl:imports" inlist="" href="{base_path}/tile/plugin/{first}" /&gt;</code>
per tile, each <code>href</code> the tile's URL — an <code>inlist</code> is an ordered
<code>rdf:List</code>, so the order of the links is the order of import, and the paste's page
renders them in it. <code>?tiles={first}</code> on any paste previews a composition without
editing it.</p>
<p>A tile is compiled to more than one target, and the reference says which one it wants:
<code>href="{base_path}/tile/plugin/{first}?target=wasm"</code>, or <code>data-target="wasm"</code>
on the link, or <code>{first}@wasm</code> in a <code>Tiles:</code> header. Written without a
target, a reference means the artifact this process runs.</p>
<table>
<tr><th>Tile</th><th>Targets</th><th>Description</th></tr>
{rows}
</table>
<p>The same tiles are callable over the API: <code>POST {base_path}/plugin/&lt;tile&gt;/&lt;paste id&gt;</code>.</p>
</body>
</html>"#,
        base_path = base_path,
        count = tiles.len(),
        first = tiles.first().map(|(n, _, _)| n.as_str()).unwrap_or("org_tile"),
        rows = rows
    );

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// Render one tile as a page, with `paste_id` as its input (empty for none).
fn tile_page(
    req: &HttpRequest,
    name: &str,
    paste_id: &str,
    registry: &plugin::PluginRegistry,
) -> HttpResponse {
    // `/tile/plugin/org_tile/<id>?target=wasm` — the same reference the paste
    // would write, for looking at one artifact on its own.
    let target = target_from_url(req.query_string());
    let base_path = env::var("BASE_PATH").unwrap_or_default();

    let not_found = |msg: String| {
        HttpResponse::NotFound()
            .content_type("text/html; charset=utf-8")
            .body(format!(
                "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><title>Tile not found</title></head>\
<body style=\"font-family:monospace;background:#0a0a0a;color:#0f0;padding:20px\">\
<p>{msg}</p><p><a href=\"{base}/tiles\" style=\"color:#0ff\">🧱 All tiles</a></p></body></html>",
                msg = msg,
                base = base_path
            ))
    };

    if !registry.get(name).map(|p| p.is_tile()).unwrap_or(false) {
        return not_found(format!("No tile named <code>{}</code>.", html_escape(name)));
    }

    let base_url = normalized_base_url(req, &base_path);
    let paste_url = if paste_id.is_empty() {
        format!("{}/", base_url)
    } else {
        format!("{}/paste/{}", base_url, encode(paste_id))
    };

    let (content, meta) = if paste_id.is_empty() {
        (Vec::new(), plugin::PasteMeta::default())
    } else {
        match storage::load_content(paste_id) {
            // The same tile is reachable as a card on the paste page and as
            // this URL. Both feed it what the paste is about, not the header
            // that addresses it and not the graph that named it.
            Some(raw) => (
                body_without_graph(paste_body(&raw)).into_bytes(),
                plugin::PasteMeta::from_paste(paste_id, &paste_url, &raw),
            ),
            None => {
                return not_found(format!(
                    "No paste with id <code>{}</code>.",
                    html_escape(paste_id)
                ))
            }
        }
    };

    let mut input = plugin::PluginInput {
        id: paste_id.to_string(),
        content,
        mime: "text/plain".into(),
        url: paste_url,
        extra: HashMap::new(),
        meta,
    };
    if let Some(target) = &target {
        input
            .extra
            .insert(crate::tiles::TARGET_KEY.to_string(), target.clone());
    }
    let target_note = match &target {
        Some(t) => format!("<span class=\"tile-target\">@</span>{}", html_escape(t)),
        None => String::new(),
    };

    let (body, details) = match render_tile(registry, name, &input) {
        Ok(render) => (render.body, render.details),
        Err(e) => (
            format!("<p class=\"err\">tile error: {}</p>", html_escape(&e)),
            String::new(),
        ),
    };

    let paste_link = if paste_id.is_empty() {
        String::new()
    } else {
        format!(
            "<a href=\"{base}/paste/{id}\">📄 {id}</a>",
            base = base_path,
            id = html_escape(&encode(paste_id))
        )
    };
    let value_attr = if paste_id.is_empty() {
        String::new()
    } else {
        format!("value=\"{}\"", html_escape(paste_id))
    };

    let actions = tile_actions(&base_path, name, paste_id);
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>{name} · Tiles</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; margin-top: 0; }}
  a {{ color: #4cc9f0; }}
  .nav {{ margin-bottom: 16px; }}
  .nav a {{ margin-right: 15px; }}
  .open {{ margin-bottom: 20px; }}
  .open input {{ padding: 6px; font-family: monospace; background: #0a0a0a; color: #0f0; border: 1px solid #0f0; width: 320px; }}
  .open button {{ padding: 6px 14px; background: #4cc9f0; color: #000; border: none; border-radius: 4px; cursor: pointer; }}
  main {{ background: #16213e; border-radius: 8px; padding: 16px; }}
  .err {{ color: #f44336; }}
  .tile-target {{ color: #e84b3d; font-weight: 700; }}
  pre {{ white-space: pre-wrap; word-wrap: break-word; }}
  details {{ margin-top: 16px; color: #9aa4b2; }}
  .tile-head {{ font-size: 12px; color: #888; margin-bottom: 8px; }}
  .tile-actions {{ float: right; }}
  .tile-action {{ background: #123; color: #0ff; border: 1px solid #2a3a5e; border-radius: 3px; padding: 1px 7px; margin-left: 6px; cursor: pointer; font-size: 11px; }}
  .tile-action:hover {{ background: #1a2a4a; }}
</style>
</head>
<body>
<div class="nav"><a href="{base_path}/">🏠 Home</a><a href="{base_path}/browse">📚 Browse</a><a href="{base_path}/tiles">🧱 Tiles</a>{paste_link}</div>
<h1>{name}{target_note}</h1>
<form class="open" onsubmit="location = {base_js} + '/tile/plugin/' + {name_js} + '/' + encodeURIComponent(this.pid.value); return false;">
  <input name="pid" placeholder="paste id" {value_attr}>
  <button type="submit">Open paste</button>
</form>
<main><div class="tile-card" id="tile-root"><div class="tile-head">{actions}</div>
{body}
{details}</div>
</main>
</body>
</html>"#,
        base_path = base_path,
        name = html_escape(name),
        target_note = target_note,
        name_js = js_attr(name),
        base_js = js_attr(&base_path),
        paste_link = paste_link,
        value_attr = value_attr,
        body = body,
        details = details,
        actions = actions
    );

    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html)
}

/// GET /tile/plugin/{name} — a tile with no paste behind it.
pub async fn tile_plugin_page(
    req: HttpRequest,
    path: web::Path<String>,
    registry: web::Data<plugin::PluginRegistry>,
) -> ActixResult<HttpResponse> {
    let name = path.into_inner();
    Ok(tile_page(&req, &name, "", registry.as_ref()))
}

/// GET /tile/plugin/{name}/{id} — a tile fed the content of one paste.
pub async fn tile_plugin_page_with_paste(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    registry: web::Data<plugin::PluginRegistry>,
) -> ActixResult<HttpResponse> {
    let (name, paste_id) = path.into_inner();
    Ok(tile_page(&req, &name, &paste_id, registry.as_ref()))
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
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add_bytes(&file_data);
    let slug = tagging::slugify(&title);
    let ext = orig_name.rsplit('.').next().unwrap_or("bin");
    let filename = format!("{}_{}.{}", ts, slug, ext);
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
    // served through the sidecar, so both must be stored before the CID
    // alias is published.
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
    // CID dedup file
    let cid_file = format!("{}/{}.cid", uucp_dir, local_cid);
    publish_cid_alias("upload_archive", &cid_file, &steam_id);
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
        tagging::slugify(&post_title)
    };
    let filename = format!("{}_all_{}.txt", ts, slug_title);
    let id = filename.trim_end_matches(".txt").to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    // Generate hash and CID
    let mut hasher = Sha256::new();
    hasher.update(allm.as_bytes());
    let hash = hasher.finalize();
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add(&allm);

    let paste_content = format!("--- {} ---\nTitle: {}\nDescription: {}\nKeywords: allm, archive, {}\nCID: {}\nWitness: {}\nIPFS: {}\n\n{}\n",
        id, post_title, post_description, result.filename, local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), allm);

    if let Err(e) = store_spool_file(&uucp, paste_content.as_bytes()) {
        error!("[archive_generate] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }
    let cid_file = format!("{}/{}.cid", uucp_dir, local_cid);
    publish_cid_alias("archive_generate", &cid_file, &id);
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
        let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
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
    let slug_title = tagging::slugify(&entry.path);
    let filename = format!("{}_{}.txt", ts, slug_title);
    let id = format!("{}_{}", ts, slug_title);
    let uucp = format!("{}/{}", uucp_dir, filename);

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
    let witness = hex::encode(&hash);
    let ipfs_cid = ipfs::ipfs_add(content);

    let post_description = format!("From archive: {}", result.title);
    let paste_content = format!("--- {} ---\nTitle: {}\nDescription: {}\nKeywords: archive, {}\nCID: {}\nWitness: {}\nIPFS: {}\n\n--- From archive: {} ---\n\n{}\n",
        id, entry.path, post_description, result.title, local_cid, witness, ipfs_cid.as_deref().unwrap_or(""), result.filename, content);

    if let Err(e) = store_spool_file(&uucp, paste_content.as_bytes()) {
        error!("[archive_post_file] failed to write paste {}: {}", uucp, e);
        return Ok(persist_failed());
    }
    let cid_file = format!("{}/{}.cid", uucp_dir, local_cid);
    publish_cid_alias("archive_post_file", &cid_file, &id);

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
        let local_cid = format!("bafk{}", hex::encode(&hash[..16]));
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

    let mut cache = crate::git_mount::get_cache();

    // Filename/path matches
    let file_results: Vec<serde_json::Value> = cache
        .search_names(&query, limit)
        .iter()
        .map(|e| {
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

    // Content matches
    if search_content && results.len() < limit {
        let remaining = limit - results.len();
        let content_results = cache.search_content(&query, remaining);
        for (entry, excerpt) in content_results {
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

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "query": query,
        "total": results.len(),
        "results": results,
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

    #[test]
    fn similarity_score_prefers_shared_keywords_and_content_terms() {
        let source_terms = vec!["rust".to_string(), "nix".to_string(), "flake".to_string()];
        let source_keywords = vec!["rust".to_string(), "nix".to_string()];
        let source_ngrams = vec![("nix rust flake".to_string(), 2)];

        let shared = PasteIndex {
            id: "shared".to_string(),
            title: "Rust Nix Flake".to_string(),
            description: Some("nix rust flake notes".to_string()),
            keywords: vec!["rust".to_string(), "nix".to_string()],
            ngrams: vec![("nix rust flake".to_string(), 2)],
            timestamp: "2".to_string(),
            ..PasteIndex::default()
        };
        let unrelated = PasteIndex {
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
    let cid_file = format!("{}/{}.cid", uucp_dir, cid);

    if let Ok(paste_id) = std::fs::read_to_string(&cid_file) {
        let paste_id = paste_id.trim();
        let paste_path = format!("{}/{}.txt", uucp_dir, paste_id);
        if let Ok(content) = std::fs::read_to_string(&paste_path) {
            return Ok(HttpResponse::Ok().json(serde_json::json!({
                "cid": cid,
                "paste_id": paste_id,
                "content_length": content.len(),
                "content": content.get(..500).unwrap_or(&content),
            })));
        }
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
        let cid_file = format!("{}/{}.cid", uucp_dir, current);

        match std::fs::read_to_string(&cid_file) {
            Ok(paste_id) => {
                let paste_id = paste_id.trim();
                let paste_path = format!("{}/{}.txt", uucp_dir, paste_id);
                if let Ok(content) = std::fs::read_to_string(&paste_path) {
                    // Look for CIDs referenced in this paste content
                    let found: Vec<&str> = content
                        .split_whitespace()
                        .filter(|w| w.starts_with("bafk") || w.starts_with("Qm"))
                        .collect();
                    if let Some(next) = found.first() {
                        current = next.to_string();
                        continue;
                    }
                }
            }
            Err(_) => break,
        }
        break;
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

#[cfg(test)]
mod rdf_composition_tests {
    use super::*;

    /// A paste declaring two tiles in its own escaped RDFa, the way it is
    /// stored: the graph is escaped, and it sits at the end of the body.
    const PASTE: &str = "Title: composition demo\n\n* one\n* two\n\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
  &lt;div about=&quot;#paste&quot; typeof=&quot;owl:Ontology&quot;&gt;\n\
    &lt;link rel=&quot;owl:imports&quot; inlist=&quot;&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
    &lt;link rel=&quot;owl:imports&quot; inlist=&quot;&quot; href=&quot;/pastebin/tile/plugin/ipld_query_tile&quot; /&gt;\n\
  &lt;/div&gt;\n\
&lt;/div&gt;\n";

    #[test]
    fn reads_escaped_rdfa_in_document_order() {
        let refs = rdfa_composition(PASTE);
        let names: Vec<&str> = refs.iter().map(|r| r.name.as_deref().unwrap_or("-")).collect();
        assert_eq!(names, vec!["org_tile", "ipld_query_tile"]);
        assert_eq!(refs[1].url, "/pastebin/tile/plugin/ipld_query_tile");
    }

    #[test]
    fn escaped_and_live_tags_are_the_same_graph() {
        let live = r#"<link rel="owl:imports" inlist="" href="/tile/plugin/org_tile" />"#;
        assert_eq!(rdfa_composition(live), rdfa_composition(&escape(&*live)));
    }

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    #[test]
    fn a_url_written_twice_imports_once() {
        let graph = "<link rel=\"owl:imports\" href=\"/tile/plugin/org_tile\"/>\n\
<link rel=\"owl:imports\" href=\"/tile/plugin/org_tile\"/>";
        assert_eq!(rdfa_composition(graph).len(), 1);
    }

    #[test]
    fn erdfa_composed_of_and_full_iris_are_the_same_statement() {
        for rel in [
            "erdfa:composedOf",
            "https://escaped-rdfa.github.io/namespace/docs/1.0.html#composedOf",
            "http://www.w3.org/2002/07/owl#imports",
        ] {
            let graph = format!("<link rel=\"{}\" href=\"/tile/plugin/org_tile\"/>", rel);
            assert_eq!(
                rdfa_composition(&graph).len(),
                1,
                "rel={} should compose",
                rel
            );
        }
    }

    #[test]
    fn other_relations_are_not_a_composition() {
        let graph = "<link rel=\"schema:hasPart\" href=\"/tile/plugin/org_tile\"/>\n\
<link rel=\"stylesheet\" href=\"/tile/plugin/org_tile\"/>";
        assert!(rdfa_composition(graph).is_empty());
    }

    #[test]
    fn a_reference_may_ask_for_one_artifact() {
        assert_eq!(
            target_from_url("/tile/plugin/org_tile?target=wasm").as_deref(),
            Some("wasm")
        );
        // A route's query string has no `?` of its own.
        assert_eq!(target_from_url("target=native&x=1").as_deref(), Some("native"));
        assert_eq!(target_from_url("/tile/plugin/org_tile"), None);

        let graph = "<link rel=\"owl:imports\" inlist=\"\" data-target=\"wasm\" \
                     href=\"/tile/plugin/org_tile\" />";
        let refs = rdfa_composition(graph);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].target.as_deref(), Some("wasm"));
        assert_eq!(refs[0].name.as_deref(), Some("org_tile"));
    }

    #[test]
    fn the_shorthand_names_a_target_too() {
        assert_eq!(
            split_target("org_tile@wasm"),
            ("org_tile".to_string(), Some("wasm".to_string()))
        );
        assert_eq!(split_target("org_tile"), ("org_tile".to_string(), None));

        let refs = tile_refs_from_names(&["org_tile@wasm".to_string()]);
        assert_eq!(refs[0].url, "/tile/plugin/org_tile?target=wasm");
        assert_eq!(refs[0].target.as_deref(), Some("wasm"));
    }

    #[test]
    fn a_tile_url_is_the_route_that_serves_it() {
        assert_eq!(tile_name_from_url("/tile/plugin/org_tile").as_deref(), Some("org_tile"));
        assert_eq!(
            tile_name_from_url("https://host/pastebin/tile/plugin/org_tile/paste_1?x=1#y").as_deref(),
            Some("org_tile")
        );
        assert_eq!(tile_name_from_url("tile:org_tile").as_deref(), Some("org_tile"));
        // the bare-name shorthand the first cut of this feature used
        assert_eq!(tile_name_from_url("org_tile").as_deref(), Some("org_tile"));
        // a URL this process does not serve
        assert_eq!(tile_name_from_url("https://example.org/other/tile"), None);
        assert_eq!(tile_name_from_url("/tile/plugin/").as_deref(), None);
    }

    #[test]
    fn tiles_are_fed_the_body_without_the_graph() {
        let body = "* one\n* two\n\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
  &lt;link rel=&quot;owl:imports&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
&lt;/div&gt;\n";
        assert_eq!(body_without_graph(body), "* one\n* two");
        // a paste with no graph is fed unchanged
        assert_eq!(body_without_graph("* one\n"), "* one\n");
    }

    #[test]
    fn a_graph_in_the_middle_leaves_the_prose_around_it() {
        let body = "* one\n\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
  &lt;link rel=&quot;owl:imports&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
&lt;/div&gt;\n\
\n\
* two: prose after the graph, still fed to the tiles\n";
        let fed = body_without_graph(body);
        assert!(fed.contains("* one"), "prose before kept: {fed}");
        assert!(fed.contains("* two"), "prose after kept: {fed}");
        assert!(!fed.contains("owl:imports"), "the graph is not content: {fed}");
    }

    #[test]
    #[test]
    fn a_paste_url_in_the_graph_is_a_nested_composition_not_a_tile() {
        let graph = "<link rel=\"owl:imports\" inlist=\"\" \
                     href=\"/paste/20260101_000000_circuit\" />\n\
                     <link rel=\"owl:imports\" href=\"/tile/plugin/org_tile\" />";
        let refs = rdfa_composition(graph);
        assert_eq!(refs.len(), 2, "one paste and one tile: {refs:?}");
        assert_eq!(refs[0].paste.as_deref(), Some("20260101_000000_circuit"));
        assert_eq!(refs[0].name, None, "a paste is not a .so: {refs:?}");
        assert_eq!(refs[1].paste, None);
        assert_eq!(refs[1].name.as_deref(), Some("org_tile"));
    }

    #[test]
    fn a_paste_reference_is_read_the_same_under_a_base_path_and_a_query() {
        assert_eq!(paste_ref_from_url("/paste/abc"), Some("abc".to_string()));
        assert_eq!(
            paste_ref_from_url("/pastebin/paste/abc"),
            Some("abc".to_string())
        );
        assert_eq!(paste_ref_from_url("/paste/abc/"), Some("abc".to_string()));
        assert_eq!(
            paste_ref_from_url("https://example.org/paste/abc?tiles=org_tile"),
            Some("abc".to_string())
        );
        assert_eq!(paste_ref_from_url("/tile/plugin/org_tile"), None);
        assert_eq!(paste_ref_from_url("/paste/"), None);
        assert_eq!(paste_ref_from_url("/paste/a/b"), None);
    }

    #[test]
    fn the_tiles_header_is_read_for_a_paste_with_no_graph() {
        let content = "Title: older\nTiles: org_tile, sparql_query_tile@wasm\n\n* body\n";
        let (name, target) = split_target(&tiles_header(content)[1]);
        assert_eq!(name, "sparql_query_tile");
        assert_eq!(target.as_deref(), Some("wasm"));
        assert_eq!(tiles_header("* no header\n"), Vec::<String>::new());
    }

    fn a_nested_element_does_not_end_the_graph_early() {
        // rdf_demo's shape: the graph's own element holds another element
        let body = "* one\n\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
  &lt;div about=&quot;#paste&quot; typeof=&quot;owl:Ontology&quot;&gt;\n\
    &lt;link rel=&quot;owl:imports&quot; inlist=&quot;&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
  &lt;/div&gt;\n\
&lt;/div&gt;\n";
        assert_eq!(rdfa_composition(body).len(), 1);
        assert_eq!(body_without_graph(body), "* one");
    }

    #[test]
    fn the_graph_is_the_element_that_declares_it_not_what_encloses_it() {
        let body = "* one\n\n<div class=\"footer\">\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
&lt;link rel=&quot;owl:imports&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
&lt;/div&gt;\n</div>\n";
        assert_eq!(rdfa_composition(body).len(), 1);
        let fed = body_without_graph(body);
        assert!(fed.contains("<div class=\"footer\">"), "wrapper kept: {fed}");
        assert!(!fed.contains("owl:imports"), "the graph is cut out: {fed}");
    }

    #[test]
    fn a_graph_quoted_in_a_pre_is_an_escaped_value() {
        // the paste is showing the syntax, not importing anything
        let body = "* how to compose:\n\n<pre>\n\
&lt;link rel=&quot;owl:imports&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
</pre>\n";
        assert!(rdfa_composition(body).is_empty());
        assert_eq!(body_without_graph(body), body);
    }

    #[test]
    fn a_graph_escaped_twice_is_a_value_inside_a_value() {
        let twice = "&amp;lt;link rel=&amp;quot;owl:imports&amp;quot; \
href=&amp;quot;/tile/plugin/org_tile&amp;quot; /&amp;gt;";
        assert!(rdfa_composition(twice).is_empty());
    }

    #[test]
    fn a_tile_is_fed_the_body_not_the_header() {
        let pasted = "Title: a title\nKeywords: k\n\n* one\n* two\n";
        assert_eq!(paste_body(pasted), "* one\n* two\n");
        // No header block: a paste that begins with content is all body.
        assert_eq!(paste_body("* one\n"), "* one\n");
        assert_eq!(paste_body("Title: only a title\n"), "Title: only a title\n");
    }

    #[test]
    fn the_single_tile_view_is_fed_what_the_card_is_fed() {
        // The card on the paste page and `/tile/plugin/<name>/<id>` are the
        // same tile: both see the body, with neither the header nor the graph.
        let pasted = "Title: a title\n\n* one\n\n\
&lt;div prefix=&quot;owl: http://www.w3.org/2002/07/owl#&quot;&gt;\n\
&lt;link rel=&quot;owl:imports&quot; href=&quot;/tile/plugin/org_tile&quot; /&gt;\n\
&lt;/div&gt;\n";
        assert_eq!(rdfa_composition(pasted).len(), 1);
        let fed = body_without_graph(paste_body(pasted));
        assert_eq!(fed, "* one");
        assert!(!fed.contains("Title:"));
    }

    #[test]
    fn the_old_name_list_still_names_tiles() {
        let refs = tile_refs_from_names(&tile_names("org_tile, org_tile ipld_query_tile"));
        let names: Vec<&str> = refs.iter().map(|r| r.name.as_deref().unwrap()).collect();
        assert_eq!(names, vec!["org_tile", "ipld_query_tile"]);
    }
}
