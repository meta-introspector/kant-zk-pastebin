//! gitmaster-tile — the gitmaster's office, as a ZOS tile.
//!
//! gitplan.org says a service is only deployed when a pipeline built it, a
//! forgejo project holds it, its data is addressable by CID, a task names it,
//! and a SPARQL query can find it — and that the policy does not exist until
//! those five are measured per unit. This tile is that measurement, and the
//! office where the evidence lives.
//!
//! It reads six sources, one plugin each (`plan`, `git`, `nora`, `pipelight`,
//! `rgit`, `plocate`, `systemd` in `plugin::all`), caches each finding for a
//! few seconds, and prints a five-property scoreboard. Every plugin reports
//! `unknown` rather than a pass when it cannot prove the property: gitplan.org
//! measured "zero of them provably satisfy all five" and this tile must not
//! improve on that number by guessing.
//!
//! Paths:
//!
//!   - `""` / `/`              the office: the plan, the lamps, the scoreboard top
//!   - `/plan`                 gitplan.org, parsed
//!   - `/plugins`              the registry
//!   - `/plugins/<id>`         one plugin; `/plugins/plocate?q=nginx` searches
//!   - `/conformance`          the five-property table, per unit
//!   - `?format=json`          any of the above, as JSON
//!
//! Nothing here writes. Probes are TCP connects, `systemctl show`, `plocate -c`
//! and filesystem reads, all bounded by a deadline and a cached result.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

pub mod conformance;
pub mod http;
pub mod plugin;
pub mod plugins;

use plugin::{Ctx, Finding, Plugin, Status, Table};

/// How long a plugin finding is reused before it is asked again.
const CACHE_TTL: Duration = Duration::from_secs(20);
/// The scoreboard is heavier (one request per unit), so it lives longer.
const CONFORMANCE_TTL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// The tiles' ABI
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
        .unwrap_or_else(|_| error(500, "the gitmaster dropped the ledger"));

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

fn json_response(value: &Value) -> Response {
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

fn findings() -> &'static Mutex<Vec<(String, Instant, Finding)>> {
    static CELL: OnceLock<Mutex<Vec<(String, Instant, Finding)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

/// Ask a plugin, reusing a finding younger than `CACHE_TTL`.
fn probe(plugin: &dyn Plugin, cx: &Ctx) -> Finding {
    let id = plugin.id();
    if let Ok(cache) = findings().lock() {
        if let Some((_, at, finding)) = cache.iter().find(|(key, _, _)| key == id) {
            if at.elapsed() < CACHE_TTL {
                return finding.clone();
            }
        }
    }
    let finding = plugin.probe(cx);
    if let Ok(mut cache) = findings().lock() {
        cache.retain(|(key, _, _)| key != id);
        cache.push((id.to_string(), Instant::now(), finding.clone()));
    }
    finding
}

fn conformance_cache() -> &'static Mutex<Option<(Instant, conformance::Report)>> {
    static CELL: OnceLock<Mutex<Option<(Instant, conformance::Report)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn scoreboard(cx: &Ctx, limit: usize) -> conformance::Report {
    if let Ok(cache) = conformance_cache().lock() {
        if let Some((at, report)) = cache.as_ref() {
            if at.elapsed() < CONFORMANCE_TTL && report.units.len() >= limit.min(report.units.len())
            {
                return report.clone();
            }
        }
    }
    let report = conformance::build(cx, limit);
    if let Ok(mut cache) = conformance_cache().lock() {
        *cache = Some((Instant::now(), report.clone()));
    }
    report
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

pub fn esc(text: &str) -> String {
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

fn lamp(status: Status) -> String {
    format!(
        "<span class=\"lamp {}\" title=\"{}\"></span>",
        status.lamp(),
        status.label()
    )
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
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(300px,1fr));gap:10px}
.card{border:1px solid #1c2229;padding:10px 12px;background:#0f1318}
.card .what{color:#6c7a89;font-size:.9em}
.fact{color:#8b98a7} .fact b{color:#d7dde5;font-weight:400}
.note{color:#8b98a7;border-left:2px solid #2a3542;padding-left:10px;margin:10px 0}
.bar{color:#6c7a89} .yes{color:#4be07a} .no{color:#f2545b} .unk{color:#7f8fa2}
";

fn shell(title: &str, subtitle: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{}</title><style>{}</style></head>\n<body><h1>GITMASTER'S OFFICE <span class=\"sub\">{}</span></h1>\n{}\n<p class=\"note\">read-only: probes are TCP connects, systemctl show, plocate -c and filesystem reads; findings cached {} s</p>\n</body></html>",
        esc(title),
        STYLE,
        esc(subtitle),
        body,
        CACHE_TTL.as_secs()
    )
}

fn table_html(table: &Table) -> String {
    if table.is_empty() {
        return "<p class=\"bar\">no rows</p>".to_string();
    }
    let mut out = String::from("<table><thead><tr>");
    for column in &table.columns {
        out.push_str(&format!("<th>{}</th>", esc(column)));
    }
    out.push_str("</tr></thead><tbody>");
    for row in &table.rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str(&format!("<td class=\"mono\">{}</td>", esc(cell)));
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
    out
}

fn finding_html(finding: &Finding) -> String {
    let mut out = format!(
        "<p>{}<b>{}</b></p>",
        lamp(finding.status),
        esc(&finding.headline)
    );
    if !finding.facts.is_empty() {
        out.push_str("<table><tbody>");
        for fact in &finding.facts {
            out.push_str(&format!(
                "<tr><th>{}</th><td class=\"mono\">{}</td></tr>",
                esc(&fact.key),
                esc(&fact.value)
            ));
        }
        out.push_str("</tbody></table>");
    }
    if let Some(table) = &finding.table {
        out.push_str(&table_html(table));
    }
    if let Some(note) = &finding.note {
        out.push_str(&format!("<p class=\"note\">{}</p>", esc(note)));
    }
    out
}

fn status_cell(status: Status, detail: &str) -> String {
    let class = match status {
        Status::Up => "yes",
        Status::Down | Status::Missing => "no",
        Status::Degraded => "unk",
        Status::Unknown => "unk",
    };
    format!(
        "<span class=\"{}\">{} {}</span><br><span class=\"bar\">{}</span>",
        class,
        lamp(status),
        esc(status.label()),
        esc(detail)
    )
}

fn conformance_html(report: &conformance::Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "<p class=\"bar\">{} units measured in {} ms{}</p>",
        report.units.len(),
        report.took_ms,
        if report.truncated { " (truncated — pass ?limit= to widen)" } else { "" }
    ));

    let mut table = String::from("<table><thead><tr><th>unit</th>");
    for property in &report.properties {
        table.push_str(&format!("<th>{}</th>", esc(property)));
    }
    table.push_str("<th>score</th></tr></thead><tbody>");
    for unit in &report.units {
        table.push_str(&format!(
            "<tr><td>{}</td><td class=\"mono\">{}</td>",
            esc(&unit.unit),
            esc(&unit.exec)
        ));
        for cell in &unit.cells {
            table.push_str(&format!("<td>{}</td>", status_cell(cell.status, &cell.detail)));
        }
        let (passed, measurable) = unit.score();
        table.push_str(&format!(
            "<td>{passed}/{measurable}<br><span class=\"bar\">repo: {}</span></td></tr>",
            esc(&unit.mapping)
        ));
    }
    table.push_str("</tbody></table>");
    out.push_str(&table);

    let pools: Vec<String> = report
        .pools
        .iter()
        .map(|(port, up)| format!("{port}: {}", if *up { "up" } else { "down" }))
        .collect();
    out.push_str(&format!(
        "<p class=\"note\">pools {} · sparql: {} {}</p>",
        pools.join(", "),
        lamp(report.sparql.status),
        esc(&report.sparql.detail)
    ));
    out.push_str(
        "<p class=\"note\">a unit cannot pass a property it was not measured on: shmem has no per-service registration step, and SPARQL holds no unit records yet, so both stay <b>unknown</b> — which is why the plan's honest baseline is that no service provably satisfies all five.</p>",
    );
    out
}

fn office_html(cx: &Ctx) -> String {
    let mut body = String::new();

    // The plan first: it is the thing the lamps are measured against.
    let plan = probe(&plugins::plan::Plan, cx);
    body.push_str("<h2>the plan</h2>");
    body.push_str(&finding_html(&plan));

    body.push_str("<h2>the sources</h2><div class=\"grid\">");
    for plugin in plugins::all() {
        if plugin.id() == "plan" {
            continue;
        }
        let finding = probe(plugin.as_ref(), cx);
        body.push_str(&format!(
            "<div class=\"card\"><a href=\"plugins/{}\">{}</a> {}<div class=\"what\">{}</div><div class=\"mono\">{}</div></div>",
            plugin.id(),
            lamp(finding.status),
            esc(plugin.title()),
            esc(&finding.headline),
            esc(plugin.what())
        ));
    }
    body.push_str("</div>");

    let report = scoreboard(cx, 6);
    body.push_str("<h2>five properties, per unit</h2>");
    body.push_str(&conformance_html(&report));
    body.push_str("<p class=\"bar\"><a href=\"conformance\">the full scoreboard</a> · <a href=\"plugins\">the plugin registry</a> · <a href=\"fleet.json\">fleet.json</a></p>");
    shell("gitmaster", "the gitplan policy, measured", &body)
}

/// rbit is thirty plugins, not one. This is the tree they hang from: every
/// workspace member as its own route, with the module count stated so an empty
/// list is visibly empty rather than quietly short.
fn modules_html(_cx: &Ctx) -> String {
    let root = plugins::rbit::workspace();
    let modules = root
        .as_deref()
        .map(plugins::rbit::discover)
        .unwrap_or_default();
    let mut out = format!(
        "<h2>rgit, decomposed</h2><p class=\"note\">every member of the rbit workspace is a plugin of its own — {} found on this host</p>",
        modules.len()
    );
    let Some(root) = root else {
        out.push_str(
            "<p class=\"mono\">no workspace to decompose; <a href=\"plugins/rgit\">rgit</a> says why</p>",
        );
        return out;
    };
    if modules.is_empty() {
        out.push_str("<p class=\"mono\">the workspace lists no members</p>");
        return out;
    }
    out.push_str("<div class=\"grid\">");
    for module in &modules {
        let finding = plugins::rbit::finding_for(module, &root);
        out.push_str(&format!(
            "<div class=\"card\"><a href=\"plugins/{}\">{}</a> {}<div class=\"mono\">{}</div></div>",
            module.slug(),
            lamp(finding.status),
            esc(module.slug()),
            esc(&finding.headline)
        ));
    }
    out.push_str("</div>");
    out
}

fn plugin_page(plugin: &dyn Plugin, cx: &Ctx, query: &std::collections::BTreeMap<String, String>) -> Response {
    let mut body = format!("<p class=\"what\">{}</p>", esc(plugin.what()));
    if plugin.id() == "plocate" {
        if let Some(term) = query.get("q").filter(|q| !q.trim().is_empty()) {
            match plugins::plocate::search(term, 60) {
                Ok((total, hits)) => {
                    body.push_str(&format!(
                        "<p>{}<b>{}</b> — {} hits for <code>{}</code></p>",
                        lamp(if total > 0 { Status::Up } else { Status::Degraded }),
                        esc(&format!("{total} hits")),
                        hits.len(),
                        esc(term)
                    ));
                    let mut table = Table::new(&["path"]);
                    for hit in hits {
                        table.push(vec![hit]);
                    }
                    body.push_str(&table_html(&table));
                }
                Err(e) => {
                    body.push_str(&format!("<p>{}<b>search failed</b> <code>{}</code></p>", lamp(Status::Missing), esc(&e)));
                }
            }
        }
    }
    body.push_str(&finding_html(&probe(plugin, cx)));
    if plugin.id() == "rgit" {
        body.push_str(&modules_html(cx));
    }
    html(shell(plugin.title(), plugin.id(), &body))
}

fn fleet_json(cx: &Ctx) -> Value {
    let mut sources = serde_json::Map::new();
    for plugin in plugins::all() {
        let finding = probe(plugin.as_ref(), cx);
        sources.insert(
            plugin.id().to_string(),
            json!({
                "title": plugin.title(),
                "what": plugin.what(),
                "finding": finding.json(),
            }),
        );
    }
    let plan = probe(&plugins::plan::Plan, cx);
    json!({
        "tile": "gitmaster",
        "protocol": "kant-tile/1",
        "plan": {
            "path": cx.plan_path.display().to_string(),
            "headline": plan.headline,
        },
        "sources": sources,
        "pools": conformance::build(cx, 0).pools,
    })
}

fn report_json(report: &conformance::Report) -> Value {
    json!({
        "properties": report.properties,
        "took_ms": report.took_ms,
        "truncated": report.truncated,
        "pools": report.pools.iter().map(|(port, up)| json!({"port": port, "up": up})).collect::<Vec<_>>(),
        "sparql": {"status": report.sparql.status.label(), "detail": report.sparql.detail},
        "units": report.units.iter().map(|u| json!({
            "unit": u.unit,
            "exec": u.exec,
            "mapping": u.mapping,
            "repo": u.repo.as_ref().map(|p| p.display().to_string()),
            "score": {"passed": u.score().0, "measurable": u.score().1},
            "cells": u.cells.iter().map(|c| json!({"status": c.status.label(), "detail": c.detail})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn wants_json(query: &std::collections::BTreeMap<String, String>) -> bool {
    query
        .get("format")
        .map(|f| f.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
}

fn limit_from(query: &std::collections::BTreeMap<String, String>) -> usize {
    query
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0 && *l <= 40)
        .unwrap_or(6)
}

/// The whole tile: a path, a query, an answer.
fn render(request_text: &str) -> Response {
    let request: Request = match serde_json::from_str(request_text) {
        Ok(request) => request,
        // An empty body is the mount's root.
        Err(_) if request_text.trim().is_empty() => Request::default(),
        Err(e) => return error(400, &format!("bad request: {e}")),
    };
    let cx = Ctx::from_env();
    let path = request.path.trim_matches('/').to_string();
    let json_wanted = wants_json(&request.query);

    if path.is_empty() {
        if json_wanted {
            return json_response(&fleet_json(&cx));
        }
        return html(office_html(&cx));
    }

    match path.as_str() {
        "fleet.json" => json_response(&fleet_json(&cx)),
        "plan" => {
            let finding = probe(&plugins::plan::Plan, &cx);
            if json_wanted {
                return json_response(&finding.json());
            }
            html(shell(
                "gitplan.org",
                "the policy, parsed",
                &finding_html(&finding),
            ))
        }
        "plugins" => {
            let mut body = String::from("<div class=\"grid\">");
            for plugin in plugins::all() {
                let finding = probe(plugin.as_ref(), &cx);
                body.push_str(&format!(
                    "<div class=\"card\"><a href=\"plugins/{}\">{}</a> {}<div class=\"what\">{}</div><div class=\"mono\">{}</div></div>",
                    plugin.id(),
                    lamp(finding.status),
                    esc(plugin.title()),
                    esc(&finding.headline),
                    esc(plugin.what())
                ));
            }
            body.push_str("</div>");
            body.push_str(&modules_html(&cx));
            if json_wanted {
                return json_response(&fleet_json(&cx));
            }
            html(shell("plugins", "one per source, one per module", &body))
        }
        "conformance" => {
            let report = scoreboard(&cx, limit_from(&request.query));
            if json_wanted {
                return json_response(&report_json(&report));
            }
            html(shell(
                "conformance",
                "gitplan.org's five properties, measured per unit",
                &conformance_html(&report),
            ))
        }
        other => {
            if let Some(id) = other.strip_prefix("plugins/") {
                return match plugins::find(id) {
                    Some(plugin) => {
                        if json_wanted {
                            json_response(&probe(plugin.as_ref(), &cx).json())
                        } else {
                            plugin_page(plugin.as_ref(), &cx, &request.query)
                        }
                    }
                    None => error(
                        404,
                        &format!("no plugin {id}; the registry is {}", plugins::ids().join(", ")),
                    ),
                };
            }
            error(
                404,
                &format!("no such path {other}; try /, plan, plugins, conformance or fleet.json"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_abi_answers_ping() {
        assert_eq!(tile_ping(), 1);
    }

    #[test]
    fn escaping_is_total_enough() {
        assert_eq!(esc("<b a=\"1\">'&</b>"), "&lt;b a=&quot;1&quot;&gt;&#39;&amp;&lt;/b&gt;");
    }

    #[test]
    fn an_empty_request_is_the_root_and_answers_html() {
        let answer = render("");
        assert_eq!(answer.status, 200);
        assert!(answer.content_type.starts_with("text/html"));
        assert!(answer.body.contains("GITMASTER'S OFFICE"));
    }

    #[test]
    fn a_bad_request_is_a_400_not_a_panic() {
        let answer = render("{not json");
        assert_eq!(answer.status, 400);
        assert!(answer.body.contains("bad request"));
    }

    #[test]
    fn unknown_paths_say_what_exists() {
        let answer = render(r#"{"path":"nope"}"#);
        assert_eq!(answer.status, 404);
        assert!(answer.body.contains("conformance"));
    }

    #[test]
    fn the_plugin_registry_lists_a_page_for_every_id() {
        for id in plugins::ids() {
            let request = format!("{{\"path\":\"plugins/{id}\"}}");
            let answer = render(&request);
            assert_eq!(answer.status, 200, "plugin {id} has no page");
        }
    }

    #[test]
    fn an_unknown_plugin_names_the_registry() {
        let answer = render(r#"{"path":"plugins/nope"}"#);
        assert_eq!(answer.status, 404);
        assert!(answer.body.contains("plan"));
    }

    #[test]
    fn json_format_is_honoured_on_the_registry() {
        let answer = render(r#"{"path":"plan","query":{"format":"json"}}"#);
        assert_eq!(answer.content_type, "application/json");
        assert!(answer.body.contains("\"status\""));
    }

    #[test]
    fn the_scoreboard_renders_the_five_properties() {
        let answer = render(r#"{"path":"conformance","query":{"limit":"1"}}"#);
        assert_eq!(answer.status, 200);
        assert!(answer.body.contains("built via pipelight"));
        assert!(answer.body.contains("queryable via SPARQL"));
    }

    #[test]
    fn limit_is_clamped_so_a_query_cannot_ask_for_a_thousand_units() {
        let mut query = std::collections::BTreeMap::new();
        query.insert("limit".to_string(), "9999".to_string());
        assert_eq!(limit_from(&query), 6);
        query.insert("limit".to_string(), "12".to_string());
        assert_eq!(limit_from(&query), 12);
    }
}
