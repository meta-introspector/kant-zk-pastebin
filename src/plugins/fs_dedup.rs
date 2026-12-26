//! 🗄️ fs-dedup tile — the content-addressed tree inventory written by
//! `fs-dedup` in `ipld-car-ipc-shmem-linux`.
//!
//! The tool stores two things per run: a DAG-CBOR summary at
//! `runs/fs-dedup/<run-id>` and a tile definition at `tiles/fs-dedup-<run-id>`
//! whose `metadata` already carries the counts a tile needs. Per-object records
//! live at `fsmeta/<sha256>` — one DAG-CBOR object per unique content, holding
//! stat fields, ELF build-id/arch/NEEDED and the parsed Nix store path.
//!
//! The tile renders from the pending paste when the paste *is* a tile
//! definition, so detection needs no I/O. Anything that has to consult the pool
//! (a run summary, a single object) shells out to `letta-ipld-memory`, the same
//! supported client the tool itself talks through — the pool's HTTP surface
//! only lists block headers, not block content.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;
use std::process::Command;

/// The client binary. Kept env-tunable so a sandbox can point the tile at
/// another pool without a rebuild.
const DEFAULT_LETTA_BIN: &str = "/mnt/data3/dasl/ipld-car-ipc-shmem-linux/target/release/letta-ipld-memory";

pub struct FsDedupPlugin;

impl FsDedupPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for FsDedupPlugin {
    fn name(&self) -> &str {
        "fs-dedup"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "fs-dedup — content-addressed tree inventory: reclaimable duplicates, ELF build-ids, Nix store paths"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let hit = is_fs_dedup(&content);
                result.insert("is_fs_dedup".into(), hit.to_string());
                if hit {
                    let base = input.extra.get("base_path").cloned().unwrap_or_default();
                    result.insert("tile_html".into(), render_tile_html(&content, &base, &input.id));
                }
            }
            "summary" => {
                let html = match parse_tile(&content) {
                    Some(tile) => render_counts(&tile),
                    None => render_run_from_pool(&content),
                };
                result.insert("html".into(), html);
                result.insert("status".into(), "ok".into());
            }
            "groups" => {
                result.insert("html".into(), render_groups(&content));
                result.insert("status".into(), "ok".into());
            }
            "binaries" => {
                result.insert("html".into(), render_binaries(&content));
                result.insert("status".into(), "ok".into());
            }
            "lookup" => {
                // Either an explicit target, or the first sha256 in the paste.
                let target = input
                    .extra
                    .get("target")
                    .cloned()
                    .or_else(|| first_sha256(&content))
                    .unwrap_or_default();
                match fetch_object(&target) {
                    Ok(html) => {
                        result.insert("html".into(), html);
                        result.insert("status".into(), "ok".into());
                    }
                    Err(e) => {
                        result.insert("error".into(), e);
                        result.insert("status".into(), "error".into());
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

// ── Detection ─────────────────────────────────────────────────────────

/// A paste is this tile when it is one of the tool's own objects: a tile
/// definition (`"id": "fs-dedup-…"`), a run summary (carrying `run_block`), or a
/// bare content address with `fsmeta/` beside it. Prose that merely mentions
/// dedup must not claim the tile.
pub fn is_fs_dedup(content: &str) -> bool {
    let t = content.trim_start();
    if !t.starts_with('{') && !content.contains("fsmeta/") {
        return false;
    }
    content.contains("\"fs-dedup-")
        || content.contains("\"run_block\"")
        || (content.contains("fsmeta/") && first_sha256(content).is_some())
}

fn parse_tile(content: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(content.trim()).ok()?;
    // Both a tile definition (metadata.metadata) and a run summary expose the
    // fields we render, just at different depths.
    if v.get("metadata").and_then(|m| m.get("reclaimable_bytes")).is_some() {
        Some(v)
    } else if v.get("reclaimable_bytes").is_some() {
        Some(v)
    } else {
        None
    }
}

fn meta<'a>(tile: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    let m = tile.get("metadata").unwrap_or(tile);
    m.get(key).unwrap_or(&serde_json::Value::Null)
}

fn num(v: &serde_json::Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn human(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn first_sha256(content: &str) -> Option<String> {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 64 <= bytes.len() {
        if bytes[i..i + 64].iter().all(|b| b.is_ascii_hexdigit()) {
            let s = std::str::from_utf8(&bytes[i..i + 64]).ok()?;
            return Some(s.to_ascii_lowercase());
        }
        i += 1;
    }
    None
}

// ── Pool access ───────────────────────────────────────────────────────

fn letta_bin() -> String {
    std::env::var("LETTA_BIN").unwrap_or_else(|_| DEFAULT_LETTA_BIN.to_string())
}

fn get_block(path: &str) -> Result<Vec<u8>, String> {
    let out = Command::new(letta_bin())
        .arg("get")
        .arg(path)
        .output()
        .map_err(|e| format!("letta-ipld-memory not runnable: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "no block at {path}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// Decode a DAG-CBOR object into JSON. `ciborium` is already a dependency of
/// this crate, so a record is read as an object rather than displayed as bytes.
fn decode_cbor(bytes: &[u8]) -> Result<serde_json::Value, String> {
    ciborium::de::from_reader(bytes).map_err(|e| format!("not DAG-CBOR: {e}"))
}

fn fetch_object(sha: &str) -> Result<String, String> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not a sha256: {sha:?}"));
    }
    let bytes = get_block(&format!("fsmeta/{sha}"))?;
    let v = decode_cbor(&bytes)?;
    Ok(render_object(&v))
}

fn render_run_from_pool(content: &str) -> String {
    let path = content
        .split("\"run_block\"")
        .nth(1)
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or_default()
        .to_string();
    if path.is_empty() {
        return "<p class=\"err\">No run summary in this paste.</p>".to_string();
    }
    match get_block(&path).and_then(|b| decode_cbor(&b)) {
        Ok(v) => format!(
            "<h4>Run {}</h4>{}",
            esc(&path),
            render_counts(&v)
        ),
        Err(e) => format!("<p class=\"err\">{}</p>", esc(&e)),
    }
}

// ── Rendering ─────────────────────────────────────────────────────────

pub fn render_tile_html(content: &str, base_path: &str, paste_id: &str) -> String {
    let summary = parse_tile(content)
        .map(|t| render_counts(&t))
        .unwrap_or_else(|| "<p>This paste has no run summary attached.</p>".to_string());
    format!(
        r#"<div class="tile" data-tile="fs-dedup">
  <h3>🗄️ fs-dedup inventory</h3>
  {summary}
  <button onclick="fsDedupAction(this,'groups')">📚 Duplicate groups</button>
  <button onclick="fsDedupAction(this,'binaries')">🧬 Binary metadata</button>
  <button onclick="fsDedupAction(this,'lookup')">🔎 Look up sha256</button>
  <div class="tile-output"></div>
</div>
<script>
async function fsDedupAction(btn, action) {{    const tile = btn.closest('.tile');
  const out = tile.querySelector('.tile-output');
  btn.disabled = true; const label = btn.textContent; btn.textContent = '⏳';
  try {{
    const r = await fetch('{base}/plugin/fs-dedup/{id}', {{
      method: 'POST', headers: {{'Content-Type':'application/json'}},
      body: JSON.stringify({{action}})
    }});
    const j = await r.json();
    out.innerHTML = j.html || j.error || 'no output';
  }} catch (e) {{ out.textContent = 'failed: ' + e; }}
  finally {{ btn.disabled = false; btn.textContent = label; }}
}}
</script>"#,
        summary = summary,
        base = esc(base_path),
        id = esc(paste_id),
    )
}

fn render_counts(v: &serde_json::Value) -> String {
    let objects = num(meta(v, "objects"));
    let names = num(meta(v, "files"));
    let bytes = num(meta(v, "bytes_scanned"));
    let reclaim = num(meta(v, "reclaimable_bytes"));
    let groups = num(meta(v, "duplicate_groups"));
    let bins = num(meta(v, "binaries"));
    let build_ids = num(meta(v, "binaries_with_build_id"));
    let nix = num(meta(v, "nix_paths"));
    let roots = meta(v, "roots");
    let root_list = roots
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| r.as_str())
                .map(esc)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| esc(roots.as_str().unwrap_or("")));
    format!(
        r#"<table class="fsd">
<tr><th>roots</th><td>{roots}</td></tr>
<tr><th>names / objects</th><td>{names} names · {objects} unique inodes</td></tr>
<tr><th>content</th><td>{bytes} scanned · {groups} duplicate groups · <b>{reclaim} reclaimable</b></td></tr>
<tr><th>binaries</th><td>{bins} ELF objects, {build_ids} with build-id · {nix} Nix store paths</td></tr>
</table>"#,
        roots = if root_list.is_empty() { "—".to_string() } else { root_list },
        names = names,
        objects = objects,
        bytes = human(bytes),
        groups = groups,
        reclaim = human(reclaim),
        bins = bins,
        build_ids = build_ids,
        nix = nix,
    )
}

fn render_groups(content: &str) -> String {
    let Some(tile) = parse_tile(content) else {
        return "<p class=\"err\">Paste is not an fs-dedup tile or run summary.</p>".to_string();
    };
    let Some(groups) = meta(&tile, "top_groups").as_array() else {
        return "<p>No duplicate groups: every object in this tree was unique.</p>".to_string();
    };
    if groups.is_empty() {
        return "<p>No duplicate groups.</p>".to_string();
    }
    let mut rows = String::new();
    for g in groups {
        let size = num(g.get("size").unwrap_or(&serde_json::Value::Null));
        let names = num(g.get("names").unwrap_or(&serde_json::Value::Null));
        let inodes = num(g.get("inodes").unwrap_or(&serde_json::Value::Null));
        let reclaim = num(g.get("reclaimable").unwrap_or(&serde_json::Value::Null));
        let sha = g.get("sha256").and_then(|s| s.as_str()).unwrap_or("");
        let paths = g
            .get("paths")
            .and_then(|p| p.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str())
                    .take(3)
                    .map(|p| format!("<code>{}</code>", esc(&short(p))))
                    .collect::<Vec<_>>()
                    .join("<br>")
            })
            .unwrap_or_default();
        rows.push_str(&format!(
            "<tr><td><code>{sha8}…</code></td><td>{size}</td><td>{names} names / {inodes} inodes</td><td>{reclaim}</td><td>{paths}</td></tr>",
            sha8 = esc(&sha[..sha.len().min(8)]),
            size = human(size),
            names = names,
            inodes = inodes,
            reclaim = human(reclaim),
            paths = paths,
        ));
    }
    format!(
        "<table class=\"fsd\"><tr><th>sha256</th><th>size</th><th>names</th><th>reclaimable</th><th>paths</th></tr>{rows}</table>"
    )
}

/// Shorten a path from the left for display. Counted in chars, not bytes: a
/// path with a non-ASCII component must not be cut mid-codepoint.
fn short(p: &str) -> String {
    let n = p.chars().count();
    if n <= 72 {
        p.to_string()
    } else {
        let tail: String = p.chars().skip(n - 70).collect();
        format!("…{tail}")
    }
}

fn render_binaries(content: &str) -> String {
    let Some(tile) = parse_tile(content) else {
        return "<p class=\"err\">Paste is not an fs-dedup tile or run summary.</p>".to_string();
    };
    let list = meta(&tile, "examples")
        .as_array()
        .or_else(|| meta(&tile, "binaries_list").as_array());
    let Some(list) = list else {
        return "<p>No binary metadata in this record.</p>".to_string();
    };
    if list.is_empty() {
        return "<p>No ELF objects in this tree.</p>".to_string();
    }
    let mut rows = String::new();
    for b in list.iter().take(50) {
        let elf = b.get("elf").unwrap_or(&serde_json::Value::Null);
        let nix = b.get("nix").unwrap_or(&serde_json::Value::Null);
        let build_id = elf.get("build_id").and_then(|v| v.as_str()).unwrap_or("—");
        let machine = elf.get("machine").and_then(|v| v.as_str()).unwrap_or("—");
        let etype = elf.get("etype").and_then(|v| v.as_str()).unwrap_or("—");
        let needed = elf
            .get("needed")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let stripped = elf
            .get("stripped")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let nix_label = if nix.is_null() {
            String::new()
        } else {
            format!(
                "{}-{}{}",
                nix.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                nix.get("version").and_then(|v| v.as_str()).unwrap_or(""),
                if nix.get("drv").and_then(|v| v.as_bool()).unwrap_or(false) {
                    " (.drv)"
                } else {
                    ""
                }
            )
        };
        rows.push_str(&format!(
            "<tr><td><code>{path}</code></td><td>{machine} {etype}{stripped}</td><td><code>{build_id}</code></td><td>{needed}</td><td>{nix}</td></tr>",
            path = esc(&short(b.get("path").and_then(|v| v.as_str()).unwrap_or(""))),
            machine = esc(machine),
            etype = esc(etype),
            stripped = if stripped { " (stripped)" } else { "" },
            build_id = esc(build_id),
            needed = needed,
            nix = esc(&nix_label),
        ));
    }
    format!(
        "<table class=\"fsd\"><tr><th>path</th><th>arch</th><th>build-id</th><th>NEEDED</th><th>nix</th></tr>{rows}</table>"
    )
}

fn render_object(v: &serde_json::Value) -> String {
    let elf = v.get("elf").unwrap_or(&serde_json::Value::Null);
    let nix = v.get("nix").unwrap_or(&serde_json::Value::Null);
    let s = |k: &str| -> String {
        v.get(k)
            .map(|x| match x {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "—".into())
    };
    let mut extra = String::new();
    if !elf.is_null() {
        extra.push_str(&format!(
            "<tr><th>ELF</th><td>{} · {} · {}{}</td></tr>\
             <tr><th>build-id</th><td><code>{}</code></td></tr>\
             <tr><th>interpreter</th><td><code>{}</code></td></tr>",
            esc(&s_from(elf, "machine")),
            esc(&s_from(elf, "etype")),
            esc(&s_from(elf, "class")),
            if elf.get("stripped").and_then(|x| x.as_bool()).unwrap_or(false) {
                " · stripped"
            } else {
                ""
            },
            esc(&s_from(elf, "build_id")),
            esc(&s_from(elf, "interpreter")),
        ));
        if let Some(needed) = elf.get("needed").and_then(|x| x.as_array()) {
            let list = needed
                .iter()
                .filter_map(|n| n.as_str())
                .map(|n| format!("<code>{}</code>", esc(n)))
                .collect::<Vec<_>>()
                .join(" ");
            extra.push_str(&format!("<tr><th>NEEDED</th><td>{list}</td></tr>"));
        }
    }
    if !nix.is_null() {
        extra.push_str(&format!(
            "<tr><th>nix store hash</th><td><code>{}</code></td></tr>\
             <tr><th>nix name</th><td>{}-{}{}</td></tr>",
            esc(&s_from(nix, "store_hash")),
            esc(&s_from(nix, "name")),
            esc(&s_from(nix, "version")),
            if nix.get("drv").and_then(|x| x.as_bool()).unwrap_or(false) {
                " (derivation)"
            } else {
                ""
            },
        ));
    }
    format!(
        "<table class=\"fsd\">\
         <tr><th>sha256</th><td><code>{sha}</code></td></tr>\
         <tr><th>size</th><td>{size}</td></tr>\
         <tr><th>mode</th><td><code>{mode:#o}</code> · uid {uid} · gid {gid}</td></tr>\
         <tr><th>mtime</th><td>{mtime}</td></tr>\
         <tr><th>nlink</th><td>{nlink}</td></tr>\
         <tr><th>kind</th><td>{kind}</td></tr>\
         <tr><th>first path</th><td><code>{path}</code></td></tr>\
         {extra}</table>",
        sha = esc(&s("sha256")),
        size = human(num(v.get("size").unwrap_or(&serde_json::Value::Null))),
        mode = num(v.get("mode").unwrap_or(&serde_json::Value::Null)),
        uid = num(v.get("uid").unwrap_or(&serde_json::Value::Null)),
        gid = num(v.get("gid").unwrap_or(&serde_json::Value::Null)),
        mtime = num(v.get("mtime").unwrap_or(&serde_json::Value::Null)),
        nlink = num(v.get("nlink").unwrap_or(&serde_json::Value::Null)),
        kind = esc(&s("kind")),
        path = esc(&s("first_path")),
        extra = extra,
    )
}

fn s_from(v: &serde_json::Value, k: &str) -> String {
    match v.get(k) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) | None => "—".into(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(content: &str, action: &str) -> PluginResult {
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), action.to_string());
        FsDedupPlugin::new().execute(&PluginInput {
            id: "abc".into(),
            content: content.as_bytes().to_vec(),
            mime: "application/json".into(),
            url: "http://localhost/paste/abc".into(),
            extra,
        })
    }

    #[test]
    fn detects_tile_definition() {
        let tile = r#"{"id":"fs-dedup-123-abcd","kind":"pipeline-tile","metadata":{"reclaimable_bytes":42,"objects":3,"top_groups":[]}}"#;
        let r = mk(tile, "detect").unwrap();
        assert_eq!(r.get("is_fs_dedup").map(|s| s.as_str()), Some("true"));
    }

    #[test]
    fn ignores_prose() {
        let r = mk("we deduplicated the nix store yesterday", "detect").unwrap();
        assert_eq!(r.get("is_fs_dedup").map(|s| s.as_str()), Some("false"));
    }

    #[test]
    fn renders_counts() {
        let tile = r#"{"id":"fs-dedup-1-a","metadata":{"objects":10,"files":12,"bytes_scanned":1073741824,"reclaimable_bytes":536870912,"duplicate_groups":2,"binaries":3,"binaries_with_build_id":2,"nix_paths":1,"roots":["/x"]}}"#;
        let r = mk(tile, "summary").unwrap();
        let html = r.get("html").unwrap();
        assert!(html.contains("10 unique inodes"));
        assert!(html.contains("512.0 MiB"));
    }

    #[test]
    fn rejects_bad_lookup() {
        let r = mk("nothing", "lookup").unwrap();
        assert_eq!(r.get("status").map(|s| s.as_str()), Some("error"));
    }
}
