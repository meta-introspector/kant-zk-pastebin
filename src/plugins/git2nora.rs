// Git2Nora plugin — detect Rust crate source code and publish to nora registry.
//
// When pasted content looks like a publishable crate (has Cargo.toml with
// [package] name + version), the paste view renders a "Push to Nora" button.
// On click: writes crate files to a workspace dir, runs cargo package + publish.
//
// Environment:
//   NORA_URL — base URL of the nora registry (default: http://127.0.0.1:4000)
//   UUCP_SPOOL — path to pastebin spool (default: /mnt/data1/spool/uucp/pastebin)
//
// The git2nora pipeline in pipelight.toml automates batch publishing from spool.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Returns true if `content` looks like a Rust crate's Cargo.toml
/// containing a `[package]` section with `name` and `version`.
pub fn is_crate_cargo_toml(content: &str) -> bool {
    let trimmed = content.trim();
    // Must have [package] header
    if !trimmed.contains("[package]") {
        return false;
    }
    let has_name = content.lines().any(|l| {
        let l = l.trim();
        l.starts_with("name") && l.contains('"')
    });
    let has_version = content.lines().any(|l| {
        let l = l.trim();
        l.starts_with("version") && l.contains('"')
    });
    has_name && has_version
}

/// Returns true if `content` contains Rust source code that could be part of a crate.
/// Matches on: `fn main()`, `use crate::`, `mod ` (module decls), `impl `, `struct `, `enum `.
pub fn is_rust_source(content: &str) -> bool {
    let keywords = [
        "fn main(",
        "use crate::",
        "mod ",
        "pub struct",
        "pub enum",
        "pub fn",
        "impl ",
    ];
    let count = keywords.iter().filter(|k| content.contains(*k)).count();
    count >= 2
}

/// Returns true if content is a git URL (clone-able) that could point to a crate.
pub fn is_git_url(content: &str) -> bool {
    let t = content.trim();
    t.starts_with("https://") || t.starts_with("git@") || t.starts_with("http://")
}

/// Returns true if the paste content looks publishable to nora.
pub fn is_publishable_crate(content: &str) -> bool {
    is_crate_cargo_toml(content) || is_rust_source(content)
}

// ---------------------------------------------------------------------------
// Tile HTML
// ---------------------------------------------------------------------------

/// Render the "Push to Nora" tile HTML snippet for a paste.
pub fn render_git2nora_tile_html(paste_id: &str, base_path: &str) -> String {
    let escaped_id = paste_id.replace('"', "&quot;");
    let escaped_base = base_path.trim_end_matches('/');
    format!(
        r#"<div class="git2nora-tile" style="background:#1a1a2e;border:1px solid #f90;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#f90;margin:0 0 10px 0">📦 Push to Nora</h3>
<p style="color:#ccc;font-size:13px;margin:0 0 10px 0">Publish this crate to the local Nora artifact registry</p>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="git2nora-btn" onclick="git2noraAction('{0}','inspect')" style="background:#f90;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔍 Inspect</button>
<button class="git2nora-btn" onclick="git2noraAction('{0}','publish')" style="background:#ff6600;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🚀 Publish to Nora</button>
</div>
<pre id="git2nora-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function git2noraAction(id,action){{
  const prefix='{1}';
  const pre=document.getElementById('git2nora-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ '+action+'...';
  fetch(prefix+'/plugin/git2nora/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+data.output:'❌ Error\n'+data.output;}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        escaped_id, escaped_base
    )
}

// ---------------------------------------------------------------------------
// Nora publishing — the registry's own API, over loopback HTTP
// ---------------------------------------------------------------------------
//
// Both actions are plain HTTP against the registry this host already runs:
//
//   GET  /cargo/index/{path}          the sparse index, one JSON doc per version
//   PUT  /cargo/api/v1/crates/new     cargo's publish wire format
//
// So neither needs cargo, a workspace directory, or a shell. The `.crate` is
// built in memory from the paste's own fenced block — the same tar.gz cargo
// would upload — and the publish body is the framing cargo uses:
// `<u32 json len> <json> <u32 crate len> <crate>`.

/// Get nora registry URL from env or default
fn nora_url() -> String {
    std::env::var("NORA_URL").unwrap_or_else(|_| "http://127.0.0.1:4000".to_string())
}

fn nora_endpoint() -> Result<(String, u16), String> {
    let url = nora_url();
    let rest = url.trim().trim_end_matches('/');
    let rest = rest.strip_prefix("http://").ok_or_else(|| {
        format!("NORA_URL {url} is not http:// — this client speaks HTTP/1.1 to a loopback registry only")
    })?;
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        Some((h, p)) => Ok((
            h.to_string(),
            p.parse::<u16>()
                .map_err(|e| format!("NORA_URL {url}: bad port: {e}"))?,
        )),
        None => Ok((authority.to_string(), 80)),
    }
}

/// One request, one response. The registry closes the connection, so the body
/// is read to EOF; `content-length` and chunked framing are both handled
/// because the shape is the server's choice, not ours.
pub(crate) fn nora_call(
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let (host, port) = nora_endpoint()?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}:{port}: {e}"))?
        .collect();
    let mut stream = addrs
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, Duration::from_secs(2)).ok())
        .ok_or_else(|| format!("cannot connect to nora at {host}:{port}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !body.is_empty() {
        request.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("writing to {host}:{port}: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("reading from {host}:{port}: {e}"))?;
    parse_http(&raw)
}

fn parse_http(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "no header terminator in the registry's answer".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = &raw[split + 4..];

    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;

    let mut chunked = false;
    let mut length: Option<usize> = None;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "content-length" => length = value.trim().parse().ok(),
            _ => {}
        }
    }

    let bytes = if chunked {
        decode_chunked(body)?
    } else if let Some(n) = length {
        body[..n.min(body.len())].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, bytes))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "chunked body: no size line".to_string())?;
        let size = std::str::from_utf8(&body[..end])
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .ok_or_else(|| "chunked body: bad size line".to_string())?;
        body = &body[end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size {
            return Err("chunked body: truncated chunk".to_string());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[(size + 2).min(body.len())..];
    }
}

/// The sparse index's path for a crate name: `se/rd/serde`, `ab/c/abc`, `ab/abc`.
pub(crate) fn index_path_for(name: &str) -> String {
    let n = name.to_ascii_lowercase();
    match n.len() {
        0 => n,
        1..=2 => n,
        3 => format!("{}/{}", &n[..1], n),
        _ => format!("{}/{}/{}", &n[..2], &n[2..4], n),
    }
}

// ---------------------------------------------------------------------------
// Turning a paste into a crate
// ---------------------------------------------------------------------------

/// A crate the paste actually carries: the fenced source, the manifest, the
/// name and version the registry will be asked for.
struct CrateSource {
    name: String,
    version: String,
    manifest: String,
    source: String,
    fence: Option<(String, usize)>,
    /// True when the manifest came from the paste's own ```toml block, false
    /// when it was generated. `manifest.contains("description")` cannot answer
    /// this: the generated one has a description too.
    manifest_from_paste: bool,
}

/// Every ```-fenced block in `body`, as (info string, text).
fn fences(body: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut open: Option<(String, Vec<&str>)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            match open.take() {
                None => open = Some((rest.trim().to_string(), Vec::new())),
                Some((lang, lines)) => out.push((lang, lines.join("\n"))),
            }
            continue;
        }
        if let Some((_, lines)) = open.as_mut() {
            lines.push(line);
        }
    }
    out
}

/// `name = "x"` out of a manifest, without a toml parser (the paste is text and
/// the field is one line).
fn manifest_field(manifest: &str, key: &str) -> Option<String> {
    manifest.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        if k.trim() != key {
            return None;
        }
        let v = v.trim().trim_end_matches(',');
        Some(v.trim_matches('"').to_string())
    })
}

/// A crate name from a title: lowercase, `-` between words, no punctuation.
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "paste-crate".to_string()
    } else if out.len() > 64 {
        // Cut at a word boundary: a crate name that ends mid-word reads like
        // the truncation it is.
        let cut = &out[..64];
        cut.rsplit_once('-').map(|(head, _)| head.to_string()).unwrap_or_else(|| cut.to_string())
    } else if !out.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
        format!("crate-{out}")
    } else {
        out
    }
}

fn crate_from(paste_id: &str, headers: &HashMap<String, String>, body: &str) -> Result<CrateSource, String> {
    let blocks = fences(body);
    // Only a ```toml block is a manifest. An unlabelled fence that happens to
    // quote `[package]` is prose about a manifest, and publishing prose as the
    // crate's metadata is the kind of quiet wrong answer this card exists to
    // avoid.
    let toml_block = blocks.iter().find(|(lang, text)| {
        lang.eq_ignore_ascii_case("toml")
            && text.contains("[package]")
            && manifest_field(text, "name").is_some()
            && manifest_field(text, "version").is_some()
    });
    let rust_block = blocks
        .iter()
        .filter(|(lang, text)| {
            !text.trim().is_empty()
                && (lang.to_ascii_lowercase().starts_with("rust")
                    || lang.eq_ignore_ascii_case("rs"))
        })
        .max_by_key(|(_, text)| text.len());

    let (source, fence) = match rust_block {
        Some((lang, text)) => (text.clone(), Some((lang.clone(), text.lines().count()))),
        None if !body.contains("```") && is_rust_source(body) => (body.to_string(), None),
        None => {
            return Err("no ```rust block in this paste — the card publishes a fenced Rust source file, not prose".into())
        }
    };

    let title = headers
        .get("Title")
        .cloned()
        .unwrap_or_else(|| paste_id.to_string());
    let (name, version, manifest) = match toml_block {
        Some((_, text)) => (
            manifest_field(text, "name").unwrap_or_else(|| slug(&title)),
            manifest_field(text, "version").unwrap_or_else(|| "0.1.0".to_string()),
            text.clone(),
        ),
        None => {
            let name = slug(&title);
            let version = "0.1.0".to_string();
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\ndescription = \"Pasted to the Kant pastebin as {paste_id}\"\nlicense = \"MIT\"\n\n[dependencies]\n"
            );
            (name, version, manifest)
        }
    };

    Ok(CrateSource {
        name,
        version,
        manifest,
        source,
        fence,
        manifest_from_paste: toml_block.is_some(),
    })
}

/// The `.crate` a publish carries: `{name}-{version}/{Cargo.toml,src/lib.rs}`,
/// tarred and gzipped in memory. `cargo publish` sends exactly this shape.
fn crate_tarball(c: &CrateSource) -> Result<Vec<u8>, String> {
    let dir = format!("{}-{}", c.name, c.version);
    let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    append_file(&mut tar, &format!("{dir}/Cargo.toml"), c.manifest.as_bytes(), mtime)?;
    append_file(&mut tar, &format!("{dir}/src/lib.rs"), c.source.as_bytes(), mtime)?;
    let enc = tar.into_inner().map_err(|e| format!("tar: {e}"))?;
    enc.finish().map_err(|e| format!("gzip: {e}"))
}

fn append_file<W: Write>(tar: &mut tar::Builder<W>, path: &str, data: &[u8], mtime: u64) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(mtime);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, path, data)
        .map_err(|e| format!("tar {path}: {e}"))
}

/// Inspect the paste to see what kind of crate content it is.
fn inspect_paste(paste_id: &str, headers: &HashMap<String, String>, body: &str) -> Result<String, String> {
    let is_git = is_git_url(body);
    let lines = body.lines().count();
    let bytes = body.len();

    let mut report = String::new();
    report.push_str(&format!("Paste: {}\n", paste_id));
    report.push_str(&format!(
        "Title: {}\n",
        headers.get("Title").unwrap_or(&"N/A".to_string())
    ));
    report.push_str(&format!("Size: {} lines, {} bytes\n", lines, bytes));
    report.push_str(&format!("Registry: {}\n", nora_url()));
    // The crate the card would publish, and whether the registry already has
    // that name — the question "is this published" is answered by the index,
    // not by remembering.
    match crate_from(paste_id, headers, body) {
        Ok(c) => {
            report.push_str(&format!(
                "Crate: {} {}{}\n",
                c.name,
                c.version,
                c.fence
                    .as_ref()
                    .map(|(lang, n)| format!("  (from a ```{lang} fence, {n} lines)"))
                    .unwrap_or_default()
            ));
            report.push_str(&format!(
                "Manifest: {}\n",
                if c.manifest_from_paste {
                    "from the paste's ```toml fence"
                } else {
                    "generated (name, version, edition 2021)"
                }
            ));
            match nora_call("GET", &format!("/cargo/index/{}", index_path_for(&c.name)), "", &[]) {
                Ok((200, bytes)) => {
                    let text = String::from_utf8_lossy(&bytes);
                    let versions: Vec<String> = text
                        .lines()
                        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                        .filter_map(|v| {
                            let vers = v.get("vers")?.as_str()?.to_string();
                            Some(vers)
                        })
                        .collect();
                    report.push_str(&format!(
                        "In the registry: {} — published versions: {}\n",
                        if versions.is_empty() { "no" } else { "yes" },
                        if versions.is_empty() { "none".to_string() } else { versions.join(", ") }
                    ));
                    if versions.iter().any(|v| v == &c.version) {
                        report.push_str(&format!(
                            "  {} {} is already there: publishing again will be refused by the\n  registry unless the version is bumped.\n",
                            c.name, c.version
                        ));
                    }
                }
                Ok((404, _)) => report.push_str("In the registry: no — the name is free\n"),
                Ok((status, b)) => report.push_str(&format!(
                    "In the registry: could not tell (HTTP {status}: {})\n",
                    String::from_utf8_lossy(&b).trim()
                )),
                Err(e) => report.push_str(&format!("In the registry: could not tell — {e}\n")),
            }
        }
        Err(e) => report.push_str(&format!("Crate: none — {e}\n")),
    }
    // The old card answered "Has Cargo.toml / Is Rust source / Publishable" as
    // three separate yeses. The crate line above already says what would be
    // published, so those three are kept only as the one sentence they were
    // standing in for.
    report.push_str(&format!(
        "Reads as: {} ({} bytes of body{})\n",
        if is_publishable_crate(body) {
            "a publishable crate"
        } else {
            "not a crate"
        },
        body.len(),
        if is_git { ", and a git URL" } else { "" }
    ));

    Ok(report)
}

/// Parse paste content into (headers, body).
fn parse_paste_headers(content: &str) -> (HashMap<String, String>, &str) {
    let mut headers = HashMap::new();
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
    let body = if body_start > 0 && body_start < content.len() {
        &content[body_start..]
    } else {
        content
    };
    (headers, body)
}

/// Publish the paste's crate to nora: build the `.crate` in memory, then PUT
/// cargo's publish framing at the registry. No workspace, no cargo, no shell.
fn publish_to_nora(paste_id: &str, headers: &HashMap<String, String>, body: &str) -> Result<String, String> {
    let c = crate_from(paste_id, headers, body)?;
    let tarball = crate_tarball(&c)?;
    let cksum = format!("{:x}", Sha256::digest(&tarball));

    let meta = serde_json::json!({
        "name": c.name,
        "vers": c.version,
        "deps": [],
        "features": {},
        "authors": ["kant-pastebin"],
        "description": format!("Pasted to the Kant pastebin as {paste_id}"),
        "documentation": null,
        "homepage": null,
        "readme": null,
        "readme_file": null,
        "keywords": ["pastebin", "kant"],
        "categories": [],
        "license": "MIT",
        "license_file": null,
        "repository": null,
        "badges": {},
        "links": null,
    });
    let json = serde_json::to_vec(&meta).map_err(|e| format!("metadata: {e}"))?;

    let mut wire = Vec::with_capacity(json.len() + tarball.len() + 8);
    wire.extend_from_slice(&(json.len() as u32).to_le_bytes());
    wire.extend_from_slice(&json);
    wire.extend_from_slice(&(tarball.len() as u32).to_le_bytes());
    wire.extend_from_slice(&tarball);

    let (status, answer) = nora_call(
        "PUT",
        "/cargo/api/v1/crates/new",
        "application/octet-stream",
        &wire,
    )?;
    let text = String::from_utf8_lossy(&answer).trim().to_string();
    if status == 200 {
        return Ok(format!(
            "published {} {}\n  .crate: {} B, sha256 {}\n  indexed: GET {}/cargo/index/{}\n  answer: {}",
            c.name,
            c.version,
            tarball.len(),
            cksum,
            nora_url(),
            index_path_for(&c.name),
            if text.is_empty() { "200 OK" } else { &text }
        ));
    }
    Err(format!(
        "the registry refused {} {} with HTTP {status}: {}",
        c.name, c.version, text
    ))
}

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

pub struct Git2NoraPlugin;

impl Git2NoraPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for Git2NoraPlugin {
    fn name(&self) -> &str {
        "git2nora"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Push a paste's fenced Rust block to the Nora registry — inspect the sparse index, or publish the .crate in-process"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let raw = String::from_utf8_lossy(&input.content).to_string();
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let mut result = HashMap::new();

        // The card is armed per code block, and a block's id is
        // `build/<parent>/<hash>`: the content a publish needs is the block's
        // parent paste, not a file named after the id. Read whichever id this
        // is, once, and answer from that.
        let content: String = if raw.trim().is_empty() {
            let parent = input
                .id
                .strip_prefix("build/")
                .and_then(|rest| rest.split('/').next())
                .unwrap_or(&input.id)
                .to_string();
            crate::storage::load_content(&parent).unwrap_or_default()
        } else {
            raw
        };
        let (headers, body) = parse_paste_headers(&content);
        let headers: HashMap<String, String> = headers.into_iter().collect();
        let body = body.to_string();

        match action {
            "detect" => {
                let is_publishable = is_publishable_crate(&content);
                result.insert("is_publishable".into(), is_publishable.to_string());
                result.insert(
                    "detected_type".into(),
                    if is_crate_cargo_toml(&content) {
                        "cargo_toml".to_string()
                    } else if is_rust_source(&content) {
                        "rust_source".to_string()
                    } else {
                        "unknown".to_string()
                    },
                );
                if is_publishable {
                    let bp = input
                        .extra
                        .get("base_path")
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    result.insert("tile_html".into(), render_git2nora_tile_html(&input.id, bp));
                }
            }
            "inspect" | "publish" => {
                if body.trim().is_empty() {
                    result.insert("status".into(), "error".into());
                    result.insert(
                        "output".into(),
                        format!(
                            "this card's id is {}, and no paste body was found for it — \
                             open the paste itself and press {} there",
                            input.id, action
                        ),
                    );
                } else {
                    let answer = if action == "inspect" {
                        inspect_paste(&input.id, &headers, &body)
                    } else {
                        publish_to_nora(&input.id, &headers, &body)
                    };
                    match answer {
                        Ok(output) => {
                            result.insert("status".into(), "ok".into());
                            result.insert("output".into(), output);
                        }
                        Err(e) => {
                            result.insert("status".into(), "error".into());
                            result.insert("output".into(), e);
                        }
                    }
                }
            }
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_cargo_toml() {
        let content = r#"[package]
name = "my-crate"
version = "0.1.0"
edition = "2021"
"#;
        assert!(is_crate_cargo_toml(content));
    }

    #[test]
    fn test_detect_cargo_toml_no_version() {
        let content = r#"[package]
name = "my-crate"
"#;
        // Needs both name and version
        assert!(!is_crate_cargo_toml(content));
    }

    #[test]
    fn test_detect_rust_source() {
        let content = r#"
fn main() {
    println!("hello");
}

pub fn helper() -> i32 { 42 }
"#;
        assert!(is_rust_source(content));
    }

    #[test]
    fn test_detect_plain_text() {
        assert!(!is_rust_source("hello world, this is not code"));
        assert!(!is_crate_cargo_toml("just some text"));
    }

    #[test]
    fn test_render_tile_html() {
        let html = render_git2nora_tile_html("test-123", "/pastebin");
        assert!(html.contains("git2nora-tile"));
        assert!(html.contains("test-123"));
        assert!(html.contains("Push to Nora"));
        assert!(html.contains("Publish"));
        assert!(html.contains("Inspect"));
    }

    #[test]
    fn test_is_git_url() {
        assert!(is_git_url("https://github.com/user/repo.git"));
        assert!(is_git_url("git@github.com:user/repo.git"));
        assert!(!is_git_url("just a sentence"));
    }
}
