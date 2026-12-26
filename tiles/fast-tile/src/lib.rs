//! fast-tile — `~/projects/fast` as a ZOS tile.
//!
//! The workspace is where the pastebin's own services came from: the pipelight
//! front (:8091), the tile service (:8870), the GOAP planner, the findings
//! dashboard, the go-live API. Onboarding it means one page that says what that
//! stack *is* right now — the six things it is made of (nix, nora, pipelight,
//! forgejo, chroot, ipv6) and whether each is answering — rather than a README
//! that was true on some day in November.
//!
//! Paths:
//!
//!   - `"")` / `/`      the workspace: services, nix pins, nora coverage,
//!                       pipelines, forgejo, chroots, IPv6
//!   - `?format=json`  the same, as one document
//!
//! Nothing here writes or spawns. The measurements are in `facts.rs`; this file
//! is the ABI, the routing and the two renderings.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

pub mod facts;

use facts::{Forge, Presence};

/// How long a reading is reused. The nora checks are nine loopback requests and
/// forgejo is one more; a page an editor refreshes twice must not become a probe
/// storm, and 15 s is shorter than anyone's idea of "now".
const CACHE_TTL: Duration = Duration::from_secs(15);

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
        .unwrap_or_else(|_| error(500, "fast dropped the workspace"));

    let answer = serde_json::to_string(&answer).unwrap_or_else(|_| {
        "{\"status\":500,\"content_type\":\"text/plain; charset=utf-8\",\"body\":\"serialise failed\"}"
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
// The request
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TileRequest {
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Serialize)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

fn json(value: &serde_json::Value) -> Response {
    Response {
        status: 200,
        content_type: "application/json; charset=utf-8".to_string(),
        body: value.to_string(),
    }
}

fn html(body: String) -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8".to_string(),
        body,
    }
}

fn error(status: u16, message: &str) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8".to_string(),
        body: format!("{message}\n"),
    }
}

/// One reading of the workspace. Shared by both renderings so the page and the
/// JSON can never disagree.
struct Reading {
    root: std::path::PathBuf,
    listeners: std::collections::BTreeSet<u16>,
    services: Vec<facts::Service>,
    installed: Vec<String>,
    nix: facts::Nix,
    crates: Vec<facts::CrateFact>,
    pipelines: Vec<facts::PipelineFact>,
    forgejo: Forge,
    chroots: Vec<facts::Chroot>,
    ipv6: facts::Ipv6,
}

fn measure() -> Reading {
    let root = facts::root();
    let listeners = facts::listeners();
    Reading {
        services: facts::services(&root, &listeners),
        installed: facts::installed(),
        nix: facts::nix(&root),
        crates: facts::crates(&root),
        pipelines: facts::pipelines(&root),
        forgejo: facts::forgejo(),
        chroots: facts::chroots(),
        ipv6: facts::ipv6(),
        listeners,
        root,
    }
}

/// One cached reading for the whole process. The cache is keyed by nothing on
/// purpose: `FAST_ROOT` is a startup decision, not a per-request one.
fn reading() -> std::sync::Arc<Reading> {
    static CACHE: OnceLock<Mutex<Option<(Instant, std::sync::Arc<Reading>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some((taken, reading)) = guard.as_ref() {
        if taken.elapsed() < CACHE_TTL {
            return std::sync::Arc::clone(reading);
        }
    }
    let fresh = std::sync::Arc::new(measure());
    *guard = Some((Instant::now(), std::sync::Arc::clone(&fresh)));
    fresh
}

pub fn render(input: &str) -> Response {
    let request: TileRequest = match serde_json::from_str(input) {
        Ok(request) => request,
        Err(reason) => return error(400, &format!("not a kant-tile/1 request: {reason}")),
    };
    let wants_json = request
        .query
        .get("format")
        .is_some_and(|format| format == "json");
    let method = match request.method.is_empty() {
        true => "GET".to_string(),
        false => request.method.to_uppercase(),
    };
    let path = request.path.trim_matches('/').to_string();

    if method != "GET" {
        return error(405, "this tile is read-only: there is nothing here to start");
    }

    let reading = reading();
    match path.as_str() {
        "" => match wants_json {
            true => json(&document(&reading)),
            false => html(page(&reading)),
        },
        _ => error(
            404,
            "no such page: / (services, nix, nora, pipelines, forgejo, chroots, ipv6) or /?format=json",
        ),
    }
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn document(reading: &Reading) -> serde_json::Value {
    let published = reading
        .crates
        .iter()
        .filter(|krate| matches!(krate.presence, Presence::Published(_)))
        .count();
    let unknown = reading
        .crates
        .iter()
        .filter(|krate| matches!(krate.presence, Presence::Unknown(_)))
        .count();
    let answering = reading.services.iter().filter(|service| service.listening).count();
    let undeclared = undeclared(reading);

    json!({
        "protocol": "kant-tile/1",
        "tile": "fast",
        "root": reading.root.display().to_string(),
        "summary": {
            "services": reading.services.len(),
            "answering": answering,
            "installed": reading.installed.len(),
            "undeclared": undeclared.len(),
            "flake_inputs": reading.nix.inputs.len(),
            "crates": reading.crates.len(),
            "published": published,
            "unknown": unknown,
            "pipelines": reading.pipelines.len(),
            "chroots": reading.chroots.len(),
            "v6_global": reading.ipv6.global.len(),
            "v6_listeners": reading.ipv6.listeners,
            "listening_ports": reading.listeners.len(),
        },
        "services": reading.services.iter().map(|service| json!({
            "unit": service.unit,
            "bind": service.bind,
            "port": service.port,
            "listening": service.listening,
        })).collect::<Vec<_>>(),
        "installed": reading.installed,
        "undeclared": undeclared,
        "nix": {
            "flake": reading.nix.flake,
            "inputs": reading.nix.inputs.iter().map(|input| json!({
                "name": input.name,
                "type": input.kind,
                "locked": input.detail,
            })).collect::<Vec<_>>(),
            "manifests": reading.nix.manifests,
        },
        "nora": {
            "index": facts::nora_api(),
            "crates": reading.crates.iter().map(|krate| match &krate.presence {
                Presence::Published(versions) => json!({
                    "name": krate.name, "state": "published", "versions": versions,
                }),
                Presence::Absent => json!({"name": krate.name, "state": "absent"}),
                Presence::Unknown(reason) => json!({
                    "name": krate.name, "state": "unknown", "error": reason,
                }),
            }).collect::<Vec<_>>(),
        },
        "pipelines": reading.pipelines.iter().map(|pipeline| json!({
            "name": pipeline.name,
            "steps": pipeline.steps,
            "state": pipeline.state,
            "progress": pipeline.progress,
            "started": pipeline.started,
        })).collect::<Vec<_>>(),
        "forgejo": match &reading.forgejo {
            Forge::Up(version) => json!({"up": true, "version": version}),
            Forge::Down(reason) => json!({"up": false, "error": reason}),
        },
        "chroots": reading.chroots.iter().map(|chroot| json!({
            "path": chroot.path,
            "entries": chroot.entries,
            "nix": chroot.nix,
        })).collect::<Vec<_>>(),
        "ipv6": {
            "global": reading.ipv6.global,
            "listeners": reading.ipv6.listeners,
            "link_local_interfaces": reading.ipv6.link_local,
        },
    })
}

/// Units systemd has that `deploy/units/` does not declare: they run, and this
/// repository cannot redeploy them. That is a finding, so it gets a name.
fn undeclared(reading: &Reading) -> Vec<String> {
    reading
        .installed
        .iter()
        .filter(|unit| !reading.services.iter().any(|service| &service.unit == *unit))
        .cloned()
        .collect()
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

const STYLE: &str = "\
body{font:14px/1.5 ui-monospace,SFMono-Regular,monospace;background:#0b0d10;color:#d7dde5;margin:0;padding:24px}
h1{font-size:1.35em;margin:0 0 4px} h1 .sub{color:#6c7a89;font-size:.7em;font-weight:400}
h2{font-size:1em;letter-spacing:.12em;text-transform:uppercase;color:#8fa6bb;margin:26px 0 8px}
a{color:#6fd3ff;text-decoration:none} a:hover{text-decoration:underline}
table{border-collapse:collapse;width:100%;margin:6px 0 0}
th,td{text-align:left;padding:5px 8px;border-bottom:1px solid #1c2229;vertical-align:top}
th{color:#7f8fa2;font-weight:400;font-size:.85em;text-transform:uppercase;letter-spacing:.08em}
code{color:#9fe6a0;word-break:break-all}
.lamp{display:inline-block;width:9px;height:9px;border-radius:50%;margin-right:7px;vertical-align:1px;background:#556}
.lamp.up{background:#4be07a;box-shadow:0 0 7px #4be07a}
.lamp.down{background:#f2545b;box-shadow:0 0 7px #f2545b}
.lamp.idle{background:#3a3f47}
.note{color:#8b98a7;border-left:2px solid #2a3542;padding-left:10px;margin:10px 0}
.warn{color:#f2c14e;border:1px solid #3a3320;background:#14120c;padding:10px 12px;margin:12px 0}
.fact{color:#8b98a7} .fact b{color:#d7dde5;font-weight:400}
.k{color:#8fa6bb}
";

fn lamp(up: bool) -> &'static str {
    match up {
        true => "<span class=\"lamp up\"></span>",
        false => "<span class=\"lamp down\"></span>",
    }
}

fn page(reading: &Reading) -> String {
    let published = reading
        .crates
        .iter()
        .filter(|krate| matches!(krate.presence, Presence::Published(_)))
        .count();
    let answering = reading.services.iter().filter(|service| service.listening).count();

    let mut out = String::new();
    out.push_str(&format!(
        "<h1>FAST <span class=\"sub\">~/projects/fast onboarded</span></h1>\n\
         <p class=\"fact\">root <code>{}</code> · {} services ({} answering) · {} flake input{} · \
         {}/{} crates in nora · {} pipeline{} · {} chroot{} · {} IPv6 listener{} on {} global address{}</p>\n",
        esc(&reading.root.display().to_string()),
        reading.services.len(),
        answering,
        reading.nix.inputs.len(),
        plural(reading.nix.inputs.len()),
        published,
        reading.crates.len(),
        reading.pipelines.len(),
        plural(reading.pipelines.len()),
        reading.chroots.len(),
        plural(reading.chroots.len()),
        reading.ipv6.listeners,
        plural(reading.ipv6.listeners),
        reading.ipv6.global.len(),
        plural(reading.ipv6.global.len()),
    ));

    // --- services
    out.push_str("<h2>services · what the units declare, and who is listening</h2>");
    if reading.services.is_empty() {
        out.push_str("<div class=\"warn\">no `deploy/units/*.service` in this root</div>");
    } else {
        out.push_str("<table><thead><tr><th>unit</th><th>address</th><th>listening</th></tr></thead><tbody>");
        for service in &reading.services {
            let address = match (&service.bind, service.port) {
                (Some(bind), Some(port)) => format!("{bind}:{port}"),
                (None, Some(port)) => format!(":{port}"),
                (_, None) => "—".to_string(),
            };
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td class=\"k\">{}</td><td>{} {}</td></tr>",
                esc(&service.unit),
                esc(&address),
                lamp(service.listening),
                match service.listening {
                    true => "up",
                    false => "not listening",
                }
            ));
        }
        out.push_str("</tbody></table>");
        out.push_str(
            "<p class=\"note\">listening is read from <code>/proc/net/tcp{,6}</code>, not from \
             <code>systemctl</code>: this tier does not spawn, and a port that answers is the part \
             a caller cares about.</p>",
        );
    }

    let undeclared = undeclared(reading);
    if !undeclared.is_empty() {
        out.push_str(&format!(
            "<div class=\"warn\">{} unit{} installed on this host that <code>deploy/units/</code> \
             does not declare: {} — they run, and this repository cannot redeploy them</div>",
            undeclared.len(),
            plural(undeclared.len()),
            esc(&undeclared.join(", "))
        ));
    } else {
        out.push_str(&format!(
            "<p class=\"fact\">{} <code>fast-*</code> unit{} installed on this host, all of them \
             declared here</p>",
            reading.installed.len(),
            plural(reading.installed.len())
        ));
    }

    // --- nix
    out.push_str("<h2>nix · what the flake pins</h2>");
    if !reading.nix.flake {
        out.push_str("<div class=\"warn\">no <code>nix/flake.nix</code> in this root</div>");
    } else {
        out.push_str(&format!(
            "<p class=\"fact\">flake <b>present</b> · {} input{} · manifests {} · the lock is what \
             makes a rebuild reproducible, so the pins are what is shown</p>",
            reading.nix.inputs.len(),
            plural(reading.nix.inputs.len()),
            match reading.nix.manifests.len() {
                0 => "none".to_string(),
                count => format!("{} ({})", count, esc(&reading.nix.manifests.join(", "))),
            }
        ));
        out.push_str("<table><thead><tr><th>input</th><th>type</th><th>locked to</th></tr></thead><tbody>");
        for input in &reading.nix.inputs {
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td class=\"k\">{}</td><td class=\"k\">{}</td></tr>",
                esc(&input.name),
                esc(&input.kind),
                esc(&input.detail)
            ));
        }
        out.push_str("</tbody></table>");
    }

    // --- nora
    out.push_str("<h2>nora · are the workspace's crates published</h2>");
    let unknown: Vec<&facts::CrateFact> = reading
        .crates
        .iter()
        .filter(|krate| matches!(krate.presence, Presence::Unknown(_)))
        .collect();
    if !unknown.is_empty() {
        let reason = match &unknown[0].presence {
            Presence::Unknown(reason) => reason.clone(),
            _ => String::new(),
        };
        out.push_str(&format!(
            "<div class=\"warn\">the index at <code>{}</code> did not answer ({}), so presence is \
             unknown for {} crate{} — not the same as absent</div>",
            esc(&facts::nora_api()),
            esc(&reason),
            unknown.len(),
            plural(unknown.len())
        ));
    }
    out.push_str(&format!(
        "<p class=\"fact\">{}/{} published to <code>{}</code> — the gap is the onboarding, and it is \
         counted rather than described</p>",
        published,
        reading.crates.len(),
        esc(&facts::nora_api())
    ));
    out.push_str("<table><thead><tr><th>crate</th><th>in nora</th></tr></thead><tbody>");
    for krate in &reading.crates {
        let (up, detail) = match &krate.presence {
            Presence::Published(versions) => (true, versions.join(", ")),
            Presence::Absent => (false, "absent".to_string()),
            Presence::Unknown(_) => (false, "unknown (index did not answer)".to_string()),
        };
        out.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{} {}</td></tr>",
            esc(&krate.name),
            lamp(up),
            esc(&detail)
        ));
    }
    out.push_str("</tbody></table>");

    // --- pipelines
    out.push_str("<h2>pipelight · the pipelines this repository declares</h2>");
    if reading.pipelines.is_empty() {
        out.push_str("<div class=\"warn\">no <code>pipelight.toml</code> pipelines in this root</div>");
    } else {
        out.push_str("<table><thead><tr><th>pipeline</th><th>state</th><th>steps</th><th>started</th></tr></thead><tbody>");
        for pipeline in &reading.pipelines {
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td>{}</td><td class=\"k\">{}</td><td class=\"k\">{}</td></tr>",
                esc(&pipeline.name),
                esc(&pipeline.state),
                pipeline.progress,
                esc(pipeline.started.as_deref().unwrap_or("—"))
            ));
        }
        out.push_str("</tbody></table>");
        out.push_str(
            "<p class=\"note\">read by the same code the pipeline tile uses \
             (<code>pipeline::model</code>), so a run whose pid is gone is <code>stale</code> here \
             too. Starting one is the pipeline tile's job — <a href=\"../pipeline\">/tile/pipeline</a> \
             — and this tier does not spawn.</p>",
        );
    }

    // --- forgejo
    out.push_str("<h2>forgejo · the forge behind the repository</h2>");
    match &reading.forgejo {
        Forge::Up(version) => out.push_str(&format!(
            "<p>{}<b>up</b> — version <code>{}</code> at <code>{}</code></p>",
            lamp(true),
            esc(version),
            esc(&facts::forgejo_api())
        )),
        Forge::Down(reason) => out.push_str(&format!(
            "<p>{}<b>down</b> — <code>{}</code>: {}</p>",
            lamp(false),
            esc(&facts::forgejo_api()),
            esc(reason)
        )),
    }

    // --- chroots
    out.push_str("<h2>chroot · a profile under its own root</h2>");
    if reading.chroots.is_empty() {
        out.push_str("<div class=\"warn\">no <code>/mnt/data3/chroot-*</code> roots on this host</div>");
    } else {
        out.push_str(&format!(
            "<p class=\"fact\">{} root{} — a root with its own store is a system-manager profile, \
             one without is a shell of one; both are listed because both exist</p>",
            reading.chroots.len(),
            plural(reading.chroots.len())
        ));
        out.push_str("<table><thead><tr><th>root</th><th>entries</th><th>own store</th></tr></thead><tbody>");
        for chroot in &reading.chroots {
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td class=\"k\">{}</td><td>{}</td></tr>",
                esc(&chroot.path),
                chroot.entries,
                match chroot.nix {
                    true => "yes",
                    false => "no",
                }
            ));
        }
        out.push_str("</tbody></table>");
    }

    // --- ipv6
    out.push_str("<h2>ipv6 · what the stack can actually answer on</h2>");
    out.push_str("<table><thead><tr><th>fact</th><th>measured</th></tr></thead><tbody>");
    out.push_str(&format!(
        "<tr><td>global addresses</td><td class=\"k\">{}</td></tr>",
        match reading.ipv6.global.len() {
            0 => "none".to_string(),
            _ => esc(&reading.ipv6.global.join(", ")),
        }
    ));
    out.push_str(&format!(
        "<tr><td>link-local interfaces</td><td class=\"k\">{}</td></tr>",
        reading.ipv6.link_local
    ));
    out.push_str(&format!(
        "<tr><td>listening on v6</td><td class=\"k\">{} port{}</td></tr>",
        reading.ipv6.listeners,
        plural(reading.ipv6.listeners)
    ));
    out.push_str("</tbody></table>");
    out.push_str(
        "<p class=\"note\">the ULA on <code>lo</code> is real v6 reachability for local callers and \
         nothing more: with no global address and an A record pointing at loopback, the stack is \
         IPv6-capable, not IPv6-reachable. Forgejo is the one service in it that already binds \
         <code>::</code>.</p>",
    );

    shell(out)
}

fn plural(count: usize) -> &'static str {
    match count {
        1 => "",
        _ => "s",
    }
}

fn shell(body: String) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>fast · onboarding</title>\
         <style>{STYLE}</style></head>\n<body>\n{body}\n\
         <p class=\"note\">every number above is read at request time and cached 15 s · \
         <a href=\"?format=json\">JSON</a> · <a href=\"../pipeline\">the pipeline tile</a></p>\n\
         </body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Response {
        render(input)
    }

    #[test]
    fn the_index_renders_without_touching_the_network() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"GET","path":"/","query":{}}"#);
        assert_eq!(response.status, 200);
        assert!(response.body.contains("FAST"), "{}", &response.body[..200.min(response.body.len())]);
    }

    #[test]
    fn json_carries_the_same_reading_as_the_page() {
        let response = parse(
            r#"{"protocol":"kant-tile/1","method":"GET","path":"/","query":{"format":"json"}}"#,
        );
        assert_eq!(response.status, 200);
        let document: serde_json::Value =
            serde_json::from_str(&response.body).expect("json document");
        assert_eq!(document["tile"], "fast");
        assert!(document["summary"]["services"].is_number());
        // The root must be reported, not assumed: the page names what it read.
        assert!(document["root"].as_str().is_some_and(|root| root.ends_with("projects/fast")));
    }

    #[test]
    fn a_post_is_refused_because_this_tile_has_nothing_to_start() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"POST","path":"/","query":{}}"#);
        assert_eq!(response.status, 405);
        assert!(response.body.contains("read-only"));
    }

    #[test]
    fn an_unknown_path_is_a_404_not_an_empty_page() {
        let response = parse(r#"{"protocol":"kant-tile/1","method":"GET","path":"/nope","query":{}}"#);
        assert_eq!(response.status, 404);
        assert!(response.body.contains("no such page"));
    }

    #[test]
    fn a_request_that_is_not_json_is_a_400() {
        let response = parse("not a request");
        assert_eq!(response.status, 400);
    }

    #[test]
    fn a_one_item_list_is_not_pluralised() {
        assert_eq!(plural(1), "");
        assert_eq!(plural(0), "s");
        assert_eq!(plural(3), "s");
    }
}
