//! 📄 task-enricher tile — surfaces the task-enricher ZOS plugin verbs (document, enrich)
//! and the /api/document enricher API endpoint.
//!
//! The paste contains a JSON tile marker with `"tile": "task-enricher"` and fields
//! `plugin { name, version, binary }` and `ops { document, enrich }` whose
//! `run` buttons invoke `zos-plugin` or the enricher API, and `detect` identifies
//! such content from mere prose that mentions `task-enricher` or `document`.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

pub struct TaskEnricherPlugin;

impl TaskEnricherPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for TaskEnricherPlugin {
    fn name(&self) -> &str {
        "task-enricher"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "task-enricher — ZOS plugin verbs (document, enrich) and /api/document API"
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
                let hit = is_task_enricher(&content);
                result.insert("is_task_enricher".into(), hit.to_string());
                if hit {
                    let base = input
                        .extra
                        .get("base_path")
                        .cloned()
                        .unwrap_or_default();
                    result.insert("tile_html".into(), render_tile_html(&content, &base));
                }
            }
            "document" => {
                // Invoke task-enricher document via the ZOS plugin or API
                result.insert("status".into(), "running".into());
                result.insert(
                    "output".into(),
                    "task-enricher document would run via zos-plugin or API".into(),
                );
            }
            "enrich" => {
                result.insert("status".into(), "running".into());
                result.insert(
                    "output".into(),
                    "task-enricher enrich would run via zos-plugin or API".into(),
                );
            }
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

/// Content trigger: a JSON document that names this tile.
pub fn is_task_enricher(content: &str) -> bool {
    // Look for the tile marker JSON block at the start of the paste body.
    let Some(doc) = detect_tile_json(content) else { return false; };
    let tile = doc.get("tile").and_then(|t| t.as_str()) == Some("task-enricher");
    if tile {
        // Also verify the plugin identity and ops we care about.
        let plugin = doc.get("plugin").and_then(|p| p.as_object());
        let has_name = plugin.map_or(false, |p| p.get("name").and_then(|v| v.as_str()) == Some("task-enricher"));
        let has_version = plugin.map_or(false, |p| p.get("version").and_then(|v| v.as_str()).is_some());
        let has_ops = doc.get("ops").and_then(|v| v.as_array()).map_or(false, |arr| {
            arr.iter()
                .any(|item| item.get("name").and_then(|v| v.as_str()) == Some("document"))
        });
        has_name && has_version && has_ops
    } else {
        false
    }
}

/// Parse the JSON tile marker at the start of paste body content.
fn detect_tile_json(content: &str) -> Option<Value> {
    let start = content.find('{')?;
    let mut deserializer = serde_json::Deserializer::from_str(&content[start..]);
    let doc = serde_json::Value::deserialize(&mut deserializer).ok()?;
    Some(doc)
}

/// Counts and details are escaped, then the whole thing lands inside one HTML
/// string: every value here is paste content, so all of it is treated as text.
///
/// `base` is the host's path prefix (`/pastebin`, or empty at the root), so the
/// run buttons reach the mount and the login endpoint on the same origin
/// whatever the deployment's prefix is.
pub fn render_tile_html(body: &str, base: &str) -> String {
    let doc = match detect_tile_json(body) {
        Some(v) => v,
        None => return String::new(),
    };
    // Only render for our tile marker; other JSON docs are not this tile.
    if doc.get("tile").and_then(|t| t.as_str()) != Some("task-enricher") {
        return String::new();
    }
    let name = value_to_string(&doc, "plugin.name");
    let version = value_to_string(&doc, "plugin.version");

    // Ops: document and enrich buttons that invoke the ZOS plugin binary or API.
    let mut ops = String::new();
    for op in doc
        .get("ops")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let op_name = value_to_string(&op, "name");
        // Build a command: zos-plugin <verb> with optional args from the op.
        let cmd = format!("zos-plugin {} {}", op_name, value_to_string(&op, "args"));
        ops.push_str(&format!(
            "<div class=\"te-op\" data-op=\"{name}\" style=\"margin:6px 0;padding:6px;\
             border:1px solid #21262d;border-radius:4px\">\
             <div><b style=\"color:#58a6ff\">{name}</b> \
             <span style=\"color:#8b949e\">{does}</span></div>\
             <div style=\"display:flex;gap:6px;margin-top:4px\">\
             <input class=\"te-arg\" spellcheck=\"false\" value=\"{args}\" \
             style=\"flex:1;background:#0d1117;color:#c9d1d9;border:1px solid #30363d;\
             border-radius:4px;padding:3px 6px;font-size:11px;font-family:monospace\">\
             <button class=\"te-run\" \
             style=\"background:#1f6feb;color:#fff;border:none;border-radius:4px;\
             padding:3px 10px;cursor:pointer;font-size:11px\">run</button>\
             <button class=\"te-copy\" data-cmd=\"{cmd}\" \
             style=\"background:#21262d;color:#c9d1d9;border:1px solid #30363d;\
             border-radius:4px;padding:3px 8px;cursor:pointer;font-size:11px\">copy</button>\
             </div>",
            name = html_escape(&op_name),
            does = html_escape(&value_to_string(&op, "does")),
            args = html_escape(&value_to_string(&op, "args")),
            cmd = html_escape(&cmd),
        ));
    }

    let mut html = String::new();
    html.push_str(
        "<div class=\"task-enricher-tile\" style=\"background:#0d1117;border:1px solid #1f6feb;\
         border-radius:8px;padding:15px;margin:15px 0;font-family:monospace;color:#c9d1d9\">",
    );
    html.push_str(&format!(
        "<h3 style=\"color:#1f6feb;margin:0 0 2px 0\">📄 task-enricher <span style=\"color:#8b949e;font-size:13px;font-weight:normal\">v{version}</span></h3>",
        version = html_escape(&version),
    ));
    html.push_str(&format!(
        "<div style=\"color:#8b949e;font-size:12px\">plugin <b style=\"color:#c9d1d9\">{name}</b> · \
         ZOS plugin verbs (document, enrich)</div>",
        name = html_escape(&name),
    ));
    if !ops.is_empty() {
        html.push_str(&format!(
            "<div style=\"border-top:1px solid #21262d;margin-top:10px;padding-top:8px;font-size:12px\">\
             <div style=\"color:#8b949e;margin-bottom:4px\">operations</div>{ops}</div>",
            ops = ops
        ));
    }
    // Script for run/copy actions — same-origin fetch with session cookie.
    html.push_str(
        "<div class=\"te-out\" style=\"font-size:11px;color:#8b949e;margin-top:8px\"></div>\n\
         <script>\n\
         if (!window.taskEnricherTile) {\n\
           window.taskEnricherTile = true;\n\
           var TE_BASE = ",
    );
    html.push_str(&serde_json::to_string(base).unwrap_or_else(|_| "\"\"".to_string()));
    html.push_str(
        ";\n\
            function tePost(path, body) {\n\
              return fetch(TE_BASE + path, { method: 'POST', credentials: 'same-origin',\n\
                headers: { 'Content-Type': 'application/json' }, body: body || '{}' });\n\
            }\n\
            function teShow(row, text, warn) {\n\
              var out = row.querySelector('.te-res');\n\
              out.hidden = false;\n\
              out.style.color = warn ? '#d29922' : '#c9d1d9';\n\
              out.textContent = text;\n\
            }\n\
            async function teRun(row, btn) {\n\
              var op = row.getAttribute('data-op');\n\
              var arg = (row.querySelector('.te-arg').value || '{}').trim();\n\
              btn.disabled = true;\n\
              teShow(row, 'running ' + op + ' …', true);\n\
              try {\n\
                var r = await tePost('/tile/task-enricher/' + op, arg);\n\
                var text = (await r.text()).trim();\n\
                if (r.status === 401 || r.status === 403) {\n\
                  row.querySelector('.te-login').hidden = false;\n\
                  teShow(row, r.status + ' · ' + text, true);\n\
                } else {\n\
                  teShow(row, (r.ok ? '' : r.status + ' · ') + text, !r.ok);\n\
                }\n\
              } catch (e) { teShow(row, 'request failed: ' + e, true); }\n\
              btn.disabled = false;\n\
            }\n\
            async function teLogin(row) {\n\
              var field = row.querySelector('.te-token');\n\
              var token = (field.value || '').trim();\n\
              if (!token) { return; }\n\
              var r = await tePost('/api/tiles/login', JSON.stringify({ token: token }));\n\
              if (!r.ok) { teShow(row, 'login failed · ' + (await r.text()).trim(), true); return; }\n\
              field.value = '';\n\
              row.querySelector('.te-login').hidden = true;\n\
              teRun(row, row.querySelector('.te-run'));\n\
            }\n\
            document.addEventListener('click', function (e) {\n\
              var b = e.target.closest('.te-copy');\n\
              if (b) {\n\
                var cmd = b.getAttribute('data-cmd') || '';\n\
                var label = b.textContent;\n\
                var done = function (ok) {\n\
                  b.textContent = ok ? 'copied' : 'copy failed';\n\
                  setTimeout(function () { b.textContent = label; }, 1200);\n\
                };\n\
                if (navigator.clipboard && navigator.clipboard.writeText) {\n\
                  navigator.clipboard.writeText(cmd).then(function () { done(true); },\n\
                    function () { done(false); });\n\
                } else { done(false); }\n\
                return;\n\
              }\n\
              var run = e.target.closest('.te-run');\n\
              if (run) { teRun(run.closest('.te-op'), run); return; }\n\
              var go = e.target.closest('.te-login-go');\n\
              if (go) { teLogin(go.closest('.te-op')); }\n\
            });\n\
         </script></div>",
    );
    html
}

/// Escape a string for use as HTML text or inside a double-quoted attribute.
/// Paste content is untrusted, so every interpolated value goes through this.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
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

/// Utility: get a string value from a serde_json Value path.
fn value_to_string(val: &Value, path: &str) -> String {
    let null = Value::Null;
    let mut current: &Value = val;
    for part in path.split('.') {
        match current {
            Value::Object(map) => current = map.get(part).unwrap_or(&null),
            _ => return String::new(),
        }
    }
    match current {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILE_DOC: &str = r#"{
      "tile": "task-enricher",
      "plugin": {"name": "task-enricher", "version": "0.1.0", "binary": "/tmp/zos-plugin.so"},
      "ops": [
        {"name": "document", "args": "--config /tmp/minimal_config.json --tasks-dir /home/mdupont/dotagents/tasks --dry-run", "does": "run task-enricher document dry-run"},
        {"name": "enrich", "args": "--config /tmp/minimal_config.json --tasks-dir /home/mdupont/dotagents/tasks --dry-run", "does": "run task-enricher enrich dry-run"}
      ],
      "live": [],
      "next": []
    }"#;

    const TILE_DOC_NO_OPS: &str = r#"{
      "tile": "task-enricher",
      "plugin": {"name": "task-enricher", "version": "0.1.0"}
    }"#;

    const PLAIN_TEXT: &str = "This is plain text about task-enricher but has no JSON marker.";

    #[test]
    fn a_tile_marker_raises_the_tile() {
        assert!(is_task_enricher(TILE_DOC));
        assert!(!is_task_enricher(PLAIN_TEXT));
        assert!(!is_task_enricher(TILE_DOC_NO_OPS));
    }

    #[test]
    fn the_tile_shows_the_status_it_was_given() {
        let html = render_tile_html(TILE_DOC, "/pastebin");
        for want in [
            "task-enricher",
            "v0.1.0",
            "document",
            "enrich",
            "data-cmd=",
            "class=\"te-run\"",
            "class=\"te-copy\"",
            "class=\"te-arg\"",
            // The run path: the mount, the login endpoint and the prefix the
            // page was served under, all as literal addresses.
            "var TE_BASE = \"/pastebin\"",
            "'/tile/task-enricher/' + op",
            "'/api/tiles/login'",
            "class=\"te-op\"",
            "te-op",
        ] {
            assert!(
                html.contains(want),
                "tile is missing {:?}",
                want
            );
        }
    }

    #[test]
    fn paste_content_is_escaped_not_interpreted() {
        let doc = TILE_DOC.replace(
            "run task-enricher document dry-run",
            "<img src=x onerror=alert(1)>",
        );
        let html = render_tile_html(&doc, "");
        assert!(!html.contains("<img src=x"), "raw tag leaked: {}", html);
        assert!(html.contains("&lt;img src=x"));
    }

    #[test]
    fn a_document_without_the_marker_renders_nothing() {
        assert!(render_tile_html("{\"tile\":\"other\"}", "").is_empty());
        assert!(render_tile_html("not json", "").is_empty());
    }
}