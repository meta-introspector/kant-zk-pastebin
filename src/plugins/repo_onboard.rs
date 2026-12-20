//! 🧾 repo-onboard tile — the status of the ZOS `repo-onboard` plugin, rendered
//! from the paste itself.
//!
//! The paste is the JSON status document the plugin's verification emits: its
//! identity, its six operations, the checks that were actually run, the live
//! results from real host data, and the next steps with the command that starts
//! each one. The status itself is content that travels with the paste —
//! content-addressed, nothing fetched to draw it.
//!
//! An operation has two buttons. `copy` puts the command on the clipboard, for
//! work that belongs in a shell. `run` asks the `repo-onboard` tile mount
//! (`POST /tile/repo-onboard/<op>`) to execute it here and shows the answer —
//! which is why it needs a session: executing a mount is executing code, so the
//! host answers a `run` only for a browser that has logged in once with the
//! deployment token. The tile supplies the login box when the host says 401;
//! nothing here knows the token.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde_json::Value;
use std::collections::HashMap;

pub struct RepoOnboardPlugin;

impl RepoOnboardPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for RepoOnboardPlugin {
    fn name(&self) -> &str {
        "repo-onboard"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "repo onboarding plugin status — ops, checks, live results, next steps"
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
                let hit = is_repo_onboard(&content);
                result.insert("is_repo_onboard".into(), hit.to_string());
                if hit {
                    let base = input
                        .extra
                        .get("base_path")
                        .cloned()
                        .unwrap_or_default();
                    result.insert("tile_html".into(), render_tile_html(&content, &base));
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

/// Content trigger: a JSON document that names this tile. Parsing rather than
/// pattern-matching keeps prose that merely mentions `repo-onboard` from
/// growing a tile.
pub fn is_repo_onboard(content: &str) -> bool {
    status_doc(content).is_some()
}

/// The status document inside the paste. The paste store keeps a `Title:` /
/// `CID:` / `DASL:` header block above the content it was given, so the
/// document starts at the first `{` and ends where the parser says it does —
/// a whole-body parse only works for content that is read back raw.
fn status_doc(content: &str) -> Option<Value> {
    let start = content.find('{')?;
    let mut values = serde_json::Deserializer::from_str(&content[start..]).into_iter::<Value>();
    let doc = values.next()?.ok()?;
    let is_ours = doc.get("tile").and_then(|t| t.as_str()) == Some("repo-onboard");
    if is_ours {
        Some(doc)
    } else {
        None
    }
}

fn s(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Counts and details are escaped, then the whole thing lands inside one HTML
/// string: every value here is paste content, so all of it is treated as text.
///
/// `base` is the host's path prefix (`/pastebin`, or empty at the root), so the
/// run buttons reach the mount and the login endpoint on the same origin
/// whatever the deployment's prefix is.
pub fn render_tile_html(body: &str, base: &str) -> String {
    let doc: Value = match status_doc(body) {
        Some(v) => v,
        None => return String::new(),
    };
    let plugin = doc.get("plugin").cloned().unwrap_or(Value::Null);
    let name = s(&plugin, "name");
    let version = s(&plugin, "version");

    let mut checks = String::new();
    for c in doc
        .get("checks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let pass = s(&c, "status") == "pass";
        let (mark, color) = if pass {
            ("✓", "#3fb950")
        } else {
            ("✗", "#f85149")
        };
        checks.push_str(&format!(
            "<div class=\"ro-check\"><span style=\"color:{color}\">{mark}</span> \
             <b>{what}</b> <span style=\"color:#8b949e\">{detail}</span></div>",
            color = color,
            mark = mark,
            what = esc(&s(&c, "what")),
            detail = esc(&s(&c, "detail")),
        ));
    }

    let mut ops = String::new();
    for op in doc
        .get("ops")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let op_name = s(&op, "name");
        let input = s(&op, "input");
        let arg = if input.trim().is_empty() {
            "{}".to_string()
        } else {
            input.clone()
        };
        let call = format!("zos invoke repo-onboard {} '{}'", op_name, arg);
        ops.push_str(&format!(
            "<div class=\"ro-op\" data-op=\"{name}\" style=\"margin:6px 0;padding:6px;\
             border:1px solid #21262d;border-radius:4px\">\
             <div><b style=\"color:#58a6ff\">{name}</b> \
             <span style=\"color:#8b949e\">{does}</span></div>\
             <div style=\"display:flex;gap:6px;margin-top:4px\">\
             <input class=\"ro-arg\" spellcheck=\"false\" value=\"{arg}\" \
             style=\"flex:1;background:#0d1117;color:#c9d1d9;border:1px solid #30363d;\
             border-radius:4px;padding:3px 6px;font-size:11px;font-family:monospace\">\
             <button class=\"ro-run\" \
             style=\"background:#1f6feb;color:#fff;border:none;border-radius:4px;\
             padding:3px 10px;cursor:pointer;font-size:11px\">run</button>\
             <button class=\"ro-copy\" data-cmd=\"{cmd}\" \
             style=\"background:#21262d;color:#c9d1d9;border:1px solid #30363d;\
             border-radius:4px;padding:3px 8px;cursor:pointer;font-size:11px\">copy</button>\
             </div>\
             <div class=\"ro-login\" hidden style=\"display:flex;gap:6px;margin-top:4px\">\
             <input class=\"ro-token\" type=\"password\" placeholder=\"KANT_TILE_PUBLISH_TOKEN (once)\" \
             style=\"flex:1;background:#0d1117;color:#c9d1d9;border:1px solid #d29922;\
             border-radius:4px;padding:3px 6px;font-size:11px\">\
             <button class=\"ro-login-go\" \
             style=\"background:#d29922;color:#000;border:none;border-radius:4px;\
             padding:3px 10px;cursor:pointer;font-size:11px\">log in</button></div>\
             <pre class=\"ro-res\" hidden style=\"margin:4px 0 0 0;padding:6px;\
             background:#010409;border:1px solid #21262d;border-radius:4px;font-size:11px;\
             max-height:260px;overflow:auto;white-space:pre-wrap\"></pre></div>",
            name = esc(&op_name),
            does = esc(&s(&op, "does")),
            arg = esc(&arg),
            cmd = esc(&call),
        ));
    }

    let mut live = String::new();
    for r in doc
        .get("live")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        live.push_str(&format!(
            "<div class=\"ro-live\"><span style=\"color:#58a6ff\">{op}</span> \
             <span style=\"color:#8b949e\">{result}</span></div>",
            op = esc(&s(&r, "op")),
            result = esc(&s(&r, "result")),
        ));
    }

    let mut next = String::new();
    for (i, n) in doc
        .get("next")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        next.push_str(&format!(
            "<div class=\"ro-next\">\
             <div><b style=\"color:#d29922\">{i}. {title}</b> \
             <span style=\"color:#8b949e\">{why}</span></div>\
             <div style=\"display:flex;gap:6px;align-items:center;margin-top:4px\">\
             <code style=\"flex:1;background:#0d1117;border:1px solid #21262d;\
             border-radius:4px;padding:4px 6px;font-size:11px;overflow:auto;white-space:nowrap\">{cmd}</code>\
             <button class=\"ro-copy\" data-cmd=\"{cmd}\" \
             style=\"background:#238636;color:#fff;border:none;border-radius:4px;\
             padding:4px 10px;cursor:pointer;font-size:11px\">copy</button></div></div>",
            i = i + 1,
            title = esc(&s(&n, "title")),
            why = esc(&s(&n, "why")),
            cmd = esc(&s(&n, "cmd")),
        ));
    }

    let loaded = plugin
        .get("loaded")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let (dot, dot_color, state) = if loaded {
        ("●", "#3fb950", "loaded by zos_server")
    } else {
        ("○", "#8b949e", "not loaded")
    };

    let mut html = String::new();
    html.push_str(
        "<div class=\"repo-onboard-tile\" style=\"background:#0d1117;border:1px solid #1f6feb;\
         border-radius:8px;padding:15px;margin:15px 0;font-family:monospace;color:#c9d1d9\">",
    );
    html.push_str(&format!(
        "<h3 style=\"color:#1f6feb;margin:0 0 2px 0\">🧾 repo-onboard <span style=\"color:{dot_color}\">{dot}</span> \
         <span style=\"color:#8b949e;font-size:13px;font-weight:normal\">v{version} · {state}</span></h3>",
        dot_color = dot_color,
        dot = dot,
        version = esc(&version),
        state = state,
    ));
    html.push_str(&format!(
        "<div style=\"color:#8b949e;font-size:12px\">plugin <b style=\"color:#c9d1d9\">{name}</b> · \
         binary <span style=\"color:#8b949e\">{binary}</span></div>",
        name = esc(&name),
        binary = esc(&s(&plugin, "binary")),
    ));
    if !checks.is_empty() {
        html.push_str(&format!(
            "<div style=\"border-top:1px solid #21262d;margin-top:10px;padding-top:8px;font-size:12px\">\
             <div style=\"color:#8b949e;margin-bottom:4px\">checks</div>{checks}</div>",
            checks = checks
        ));
    }
    if !live.is_empty() {
        html.push_str(&format!(
            "<div style=\"border-top:1px solid #21262d;margin-top:10px;padding-top:8px;font-size:12px\">\
             <div style=\"color:#8b949e;margin-bottom:4px\">live results</div>{live}</div>",
            live = live
        ));
    }
    if !ops.is_empty() {
        html.push_str(&format!(
            "<div style=\"border-top:1px solid #21262d;margin-top:10px;padding-top:8px;font-size:12px\">\
             <div style=\"color:#8b949e;margin-bottom:4px\">operations \
             <span style=\"color:#484f58\">· run executes here, copy puts it on the clipboard</span></div>\
             {ops}</div>",
            ops = ops
        ));
    }
    if !next.is_empty() {
        html.push_str(&format!(
            "<div style=\"border-top:1px solid #21262d;margin-top:10px;padding-top:8px;font-size:12px\">\
             <div style=\"color:#8b949e;margin-bottom:4px\">next steps</div>{next}</div>",
            next = next
        ));
    }
    // The two buttons, and the one login. `fetch` is same-origin, so the
    // session cookie rides along and the tile never sees the token after the
    // login call; a 401 from the mount opens the login row in that same row.
    html.push_str(
        "<div class=\"ro-out\" style=\"font-size:11px;color:#8b949e;margin-top:8px\"></div>\n\
         <script>\n\
         if (!window.repoOnboardTile) {\n\
           window.repoOnboardTile = true;\n\
           var RO_BASE = ",
    );
    html.push_str(&serde_json::to_string(base).unwrap_or_else(|_| "\"\"".to_string()));
    html.push_str(
        ";\n\
           function roPost(path, body) {\n\
             return fetch(RO_BASE + path, { method: 'POST', credentials: 'same-origin',\n\
               headers: { 'Content-Type': 'application/json' }, body: body || '{}' });\n\
           }\n\
           function roShow(row, text, warn) {\n\
             var out = row.querySelector('.ro-res');\n\
             out.hidden = false;\n\
             out.style.color = warn ? '#d29922' : '#c9d1d9';\n\
             out.textContent = text;\n\
           }\n\
           async function roRun(row, btn) {\n\
             var op = row.getAttribute('data-op');\n\
             var arg = (row.querySelector('.ro-arg').value || '{}').trim();\n\
             btn.disabled = true;\n\
             roShow(row, 'running ' + op + ' …', true);\n\
             try {\n\
               var r = await roPost('/tile/repo-onboard/' + op, arg);\n\
               var text = (await r.text()).trim();\n\
               if (r.status === 401 || r.status === 403) {\n\
                 row.querySelector('.ro-login').hidden = false;\n\
                 roShow(row, r.status + ' · ' + text, true);\n\
               } else {\n\
                 roShow(row, (r.ok ? '' : r.status + ' · ') + text, !r.ok);\n\
               }\n\
             } catch (e) { roShow(row, 'request failed: ' + e, true); }\n\
             btn.disabled = false;\n\
           }\n\
           async function roLogin(row) {\n\
             var field = row.querySelector('.ro-token');\n\
             var token = (field.value || '').trim();\n\
             if (!token) { return; }\n\
             var r = await roPost('/api/tiles/login', JSON.stringify({ token: token }));\n\
             if (!r.ok) { roShow(row, 'login failed · ' + (await r.text()).trim(), true); return; }\n\
             field.value = '';\n\
             row.querySelector('.ro-login').hidden = true;\n\
             roRun(row, row.querySelector('.ro-run'));\n\
           }\n\
           document.addEventListener('click', function (e) {\n\
             var b = e.target.closest('.ro-copy');\n\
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
             var run = e.target.closest('.ro-run');\n\
             if (run) { roRun(run.closest('.ro-op'), run); return; }\n\
             var go = e.target.closest('.ro-login-go');\n\
             if (go) { roLogin(go.closest('.ro-op')); }\n\
           });\n\
         }\n\
         </script></div>",
    );
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = r#"{
      "tile": "repo-onboard",
      "plugin": {"name": "repo-onboard", "version": "0.1.0", "binary": "/tmp/x.so", "loaded": true},
      "checks": [{"what": "unit tests", "status": "pass", "detail": "13/13"}],
      "ops": [{"name": "dedup_blobs", "input": "{\"root\":\"/x\"}", "does": "blob dedup"}],
      "live": [{"op": "dedup_blobs", "result": "3 repos"}],
      "next": [{"title": "Submodules", "why": "not yet", "cmd": "cargo test"}]
    }"#;

    #[test]
    fn a_status_document_raises_the_tile() {
        assert!(is_repo_onboard(DOC));
        assert!(!is_repo_onboard("plain text about repo-onboard"));
        assert!(!is_repo_onboard("{\"tile\":\"zkperf\"}"));
        assert!(!is_repo_onboard("{not json"));
    }

    #[test]
    fn the_tile_shows_the_status_it_was_given() {
        let html = render_tile_html(DOC, "/pastebin");
        for want in [
            "repo-onboard",
            "v0.1.0 · loaded by zos_server",
            "13/13",
            "blob dedup",
            "3 repos",
            "Submodules",
            "cargo test",
            "data-cmd=",
            // The run path: the mount, the login endpoint and the prefix the
            // page was served under, all as literal addresses.
            "var RO_BASE = \"/pastebin\"",
            "'/tile/repo-onboard/' + op",
            "'/api/tiles/login'",
            "class=\"ro-run\"",
            "KANT_TILE_PUBLISH_TOKEN (once)",
        ] {
            assert!(html.contains(want), "tile is missing {:?}", want);
        }
        // The op's documented input is what the run button starts from.
        assert!(html.contains("value=\"{&quot;root&quot;:&quot;/x&quot;}\""), "input not prefilled");
    }

    #[test]
    fn paste_content_is_escaped_not_interpreted() {
        let doc = DOC.replace("blob dedup", "<img src=x onerror=alert(1)>");
        let html = render_tile_html(&doc, "");
        assert!(!html.contains("<img src=x"), "raw tag leaked: {}", html);
        assert!(html.contains("&lt;img src=x"));
    }

    #[test]
    fn the_stores_header_block_does_not_hide_the_document() {
        // What the paste view actually hands over: the spool's headers, a blank
        // line, then the document — plus a footer trailer after it.
        let stored = format!(
            "--- 20260101_000000_x ---\nTitle: t\nDASL: 0xda51\n\n{}\n-- trailer --\n",
            DOC
        );
        assert!(is_repo_onboard(&stored));
        let html = render_tile_html(&stored, "");
        assert!(html.contains("v0.1.0 · loaded by zos_server"), "tile did not render");
    }

    #[test]
    fn a_document_without_the_marker_renders_nothing() {
        assert!(render_tile_html("{\"tile\":\"other\"}", "").is_empty());
        assert!(render_tile_html("not json", "").is_empty());
    }
}
