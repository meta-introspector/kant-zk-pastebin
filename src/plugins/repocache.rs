//! Repocache plugin — every known repo (local mirrors, worktrees,
//! checkouts, submodules) joined against the GitHub starred index.
//!
//! Detection is a paste saying so: `[[repocache]]`, or a kant-tile/1
//! mount naming this plugin. Data files are written by the
//! repocache-ingest pipeline (deploy/bin/repocache-ingest in the fast
//! repo, run by pipelight via fast-repocache-worker):
//!   /mnt/data3/repocache/master-list.tsv
//!   /mnt/data3/repocache/starred.jsonl
//!
//! Actions (POST /plugin/repocache/<paste-id>, JSON):
//!   {"action":"status"}                         counts + starred join summary
//!   {"action":"search","q":"lean","kind":"mirror","filter":"starred","limit":"50"}
//!   {"action":"detail","path":"/home/.../lean4.git"}
//!   {"action":"ingest"|"starred"|"check"}       spool a request for
//!     fast-repocache-worker, which runs the pipelight pipeline.
//!
//! The card itself carries no script: its forms post to the tile-service
//! repocache tile (same-origin, form+iframe), which renders search and
//! handles the spool write.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, HashMap};

const DATA_TSV: &str = "/mnt/data3/repocache/master-list.tsv";
const STARRED: &str = "/mnt/data3/repocache/starred.jsonl";
const SPOOL: &str = "/dev/shm/repocache-requests";

pub struct RepocachePlugin;
impl RepocachePlugin { pub fn new() -> Self { Self } }

pub fn is_repocache(body: &str) -> bool {
    body.contains("[[repocache]]")
        || (body.contains("kant-tile/1") && body.contains("\"repocache\""))
}

#[derive(Clone, Debug)]
struct Entry { kind: String, owner: String, repo: String, path: String, url: String }
impl Entry { fn id(&self) -> String { format!("{}/{}", self.owner.to_lowercase(), self.repo.to_lowercase()) } }

fn load_entries() -> Result<Vec<Entry>, String> {
    let text = std::fs::read_to_string(DATA_TSV).map_err(|e| format!("read {DATA_TSV}: {e} (run ingest)"))?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') { continue; }
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 4 { continue; }
        out.push(Entry { kind: p[0].into(), owner: p[1].into(), repo: p[2].into(), path: p[3].into(), url: p.get(4).unwrap_or(&"").to_string() });
    }
    Ok(out)
}

fn load_starred() -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(STARRED) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v.get("full_name").is_some()).collect()
}

fn txt(v: &Value, k: &str) -> String { v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string() }
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn stats(entries: &[Entry], starred: &[Value]) -> (BTreeMap<String, usize>, usize, usize, usize) {
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut local: HashSet<String> = HashSet::new();
    for e in entries { *kinds.entry(e.kind.clone()).or_default() += 1; local.insert(e.id()); }
    let (mut cached, mut missing) = (0usize, 0usize);
    for s in starred {
        if local.contains(&txt(s, "full_name").to_lowercase()) { cached += 1; } else { missing += 1; }
    }
    (kinds, local.len(), cached, missing)
}

pub fn render_repocache_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = esc(paste_id);
    let base = esc(base_path.trim_end_matches('/'));
    let (mut head, mut foot) = (String::new(), String::new());
    match load_entries() {
        Ok(entries) => {
            let starred = load_starred();
            let (kinds, distinct, cached, missing) = stats(&entries, &starred);
            let kinds_s = kinds.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(" · ");
            head = format!("{} entries · {} distinct repos · starred {} ({} cached · {} missing)<br>{}", entries.len(), distinct, starred.len(), cached, missing, kinds_s);
        }
        Err(e) => { head = format!("no index yet: {}", esc(&e)); }
    }
    foot = format!(r#"<form method="post" action="{base}/tile/repocache/" target="repocache-out-{id}" style="margin:8px 0;display:flex;gap:6px;flex-wrap:wrap"><textarea name="body" hidden>[[repocache]]</textarea><input type="hidden" name="paste_id" value="{id}"><input name="q" placeholder="search owner/repo/path…" style="background:#111827;color:#e5e7eb;border:1px solid #374151;border-radius:3px;padding:3px 8px;min-width:220px"><select name="filter" style="background:#111827;color:#e5e7eb;border:1px solid #374151;border-radius:3px"><option value="all">all</option><option value="local">local</option><option value="starred">starred</option><option value="starred-missing">starred-missing</option></select><button style="background:#134e4a;color:#5eead4;border:1px solid #2dd4bf;border-radius:3px;padding:2px 12px;cursor:pointer;font:inherit">🔍 search</button></form>"#);
    format!(r#"<div style="background:#0b0f14;border:1px solid #164e63;border-radius:8px;padding:12px;font-family:monospace;color:#ddd"><h3 style="color:#22d3ee;margin:0 0 4px 0">🗄 Repocache</h3><div style="color:#aaa;font-size:12px">{head}</div>{foot}<iframe name="repocache-out-{id}" title="repocache results" style="width:100%;min-height:260px;border:0;background:#0b0f14;display:block"></iframe></div>"#)
}
fn spool_request(paste_id: &str, action: &str) -> Result<String, String> {
    if !["ingest", "starred", "check"].contains(&action) { return Err(format!("unknown action: {action}")); }
    std::fs::create_dir_all(SPOOL).map_err(|e| e.to_string())?;
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let safe: String = paste_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let fname = format!("{ts}-{safe}-{action}.json");
    let body = serde_json::json!({"action": action, "paste_id": paste_id, "requested_at": ts}).to_string();
    std::fs::write(format!("{SPOOL}/{fname}"), body).map_err(|e| e.to_string())?;
    Ok(fname)
}

impl Plugin for RepocachePlugin {
    fn name(&self) -> &str { "repocache" }
    fn version(&self) -> &str { "0.1.0" }
    fn description(&self) -> &str { "Repo cache — search local repos joined with GitHub starred; ingest via pipelight" }
    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut r: HashMap<String, String> = HashMap::new();
        match action {
            "detect" => {
                let on = is_repocache(&content);
                r.insert("is_repocache".into(), on.to_string());
                if on { r.insert("tile_html".into(), render_repocache_tile_html(&input.id, input.extra.get("base_path").map(|s| s.as_str()).unwrap_or(""))); }
            }
            "status" => match load_entries() {
                Ok(entries) => {
                    let starred = load_starred();
                    let (kinds, distinct, cached, missing) = stats(&entries, &starred);
                    r.insert("status".into(), "ok".into());
                    r.insert("output".into(), format!("{} entries, {} distinct, starred {} ({} cached, {} missing); kinds: {}", entries.len(), distinct, starred.len(), cached, missing, kinds.iter().map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(", ")));
                }
                Err(e) => { r.insert("status".into(), "error".into()); r.insert("output".into(), e); }
            },
            "search" => match load_entries() {
                Ok(entries) => {
                    let starred = load_starred();
                    let q = input.extra.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
                    let kind = input.extra.get("kind").cloned().unwrap_or_else(|| "all".into());
                    let filter = input.extra.get("filter").cloned().unwrap_or_else(|| "all".into());
                    let limit: usize = input.extra.get("limit").and_then(|s| s.parse().ok()).unwrap_or(50).clamp(1, 5000);
                    let sids: HashSet<String> = starred.iter().map(|s| txt(s, "full_name").to_lowercase()).collect();
                    let mut rows: Vec<String> = Vec::new();
                    for e in &entries {
                        if kind != "all" && e.kind != kind { continue; }
                        if !q.is_empty() && !(e.owner.to_lowercase().contains(&q) || e.repo.to_lowercase().contains(&q) || e.path.to_lowercase().contains(&q)) { continue; }
                        if filter == "starred" && !sids.contains(&e.id()) { continue; }
                        if filter == "starred-missing" { continue; }
                        rows.push(format!("{}\t{}\t{}\t{}", e.kind, e.id(), e.path, e.url));
                        if rows.len() >= limit { break; }
                    }
                    if filter == "starred-missing" {
                        let local: HashSet<String> = entries.iter().map(|e| e.id()).collect();
                        for s in &starred {
                            let fn_ = txt(s, "full_name");
                            if local.contains(&fn_.to_lowercase()) { continue; }
                            if !q.is_empty() && !fn_.to_lowercase().contains(&q) { continue; }
                            rows.push(format!("starred-missing\t{}\t{}\t{}", fn_.to_lowercase(), txt(s, "pushed_at"), txt(s, "html_url")));
                            if rows.len() >= limit { break; }
                        }
                    }
                    r.insert("status".into(), "ok".into());
                    r.insert("output".into(), rows.join("\n"));
                }
                Err(e) => { r.insert("status".into(), "error".into()); r.insert("output".into(), e); }
            },
            "ingest" | "starred" | "check" => match spool_request(&input.id, action) {
                Ok(f) => { r.insert("status".into(), "ok".into()); r.insert("output".into(), format!("queued {action} ({f}) — fast-repocache-worker runs pipelight repocache-{action}")); }
                Err(e) => { r.insert("status".into(), "error".into()); r.insert("output".into(), e); }
            },
            other => { r.insert("status".into(), "error".into()); r.insert("output".into(), format!("unknown action: {other}")); }
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detect_markers() {
        assert!(is_repocache("[[repocache]]\nq = \"lean\""));
        assert!(is_repocache("{\"kant-tile/1\":{},\"mount\":\"repocache\"}"));
        assert!(!is_repocache("[[gitmerged]]"));
    }
    #[test]
    fn card_has_no_script() {
        let html = render_repocache_tile_html("abc", "/pastebin");
        assert!(!html.contains("<script"));
        assert!(html.contains("/tile/repocache/"));
    }
}
