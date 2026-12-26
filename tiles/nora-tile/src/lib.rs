//! nora-tile — the crate registry, as a ZOS tile.
//!
//! nora was a built-in plugin of ten lines of buttons and four actions that all
//! answered "nora registry actions disabled: no shell-out allowed", while the
//! only real reading of the registry lived inside gitmaster. A plugin that
//! cannot answer is not onboarded; this one is a `.so` like vendormod, so the
//! same file is a mount (`/tile/nora`) and a plugin (`/plugins`), discovered
//! from `TILES_DIR` under the name in `[lib] name = "nora"`.
//!
//! What it measures, and the distinction it exists for: `/health` says the
//! registry is answering, but nora's own config still carries
//! `[cargo] proxy = "https://crates.io"`, so a build is *cached*, not
//! offline-pure. The served index config cannot show that — it is what the
//! proxy hands the client — so purity is read from the file on disk and the
//! status is `warn` while the proxy stands.
//!
//! Paths:
//!
//!   - `""` / `/`            the registry: health, registries, purity, cache
//!   - `/crate/<name>`       one crate: does the index hold a document, versions
//!   - `?format=json`        either page, as JSON
//!
//! Nothing here writes. Three loopback GETs and one config file, cached for a
//! few seconds.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

pub mod http;
pub mod registry;

use registry::{CrateDoc, Report};

/// How long a measurement is reused before the registry is asked again.
const CACHE_TTL: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// The tile ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn tile_render(input: *const std::os::raw::c_char) -> *mut std::os::raw::c_char {
    let text = if input.is_null() {
        String::new()
    } else {
        match unsafe { std::ffi::CStr::from_ptr(input) }.to_str() {
            Ok(text) => text.to_string(),
            Err(_) => String::new(),
        }
    };

    let answer = std::panic::catch_unwind(|| render(&text))
        .unwrap_or_else(|_| error(500, "nora dropped the registry"));

    let answer = serde_json::to_string(&answer).unwrap_or_else(|_| {
        "{\"status\":500,\"content_type\":\"text/plain; charset=utf-8\",\"body\":\"serialise failed\\n\"}"
            .to_string()
    });

    std::ffi::CString::new(answer.replace('\0', ""))
        .map(|owned| owned.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn tile_free_result(pointer: *mut std::os::raw::c_char) {
    if !pointer.is_null() {
        drop(std::ffi::CString::from_raw(pointer));
    }
}

// ---------------------------------------------------------------------------
// Request, response, cache
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct Request {
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Serialize)]
struct Response {
    status: u16,
    content_type: &'static str,
    body: String,
}

fn html(body: String) -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body,
    }
}

fn json_response(value: &serde_json::Value) -> Response {
    Response {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string()),
    }
}

fn error(status: u16, message: &str) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8",
        body: format!("{message}\n"),
    }
}

fn cached() -> &'static Mutex<Option<(Instant, Report)>> {
    static CELL: OnceLock<Mutex<Option<(Instant, Report)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn report() -> Report {
    if let Ok(cache) = cached().lock() {
        if let Some((at, measured)) = cache.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return measured.clone();
            }
        }
    }
    let measured = registry::measure();
    if let Ok(mut cache) = cached().lock() {
        *cache = Some((Instant::now(), measured.clone()));
    }
    measured
}

fn render(input: &str) -> Response {
    let request: Request = serde_json::from_str(input).unwrap_or_default();
    let path = request.path.trim_matches('/').to_string();
    let wants_json = request
        .query
        .get("format")
        .is_some_and(|format| format == "json");

    // `/crate/<name>` — the one question the registry's own UI cannot answer
    // without a shell-out: does cargo find a document for this crate.
    if let Some(name) = path.strip_prefix("crate/") {
        let measured = report();
        let doc = registry::crate_doc(&measured.base, name);
        return match wants_json {
            true => json_response(&crate_json(&doc)),
            false => html(shell(&format!("crate {name}"), &crate_html(&measured, &doc))),
        };
    }

    let measured = report();
    if wants_json {
        return json_response(&index_json(&measured));
    }

    match path.as_str() {
        "" | "/" | "index.html" => html(shell(&measured.base.clone(), &index_html(&measured))),
        _ => error(404, "no such page: / and /crate/<name>"),
    }
}

fn index_json(measured: &Report) -> serde_json::Value {
    json!({
        "protocol": "kant-tile/1",
        "tile": "nora",
        "measured": measured.health.is_some(),
        "base": measured.base,
        "status": measured.status(),
        "headline": measured.headline(),
        "version": measured.version(),
        "health_error": measured.health_error,
        "uptime_seconds": measured.health.as_ref().map(|health| health.uptime_seconds),
        "storage": measured.health.as_ref().map(|health| json!({
            "backend": health.storage.backend,
            "reachable": health.storage.reachable,
            "total_size_bytes": health.storage.total_size_bytes,
        })),
        "registries": measured.health.as_ref().map(|health| health.registries.clone()),
        "registries_ok": measured.registries_ok(),
        "purity": match &measured.purity {
            registry::Purity::OfflinePure => "offline-pure".to_string(),
            registry::Purity::Proxied(url) => format!("proxied:{url}"),
            registry::Purity::NoConfig => "unknown".to_string(),
        },
        "purity_note": measured.purity_note(),
        "config_path": measured.config_path,
        "client_index_config": measured.client_config,
        "counters": measured.counters.iter().map(|(registry, result, count)| json!({
            "registry": registry,
            "result": result,
            "count": count,
        })).collect::<Vec<_>>(),
        "counters_error": measured.counters_error,
    })
}

fn crate_json(doc: &CrateDoc) -> serde_json::Value {
    json!({
        "protocol": "kant-tile/1",
        "tile": "nora",
        "crate": doc.name,
        "indexed": doc.present(),
        "index_status": doc.status,
        "versions": doc.versions.iter().map(|version| json!({
            "vers": version.vers,
            "yanked": version.yanked,
        })).collect::<Vec<_>>(),
        "latest": doc.latest().map(|version| version.vers.clone()),
        "error": doc.error,
    })
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn lamp(kind: &str, label: &str) -> String {
    format!("<span class=\"lamp {kind}\" title=\"{label}\"></span>")
}

const STYLE: &str = "\
body{font:14px/1.5 ui-monospace,SFMono-Regular,monospace;background:#0b0d10;color:#d7dde5;margin:0;padding:24px}
h1{font-size:1.35em;margin:0 0 4px} h1 .sub{color:#6c7a89;font-size:.7em;font-weight:400}
h2{font-size:1em;letter-spacing:.12em;text-transform:uppercase;color:#8fa6bb;margin:28px 0 8px}
a{color:#6fd3ff;text-decoration:none} a:hover{text-decoration:underline}
table{border-collapse:collapse;width:100%;margin:6px 0 0}
th,td{text-align:left;padding:4px 8px;border-bottom:1px solid #1c2229;vertical-align:top}
th{color:#7f8fa2;font-weight:400;font-size:.85em;text-transform:uppercase;letter-spacing:.08em}
code,.mono{color:#9fe6a0;word-break:break-all}
.lamp{display:inline-block;width:9px;height:9px;border-radius:50%;margin-right:7px;vertical-align:1px;background:#556}
.lamp.up{background:#4be07a;box-shadow:0 0 7px #4be07a}
.lamp.warn{background:#f2c14e;box-shadow:0 0 7px #f2c14e}
.lamp.down{background:#f2545b;box-shadow:0 0 7px #f2545b}
.lamp.gone{background:#3a3f47}
.fact{color:#8b98a7} .fact b{color:#d7dde5;font-weight:400}
.note{color:#8b98a7;border-left:2px solid #2a3542;padding-left:10px;margin:10px 0}
.yes{color:#4be07a} .no{color:#f2545b} .unk{color:#7f8fa2}
.directive{font-size:1.05em;color:#f2c14e;border:1px solid #3a3320;background:#14120c;padding:10px 12px;margin:12px 0}
";

fn shell(subtitle: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>nora</title><style>{}</style></head>\n<body><h1>NORA <span class=\"sub\">{}</span></h1>\n{}\n<p class=\"note\">read-only: three loopback GETs and one config file; measured again every {} s</p>\n</body></html>",
        STYLE,
        esc(subtitle),
        body,
        CACHE_TTL.as_secs()
    )
}

fn rows(headers: &[&str], body: String) -> String {
    let mut out = String::from("<table><thead><tr>");
    for header in headers {
        out.push_str(&format!("<th>{}</th>", esc(header)));
    }
    out.push_str("</tr></thead><tbody>");
    out.push_str(&body);
    out.push_str("</tbody></table>");
    out
}

fn status_label(measured: &Report) -> &'static str {
    match measured.status() {
        "up" => "up",
        "down" => "down",
        _ => "degraded",
    }
}

fn index_html(measured: &Report) -> String {
    let mut out = format!(
        "<p>{}<b>{}</b></p>\n",
        lamp(measured.status(), status_label(measured)),
        esc(&measured.headline())
    );

    if measured.health.is_none() {
        out.push_str(&format!(
            "<div class=\"directive\">no measurement: {}</div>\n",
            esc(measured.health_error.as_deref().unwrap_or("nora did not answer"))
        ));
        return out;
    }

    // Purity is the claim this tile exists to keep honest: healthy is not pure.
    out.push_str(&format!(
        "<div class=\"directive\">purity: {}</div>\n",
        esc(&measured.purity_note())
    ));

    let health = measured.health.as_ref().expect("checked above");
    out.push_str(&format!(
        "<p class=\"fact\">nora <b>{}</b> · {} registries · storage <b>{}</b> ({} bytes) · uptime <b>{} s</b></p>",
        esc(measured.version()),
        health.registries.len(),
        esc(&health.storage.backend),
        health.storage.total_size_bytes,
        health.uptime_seconds
    ));

    out.push_str("<h2>registries</h2>");
    let mut body = String::new();
    for (name, state) in &health.registries {
        let kind = if state == "ok" { "up" } else { "warn" };
        body.push_str(&format!(
            "<tr><td class=\"mono\">{}</td><td>{} {}</td></tr>",
            esc(name),
            lamp(kind, state),
            esc(state)
        ));
    }
    out.push_str(&rows(&["registry", "state"], body));

    out.push_str("<h2>cache</h2>");
    match (&measured.counters_error, measured.counters.is_empty()) {
        (Some(error), true) => out.push_str(&format!(
            "<p class=\"unk\">counters unreadable: {}</p>",
            esc(error)
        )),
        (_, true) => out.push_str(
            "<p class=\"unk\">no <code>nora_cache_requests_total</code> samples: nothing cached yet</p>",
        ),
        _ => {
            let mut body = String::new();
            for (registry, result, count) in &measured.counters {
                body.push_str(&format!(
                    "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td></tr>",
                    esc(registry),
                    esc(result),
                    count
                ));
            }
            out.push_str(&rows(&["registry", "result", "count"], body));
        }
    }

    out.push_str("<h2>client</h2>");
    let mut body = String::new();
    if let Some(config) = &measured.client_config {
        body.push_str(&format!(
            "<tr><td class=\"mono\">/cargo/index/config.json</td><td>{}</td></tr>",
            esc(config)
        ));
    }
    body.push_str(&format!(
        "<tr><td class=\"mono\">config file</td><td>{}</td></tr>",
        match &measured.config_path {
            Some(path) => format!("<code>{}</code>", esc(path)),
            None => "<span class=\"unk\">none readable on this host</span>".to_string(),
        }
    ));
    body.push_str(
        "<tr><td class=\"mono\">/crate/&lt;name&gt;</td><td><a href=\"crate/serde\">crate/serde</a> — does the index hold a document</td></tr>",
    );
    out.push_str(&rows(&["surface", "value"], body));

    out.push_str(
        "<p class=\"note\">the served index config is what the proxy hands a client, so it cannot show \
         whether resolution stops at nora; purity is read from the config file on disk instead</p>",
    );
    out
}

fn crate_html(measured: &Report, doc: &CrateDoc) -> String {
    let mut out = String::new();
    let state = if doc.present() {
        "up"
    } else if doc.status == Some(404) {
        "gone"
    } else {
        "unknown"
    };
    let summary = match (doc.status, &doc.error) {
        (_, Some(error)) => format!("could not ask: {error}"),
        (Some(200), _) if doc.versions.is_empty() => {
            "the index answered 200 with no parseable versions".to_string()
        }
        (Some(200), _) => format!(
            "{} version{}, latest {}",
            doc.versions.len(),
            if doc.versions.len() == 1 { "" } else { "s" },
            doc.latest().map(|v| v.vers.as_str()).unwrap_or("none unyanked")
        ),
        (Some(status), _) => format!("index answered {status}"),
        (None, _) => "no answer".to_string(),
    };
    out.push_str(&format!(
        "<p>{}<b>{}</b> · {}</p>\n",
        lamp(state, state),
        esc(&doc.name),
        esc(&summary)
    ));
    out.push_str(&format!(
        "<p class=\"fact\">asked <code>{}/cargo/index/{}</code></p>",
        esc(&measured.base),
        esc(&registry::index_path(&doc.name))
    ));

    if !doc.versions.is_empty() {
        let mut body = String::new();
        for version in doc.versions.iter().rev().take(20) {
            body.push_str(&format!(
                "<tr><td class=\"mono\">{}</td><td>{}</td></tr>",
                esc(&version.vers),
                if version.yanked {
                    "<span class=\"no\">yanked</span>"
                } else {
                    "<span class=\"yes\">installable</span>"
                }
            ));
        }
        out.push_str(&rows(&["version", "state"], body));
    }
    out.push_str("<p class=\"note\">a 404 here is not a nora outage: the index answered, and the crate is absent</p>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> serde_json::Value {
        let response = render(input);
        assert_eq!(response.status, 200, "body: {}", response.body);
        serde_json::from_str(&response.body).expect("valid json")
    }

    #[test]
    fn the_index_states_the_purity_it_can_prove() {
        let value = parse(r#"{"protocol":"kant-tile/1","path":"/","query":{"format":"json"}}"#);
        assert_eq!(value["tile"], "nora");
        // Whatever the host says, the two must agree: `up` only with no proxy.
        assert_eq!(
            value["status"] == "up",
            value["purity"] == "offline-pure",
            "status {} with purity {}",
            value["status"],
            value["purity"]
        );
        assert!(value["registries_ok"].is_array());
    }

    #[test]
    fn a_crate_page_reads_the_index_rather_than_guessing() {
        let value = parse(r#"{"protocol":"kant-tile/1","path":"/crate/serde","query":{"format":"json"}}"#);
        assert_eq!(value["crate"], "serde");
        assert!(value["indexed"].is_boolean());
        assert!(value["versions"].is_array());
    }

    #[test]
    fn a_traversal_is_refused_before_the_network() {
        let value = parse(r#"{"protocol":"kant-tile/1","path":"/crate/..%2Fetc","query":{"format":"json"}}"#);
        assert_eq!(value["indexed"], false);
        assert!(value["error"].as_str().unwrap().contains("not a crate name"));
    }

    #[test]
    fn an_unknown_page_is_a_404_not_a_blank_registry() {
        let response = render(r#"{"protocol":"kant-tile/1","path":"/nope","query":{}}"#);
        assert_eq!(response.status, 404);
    }
}
