//! kagenti-tile — the agent plane's control plane, as a ZOS plugin and a tile.
//!
//! Two ABIs, one library, exactly as `tiles/harbormaster-tile` does it:
//!
//!   tile:   `tile_ping() -> 1`, `tile_render(request_json) -> json`
//!   plugin: `zos_plugin_init/invoke/destroy/free_string`, where
//!           `zos_plugin_invoke(handle, op, request)` answers one operation.
//!
//! What it reads is kagenti-native's own API — nothing is cached, nothing is
//! written. The tile is the read side of the control plane: `/tile/kagenti/`
//! shows the namespaces, the agents in each and the status the daemon reports,
//! and `fleet.json` hands back the same data without the HTML.
//!
//! WHERE THE CONTROL PLANE IS
//!   `127.0.0.1:8480` is the host daemon. Each harbour has its own instance on
//!   its granted door (the ci harbour is `127.64.2.1:8413`), and since the jails
//!   share the host's network namespace those are reachable from here with no
//!   hops: `?addr=127.64.2.1:8413` (or `{"addr": …}` in a request) reads that
//!   harbour's plane instead. The default is the host's, so a mount that says
//!   nothing gets the machine's own agent plane.
//!
//! WHY NO CLIENT CRATE
//!   The API is three GETs of JSON on loopback. Linking the daemon's own client
//!   would make a tile that cannot load when the daemon's tree moves; a socket
//!   and serde_json keep the tile loadable while the plane is down, which is
//!   when a tile is most useful — it can say the plane is down.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::raw::{c_char, c_void};
use std::time::Duration;

use serde_json::{json, Value};

const DEFAULT_ADDR: &str = "127.0.0.1:8480";
const TIMEOUT: Duration = Duration::from_millis(1500);

// ---------------------------------------------------------------------------
// The control plane, read over loopback
// ---------------------------------------------------------------------------

/// One GET, `Connection: close`, body only. A hand-written read is enough here:
/// the daemon answers loopback JSON, and a tile that pulls a whole HTTP client
/// into a `.so` the pastebin dlopen()s is a tile that fails to load for a
/// dependency it never needed.
fn get_json(addr: &str, path: &str) -> Result<Value, String> {
    let mut stream =
        TcpStream::connect(addr).map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write {path}: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {path}: {e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{path}: no header terminator"))?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("{path}: no status line"))?;
    if status != 200 {
        return Err(format!("{path}: HTTP {status}"));
    }
    // Chunked responses are not used by the daemon, but a body that starts with
    // the chunk size and contains the JSON must not be reported as "parse
    // error" for a reason nobody can see, so fall back to the first '{'.
    let body = body.trim();
    let body = match body.find('{') {
        Some(i) if !body.starts_with('{') => &body[i..],
        _ => body,
    };
    serde_json::from_str(body).map_err(|e| format!("{path}: {e}"))
}

fn namespaces(addr: &str) -> Result<Value, String> {
    get_json(addr, "/apis/kagenti/v1/namespaces")
}

fn agents(addr: &str, namespace: &str) -> Result<Value, String> {
    get_json(
        addr,
        &format!("/apis/kagenti/v1/namespaces/{namespace}/agents"),
    )
}

/// Every namespace with its agents, as one object. The daemon's own list shape
/// is `{"namespaces": ["default", …]}`, but a plane with one namespace has been
/// seen to answer a bare array, so both are accepted — a tile that renders
/// nothing because the daemon was tidier than expected is worse than a lenient
/// read.
fn fleet(addr: &str) -> Result<Value, String> {
    let listing = namespaces(addr)?;
    let names: Vec<String> = match &listing {
        Value::Object(map) => map
            .get("namespaces")
            .and_then(|n| n.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };

    let mut out = Vec::new();
    for ns in names {
        let listed = agents(addr, &ns).unwrap_or_else(|e| json!({"error": e}));
        out.push(json!({"namespace": ns, "agents": listed}));
    }
    Ok(json!({"addr": addr, "harbours": out}))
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

fn page(addr: &str, fleet: &Value) -> String {
    let mut rows = String::new();
    let mut count = 0usize;
    if let Some(harbours) = fleet.get("harbours").and_then(|h| h.as_array()) {
        for h in harbours {
            let ns = h.get("namespace").and_then(|n| n.as_str()).unwrap_or("?");
            let listed = h.get("agents").cloned().unwrap_or(Value::Null);
            // kagenti-native answers a namespaced list as `{"items": [...]}`
            // (k8s-shaped). Reading only `agents` or a bare array is why the
            // table showed the namespace with an empty agent cell while
            // fleet.json carried the agent.
            let list = listed
                .get("items")
                .and_then(|a| a.as_array())
                .or_else(|| listed.get("agents").and_then(|a| a.as_array()))
                .or_else(|| listed.as_array());
            match list {
                Some(agents) if !agents.is_empty() => {
                    for a in agents {
                        count += 1;
                        let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                        let status = a
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("declared");
                        rows.push_str(&format!(
                            "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                            html_escape(ns),
                            html_escape(name),
                            html_escape(status)
                        ));
                    }
                }
                _ => rows.push_str(&format!(
                    "<tr><td>{}</td><td colspan=2><em>{}</em></td></tr>",
                    html_escape(ns),
                    match listed.get("error").and_then(|e| e.as_str()) {
                        Some(e) => html_escape(e),
                        None => "no agents".to_string(),
                    }
                )),
            }
        }
    }
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
<meta name=\"tile\" content=\"kagenti\"><title>kagenti — the agent plane</title>\
<style>body{{background:#0d1117;color:#c9d1d9;font:14px/1.55 ui-monospace,monospace;margin:0;padding:1.4rem}}\
h1{{letter-spacing:.18em;color:#f0f6fc}}h1 span{{color:#d29922}}\
th,td{{text-align:left;padding:.3rem .6rem;border-bottom:1px solid #21262d}}\
th{{color:#8b949e;font-weight:normal;font-size:.78rem;text-transform:uppercase}}\
code{{color:#a5d6ff}}</style></head><body>\
<h1>KAGENTI<span> · agent plane</span></h1>\
<p>control plane at <code>{addr}</code> &middot; {count} agent(s) in {n} namespace(s) &middot; <a href=\"fleet.json\">fleet.json</a></p>\
<table><tr><th>namespace</th><th>agent</th><th>status</th></tr>{rows}</table>\
</body></html>",
        addr = html_escape(addr),
        n = fleet
            .get("harbours")
            .and_then(|h| h.as_array())
            .map(|a| a.len())
            .unwrap_or(0),
        rows = rows,
        count = count,
    )
}

// ---------------------------------------------------------------------------
// The tile ABI
// ---------------------------------------------------------------------------

fn answer(status: u16, content_type: &str, body: String) -> Value {
    json!({"status": status, "content_type": content_type, "body": body})
}

fn addr_from(request: &Value) -> String {
    // Two callers, two shapes: the mount hands a URL's parameters in `query`
    // (`?addr=…` therefore arrives as query.addr), while a plugin caller that
    // already knows the address puts it at the top level. Reading only the top
    // level is why `?addr=` silently rendered the host plane instead.
    let top = request.get("addr").and_then(|a| a.as_str());
    let query = request
        .get("query")
        .and_then(|q| q.get("addr"))
        .and_then(|a| a.as_str());
    top.or(query)
        .filter(|a| !a.is_empty())
        .unwrap_or(DEFAULT_ADDR)
        .to_string()
}

fn render(text: &str) -> Value {
    let request: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({}));
    let path = request
        .get("path")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .trim_matches('/')
        .to_string();
    let addr = addr_from(&request);

    match path.as_str() {
        "" | "index.html" => match fleet(&addr) {
            Ok(fleet) => answer(200, "text/html; charset=utf-8", page(&addr, &fleet)),
            Err(e) => answer(
                503,
                "text/html; charset=utf-8",
                format!(
                    "<!DOCTYPE html><html><body style=\"background:#0d1117;color:#c9d1d9;\
font:14px ui-monospace,monospace;padding:1.4rem\"><h1>kagenti</h1>\
<p>the control plane at <code>{}</code> is not answering: {}</p>\
<p>The unit is <code>kagenti-daemon</code> (host) or <code>kagenti-&lt;name&gt;</code> (a harbour).</p>\
</body></html>",
                    html_escape(&addr),
                    html_escape(&e)
                ),
            ),
        },
        "fleet.json" => match fleet(&addr) {
            Ok(fleet) => answer(200, "application/json", fleet.to_string()),
            Err(e) => answer(503, "application/json", json!({"error": e}).to_string()),
        },
        _ => answer(
            404,
            "application/json",
            json!({"error": format!("kagenti-tile has no path `{path}`; try /, /fleet.json")})
                .to_string(),
        ),
    }
}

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
    let rendered = std::panic::catch_unwind(|| render(&text))
        .unwrap_or_else(|_| answer(500, "application/json", json!({"error": "kagenti-tile panicked"}).to_string()));
    into_c(rendered.to_string())
}

#[no_mangle]
pub extern "C" fn tile_free_result(pointer: *mut c_char) {
    if !pointer.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(pointer)) };
    }
}

// ---------------------------------------------------------------------------
// The ZOS plugin ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn zos_plugin_name() -> *const c_char {
    b"kagenti\0".as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_version() -> *const c_char {
    b"0.1.0\0".as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_description() -> *const c_char {
    b"kagenti - namespaces, agents and status read from kagenti-native\0".as_ptr() as *const c_char
}

/// The config is `{"addr":"127.0.0.1:8480"}`; a config that names nothing keeps
/// the host plane. The handle is a leaked String so `destroy` has something to
/// free and two mounts with different addresses cannot share state.
#[no_mangle]
pub extern "C" fn zos_plugin_init(config_json: *const c_char) -> *mut c_void {
    let config: Value = serde_json::from_str(&input_string(config_json)).unwrap_or_else(|_| json!({}));
    let addr = addr_from(&config);
    Box::into_raw(Box::new(addr)) as *mut c_void
}

#[no_mangle]
pub extern "C" fn zos_plugin_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle as *mut String)) };
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_invoke(
    handle: *mut c_void,
    op: *const c_char,
    request_json: *const c_char,
) -> *mut c_char {
    let addr = if handle.is_null() {
        DEFAULT_ADDR.to_string()
    } else {
        unsafe { (*(handle as *const String)).clone() }
    };
    let op = input_string(op);
    let request: Value =
        serde_json::from_str(&input_string(request_json)).unwrap_or_else(|_| json!({}));
    // A request that names an address wins over the one the handle carries: the
    // handle is the mount's default, the request is what this call is about.
    let addr = match request.get("addr").and_then(|a| a.as_str()).filter(|a| !a.is_empty()) {
        Some(a) => a.to_string(),
        None => addr,
    };
    let namespace = request
        .get("namespace")
        .and_then(|n| n.as_str())
        .unwrap_or("default");

    let result = match op.as_str() {
        "kagenti_health" => json!({"addr": addr, "answers": TcpStream::connect(&addr).is_ok()}),
        "kagenti_namespaces" => match namespaces(&addr) {
            Ok(v) => v,
            Err(e) => json!({"error": e}),
        },
        "kagenti_agents" => match agents(&addr, namespace) {
            Ok(v) => v,
            Err(e) => json!({"error": e}),
        },
        "kagenti_fleet" => match fleet(&addr) {
            Ok(v) => v,
            Err(e) => json!({"error": e}),
        },
        other => json!({"error": format!("unknown operation `{other}`"),
                         "operations": ["kagenti_health", "kagenti_namespaces", "kagenti_agents", "kagenti_fleet"]}),
    };
    into_c(result.to_string())
}

#[no_mangle]
pub extern "C" fn zos_plugin_free_string(pointer: *mut c_char) {
    if !pointer.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(pointer)) };
    }
}
