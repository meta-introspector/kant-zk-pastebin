//! pipeline-tile — pipelight pipelines as a zos plugin.
//!
//! One crate, three surfaces that are the same measurement:
//!
//!   - the **tile** (`tile_render`, this file): what the pipelines are and what
//!     their last runs did, read from `pipelight.toml` and `.pipelight/logs`;
//!   - the **CLI** (`src/bin/pipeline.rs`, `pipeline ls|status|logs|run`): the
//!     same data in a terminal, and the way to start a run without a browser;
//!   - the **service** (`src/service.rs`, `pipeline serve`): the only process
//!     that starts a pipeline, with an allowlist that a request cannot widen.
//!
//! The tile never spawns anything. Its Run button POSTs here, and this file
//! forwards that one call to the service; when the service is not running the
//! answer names the address it tried and the command that would start it, which
//! is more useful than a button that silently does nothing.
//!
//! Why the status is not simply pipelight's word: pipelight leaves a run marked
//! `running` when its process died — 95 of 110 stored documents on this host say
//! `running`, and at most one can be. A run whose pid is gone is `stale`.
//!
//! Paths:
//!
//!   - `""` / `/`             the nora publishers, with last-run state
//!                             (`?all=1` for every declared pipeline)
//!   - `/pipeline/<name>`     one pipeline: steps, timings, output tail
//!   - `/logs/<name>`         the tail alone, as text
//!   - `/run/<name>` (POST)   start it through the service
//!   - `?format=json`         any page, as data

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

pub mod api;
pub mod model;
pub mod service;

/// Where the repository with `pipelight.toml` and `.pipelight/` is. The service
/// and the tile must agree on it, so it is one variable with one default.
pub fn root() -> PathBuf {
    PathBuf::from(
        std::env::var("PIPELIGHT_ROOT")
            .unwrap_or_else(|_| "/mnt/data3/kant/pastebin-tiles-prod".to_string()),
    )
}

/// `pipelight` on this host is not on PATH for the service user; the store path
/// the host's own docs hand out is the default, and `PIPELIGHT_BIN` overrides.
pub fn pipelight_bin() -> PathBuf {
    PathBuf::from(
        std::env::var("PIPELIGHT_BIN").unwrap_or_else(|_| {
            "/nix/store/lxaracwc4gcjchzzlpirk330pc586iyq-pipelight-0.10.1/bin/pipelight".to_string()
        }),
    )
}

/// The mount's own path, for links out of the tile. `BASE_PATH` is what the host
/// serves under (empty on loopback, `/pastebin` behind nginx).
pub fn prefix() -> String {
    if let Ok(explicit) = std::env::var("PIPELINE_TILE_PATH") {
        return explicit.trim_end_matches('/').to_string();
    }
    let base = std::env::var("BASE_PATH").unwrap_or_default();
    format!("{}/tile/pipeline", base.trim_end_matches('/'))
}

// ---------------------------------------------------------------------------
// Tile ABI
// ---------------------------------------------------------------------------

#[cfg(feature = "tile-abi")]
#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[cfg(feature = "tile-abi")]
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
        .unwrap_or_else(|_| error(500, "pipeline tile panicked"));
    let answer = serde_json::to_string(&answer).unwrap_or_else(|_| {
        "{\"status\":500,\"content_type\":\"text/plain; charset=utf-8\",\"body\":\"serialise failed\\n\"}"
            .to_string()
    });
    std::ffi::CString::new(answer.replace('\0', ""))
        .map(|owned| owned.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[cfg(feature = "tile-abi")]
#[no_mangle]
pub unsafe extern "C" fn tile_free_result(pointer: *mut std::os::raw::c_char) {
    if !pointer.is_null() {
        drop(std::ffi::CString::from_raw(pointer));
    }
}

// ---------------------------------------------------------------------------
// Request and response
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct Request {
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: BTreeMap<String, String>,
}

#[derive(serde::Serialize)]
pub struct Response {
    status: u16,
    content_type: &'static str,
    body: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
}

pub fn html(body: String) -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body,
        headers: BTreeMap::new(),
    }
}

pub fn text(status: u16, body: String) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8",
        body,
        headers: BTreeMap::new(),
    }
}

pub fn error(status: u16, message: &str) -> Response {
    text(status, format!("{message}\n"))
}

pub fn json(value: &serde_json::Value) -> Response {
    Response {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string()),
        headers: BTreeMap::new(),
    }
}

fn redirect(to: String) -> Response {
    let mut headers = BTreeMap::new();
    headers.insert("location".to_string(), to);
    Response {
        status: 303,
        content_type: "text/plain; charset=utf-8",
        body: "started\n".to_string(),
        headers,
    }
}

fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn render(input: &str) -> Response {
    let request: Request = serde_json::from_str(input).unwrap_or_default();
    let path = request.path.trim_matches('/').to_string();
    let wants_json = request
        .query
        .get("format")
        .is_some_and(|format| format == "json");
    let method = match request.method.is_empty() {
        true => "GET".to_string(),
        false => request.method.to_uppercase(),
    };

    let root = root();
    let declared = std::fs::read_to_string(root.join("pipelight.toml"))
        .map(|text| model::declared(&text))
        .unwrap_or_default();
    let runs = model::load_runs(&root);
    let service_up = service_health();
    let live = live_states();

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match (segments.as_slice(), method.as_str()) {
        ([], "GET") => {
            let all = request.query.get("all").is_some_and(|value| value == "1");
            if wants_json {
                return json(&index_json(&root, &declared, &runs, &service_up, &live, all));
            }
            html(shell("pipelines", &index_html(&root, &declared, &runs, &service_up, &live, all)))
        }
        (["pipeline", name], "GET") => {
            let name = decode(name);
            let Some(pipeline) = declared.iter().find(|p| p.name == name) else {
                return error(404, &format!("no pipeline named '{name}' in pipelight.toml"));
            };
            let run = runs.iter().find(|run| run.name == name);
            if wants_json {
                return json(&pipeline_json(pipeline, run, &root, live.get(&name)));
            }
            html(shell(
                &format!("pipeline {name}"),
                &pipeline_html(pipeline, run, &root, &service_up, live.get(&name)),
            ))
        }
        (["logs", name], "GET") => {
            let name = decode(name);
            match runs.iter().find(|run| run.name == name) {
                Some(run) => {
                    let body: String = run
                        .steps
                        .iter()
                        .filter(|step| !step.output.is_empty())
                        .map(|step| format!("--- {} ({}) ---\n{}", step.name, step.state, step.output))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    match body.is_empty() {
                        true => text(200, format!("no output recorded for '{name}'\n")),
                        false => text(200, body),
                    }
                }
                None => error(404, &format!("no run of '{name}' recorded")),
            }
        }
        (["run", name], "POST") => {
            let name = decode(name);
            match start(&name) {
                Ok(() ) => redirect(format!("{}/pipeline/{}", prefix(), name)),
                Err(message) => error(503, &message),
            }
        }
        (["run", name], _) => error(
            405,
            &format!(
                "starting '{}' is a POST to {}/run/{} — from a shell: pipeline run {}",
                decode(name),
                prefix(),
                name,
                name
            ),
        ),
        _ => error(404, "no such page: /, /pipeline/<name>, /logs/<name>, POST /run/<name>"),
    }
}

/// What the service says it is running, per pipeline.
///
/// The tile reads `.pipelight/logs` itself, and pipelight writes a run's first
/// document a moment after the process starts. In that gap the recorded run is
/// the *previous* one, so a page reloaded straight after clicking Run showed the
/// last build's "succeeded" for a build that had not begun — and it was read as
/// exactly that. The service knows what it spawned, so the page asks it.
struct Live {
    state: String,
    pid: Option<u32>,
}

fn live_states() -> std::collections::BTreeMap<String, Live> {
    let mut out = std::collections::BTreeMap::new();
    let Ok((200, body)) = api::call(
        &api::service_address(),
        "GET",
        "/api/pipelines",
        None,
        Duration::from_millis(600),
    ) else {
        return out;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&body) else {
        return out;
    };
    let entries = document.get("pipelines").and_then(|list| list.as_array());
    for pipeline in entries.into_iter().flatten() {
        let (Some(name), Some(state)) = (
            pipeline.get("name").and_then(|value| value.as_str()),
            pipeline.get("state").and_then(|value| value.as_str()),
        ) else {
            continue;
        };
        out.insert(
            name.to_string(),
            Live {
                state: state.to_string(),
                pid: pipeline.get("pid").and_then(|value| value.as_u64()).map(|pid| pid as u32),
            },
        );
    }
    out
}

/// The state to print, which is not always the state recorded in the log.
///
/// `running` only when the recorded run is the one the service spawned. A live
/// service whose pid is not the recorded run's means the new run has started
/// and pipelight has not written it yet: that is `starting`, not the previous
/// run's verdict.
fn figure_state(run: Option<&model::Run>, live: Option<&Live>) -> String {
    let recorded = run.map(|run| run.state).unwrap_or("never run");
    match live {
        Some(live) if live.state == "running" => match (run.and_then(|run| run.pid), live.pid) {
            (Some(recorded), Some(spawned)) if recorded == spawned => "running".to_string(),
            _ => "starting".to_string(),
        },
        _ => recorded.to_string(),
    }
}

/// Is the service answering? A short timeout: a page must not hang because the
/// thing behind a button is down.
fn service_health() -> Result<String, String> {
    api::call(&api::service_address(), "GET", "/health", None, Duration::from_millis(400))
        .map(|(status, body)| match status {
            200 => body,
            other => format!("service answered {other}"),
        })
}

fn start(name: &str) -> Result<(), String> {
    start_at(&api::service_address(), name)
}

/// The address is a parameter so the "service is down" answer can be tested
/// without a service and without depending on what this host happens to run.
fn start_at(address: &str, name: &str) -> Result<(), String> {
    if !service::valid_name(name) {
        return Err(format!("'{name}' is not a pipeline name"));
    }
    match api::call(
        &address,
        "POST",
        &format!("/api/pipelines/{name}/run"),
        Some("{}"),
        Duration::from_secs(10),
    ) {
        Ok((202 | 200, _)) => Ok(()),
        Ok((status, body)) => Err(format!(
            "the service at {address} refused: HTTP {status} — {}",
            body.trim()
        )),
        Err(reason) => Err(format!(
            "{reason}\n\nstart it with:\n  pipeline serve --allow {name}\n(or: PIPELINE_API=<host:port> pipeline run {name})"
        )),
    }
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn index_json(
    root: &std::path::Path,
    declared: &[model::Pipeline],
    runs: &[model::Run],
    service: &Result<String, String>,
    live: &std::collections::BTreeMap<String, Live>,
    all: bool,
) -> serde_json::Value {
    let service = match service {
        Ok(_) => serde_json::json!({"up": true, "address": api::service_address()}),
        Err(reason) => serde_json::json!({"up": false, "address": api::service_address(), "error": reason}),
    };
    serde_json::json!({
        "protocol": "kant-tile/1",
        "tile": "pipeline",
        "root": root.display().to_string(),
        "service": service,
        "pipelines": declared.iter()
            .filter(|pipeline| all || pipeline.touches_nora())
            .map(|pipeline| {
                let run = runs.iter().find(|run| run.name == pipeline.name);
                let live = live.get(&pipeline.name);
                serde_json::json!({
                    "name": pipeline.name,
                    "steps": pipeline.steps.iter().map(|step| step.name.clone()).collect::<Vec<_>>(),
                    "state": figure_state(run, live),
                    "progress": run.map(|run| run.progress()).unwrap_or_else(|| format!("0/{}", pipeline.steps.len())),
                    "started": run.map(|run| run.started.clone()),
                    "finished": run.and_then(|run| run.ended.clone()),
                    "pid": live.and_then(|live| live.pid).or_else(|| run.and_then(|run| run.pid)),
                    "output_tail": run.and_then(|run| run.steps.iter().rev().find_map(|step| {
                        (!step.output.is_empty()).then(|| step.output.clone())
                    })),
                })
            })
            .collect::<Vec<_>>(),
    })
}

fn pipeline_json(
    pipeline: &model::Pipeline,
    run: Option<&model::Run>,
    root: &std::path::Path,
    live: Option<&Live>,
) -> serde_json::Value {
    serde_json::json!({
        "protocol": "kant-tile/1",
        "tile": "pipeline",
        "root": root.display().to_string(),
        "name": pipeline.name,
        "declared_steps": pipeline.steps.iter().map(|step| serde_json::json!({
            "name": step.name,
            "commands": step.commands,
        })).collect::<Vec<_>>(),
        "state": figure_state(run, live),
        "uuid": run.map(|run| run.uuid.clone()),
        "started": run.map(|run| run.started.clone()),
        "finished": run.and_then(|run| run.ended.clone()),
        "pid": live.and_then(|live| live.pid).or_else(|| run.and_then(|run| run.pid)),
        "steps": run.map(|run| run.steps.iter().map(|step| serde_json::json!({
            "name": step.name,
            "state": step.state,
            "output_tail": step.output,
        })).collect::<Vec<_>>()),
    })
}

// ---------------------------------------------------------------------------
// HTML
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

fn lamp(state: &str) -> String {
    let kind = match state {
        "succeeded" | "ok" => "up",
        "running" | "starting" => "live",
        "failed" => "down",
        "stale" => "stale",
        _ => "idle",
    };
    format!("<span class=\"lamp {kind}\" title=\"{}\"></span>", esc(state))
}

const STYLE: &str = "\
body{font:14px/1.5 ui-monospace,SFMono-Regular,monospace;background:#0b0d10;color:#d7dde5;margin:0;padding:24px}
h1{font-size:1.35em;margin:0 0 4px} h1 .sub{color:#6c7a89;font-size:.7em;font-weight:400}
h2{font-size:1em;letter-spacing:.12em;text-transform:uppercase;color:#8fa6bb;margin:26px 0 8px}
a{color:#6fd3ff;text-decoration:none} a:hover{text-decoration:underline}
table{border-collapse:collapse;width:100%;margin:6px 0 0}
th,td{text-align:left;padding:5px 8px;border-bottom:1px solid #1c2229;vertical-align:top}
th{color:#7f8fa2;font-weight:400;font-size:.85em;text-transform:uppercase;letter-spacing:.08em}
code,.mono{color:#9fe6a0;word-break:break-all}
pre{background:#0d1117;border:1px solid #1c2229;padding:10px;overflow:auto;max-height:420px;white-space:pre-wrap;color:#c8d1d9}
.lamp{display:inline-block;width:9px;height:9px;border-radius:50%;margin-right:7px;vertical-align:1px;background:#556}
.lamp.up{background:#4be07a;box-shadow:0 0 7px #4be07a}
.lamp.live{background:#6fd3ff;box-shadow:0 0 7px #6fd3ff;animation:pulse 1.2s infinite}
.lamp.down{background:#f2545b;box-shadow:0 0 7px #f2545b}
.lamp.stale{background:#f2c14e;box-shadow:0 0 7px #f2c14e}
.lamp.idle{background:#3a3f47}
@keyframes pulse{50%{opacity:.35}}
.note{color:#8b98a7;border-left:2px solid #2a3542;padding-left:10px;margin:10px 0}
.warn{color:#f2c14e;border:1px solid #3a3320;background:#14120c;padding:10px 12px;margin:12px 0}
.fact{color:#8b98a7} .fact b{color:#d7dde5;font-weight:400}
button{font:inherit;background:#1f6feb;color:#fff;border:0;border-radius:4px;padding:4px 12px;cursor:pointer}
button:hover{background:#2f81f7}
form{display:inline}
";

fn shell(subtitle: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>pipeline · {}</title><style>{}</style></head>\n<body><h1>PIPELINE <span class=\"sub\">{}</span></h1>\n{}\n<p class=\"note\">state read from <code>.pipelight/logs</code>; a run marked running whose pid is gone is reported <code>stale</code></p>\n</body></html>",
        esc(subtitle),
        STYLE,
        esc(subtitle),
        body
    )
}

fn index_html(
    root: &std::path::Path,
    declared: &[model::Pipeline],
    runs: &[model::Run],
    service: &Result<String, String>,
    live: &std::collections::BTreeMap<String, Live>,
    all: bool,
) -> String {
    let mut out = String::new();
    match service {
        Ok(body) => out.push_str(&format!(
            "<p class=\"fact\">service <b>up</b> at <code>{}</code> · {}</p>",
            esc(&api::service_address()),
            esc(body.trim())
        )),
        Err(reason) => out.push_str(&format!(
            "<div class=\"warn\">service down — {}<br>Run is unavailable until <code>pipeline serve --allow &lt;name&gt;</code> is running. The last recorded run is still shown.</div>",
            esc(reason)
        )),
    }
    out.push_str(&format!(
        "<p class=\"fact\">root <code>{}</code> · {} declared pipeline{} · showing {}</p>",
        esc(&root.display().to_string()),
        declared.len(),
        if declared.len() == 1 { "" } else { "s" },
        if all { "all of them" } else { "the nora publishers (<a href=\"?all=1\">all</a>)" }
    ));

    let shown: Vec<&model::Pipeline> = declared
        .iter()
        .filter(|pipeline| all || pipeline.touches_nora())
        .collect();
    if shown.is_empty() {
        out.push_str("<div class=\"warn\">no pipeline in pipelight.toml publishes to nora — nothing to run here</div>");
        return out;
    }

    out.push_str("<table><thead><tr><th>pipeline</th><th>state</th><th>steps</th><th>started</th><th></th></tr></thead><tbody>");
    for pipeline in shown {
        let run = runs.iter().find(|run| run.name == pipeline.name);
        let state = figure_state(run, live.get(&pipeline.name));
        let progress = run
            .map(|run| run.progress())
            .unwrap_or_else(|| format!("0/{}", pipeline.steps.len()));
        let started = run.map(|run| short(&run.started)).unwrap_or_default();
        let notes = match state.as_str() {
            // The previous run's verdict must not stand in for a new one.
            "starting" => " <span class=\"stale\">requested — pipelight has not recorded it yet</span>".to_string(),
            _ => run
                .map(|run| match (run.raw.as_str(), run.state) {
                    ("running" | "started", "stale") => format!(
                        " <span class=\"stale\">marked {} but pid {} is gone</span>",
                        esc(&run.raw),
                        run.pid.map(|pid| pid.to_string()).unwrap_or_else(|| "?".into())
                    ),
                    (raw, _) if !raw.is_empty() => format!(" <span class=\"fact\">pipelight says {}</span>", esc(raw)),
                    _ => String::new(),
                })
                .unwrap_or_default(),
        };
        out.push_str(&format!(
            "<tr><td><a href=\"pipeline/{name}\">{name}</a>{notes}</td><td>{lamp}{state}</td><td class=\"mono\">{progress}</td><td class=\"fact\">{started}</td><td><form action=\"run/{name}\" method=\"post\"><button type=\"submit\">▶ run</button></form></td></tr>",
            name = esc(&pipeline.name),
            notes = notes,
            lamp = lamp(&state),
            state = esc(&state),
            progress = progress,
            started = started,
        ));
    }
    out.push_str("</tbody></table>");
    out
}

fn short(stamp: &str) -> String {
    // "2026-11-19 09:10:29.969828633 -05:00" → "2026-11-19 09:10:29"
    match stamp.find('.') {
        Some(dot) if stamp.len() > dot + 1 => stamp[..dot].to_string(),
        _ => stamp.to_string(),
    }
}

fn pipeline_html(
    pipeline: &model::Pipeline,
    run: Option<&model::Run>,
    root: &std::path::Path,
    service: &Result<String, String>,
    live: Option<&Live>,
) -> String {
    let name = esc(&pipeline.name);
    let mut out = String::new();
    let state = figure_state(run, live);
    out.push_str(&format!(
        "<p>{}<b>{state}</b> ({})</p>\n",
        lamp(&state),
        pipeline.steps.len()
    ));

    if state == "starting" {
        out.push_str(
            "<p class=\"fact\">the service spawned a run and pipelight has not written its first record yet — this page reloads every 2 s · <a href=\"../logs\">tail</a></p>\n<meta http-equiv=\"refresh\" content=\"2\">",
        );
    } else {
        match run {
        Some(_) if state == "running" => out.push_str(
            "<p class=\"fact\">running — this page reloads every 3 s while it does · <a href=\"../logs\">tail</a></p>\n<meta http-equiv=\"refresh\" content=\"3\">",
        ),
        Some(run) => out.push_str(&format!(
            "<p class=\"fact\">uuid <code>{}</code> · started {} · {} · steps {}</p>\n",
            esc(&run.uuid),
            esc(&short(&run.started)),
            match &run.ended {
                Some(ended) => format!("ended {}", esc(&short(ended))),
                None => "no end recorded".to_string(),
            },
            run.progress()
        )),
        None => out.push_str("<p class=\"fact\">this pipeline has never run in this root</p>\n"),
        }
    }

    if service.is_ok() {
        out.push_str(&format!(
            "<form action=\"{}/run/{}\" method=\"post\"><button type=\"submit\">▶ run {}</button></form>\n",
            esc(&prefix()),
            name,
            name
        ));
    } else {
        out.push_str("<div class=\"warn\">Run is unavailable: the service is down. Start it with <code>pipeline serve --allow &lt;name&gt;</code>, then reload.</div>");
    }

    out.push_str("<h2>steps</h2><table><thead><tr><th>step</th><th>state</th><th>command</th></tr></thead><tbody>");
    for step in &pipeline.steps {
        let step_state = match state.as_str() {
            // A starting run has no steps yet; the previous run's must not show.
            "starting" => "pending",
            _ => run
            .and_then(|run| run.steps.iter().find(|candidate| candidate.name == step.name))
            .map(|recorded| recorded.state)
            .unwrap_or("pending"),
        };
        let command = step.commands.first().cloned().unwrap_or_default();
        out.push_str(&format!(
            "<tr><td class=\"mono\">{}</td><td>{}{}</td><td class=\"mono\">{}</td></tr>",
            esc(&step.name),
            lamp(step_state),
            esc(step_state),
            esc(&command)
        ));
    }
    out.push_str("</tbody></table>");

    if let Some(run) = run {
        let output: String = run
            .steps
            .iter()
            .filter(|step| !step.output.is_empty())
            .map(|step| format!("--- {} ({}) ---\n{}", step.name, step.state, step.output))
            .collect::<Vec<_>>()
            .join("\n\n");
        out.push_str("<h2>output</h2>");
        match output.is_empty() {
            true => out.push_str("<p class=\"fact\">no output recorded; pipelight writes command output under <code>.pipelight/proc/</code></p>"),
            false => out.push_str(&format!("<pre>{}</pre>", esc(&output))),
        }
    }
    out.push_str(&format!(
        "<p class=\"note\">recorded under <code>{}/.pipelight</code></p>",
        esc(&root.display().to_string())
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Response {
        render(input)
    }

    #[test]
    fn the_index_lists_what_the_config_declares() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"GET","path":"/","query":{}}"#);
        assert_eq!(response.status, 200, "{}", response.body);
        // Whatever the checked-out config says, the page must not invent a
        // pipeline: either a name from the file appears, or it says the file
        // had none.
        assert!(
            response.body.contains("publish-") || response.body.contains("no pipeline in pipelight.toml"),
            "{}",
            response.body
        );
    }

    #[test]
    fn an_unknown_pipeline_is_a_404_not_an_empty_page() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"GET","path":"/pipeline/nope-does-not-exist","query":{}}"#);
        assert_eq!(response.status, 404);
        assert!(response.body.contains("pipelight.toml"));
    }

    #[test]
    fn starting_without_a_service_says_where_to_start_one() {
        // Nothing listens on port 1; this must not depend on the host's state.
        let refused = start_at("127.0.0.1:1", "publish-nora-tiles").expect_err("no service there");
        assert!(refused.contains("pipeline serve"), "{refused}");
    }

    #[test]
    fn starting_is_a_post_and_a_get_says_so() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"GET","path":"/run/publish-nora-tiles","query":{}}"#);
        assert_eq!(response.status, 405);
        assert!(response.body.contains("POST"));
    }

    #[test]
    fn a_starting_run_is_not_the_previous_runs_verdict() {
        let recorded = model::Run {
            uuid: "u".into(),
            name: "p".into(),
            raw: "succeeded".into(),
            state: "succeeded",
            started: "2026-11-20 21:46:45.5 -05:00".into(),
            ended: None,
            pid: Some(7),
            steps: Vec::new(),
        };
        // The service spawned pid 42; the log still holds pid 7's success.
        let spawned = Live { state: "running".into(), pid: Some(42) };
        assert_eq!(figure_state(Some(&recorded), Some(&spawned)), "starting");
        // Same pid: this *is* the recorded run.
        let same = Live { state: "running".into(), pid: Some(7) };
        assert_eq!(figure_state(Some(&recorded), Some(&same)), "running");
        // A service that is not running that pipeline changes nothing.
        let idle = Live { state: "succeeded".into(), pid: Some(7) };
        assert_eq!(figure_state(Some(&recorded), Some(&idle)), "succeeded");
        assert_eq!(figure_state(Some(&recorded), None), "succeeded");
        assert_eq!(figure_state(None, None), "never run");
        // No recorded run at all, but the service is running one.
        let fresh = Live { state: "running".into(), pid: Some(42) };
        assert_eq!(figure_state(None, Some(&fresh)), "starting");
    }

    #[test]
    fn a_name_that_is_a_path_is_refused_before_the_service() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"POST","path":"/run/..%2Fetc","query":{}}"#);
        assert_eq!(response.status, 503);
        assert!(response.body.contains("not a pipeline name"));
    }
}
