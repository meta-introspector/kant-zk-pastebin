//! lean-ctx as a plugin: the answers come from lean-ctx, not from a table of
//! plausible strings.
//!
//! Until 2026-11-23 this plugin answered `action=call` with literals —
//! "Search results: (simulated)", "Paste created: ID=sim_1234567890" — and
//! `tools_list` with a hand-written list of fourteen tools that lean-ctx does
//! not have. lean-ctx runs as `lean-ctx-mcp` on 127.0.0.1:8871 with a bearer
//! token, so the plugin can ask it: `tools/list` for the surface, `tools/call`
//! for a tool, `initialize` for identity. Everything below is that conversation.
//!
//! The plugin trait is synchronous and `reqwest`'s blocking client is not a
//! enabled feature, so this speaks HTTP/1.1 over a loopback `TcpStream`: no TLS
//! (the listener is loopback), `Connection: close`, and a read-to-EOF body.
//! Timeouts are short (2 s connect, 5 s read) because `PluginRegistry` is
//! guarded by a mutex the whole time `execute` runs.
//!
//! `action=snapshot` stores what lean-ctx currently says as CAR blocks in the
//! sessions shmem pool (`127.0.0.1:8151`), under `lean-ctx/status/<name>`. The
//! pool's REST surface is read-only, so the write goes through its own client,
//! `letta-ipld-memory --pool data3_sessions put <path> <description>`, with the
//! block on stdin; the client prints the CID. Paths outside
//! `lean-ctx/status/` are refused, so the card cannot rewrite someone else's
//! block.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_ENDPOINT: &str = "127.0.0.1:8871";
const DEFAULT_TOKEN_FILE: &str = "/etc/lean-ctx/http-token";
const POOL_ENDPOINT: &str = "127.0.0.1:8151";
/// The pool's write client. Its REST surface has no write verb.
const SHMEM_CLIENT: &str = "/mnt/data3/dasl/ipld-car-ipc-shmem-linux/target/release/letta-ipld-memory";
const POOL: &str = "data3_sessions";
const SNAPSHOT_PREFIX: &str = "lean-ctx/status";
/// Largest answer shown in the card; `ctx_artifacts list` on a big registry can
/// run to hundreds of kilobytes and the `<pre>` scrolls anyway.
const MAX_OUTPUT: usize = 16 * 1024;

pub struct LeanCtxPlugin;

impl LeanCtxPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for LeanCtxPlugin {
    fn name(&self) -> &str {
        "lean-ctx"
    }
    fn version(&self) -> &str {
        "0.3.0"
    }
    fn description(&self) -> &str {
        "Lean-ctx agent context — live MCP tools, calls, and pool snapshots"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let is_lean_ctx = is_lean_ctx(&content);
                result.insert("is_lean_ctx".into(), is_lean_ctx.to_string());
                if (is_lean_ctx) {
                    result.insert(
                        "tile_html".into(),
                        render_lean_ctx_tile_html(&input.id, &input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("")),
                    );
                }
            }
            "tools_list" => match mcp_rpc("tools/list", json!({})) {
                Ok(v) => {
                    let tools = v.get("tools").and_then(|t| t.as_array()).cloned().unwrap_or_default();
                    let mut out = format!("{} tools, from tools/list:\n", tools.len());
                    for tool in &tools {
                        let name = tool.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                        let description = tool
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("");
                        out.push_str(&format!("- {name}: {}\n", ellipsis(description, 90)));
                    }
                    result.insert("status".into(), "ok".into());
                    result.insert("output".into(), clip(&out));
                }
                Err(e) => unreachable_answer(&mut result, e),
            },
            "call" => {
                let tool = input.extra.get("tool").map(|s| s.as_str()).unwrap_or("");
                if tool.trim().is_empty() {
                    unreachable_answer(
                        &mut result,
                        "call needs a tool name; tools_list shows the ones lean-ctx has".into(),
                    );
                } else {
                    let args: Value = match input.extra.get("args").map(|s| s.as_str()).unwrap_or("") {
                        "" => json!({}),
                        raw => match serde_json::from_str(raw) {
                            Ok(v) => v,
                            Err(e) => {
                                unreachable_answer(&mut result, format!("args is not JSON: {e}"));
                                return Ok(result);
                            }
                        },
                    };
                    match mcp_rpc("tools/call", json!({"name": tool, "arguments": args})) {
                        Ok(v) => {
                            let failed = v.get("isError").and_then(|b| b.as_bool()).unwrap_or(false);
                            result.insert("tool".into(), tool.to_string());
                            result.insert("status".into(), if failed { "error" } else { "ok" }.into());
                            result.insert("output".into(), clip(&tool_result_text(&v)));
                        }
                        Err(e) => {
                            result.insert("tool".into(), tool.to_string());
                            unreachable_answer(&mut result, e);
                        }
                    }
                }
            }
            "session_status" => match initialize(self.version()) {
                Ok(v) => {
                    let info = v.get("serverInfo").cloned().unwrap_or(Value::Null);
                    let name = info.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                    let version = info.get("version").and_then(|n| n.as_str()).unwrap_or("?");
                    let protocol = v.get("protocolVersion").and_then(|n| n.as_str()).unwrap_or("?");
                    let tools = tools_list().ok().map(|t| t.len());
                    let mut out = format!(
                        "lean-ctx {version} ({name})\nprotocol: {protocol}\nendpoint: {}\ntools: {}\n",
                        endpoint(),
                        tools.map(|n| n.to_string()).unwrap_or_else(|| "unreachable".into())
                    );
                    match pool_health() {
                        Ok(v) => out.push_str(&format!(
                            "shmem pool: {} at {} : {} blocks\n",
                            v.get("status").and_then(|s| s.as_str()).unwrap_or("?"),
                            POOL_ENDPOINT,
                            v.get("blocks").and_then(|b| b.as_u64()).map(|n| n.to_string()).unwrap_or_else(|| "?".into())
                        )),
                        Err(e) => out.push_str(&format!("shmem pool: unreachable ({e})\n")),
                    }
                    result.insert("status".into(), "ok".into());
                    result.insert("output".into(), clip(&out));
                }
                Err(e) => unreachable_answer(&mut result, e),
            },
            "snapshot" => {
                let path = input
                    .extra
                    .get("path")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{SNAPSHOT_PREFIX}/latest"));
                if !path.starts_with(&format!("{SNAPSHOT_PREFIX}/")) || path.contains("..") {
                    unreachable_answer(
                        &mut result,
                        format!("snapshot path must be under {SNAPSHOT_PREFIX}/, not {path}"),
                    );
                } else {
                    let stored = snapshot_payload(self.version())
                        .and_then(|payload| pool_put(&path, &payload).map(|cid| (payload.len(), cid)));
                    match stored {
                        Ok((len, cid)) => {
                            result.insert("status".into(), "ok".into());
                            result.insert(
                                "output".into(),
                                format!("stored {len} B of live state at {path}\nas cid {cid}\n"),
                            );
                        }
                        Err(e) => unreachable_answer(&mut result, e),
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

/// Whether a paste is about lean-ctx. This used to also fire on "mcp",
/// "agent", "memory" and "knowledge", which put a lean-ctx card on pastes
/// about anything else; only the gateway's own names count now.
pub fn is_lean_ctx(content: &str) -> bool {
    content.contains("lean-ctx") || content.contains("lean_ctx") || content.contains("ctx_")
}

fn unreachable_answer(result: &mut HashMap<String, String>, message: String) {
    result.insert("status".into(), "error".into());
    result.insert("output".into(), message);
}

fn ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn clip(s: &str) -> String {
    if s.len() <= MAX_OUTPUT {
        return s.to_string();
    }
    let mut end = MAX_OUTPUT;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… truncated at {MAX_OUTPUT} B", &s[..end])
}

/// `host:port` from `LEAN_CTX_MCP`, else the berth lean-ctx was allocated.
fn endpoint() -> String {
    std::env::var("LEAN_CTX_MCP").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string())
}

fn split_endpoint(hostport: &str) -> Result<(String, u16), String> {
    let (host, port) = hostport
        .rsplit_once(':')
        .ok_or_else(|| format!("LEAN_CTX_MCP={hostport} is not host:port"))?;
    let port: u16 = port.parse().map_err(|_| format!("LEAN_CTX_MCP={hostport} has no numeric port"))?;
    Ok((host.to_string(), port))
}

/// The bearer token, from `LEAN_CTX_TOKEN` or the root-only file the listener
/// reads. The file is 0640 `mdupont:kant`, so the pastebin (user `kant`) reads
/// it without being root.
fn token() -> Result<String, String> {
    if let Ok(t) = std::env::var("LEAN_CTX_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    let path = std::env::var("LEAN_CTX_TOKEN_FILE").unwrap_or_else(|_| DEFAULT_TOKEN_FILE.to_string());
    std::fs::read_to_string(&path)
        .map(|t| t.trim().to_string())
        .map_err(|e| format!("cannot read lean-ctx token from {path}: {e}"))
}

fn mcp_rpc(method: &str, params: Value) -> Result<Value, String> {
    let token = token()?;
    let hostport = endpoint();
    let (host, port) = split_endpoint(&hostport)?;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let (status, text) = http("POST", &host, port, "/mcp", Some(&token), Some(&body))?;
    if status != 200 {
        return Err(format!("{method}: HTTP {status} from {hostport}/mcp: {}", ellipsis(&text, 200)));
    }
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{method}: {hostport}/mcp answered unparseable JSON: {e}"))?;
    if let Some(err) = v.get("error") {
        let message = err.get("message").and_then(|m| m.as_str()).unwrap_or("no message");
        return Err(format!("{method}: MCP error {}: {message}", err.get("code").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_else(|| "?".into())));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// The pool's own `/health`, which is the only thing its REST surface offers
/// besides `/stats` and a capped `/blocks` list.
fn pool_health() -> Result<Value, String> {
    let (host, port) = split_endpoint(POOL_ENDPOINT)?;
    let (status, text) = http("GET", &host, port, "/health", None, None)?;
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("unparseable /health: {e}"))
}

/// `initialize`, which is how the server names itself and its protocol.
fn initialize(version: &str) -> Result<Value, String> {
    mcp_rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "kant-pastebin/plugin", "version": version},
        }),
    )
}

fn tools_list() -> Result<Vec<Value>, String> {
    let v = mcp_rpc("tools/list", json!({}))?;
    Ok(v.get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default())
}

/// What a snapshot stores: the server's identity, its whole tool surface, and
/// the pool's health, as one JSON block. `measured_unix` is the measurement's
/// time; the pool records when it received the block.
fn snapshot_payload(version: &str) -> Result<String, String> {
    let init = initialize(version)?;
    let tools = tools_list()?;
    let health = pool_health().unwrap_or_else(|e| json!({"error": e}));
    let measured = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let value = json!({
        "measured_unix": measured,
        "plugin": {"name": "lean-ctx", "version": version},
        "mcp": init,
        "tools": tools,
        "shmem": {"endpoint": POOL_ENDPOINT, "health": health},
    });
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

/// Store one block by path, through the pool's own client. Answers the CID the
/// client printed, so the card can be checked against `query`.
fn pool_put(path: &str, block: &str) -> Result<String, String> {
    let mut child = Command::new(SHMEM_CLIENT)
        .arg("--pool")
        .arg(POOL)
        .arg("put")
        .arg(path)
        .arg("lean-ctx plugin snapshot")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {SHMEM_CLIENT}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "the pool client has no stdin".to_string())?
        .write_all(block.as_bytes())
        .map_err(|e| format!("writing the block to {SHMEM_CLIENT}: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("waiting for {SHMEM_CLIENT}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "pool put failed ({}): {}",
            out.status,
            ellipsis(String::from_utf8_lossy(&out.stderr).trim(), 300)
        ));
    }
    let cid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if cid.is_empty() {
        return Err("pool put printed no cid".into());
    }
    Ok(cid)
}

/// Text out of a `tools/call` result: concatenate `content[].text`, and fall
/// back to the raw result for tools that answer with structured content only.
fn tool_result_text(result: &Value) -> String {
    let mut out = String::new();
    if let Some(items) = result.get("content").and_then(|c| c.as_array()) {
        for item in items {
            if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            } else if let Some(kind) = item.get("type").and_then(|t| t.as_str()) {
                out.push_str(&format!("[{kind} content omitted]"));
            }
        }
    }
    if out.is_empty() {
        out = serde_json::to_string_pretty(result).unwrap_or_else(|_| "{}".into());
    }
    out
}

/// One request, one response. The listener closes the connection, so the body
/// is read to EOF; `content-length` and chunked framing are both handled
/// because the shape is the server's choice, not ours.
fn http(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}:{port}: {e}"))?
        .collect();
    let connect_timeout = Duration::from_secs(2);
    let mut stream = addrs
        .iter()
        .find_map(|addr| TcpStream::connect_timeout(addr, connect_timeout).ok())
        .ok_or_else(|| format!("cannot connect to {host}:{port}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json, text/event-stream\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
    );
    if let Some(t) = token {
        request.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(b) = body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .and_then(|_| match body {
            Some(b) => stream.write_all(b.as_bytes()),
            None => Ok(()),
        })
        .and_then(|_| stream.flush())
        .map_err(|e| format!("writing to {host}:{port}: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("reading from {host}:{port}: {e}"))?;
    parse_response(&raw).map_err(|e| format!("{host}:{port} answered: {e}"))
}

fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "no header terminator".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = &raw[split + 4..];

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
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "content-length" => length = value.parse().ok(),
            _ => {}
        }
    }

    let bytes: Vec<u8> = if chunked {
        decode_chunked(body)?
    } else if let Some(n) = length {
        if body.len() < n {
            return Err(format!("body is {} B, content-length says {n}", body.len()));
        }
        body = &body[..n];
        body.to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&bytes).to_string()))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "chunk header unterminated".to_string())?;
        let header = String::from_utf8_lossy(&body[..line_end]).to_string();
        let size_hex = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("bad chunk size {size_hex:?}"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size {
            return Err(format!("chunk claims {size} B, {} left", body.len()));
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size..];
        if body.starts_with(b"\r\n") {
            body = &body[2..];
        }
    }
}

pub fn render_lean_ctx_tile_html(paste_id: &str, base_path: &str) -> String {
    format!(
        r#"<div class="lean-ctx-tile" style="background:#1a1a2e;border:1px solid #4cc9f0;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#4cc9f0;margin:0 0 10px 0">🧠 Lean-ctx Context</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','tools_list')" style="background:#4cc9f0;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 Tools</button>
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','call')" style="background:#28a745;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔧 Call Tool</button>
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','session_status')" style="background:#ffc107;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📊 Status</button>
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','snapshot')" style="background:#9d4edd;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🗄 Snapshot</button>
</div>
<div style="display:flex;gap:8px;margin-top:8px;flex-wrap:wrap">
<input id="lean-ctx-tool-{0}" placeholder="tool, e.g. ctx_tools" style="background:#0d0d1a;color:#4cc9f0;border:1px solid #4cc9f0;border-radius:4px;padding:6px;font-family:monospace;min-width:180px">
<input id="lean-ctx-args-{0}" placeholder='{{"action":"status"}}' style="background:#0d0d1a;color:#4cc9f0;border:1px solid #4cc9f0;border-radius:4px;padding:6px;font-family:monospace;min-width:200px">
<input id="lean-ctx-path-{0}" value="lean-ctx/status/latest" title="pool path for Snapshot; must stay under lean-ctx/status/" style="background:#0d0d1a;color:#9d4edd;border:1px solid #9d4edd;border-radius:4px;padding:6px;font-family:monospace;min-width:220px">
</div>
<pre id="lean-ctx-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runLeanCtx(id,action){{
  const prefix='{1}';
  const pre=document.getElementById('lean-ctx-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ Running...';
  const payload=action==='call'?{{action:action,tool:document.getElementById('lean-ctx-tool-'+id).value,args:document.getElementById('lean-ctx-args-'+id).value}}
    :action==='snapshot'?{{action:action,path:document.getElementById('lean-ctx-path-'+id).value}}
    :{{action:action}};
  fetch(prefix+'/plugin/lean-ctx/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(payload)}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+data.output:'❌ Error\n'+data.output;}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        paste_id, base_path
    )
}
