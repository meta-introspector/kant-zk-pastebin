//! vendormod-tile — the vendorizing ledger, as a ZOS tile.
//!
//! rbit does not take `gix-utils` and `sqlx-sqlite` from a registry: it carries
//! them in `vendor/rust/`, pins them by path in `[patch.crates-io]`, and
//! excludes them from the workspace. That is one of the two onboardings this
//! tile measures; the other is whether the vendormod registry names the project
//! at all. They are reported separately, because a project can vendored-and-
//! pinned and still be absent from the registry — which is exactly the state
//! this host was in when the tile was written.
//!
//! The third thing it prints is the work: the third-party crates the workspace
//! still resolves from a registry, ordered by how many members depend on them.
//! That list is what "continue vendorizing" means concretely.
//!
//! Paths:
//!
//!   - `""` / `/`        the ledger: vendored modules, registry, worklist top
//!   - `/worklist`       every crate still taken from a registry
//!   - `?format=json`    either page, as JSON
//!
//! Nothing here writes. It reads manifests, `vendor/rust/` and one registry
//! document, and caches the result for a few seconds.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

pub mod ledger;
pub mod manifest;
pub mod onboard;

use ledger::{Ledger, ThirdParty};

/// How long a measurement is reused before the checkouts are read again.
const CACHE_TTL: Duration = Duration::from_secs(20);
/// Worklist rows on the front page; the rest are counted, not hidden.
const WORKLIST_SHOWN: usize = 15;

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
        .unwrap_or_else(|_| error(500, "vendormod dropped the ledger"));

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

fn cached() -> &'static Mutex<Option<(Instant, Option<Ledger>)>> {
    static CELL: OnceLock<Mutex<Option<(Instant, Option<Ledger>)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn ledger() -> Option<Ledger> {
    if let Ok(cache) = cached().lock() {
        if let Some((at, measured)) = cache.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return measured.clone();
            }
        }
    }
    let measured = ledger::build();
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

    let Some(measured) = ledger() else {
        return match wants_json {
            true => json_response(&json!({
                "protocol": "kant-tile/1",
                "tile": "vendormod",
                "measured": false,
                "why": "no checkout with a [workspace] on this host",
                "roots": ledger::roots().iter().map(|root| root.display().to_string()).collect::<Vec<_>>(),
            })),
            false => html(shell(
                "no workspace",
                "<p class=\"bar\">No checkout with a <code>[workspace]</code> is readable here, so there is nothing \
                 to vendorize and nothing to claim.</p>",
            )),
        };
    };

    if wants_json {
        return json_response(&json!({
            "protocol": "kant-tile/1",
            "tile": "vendormod",
            "measured": true,
            "headline": headline(&measured),
            "status": status(&measured),
            "onboarding": onboard::matrix(
                std::path::Path::new(&measured.root),
                &measured.members,
                measured.registered(),
                measured.registry.as_ref().map(|registry| registry.modules).unwrap_or(0),
            ),
            "ledger": measured,
            "worklist": measured.remaining().iter().map(|dep| json!({
                "crate": dep.name,
                "members": dep.members,
                "requirements": dep.versions,
            })).collect::<Vec<_>>(),
        }));
    }

    match path.as_str() {
        "" | "/" | "index.html" => html(shell(&measured.root, &index_html(&measured))),
        "worklist" => html(shell(&format!("{} — worklist", measured.root), &worklist_html(&measured, usize::MAX))),
        _ => error(404, "no such page: / and /worklist"),
    }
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
.lamp.unknown{background:#5b6b7d}
.fact{color:#8b98a7} .fact b{color:#d7dde5;font-weight:400}
.note{color:#8b98a7;border-left:2px solid #2a3542;padding-left:10px;margin:10px 0}
.bar{color:#6c7a89} .yes{color:#4be07a} .no{color:#f2545b} .unk{color:#7f8fa2}
.directive{font-size:1.05em;color:#f2c14e;border:1px solid #3a3320;background:#14120c;padding:10px 12px;margin:12px 0}
";

fn shell(subtitle: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>vendormod</title><style>{}</style></head>\n<body><h1>VENDORMOD <span class=\"sub\">{}</span></h1>\n{}\n<p class=\"note\">read-only: manifests, <code>vendor/rust/</code> and one registry document; measured again every {} s</p>\n</body></html>",
        STYLE,
        esc(subtitle),
        body,
        CACHE_TTL.as_secs()
    )
}

fn status(measured: &Ledger) -> &'static str {
    if measured.vendored.is_empty() {
        "warn"
    } else if measured.all_pinned() && measured.registered() > 0 {
        "up"
    } else {
        "warn"
    }
}

fn status_label(measured: &Ledger) -> &'static str {
    match status(measured) {
        "up" => "up",
        "down" => "down",
        "gone" => "missing",
        _ => "degraded",
    }
}

/// The one sentence the tile exists to say. The two counts are separate on
/// purpose: a crate a member names and a module patched in transitively are not
/// the same kind of vendorization, and one can be true while the other is not.
fn headline(measured: &Ledger) -> String {
    let named = measured.third_party_count();
    let vendored_by_members = measured.third_party.iter().filter(|dep| dep.vendored).count();
    let modules = measured.vendored_count();
    let pinned = measured
        .vendored
        .iter()
        .filter(|module| module.patched && module.excluded)
        .count();
    format!(
        "continue vendorizing: {named} third-party crates named by members, {vendored_by_members} vendored by path; \
         {modules} vendored module{}, {pinned}/{modules} pinned",
        if modules == 1 { "" } else { "s" }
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

fn index_html(measured: &Ledger) -> String {
    let mut out = format!(
        "<p>{}<b>{}</b></p>\n<div class=\"directive\">continue vendorizing</div>\n",
        lamp(status(measured), status_label(measured)),
        esc(&headline(measured))
    );

    out.push_str(&format!(
        "<p class=\"fact\">rbit <b>{}</b> · {} members · {} workspace dependencies · {} vendored modules · {} third-party crates</p>",
        esc(&measured.version),
        measured.members.len(),
        measured.workspace_dependencies,
        measured.vendored_count(),
        measured.third_party_count()
    ));

    // Five surfaces, five separate answers: "onboarded" is not one fact.
    out.push_str("<h2>onboarding by surface</h2>");
    let mut body = String::new();
    for cell in onboard::matrix(
        std::path::Path::new(&measured.root),
        &measured.members,
        measured.registered(),
        measured.registry.as_ref().map(|registry| registry.modules).unwrap_or(0),
    ) {
        body.push_str(&format!(
            "<tr><td>{} <b>{}</b></td><td>{}</td><td class=\"bar\">{}</td></tr>",
            lamp(cell.state, cell.state),
            esc(cell.substrate),
            esc(&cell.evidence),
            esc(&cell.next)
        ));
    }
    out.push_str(&rows(&["surface", "what was read", "what remains"], body));

    // What is vendored, and whether it is actually pinned.
    out.push_str("<h2>vendored by path</h2>");
    let mut body = String::new();
    for module in &measured.vendored {
        body.push_str(&format!(
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&module.name),
            if module.patched { "<span class=\"yes\">patched</span>" } else { "<span class=\"no\">not patched</span>" },
            if module.excluded { "<span class=\"yes\">excluded</span>" } else { "<span class=\"no\">in workspace</span>" },
            module.modules,
            if module.users.is_empty() {
                // Patched transitive dependencies are the point: no member names
                // `gix-utils`, `[patch.crates-io]` redirects gix's own dep.
                "<span class=\"unk\">transitive — patched, not named by a member</span>".to_string()
            } else {
                esc(&module.users.join(", "))
            }
        ));
    }
    if measured.vendored.is_empty() {
        body.push_str("<tr><td colspan=\"5\" class=\"bar\">nothing under vendor/rust</td></tr>");
    }
    out.push_str(&rows(&["module", "patch.crates-io", "workspace exclude", "rs files", "resolved by"], body));
    out.push_str(
        "<p class=\"note\">a module here is a directory under <code>vendor/rust</code> that <code>[patch.crates-io]</code> \
         points at and <code>exclude</code> keeps out of the workspace: it can be pinned without any member naming it. \
         A crate a member names is measured in the worklist below, not here.</p>",
    );

    // The worklist.
    out.push_str("<h2>continue vendorizing — next</h2>");
    out.push_str(&worklist_table(measured, WORKLIST_SHOWN));
    let remaining = measured.remaining().len();
    if remaining > WORKLIST_SHOWN {
        out.push_str(&format!(
            "<p class=\"bar\">{} more · <a href=\"worklist\">the whole worklist</a></p>",
            remaining - WORKLIST_SHOWN
        ));
    }

    // The second onboarding, reported as its own fact.
    out.push_str("<h2>registry onboarding</h2>");
    match &measured.registry {
        Some(registry) => {
            let named = registry.rbit_entries > 0;
            out.push_str(&format!(
                "<p>{}<b>{}</b></p>",
                lamp(if named { "up" } else { "warn" }, if named { "registered" } else { "not registered" }),
                if named {
                    format!("the vendormod registry names rbit {}×", registry.rbit_entries)
                } else {
                    "the vendormod registry holds no entry naming rbit".to_string()
                }
            ));
            out.push_str(&format!(
                "<p class=\"fact\">registry <b>{}</b> · <b>{}</b> modules · source_dir <b>{}</b></p>",
                esc(&registry.path),
                registry.modules,
                esc(&registry.source_dir)
            ));
            out.push_str(
                "<p class=\"note\">the registry indexes its own <code>source_dir</code>; an rbit module absent from it is \
                 not evidence that the module is missing, only that this registry never scanned the checkout</p>",
            );
        }
        None => out.push_str(
            "<p>No readable vendormod registry on this host — that is <b>unknown</b> onboarding, not a pass.</p>",
        ),
    }

    // Members, so the worklist has a denominator.
    out.push_str("<h2>members</h2>");
    let mut body = String::new();
    for member in &measured.members {
        body.push_str(&format!(
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&member.path),
            esc(&member.name),
            esc(&member.kind),
            member.dependencies
        ));
    }
    out.push_str(&rows(&["path", "crate", "kind", "direct deps"], body));

    if !measured.unread.is_empty() {
        out.push_str("<h2>not read</h2><ul>");
        for what in &measured.unread {
            out.push_str(&format!("<li class=\"mono\">{}</li>", esc(what)));
        }
        out.push_str("</ul>");
    }

    out
}

fn worklist_html(measured: &Ledger, limit: usize) -> String {
    format!(
        "<p>{}<b>{}</b></p>\n{}",
        lamp(status(measured), status_label(measured)),
        esc(&headline(measured)),
        worklist_table(measured, limit)
    )
}

fn worklist_table(measured: &Ledger, limit: usize) -> String {
    let remaining = measured.remaining();
    let mut body = String::new();
    for dep in remaining.iter().take(limit) {
        body.push_str(&format!(
            "<tr><td class=\"mono\">{}</td><td>{}</td><td class=\"mono\">{}</td></tr>",
            esc(&dep.name),
            dep.members,
            esc(&requirement(dep))
        ));
    }
    if remaining.is_empty() {
        body.push_str("<tr><td colspan=\"3\" class=\"bar\">every third-party crate resolves to a path</td></tr>");
    }
    rows(&["crate", "members", "requirement"], body)
}

fn requirement(dep: &ThirdParty) -> String {
    match dep.versions.as_slice() {
        [] => "unspecified".to_string(),
        [one] => one.clone(),
        many => many.join(", "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &str, query: &str) -> String {
        format!(r#"{{"protocol":"kant-tile/1","mount":"vendormod","method":"GET","path":"{path}","query":{{{query}}},"body":null}}"#)
    }

    #[test]
    fn the_tile_pings() {
        assert_eq!(tile_ping(), 1);
    }

    #[test]
    fn the_worklist_names_crates_and_never_claims_a_pass() {
        let Some(_measured) = ledger() else {
            eprintln!("no rbit workspace on this host — pages not asserted");
            return;
        };
        let text = render(&request("", "\"format\":\"json\""));
        assert_eq!(text.status, 200);
        let value: serde_json::Value = serde_json::from_str(&text.body).unwrap();
        assert_eq!(value["tile"], "vendormod");
        assert_eq!(value["measured"], true);
        assert!(value["headline"]
            .as_str()
            .unwrap()
            .starts_with("continue vendorizing"));
        // The status is the conjunction, not a constant: it may only be "up" when
        // the registry names the project *and* every vendored module is pinned.
        let registered = value["ledger"]["registry"]["rbit_entries"].as_u64().unwrap_or(0);
        let pinned = value["ledger"]["vendored"]
            .as_array()
            .map(|modules| modules.iter().all(|module| {
                module["patched"] == true && module["excluded"] == true
            }))
            .unwrap_or(false);
        assert_eq!(value["status"], if registered > 0 && pinned { "up" } else { "warn" });
        let worklist = value["worklist"].as_array().unwrap();
        assert!(!worklist.is_empty());
        let first = &worklist[0];
        assert!(first["crate"].is_string());
        assert!(!ledger::names_rbit("submodules/arbitrary"));
    }

    #[test]
    fn an_unknown_page_is_a_404_not_a_blank_ledger() {
        let answer = render(&request("nope", ""));
        assert_eq!(answer.status, 404);
    }
}
