//! Nora tile — the crate registry, read through its own HTTP surface.
//!
//! WHY THIS FILE NO LONGER SHELLS OUT
//! ----------------------------------
//! All four buttons used to answer `nora registry actions disabled: no
//! shell-out allowed`: the actions wanted a `git2nora`/`kellnr` CLI, and a tile
//! runs inside the pastebin, so that was the right refusal and the wrong card.
//! The registry speaks HTTP on loopback and needs nothing else, so every action
//! here is a request:
//!
//! | action | route |
//! |---|---|
//! | `list` | `GET /api/ui/dashboard` — the registry's own activity feed |
//! | `search` | `GET /cargo/index/{path}` for the query, plus that feed |
//! | `info` | `GET /cargo/index/{path}`, then `HEAD` the download |
//! | `versions` | `GET /cargo/index/{path}`, one line per version |
//!
//! WHAT THE REGISTRY DOES NOT HAVE
//! -------------------------------
//! There is no collection endpoint: `/cargo/api/v1/crates` and
//! `/api/v1/search` are 404, and `/api-docs/openapi.json` lists no route that
//! enumerates crates. `/cargo/api/v1/crates/{name}` exists in the spec but 404s
//! for crates that are there, so it is not used either. That is why `list` shows
//! the activity feed and says so instead of pretending to be a catalogue, and
//! why `search` probes the index for the name you give it — the index is the one
//! read route that answers truthfully.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use crate::plugins::git2nora::{index_path_for, nora_call};
use std::collections::HashMap;

pub struct NoraPlugin;

impl NoraPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for NoraPlugin {
    fn name(&self) -> &str {
        "nora"
    }
    fn version(&self) -> &str {
        "0.2.0"
    }
    fn description(&self) -> &str {
        "Nora crate registry — its activity, and any crate's published versions, over HTTP"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content).to_string();
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let mut result = HashMap::new();

        let field = |key: &str| {
            input
                .extra
                .get(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        // A box on the tile, else whatever the paste itself names.
        let name = field("name").or_else(|| paste_crate_name(&content));
        let query = field("q").or_else(|| name.clone());

        match action {
            "detect" => {
                let is_nora = is_nora(&content);
                result.insert("is_nora".into(), is_nora.to_string());
                if is_nora {
                    result.insert(
                        "tile_html".into(),
                        render_nora_tile_html(
                            &input.id,
                            &input
                                .extra
                                .get("base_path")
                                .map(|s| s.as_str())
                                .unwrap_or(""),
                            name.as_deref().unwrap_or(""),
                        ),
                    );
                }
            }
            "list" => match dashboard() {
                Ok(report) => {
                    result.insert("status".into(), "ok".into());
                    result.insert("output".into(), report);
                }
                Err(error) => {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(), error);
                }
            },
            "search" => match query {
                None => {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(),
                        "search needs a name: put it in the box, or in a `name = \"…\"` line in the paste.\n\
                         The registry has no search route — what this does is ask the sparse index whether\n\
                         that name exists, and match it against the activity the registry lists.".to_string());
                }
                Some(query) => match search(&query) {
                    Ok(report) => {
                        result.insert("status".into(), "ok".into());
                        result.insert("output".into(), report);
                    }
                    Err(error) => {
                        result.insert("status".into(), "error".into());
                        result.insert("output".into(), error);
                    }
                },
            },
            "info" | "versions" => match name {
                None => {
                    result.insert("status".into(), "error".into());
                    result.insert(
                        "output".into(),
                        "this paste names no crate: use the box, or a `name = \"…\"` line."
                            .to_string(),
                    );
                }
                Some(name) => match versions_of(&name) {
                    Ok((path, status, versions)) => {
                        let report = if action == "versions" {
                            versions_report(&name, &path, status, &versions)
                        } else {
                            info_report(&name, &path, status, &versions)
                        };
                        result.insert("status".into(), "ok".into());
                        result.insert("output".into(), report);
                    }
                    Err(error) => {
                        result.insert("status".into(), "error".into());
                        result.insert("output".into(), error);
                    }
                },
            },
            other => {
                result.insert("error".into(), format!("unknown action: {other}"));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

fn registry() -> String {
    std::env::var("NORA_URL").unwrap_or_else(|_| "http://127.0.0.1:4000".to_string())
}

/// One version line of the sparse index, as the registry wrote it.
struct Published {
    vers: String,
    cksum: String,
    deps: usize,
    features: usize,
    yanked: bool,
}

/// `GET /cargo/index/{path}` — 200 with one JSON line per version, 404 when the
/// name has never been published. Anything else is reported as itself.
fn versions_of(name: &str) -> Result<(String, u16, Vec<Published>), String> {
    let name = name.trim();
    if name.is_empty() || !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "'{name}' is not a crate name: letters, digits, '-' and '_' only."
        ));
    }
    let path = index_path_for(name);
    let (status, body) = nora_call("GET", &format!("/cargo/index/{path}"), "", &[])?;
    if status == 404 {
        return Ok((path, status, Vec::new()));
    }
    if status != 200 {
        return Err(format!(
            "GET /cargo/index/{path} answered HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        ));
    }
    let text = String::from_utf8_lossy(&body);
    let mut versions: Vec<Published> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .filter_map(|value| {
            Some(Published {
                vers: value.get("vers")?.as_str()?.to_string(),
                cksum: value
                    .get("cksum")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                deps: value
                    .get("deps")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0),
                features: value
                    .get("features")
                    .and_then(|v| v.as_object())
                    .map(|o| o.len())
                    .unwrap_or(0),
                yanked: value.get("yanked").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect();
    // The index is append-ordered, but a version list read newest-last is a
    // trap: sort by version so "newest" is not a guess about line order.
    versions.sort_by(|a, b| version_key(&a.vers).cmp(&version_key(&b.vers)));
    Ok((path, status, versions))
}

fn version_key(vers: &str) -> Vec<u64> {
    vers.split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn info_report(name: &str, path: &str, status: u16, versions: &[Published]) -> String {
    let mut out = format!("Crate: {name}\nRegistry: {}\nIndex: GET /cargo/index/{path} → HTTP {status}\n", registry());
    if versions.is_empty() {
        out.push_str("Published versions: none — the name is free\n");
        out.push_str("Publish a paste whose ```toml fence names it, and it appears here.\n");
        return out;
    }
    let newest = versions.last().expect("non-empty");
    out.push_str(&format!(
        "Published versions: {} ({})\nNewest: {}\n  sha256 {}\n  deps {}  features {}  yanked {}\n",
        versions.len(),
        versions
            .iter()
            .map(|v| v.vers.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        newest.vers,
        if newest.cksum.is_empty() { "—" } else { &newest.cksum },
        newest.deps,
        newest.features,
        if newest.yanked { "YES" } else { "no" }
    ));
    let download = format!("/cargo/api/v1/crates/{name}/{}/download", newest.vers);
    match nora_call("GET", &download, "", &[]) {
        Ok((200, bytes)) => out.push_str(&format!(
            "Archive: GET {download} → 200, {} B\n",
            comma(bytes.len() as u64)
        )),
        Ok((code, _)) => out.push_str(&format!("Archive: GET {download} → HTTP {code}\n")),
        Err(error) => out.push_str(&format!("Archive: could not fetch — {error}\n")),
    }
    out.push_str("No shell, no CLI: the index line and the archive are the whole record.\n");
    out
}

fn versions_report(name: &str, path: &str, status: u16, versions: &[Published]) -> String {
    let mut out = format!(
        "Crate: {name}\nIndex: GET /cargo/index/{path} → HTTP {status}\n",
    );
    if versions.is_empty() {
        out.push_str("No versions published.\n");
        return out;
    }
    out.push_str(&format!("\n{:<14} {:<18} {:>4} {:>8}  {}\n", "version", "sha256", "deps", "features", "yanked"));
    for v in versions {
        out.push_str(&format!(
            "{:<14} {:<18} {:>4} {:>8}  {}\n",
            v.vers,
            if v.cksum.len() > 16 { &v.cksum[..16] } else { &v.cksum },
            v.deps,
            v.features,
            if v.yanked { "yes" } else { "no" }
        ));
    }
    out
}

/// `GET /api/ui/dashboard` — totals, per-registry counts, and the recent
/// activity the registry itself publishes. Not a crate catalogue: see the
/// module comment.
fn dashboard() -> Result<String, String> {
    let (status, body) = nora_call("GET", "/api/ui/dashboard", "", &[])?;
    if status != 200 {
        return Err(format!(
            "GET /api/ui/dashboard answered HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        ));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("dashboard is not JSON: {e}"))?;
    let mut out = format!("Registry: {}\n", registry());
    if let Some(stats) = value.get("global_stats") {
        out.push_str(&format!(
            "Totals: {} artifacts, {} B, {} downloads, {:.1}% cached\n",
            num(stats, "artifacts"),
            comma(num(stats, "storage_bytes")),
            num(stats, "downloads"),
            stats
                .get("cache_hit_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        ));
    }
    if let Some(registries) = value.get("registry_stats").and_then(|v| v.as_array()) {
        for registry in registries {
            out.push_str(&format!(
                "  {}: {} artifacts, {} B, {} downloads\n",
                registry.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                num(registry, "artifact_count"),
                comma(num(registry, "size_bytes")),
                num(registry, "downloads")
            ));
        }
    }
    if let Some(activity) = value.get("activity").and_then(|v| v.as_array()) {
        out.push_str(&format!(
            "\nRecent activity ({} events the registry reports):\n",
            activity.len()
        ));
        for event in activity {
            out.push_str(&format!(
                "  {}  {:<10} {}\n",
                event
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(19)
                    .collect::<String>(),
                event.get("action").and_then(|v| v.as_str()).unwrap_or("?"),
                event.get("artifact").and_then(|v| v.as_str()).unwrap_or("?")
            ));
        }
    }
    out.push_str(
        "\nWhy this is activity and not a catalogue: the registry has no collection\n\
         endpoint (/cargo/api/v1/crates and /api/v1/search are 404, and\n\
         /api-docs/openapi.json lists none). Per-crate truth is\n\
         GET /cargo/index/{path}, which Search, Info and Versions use.\n",
    );
    Ok(out)
}

/// A query is honest about what it can do: probe the index for the name, and
/// match the activity feed. There is no full-text search to call.
fn search(query: &str) -> Result<String, String> {
    let query = query.trim();
    let mut out = format!("Query: {query}\nRegistry: {}\n\n", registry());
    let probe = query
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

    if probe {
        let (path, status, versions) = versions_of(query)?;
        match status {
            200 if !versions.is_empty() => out.push_str(&format!(
                "Index probe: GET /cargo/index/{path} → 200, {} version(s): {}\n",
                versions.len(),
                versions
                    .iter()
                    .map(|v| v.vers.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            404 => out.push_str(&format!(
                "Index probe: GET /cargo/index/{path} → 404, no crate of that name\n"
            )),
            other => out.push_str(&format!(
                "Index probe: GET /cargo/index/{path} → HTTP {other}\n"
            )),
        }
    } else {
        out.push_str(&format!(
            "Index probe: skipped — '{query}' is not a crate name\n"
        ));
    }

    let (status, body) = nora_call("GET", "/api/ui/dashboard", "", &[])?;
    if status == 200 {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) {
            let needle = query.to_ascii_lowercase();
            let events: Vec<&serde_json::Value> = value
                .get("activity")
                .and_then(|v| v.as_array())
                .map(|rows| {
                    rows.iter()
                        .filter(|row| {
                            row.get("artifact")
                                .and_then(|v| v.as_str())
                                .map(|a| a.to_ascii_lowercase().contains(&needle))
                                .unwrap_or(false)
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push_str(&format!(
                "\nActivity matches: {} of the last {} events\n",
                events.len(),
                value
                    .get("activity")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0)
            ));
            for event in events {
                out.push_str(&format!(
                    "  {}  {:<10} {}\n",
                    event
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .chars()
                        .take(19)
                        .collect::<String>(),
                    event.get("action").and_then(|v| v.as_str()).unwrap_or("?"),
                    event.get("artifact").and_then(|v| v.as_str()).unwrap_or("?")
                ));
            }
        }
    }
    Ok(out)
}

fn num(value: &serde_json::Value, key: &str) -> u64 {
    value.get(key).and_then(|v| v.as_u64()).unwrap_or(0)
}

fn comma(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The crate a paste names: the `name` in its ```toml manifest, else the first
/// `name = "…"` line, which is what a bare Cargo.toml paste has.
pub fn paste_crate_name(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("name")?.trim_start();
        let rest = rest.strip_prefix('=')?.trim();
        let rest = rest.strip_prefix('"').or_else(|| rest.strip_prefix('\''))?;
        let end = rest.find(['"', '\''])?;
        let candidate = rest[..end].trim();
        // A path, a URL or prose is not a name; the registry only takes
        // letters, digits, '-' and '_'.
        let usable = !candidate.is_empty()
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        usable.then(|| candidate.to_string())
    })
}

pub fn is_nora(content: &str) -> bool {
    content.contains("registry = \"nora\"")
        || content.contains("[[nora]]")
        || content.contains("/cargo/index/")
        || content.contains("nora")
}

// ---------------------------------------------------------------------------
// The card
// ---------------------------------------------------------------------------
//
// The card used to be four buttons that POSTed to `/plugin/nora/<id>`. That
// name is now served by the loaded `nora` tile `.so` (TILES_DIR registers after
// the built-ins and overwrites), whose answer is a `kant-tile/1` **page**, not
// `{status, output}` — so every press came back as HTML and the card printed
// `❌ Error undefined`. A card whose buttons cannot reach its own actions is
// worse than a card that just shows the measurement, so this one does the work
// at render time: two loopback GETs, cached for a few seconds, no press and no
// session. The actions above still answer `/plugin/nora` if the tile ever goes
// away, and the tile's own page is linked for the full picture.

const CARD_TTL: std::time::Duration = std::time::Duration::from_secs(15);

fn cached<T: Clone>(
    slot: &'static std::sync::OnceLock<std::sync::Mutex<(std::time::Instant, T)>>,
    build: &dyn Fn() -> T,
) -> T {
    let cell = slot.get_or_init(|| std::sync::Mutex::new((std::time::Instant::now(), build())));
    let mut held = cell.lock().unwrap_or_else(|poison| poison.into_inner());
    if held.0.elapsed() > CARD_TTL {
        *held = (std::time::Instant::now(), build());
    }
    held.1.clone()
}

fn summary_report() -> String {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<(std::time::Instant, String)>> =
        std::sync::OnceLock::new();
    cached(&SLOT, &|| {
        dashboard().unwrap_or_else(|error| format!("registry unreachable: {error}\n"))
    })
}

fn crate_report(name: &str) -> String {
    match versions_of(name) {
        Ok((path, status, versions)) => info_report(name, &path, status, &versions),
        Err(error) => format!("crate '{name}': {error}\n"),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn render_nora_tile_html(paste_id: &str, base_path: &str, default_name: &str) -> String {
    let crate_block = if default_name.is_empty() {
        String::new()
    } else {
        format!(
            "<h4 style=\"color:#6fd3ff;margin:12px 0 4px 0\">crate {0}</h4>\n<pre style=\"background:#0d0d1a;padding:10px;border-radius:4px;margin:0;max-height:260px;overflow:auto;font-size:12px;white-space:pre-wrap\">{1}</pre>\n",
            escape(default_name),
            escape(&crate_report(default_name))
        )
    };
    format!(
        r#"<div class="nora-tile" id="nora-tile-{0}" style="background:#1a1a2e;border:1px solid #0f0;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#0ff;margin:0 0 8px 0">📦 Nora Registry <span style="color:#6c7a89;font-size:.8em;font-weight:400">read at page build, no press</span></h3>
<pre style="background:#0d0d1a;padding:10px;border-radius:4px;margin:0;max-height:300px;overflow:auto;font-size:12px;white-space:pre-wrap">{2}</pre>
{3}<p style="margin:10px 0 0 0;font-size:12px;color:#8b98a7">the whole tile: <a style="color:#6fd3ff" href="{1}/tile/nora">/tile/nora</a> · the registry itself: <a style="color:#6fd3ff" href="{4}">ui/</a> · the same page as JSON: <a style="color:#6fd3ff" href="{1}/tile/nora?format=json">/tile/nora?format=json</a></p>
</div>"#,
        escape(paste_id),
        base_path,
        escape(&summary_report()),
        crate_block,
        escape(&registry()),
    )
}
