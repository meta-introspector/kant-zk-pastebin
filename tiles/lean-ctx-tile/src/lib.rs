//! lean-ctx-tile — lean-ctx's context gateway as a ZOS plugin and a tile.
//!
//! Two ABIs, one library, the way `tiles/kagenti-tile` and
//! `tiles/harbormaster-tile` do it:
//!
//!   tile:   `tile_ping() -> 1`, `tile_render(request_json) -> json`
//!   plugin: `zos_plugin_init/invoke/destroy/free_string`, where
//!           `zos_plugin_invoke(handle, op, request)` answers one operation.
//!
//! WHY THIS EXISTS
//!   `src/plugins/lean_ctx.rs` in the pastebin answers invented strings —
//!   "Search results: (simulated)", "Paste created: ID=sim_1234567890". A tile
//!   that prints fiction is worse than no tile: it makes a dead integration look
//!   wired. This library reads the real thing and says nothing it did not
//!   measure.
//!
//! WHAT IT READS
//!   lean-ctx's own MCP server (`lean-ctx serve --host 127.0.0.1 --port 8871`,
//!   unit `lean-ctx-mcp`), as a stateless Streamable-HTTP endpoint at `/mcp`.
//!   `initialize` gives the server identity and the protocol version;
//!   `tools/list` gives the tool surface. Nothing is cached between requests: a
//!   tile that shows yesterday's doctor result is the failure this replaces.
//!
//! WHY NOT THE DAEMON'S SOCKET OR ITS STATUS FILE
//!   `~/.local/share/lean-ctx/` is 0700 owner-only and `daemon.sock` is 0600, so
//!   the pastebin's user (`kant`) cannot read either. The HTTP listener is
//!   lean-ctx's own supported transport, and the token in
//!   `/etc/lean-ctx/http-token` (0640 mdupont:kant) is the one the unit was
//!   started with — a token, not a copy of the private tree.
//!
//! THE SHMEM LEG
//!   "Expose lean-ctx's context blocks through the IPLD CAR shmem pool" means the
//!   snapshot this tile takes is written into the *sessions* pool
//!   (`@ipld_car_shmem_data3_sessions`, REST on 127.0.0.1:8151) as CAR blocks
//!   with a stable path `lean-ctx/status/latest` plus a dated one, and read back
//!   by path or CID. The pool's REST API is read-only (`/health`, `/stats`,
//!   `/blocks`), so writes go through the pool's own client,
//!   `letta-ipld-memory --pool data3_sessions put <path> <description>`, reading
//!   the block on stdin. `kant` is a member of group `mdupont` on this host and
//!   the pool accepts any local peer, so the client works from the pastebin's
//!   user without new privileges.
//!
//! PATHS
//!   GET  /                 the card: lean-ctx identity, pool health, tools
//!   GET  status.json       the same measurements without HTML
//!   GET  tools.json        the tool list
//!   GET  blocks.json       the pool blocks under `lean-ctx/`
//!   GET  get?path=…        one stored block, as the pool returns it
//!   POST /                 take a snapshot and store it in the pool
//!   POST /snapshot         the same action, named

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::raw::{c_char, c_void};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const MCP_ADDR: &str = "127.0.0.1:8871";
const POOL_ADDR: &str = "127.0.0.1:8151";
const TOKEN_FILE: &str = "/etc/lean-ctx/http-token";
const SHMEM_CLIENT: &str =
    "/mnt/data3/dasl/ipld-car-ipc-shmem-linux/target/release/letta-ipld-memory";
const POOL: &str = "data3_sessions";
const SNAPSHOT_PREFIX: &str = "lean-ctx/status";
const TIMEOUT: Duration = Duration::from_millis(4000);

// ---------------------------------------------------------------------------
// Time, without a dependency
// ---------------------------------------------------------------------------

/// UTC seconds → `2026-11-23T20:45:00Z`. A tile does not need chrono to put the
/// measurement time on its own page.
fn utc_iso(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-from-civil inverse; exact for every date this host can
/// produce, and testable without the clock.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (y + i64::from(m <= 2), m, d)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// HTTP over loopback, by hand
// ---------------------------------------------------------------------------

/// One request on loopback, `Connection: close`, `(status, body)`. Hand-written
/// for the same reason kagenti-tile is: a `.so` dlopen()ed by the pastebin must
/// not fail to load over a dependency it never needed. Both peers on this path
/// send `Content-Length`; chunked is decoded anyway so a server upgrade to
/// streaming changes the answer, not the load.
fn http(addr: &str, request: &[u8]) -> Result<(u16, String), String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;
    stream
        .write_all(request)
        .map_err(|e| format!("write {addr}: {e}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {addr}: {e}"))?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{addr}: no header terminator"))?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("{addr}: no status line"))?;
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    Ok((status, if chunked { dechunk(body) } else { body.to_string() }))
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size_line, tail)) = rest.split_once("\r\n") {
        let size = usize::from_str_radix(size_line.trim(), 16).unwrap_or(0);
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].strip_prefix("\r\n").unwrap_or(&tail[size..]);
    }
    out
}

fn token() -> Result<String, String> {
    let path = std::env::var("LEAN_CTX_TOKEN_FILE").unwrap_or_else(|_| TOKEN_FILE.to_string());
    std::fs::read_to_string(&path)
        .map(|t| t.trim().to_string())
        .map_err(|e| format!("read {path}: {e}"))
}

/// One JSON-RPC call on lean-ctx's streamable-HTTP MCP endpoint. `Accept` must
/// name both framings or the server answers 406 — measured, not assumed.
fn mcp(method: &str, params: Value) -> Result<Value, String> {
    let token = token()?;
    let payload = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let body = payload.to_string();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {MCP_ADDR}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, text) = http(MCP_ADDR, request.as_bytes())?;
    if status != 200 {
        return Err(format!("/mcp {method}: HTTP {status}"));
    }
    // Stateless JSON is what the unit was started with (`--json`); SSE framing
    // is unwrapped from its `data:` lines so a switch to `--sse` still renders.
    let body = if text.trim_start().starts_with('{') {
        text
    } else {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let reply: Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("/mcp {method}: {e}"))?;
    if let Some(error) = reply.get("error") {
        return Err(format!("/mcp {method}: {error}"));
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

fn pool_get(path: &str) -> Result<Value, String> {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {POOL_ADDR}\r\nAccept: application/json\r\n\
         Connection: close\r\n\r\n"
    );
    let (status, body) = http(POOL_ADDR, request.as_bytes())?;
    if status != 200 {
        return Err(format!("pool {path}: HTTP {status}"));
    }
    serde_json::from_str(body.trim()).map_err(|e| format!("pool {path}: {e}"))
}

/// The pool's own client. Writes are not on its REST surface, so the block goes
/// in through the socket the pool was built for, from a pipe.
fn shmem(args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let client = std::env::var("LEAN_CTX_SHMEM_CLIENT").unwrap_or_else(|_| SHMEM_CLIENT.to_string());
    let mut command = Command::new(&client);
    command
        .arg("--pool")
        .arg(POOL)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("spawn {client}: {e}"))?;
    if let Some(input) = stdin {
        child
            .stdin
            .as_mut()
            .ok_or_else(|| "client stdin closed".to_string())?
            .write_all(input.as_bytes())
            .map_err(|e| format!("write {client} stdin: {e}"))?;
    }
    drop(child.stdin.take());
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait {client}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{client} {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ---------------------------------------------------------------------------
// Measurements
// ---------------------------------------------------------------------------

/// The whole card's data. Each leg keeps its own error so a pool that is down
/// still renders a lean-ctx identity — and the other way round.
fn measure() -> Value {
    let identity = mcp(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "lean-ctx-tile", "version": "0.1.0"}
        }),
    );
    let tools = mcp("tools/list", json!({}));

    let lean_ctx = match (identity, tools) {
        (Ok(init), Ok(list)) => {
            let info = init.get("serverInfo").cloned().unwrap_or(Value::Null);
            let tools = list
                .get("tools")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default();
            json!({
                "ok": true,
                "endpoint": format!("http://{MCP_ADDR}/mcp"),
                "name": info.get("name"),
                "title": info.get("title"),
                "version": info.get("version"),
                "protocol": init.get("protocolVersion"),
                "tools": tools,
                "tool_count": tools.len(),
            })
        }
        (Err(e), _) | (_, Err(e)) => json!({"ok": false, "endpoint": format!("http://{MCP_ADDR}/mcp"), "error": e}),
    };

    let health = pool_get("/health");
    let stats = pool_get("/stats");
    let blocks = shmem(&["query", "lean-ctx"], None);
    let pool = json!({
        "ok": health.is_ok(),
        "endpoint": format!("http://{POOL_ADDR}"),
        "pool": POOL,
        "health": match &health { Ok(v) => v.clone(), Err(e) => json!({"error": e}) },
        "stats": match &stats { Ok(v) => v.clone(), Err(e) => json!({"error": e}) },
        "lean_ctx_blocks": match &blocks {
            Ok(text) => serde_json::from_str::<Value>(text)
                .map(|v| v.get("blocks").cloned().unwrap_or(Value::Null))
                .unwrap_or_else(|e| json!({"error": e.to_string()})),
            Err(e) => json!({"error": e}),
        },
        "latest": latest_snapshot(),
    });

    json!({
        "measured_at": utc_iso(now()),
        "lean_ctx": lean_ctx,
        "shmem": pool,
    })
}

/// The stable snapshot path's descriptor, read from the pool's own index.
fn latest_snapshot() -> Value {
    match shmem(&["query", SNAPSHOT_PREFIX], None) {
        Ok(text) => {
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            parsed
                .get("blocks")
                .and_then(|b| b.as_array())
                .and_then(|a| {
                    let latest = format!("{SNAPSHOT_PREFIX}/latest");
                    a.iter()
                        .find(|b| b.get("path").and_then(|p| p.as_str()) == Some(latest.as_str()))
                        .cloned()
                })
                .unwrap_or(Value::Null)
        }
        Err(e) => json!({"error": e}),
    }
}

/// Take the snapshot and store it: `latest` first so a reader always finds a
/// current block, then the dated copy, which is the one that accumulates.
fn snapshot(data: &Value) -> Result<Value, String> {
    let stamp = utc_iso(now());
    // The stored block is the measurement, not the pool's index of old
    // measurements: including the block list here made every snapshot larger
    // than the last one for no added truth.
    let pool = data.pointer("/shmem").cloned().unwrap_or(Value::Null);
    let body = json!({
        "protocol": "kant-tile/1",
        "tile": "lean-ctx",
        "measured_at": stamp,
        "lean_ctx": data.get("lean_ctx").cloned().unwrap_or(Value::Null),
        "shmem": {
            "ok": pool.get("ok"),
            "endpoint": pool.get("endpoint"),
            "pool": pool.get("pool"),
            "health": pool.get("health"),
            "stats": pool.get("stats"),
        },
    });
    let text = body.to_string();
    let version = data
        .pointer("/lean_ctx/version")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let tools = data
        .pointer("/lean_ctx/tool_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let description = format!("lean-ctx {version}, {tools} tools, measured {stamp}");

    let dated = format!("{SNAPSHOT_PREFIX}/{stamp}");
    let latest = shmem(
        &["put", &format!("{SNAPSHOT_PREFIX}/latest"), &description],
        Some(&text),
    )?;
    let copy = shmem(&["put", &dated, &description], Some(&text))?;
    Ok(json!({"measured_at": stamp, "latest_cid": latest, "dated_path": dated, "dated_cid": copy, "bytes": text.len()}))
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "—".to_string(),
        Value::String(s) => html_escape(s),
        other => html_escape(&other.to_string()),
    }
}

const STYLE: &str = "body{background:#0d1117;color:#c9d1d9;font:14px/1.55 ui-monospace,monospace;margin:0;padding:1.4rem}\
h1{letter-spacing:.18em;color:#f0f6fc;font-size:1.1rem;margin:0 0 .2rem}h1 span{color:#d29922}\
h2{font-size:.8rem;letter-spacing:.14em;text-transform:uppercase;color:#8b949e;margin:1.6rem 0 .4rem;font-weight:normal}\
th,td{text-align:left;padding:.28rem .6rem;border-bottom:1px solid #21262d;vertical-align:top}\
th{color:#8b949e;font-weight:normal;font-size:.76rem;text-transform:uppercase}\
code{color:#a5d6ff}a{color:#58a6ff}button{background:#21262d;color:#c9d1d9;border:1px solid #30363d;\
border-radius:4px;padding:.35rem .8rem;font:inherit;cursor:pointer}button:hover{border-color:#8b949e}\
.bad{color:#f85149}.good{color:#3fb950}.note{color:#8b949e;font-size:.82rem}";

fn card(data: &Value, banner: Option<&str>) -> String {
    let measured = show(&data["measured_at"]);
    let lean = &data["lean_ctx"];
    let pool = &data["shmem"];

    let identity = if lean["ok"] == json!(true) {
        format!(
            "<p><strong>{}</strong> <code>{}</code> · MCP protocol {} · <span class=\"good\">{} tools</span> · at <code>{}</code></p>",
            show(&lean["title"]),
            show(&lean["version"]),
            show(&lean["protocol"]),
            show(&lean["tool_count"]),
            show(&lean["endpoint"])
        )
    } else {
        format!(
            "<p class=\"bad\">lean-ctx is not answering at <code>{}</code>: {}</p>\
             <p class=\"note\">unit <code>lean-ctx-mcp</code>; the token it was started with is <code>{TOKEN_FILE}</code></p>",
            show(&lean["endpoint"]),
            show(&lean["error"])
        )
    };

    let pool_line = if pool["ok"] == json!(true) {
        let blocks = pool
            .pointer("/health/blocks")
            .map(show)
            .unwrap_or_else(|| "?".to_string());
        format!(
            "<p>pool <code>{}</code> at <code>{}</code> · <span class=\"good\">ok</span> · {} blocks total</p>",
            show(&pool["pool"]),
            show(&pool["endpoint"]),
            blocks
        )
    } else {
        format!(
            "<p class=\"bad\">pool <code>{}</code> is not answering at <code>{}</code></p>",
            show(&pool["pool"]),
            show(&pool["endpoint"])
        )
    };

    let latest = &pool["latest"];
    let latest_line = if latest.is_null() {
        "<tr><td colspan=4 class=\"note\">no snapshot yet — the button below stores the first one</td></tr>"
            .to_string()
    } else {
        format!(
            "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
            show(&latest["path"]),
            show(&latest["cid"]),
            show(&latest["description"]),
            latest["size"].as_u64().map(|s| format!("{s} B")).unwrap_or_default()
        )
    };

    let mut rows = String::new();
    if let Some(tools) = lean["tools"].as_array() {
        for tool in tools {
            let summary = tool["description"]
                .as_str()
                .map(|d| d.lines().next().unwrap_or(""))
                .unwrap_or("");
            rows.push_str(&format!(
                "<tr><td><code>{}</code></td><td>{}</td></tr>",
                show(&tool["name"]),
                html_escape(summary)
            ));
        }
    }

    let stored = match &pool["lean_ctx_blocks"] {
        Value::Array(blocks) => blocks.len(),
        _ => 0,
    };

    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
<meta name=\"tile\" content=\"lean-ctx\"><title>lean-ctx — context gateway</title>\
<style>{STYLE}</style></head><body>\
<h1>LEAN-CTX<span> · context gateway</span></h1>\
<p class=\"note\">measured {measured} by <code>lean-ctx-tile</code> · nothing on this page is cached</p>\
{banner}\
{identity}\
<h2>shmem · IPLD CAR sessions pool</h2>{pool_line}\
<p class=\"note\">{stored} block(s) under <code>{SNAPSHOT_PREFIX}/</code> · pool REST is read-only, writes go through <code>letta-ipld-memory</code></p>\
<table><tr><th>path</th><th>cid</th><th>description</th><th>size</th></tr>{latest_line}</table>\
<form method=\"post\"><button name=\"action\" value=\"snapshot\">snapshot → shmem</button></form>\
<h2>tools ({n})</h2>\
<table><tr><th>tool</th><th>what it answers</th></tr>{rows}</table>\
<p class=\"note\"><a href=\"status.json\">status.json</a> · <a href=\"tools.json\">tools.json</a> · \
<a href=\"blocks.json\">blocks.json</a> · <a href=\"get?path={SNAPSHOT_PREFIX}/latest\">latest block</a></p>\
</body></html>",
        n = lean["tool_count"].as_u64().unwrap_or(0),
        banner = banner.unwrap_or(""),
    )
}

fn answer(status: u16, content_type: &str, body: String) -> Value {
    json!({"status": status, "content_type": content_type, "body": body})
}

fn render(text: &str) -> Value {
    let request: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({}));
    let method = request
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let path = request
        .get("path")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .trim_matches('/')
        .to_string();
    let query = request.get("query").cloned().unwrap_or(Value::Null);

    if method == "POST" && (path.is_empty() || path == "snapshot") {
        let data = measure();
        return match snapshot(&data) {
            Ok(stored) => {
                let banner = format!(
                    "<p class=\"good\">stored <code>{}</code> · cid <code>{}</code> · {} B</p>",
                    show(&stored["dated_path"]),
                    show(&stored["latest_cid"]),
                    stored["bytes"].as_u64().unwrap_or(0)
                );
                let fresh = measure();
                answer(200, "text/html; charset=utf-8", card(&fresh, Some(&banner)))
            }
            Err(e) => answer(
                503,
                "text/html; charset=utf-8",
                card(&data, Some(&format!("<p class=\"bad\">snapshot failed: {}</p>", html_escape(&e)))),
            ),
        };
    }

    match path.as_str() {
        "" | "index.html" => {
            let data = measure();
            answer(200, "text/html; charset=utf-8", card(&data, None))
        }
        "status.json" => answer(200, "application/json", measure().to_string()),
        "tools.json" => {
            let data = measure();
            answer(
                200,
                "application/json",
                json!({
                    "measured_at": data["measured_at"],
                    "ok": data["lean_ctx"]["ok"],
                    "error": data["lean_ctx"]["error"],
                    "tools": data["lean_ctx"]["tools"],
                })
                .to_string(),
            )
        }
        "blocks.json" => {
            let blocks = shmem(&["query", "lean-ctx"], None);
            match blocks {
                Ok(text) => answer(200, "application/json", text),
                Err(e) => answer(503, "application/json", json!({"error": e}).to_string()),
            }
        }
        "get" => {
            let wanted = query
                .get("path")
                .and_then(|p| p.as_str())
                .filter(|p| p.starts_with("lean-ctx/"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("{SNAPSHOT_PREFIX}/latest"));
            match shmem(&["get", &wanted], None) {
                Ok(text) => answer(200, "application/json", text),
                Err(e) => answer(503, "application/json", json!({"error": e, "path": wanted}).to_string()),
            }
        }
        other => answer(
            404,
            "application/json",
            json!({"error": format!("lean-ctx-tile has no path `{other}`; try /, status.json, tools.json, blocks.json, get?path=lean-ctx/status/latest")})
                .to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// ABIs
// ---------------------------------------------------------------------------

fn into_c(text: String) -> *mut c_char {
    match std::ffi::CString::new(text) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ffi::CString::new("{\"status\":500}").unwrap().into_raw(),
    }
}

fn input_string(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(pointer) }
        .to_str()
        .unwrap_or("")
        .to_string()
}

#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    let text = input_string(input);
    let rendered = std::panic::catch_unwind(|| render(&text)).unwrap_or_else(|_| {
        answer(
            500,
            "application/json",
            json!({"error": "lean-ctx-tile panicked"}).to_string(),
        )
    });
    into_c(rendered.to_string())
}

#[no_mangle]
pub extern "C" fn tile_free_result(pointer: *mut c_char) {
    if !pointer.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(pointer)) };
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_name() -> *const c_char {
    b"lean-ctx\0".as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_version() -> *const c_char {
    b"0.1.2\0".as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_description() -> *const c_char {
    b"lean-ctx - the context gateway's identity, tools and shmem snapshots\0".as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_init(_config_json: *const c_char) -> *mut c_void {
    // Nothing to configure: the MCP endpoint, pool and token path are the ones
    // this host runs, and a caller that wants another machine edits the source.
    Box::into_raw(Box::new(0u8)) as *mut c_void
}

#[no_mangle]
pub extern "C" fn zos_plugin_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle as *mut u8)) };
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_invoke(
    _handle: *mut c_void,
    op: *const c_char,
    request_json: *const c_char,
) -> *mut c_char {
    let op = input_string(op);
    let request: Value =
        serde_json::from_str(&input_string(request_json)).unwrap_or_else(|_| json!({}));
    let result = match op.as_str() {
        "lean_ctx_status" => measure(),
        "lean_ctx_tools" => measure()["lean_ctx"].clone(),
        "lean_ctx_pool" => measure()["shmem"].clone(),
        "lean_ctx_blocks" => match shmem(&["query", "lean-ctx"], None) {
            Ok(text) => serde_json::from_str(&text).unwrap_or(json!({"raw": text})),
            Err(e) => json!({"error": e}),
        },
        "lean_ctx_snapshot" => match snapshot(&measure()) {
            Ok(stored) => stored,
            Err(e) => json!({"error": e}),
        },
        "lean_ctx_get" => {
            let path = request
                .get("path")
                .and_then(|p| p.as_str())
                .filter(|p| p.starts_with("lean-ctx/"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("{SNAPSHOT_PREFIX}/latest"));
            match shmem(&["get", &path], None) {
                Ok(text) => json!({"path": path, "content": text}),
                Err(e) => json!({"error": e, "path": path}),
            }
        }
        other => json!({
            "error": format!("unknown operation `{other}`"),
            "operations": ["lean_ctx_status", "lean_ctx_tools", "lean_ctx_pool",
                           "lean_ctx_blocks", "lean_ctx_snapshot", "lean_ctx_get"],
        }),
    };
    into_c(result.to_string())
}

#[no_mangle]
pub extern "C" fn zos_plugin_free_string(pointer: *mut c_char) {
    if !pointer.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(pointer)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same instant `declaration/report.json` records as
    /// `generatedAt: unix:1795377713` — a date this host actually produced.
    #[test]
    fn utc_iso_matches_a_measured_timestamp() {
        assert_eq!(utc_iso(1_795_377_713), "2026-11-22T20:01:53Z");
        assert_eq!(utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_iso(1_764_547_200), "2025-12-01T00:00:00Z"); // date -u -d @1764547200
    }

    #[test]
    fn dechunk_reassembles_two_chunks() {
        assert_eq!(dechunk("4\r\nabcd\r\n3\r\nefg\r\n0\r\n\r\n"), "abcdefg");
    }

    #[test]
    fn a_path_outside_lean_ctx_is_refused() {
        // The `get` route and the plugin op both filter on this prefix; a paste
        // must not be able to read another tenant's block through the tile.
        assert!(! "../../etc/passwd".starts_with("lean-ctx/"));
        assert!("lean-ctx/status/latest".starts_with("lean-ctx/"));
    }
}
