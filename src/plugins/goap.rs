// Goap plugin — GOAP planner tile for the pastebin.
//
// The tile renders buttons (State / Plan / Tile-Tasks / Agents / Narrative /
// Unregistered) that call the goap-tile HTTP API from the browser. The API
// runs on port 8842 (proxied by nginx at `<base>/goap/` or on 127.0.0.1:8842).
// This mirrors the pipelight tile pattern: no process is spawned in the web
// tier; the browser calls the API directly.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

const MAX_TILE_BUTTONS: usize = 8;

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Returns true if `content` looks like a GOAP planner paste.
pub fn is_goap_config(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.contains("[[goap]]") {
        return true;
    }
    if trimmed.contains("GOAP Plan") {
        return true;
    }
    if trimmed.contains("dasl-planner") {
        return true;
    }
    false
}

/// Tile names declared in `content`, in paste order, de-duplicated.
/// Used for the narrative/unregistered buttons if a specific tile is named.
pub fn tile_names(content: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line);
        let Some(rest) = line.strip_prefix("tile") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest
            .strip_prefix('=')
            .or_else(|| rest.strip_prefix(':'))
        else {
            continue;
        };
        let value = rest.trim().trim_end_matches(',').trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        if value.is_empty()
            || !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            continue;
        }
        if names.iter().any(|n| n == value) {
            continue;
        }
        names.push(value.to_string());
        if names.len() >= MAX_TILE_BUTTONS {
            break;
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Tile HTML generation
// ---------------------------------------------------------------------------

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// The tile's script, emitted once per page. Every button passes its own paste
/// id, base path and endpoint, so two GOAP tiles on one page (a thread view)
/// neither collide nor double-install the handlers.
const TILE_SCRIPT: &str = r##"<script>
if (!window.goapTile) {
  var goapBases = {};
  window.goapTile = function (id, endpoint, bp) {
    var pre = document.getElementById('goap-out-' + id);
    if (!pre) { return; }
    pre.style.display = 'block';
    pre.textContent = '⌛ ' + endpoint + ' …';
    var resolve = function (base) {
      var url = base + endpoint;
      fetch(url, { method: 'GET' })
        .then(function (r) {
          return r.text().then(function (t) {
            if (!r.ok) { throw new Error('HTTP ' + r.status + ' — ' + t.trim()); }
            return t;
          });
        })
        .then(function (t) {
          var text = t;
          try { text = JSON.stringify(JSON.parse(t), null, 2); } catch (e) { }
          pre.textContent = text;
        })
        .catch(function (e) {
          pre.textContent = '❌ ' + e.message + '\n\nExpected the GOAP API at ' + base
            + '.\nOn a pastebin served from 127.0.0.1:8090 that is 8842; on a public page'
            + ' nginx /goap/ must proxy the goap-tile service.';
        });
    };
    if (goapBases[bp]) { resolve(goapBases[bp]); return; }
    var local = (bp || '').replace(/\/$/, '') + '/goap';
    fetch(local + '/api/health')
      .then(function (r) {
        if (!r.ok) { throw new Error('HTTP ' + r.status); }
        goapBases[bp] = local;
        resolve(local);
      })
      .catch(function () {
        /* Behind nginx the same-origin path answers. On 127.0.0.1:8090 there is no
           nginx in front, and the API is loopback + CORS-open, so ask it directly. */
        goapBases[bp] = 'http://127.0.0.1:8842';
        resolve(goapBases[bp]);
      });
  };
}
</script>"##;

/// Render the interactive tile HTML snippet for a GOAP planner config.
/// `paste_id` scopes the output element, `base_path` is where the API is mounted.
pub fn render_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let mut html = String::with_capacity(2048);

    html.push_str(
        "<div class=\"goap-tile\" style=\"background:#1a1a2e;border:1px solid #ff8800;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace\">\n",
    );
    html.push_str("<h3 style=\"color:#ffcc00;margin:0 0 6px 0\">🎯 GOAP Planner</h3>\n");
    html.push_str(
        "<div style=\"margin-bottom:10px;color:#888;font-size:12px\">buttons call the GOAP API — no process starts in the web tier</div>\n",
    );
    html.push_str("<div style=\"display:flex;gap:10px;flex-wrap:wrap;align-items:center\">\n");
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#ff8800;color:#000\" onclick=\"goapTile('{id}','/api/state','{bp}')\">📊 State</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#ff6600;color:#fff\" onclick=\"goapTile('{id}','/api/plan','{bp}')\">📋 Plan</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#cc4400;color:#fff\" onclick=\"goapTile('{id}','/api/tile-tasks','{bp}')\">🧱 Tile-Tasks</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#aa2200;color:#fff\" onclick=\"goapTile('{id}','/api/agents','{bp}')\">🤖 Agents</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#880044;color:#fff\" onclick=\"goapTile('{id}','/api/narrative','{bp}')\">📖 Narrative</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#660066;color:#fff\" onclick=\"goapTile('{id}','/api/unregistered','{bp}')\">📝 Unregistered</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"goap-btn\" style=\"background:#440088;color:#fff\" onclick=\"goapTile('{id}','/dashboard','{bp}')\">🌐 Dashboard</button>\n"
    ));
    html.push_str("</div>\n");
    html.push_str(&format!(
        "<pre id=\"goap-out-{id}\" style=\"background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap\"></pre>\n"
    ));
    html.push_str(TILE_SCRIPT);
    html.push_str("\n</div>");
    html
}

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

pub struct GoapPlugin;

impl GoapPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for GoapPlugin {
    fn name(&self) -> &str {
        "goap"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "GOAP planner tile — shows state, A* plan, tile tasks, agents, narrative via the GOAP API"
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
                let is_goap = is_goap_config(&content);
                result.insert("is_goap".into(), is_goap.to_string());
                if is_goap {
                    let bp = input
                        .extra
                        .get("base_path")
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    result.insert(
                        "tile_html".into(),
                        render_tile_html(&input.id, bp),
                    );
                }
            }
            // Not an error: the action exists, it just is not this process's to
            // perform. Saying so (and naming where) is more useful than a bare
            // "disabled", which is what sent people looking for a shell-out flag.
            "state" | "plan" | "tile-tasks" | "agents" | "narrative" | "unregistered" | "dashboard" => {
                let bp = input
                    .extra
                    .get("base_path")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                result.insert("status".into(), "delegated".into());
                result.insert(
                    "api".into(),
                    format!("{}/goap", bp.trim_end_matches('/')),
                );
                result.insert(
                    "output".into(),
                    "GOAP actions run in the goap-tile service, not in the web tier: \
                     the tile's buttons call it directly and stream the planner's own output."
                        .to_string(),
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PASTE: &str = "[[goap]]\ntile = \"my-tile\"\n";

    #[test]
    fn test_detect_goap_toml() {
        let content = "[[goap]]\ntile = \"test\"\n";
        assert!(is_goap_config(content));
    }

    #[test]
    fn test_detect_goap_plan() {
        let content = "GOAP Plan:\n  1. action (cost: 5)\n";
        assert!(is_goap_config(content));
    }

    #[test]
    fn test_detect_dasl_planner() {
        let content = "dasl-planner output here\n";
        assert!(is_goap_config(content));
    }

    #[test]
    fn test_detect_plain_text() {
        let content = "hello world\nthis is not goap";
        assert!(!is_goap_config(content));
    }

    #[test]
    fn test_tile_names() {
        assert_eq!(
            tile_names("tile = \"a\"\ntile = \"b\"\n"),
            vec!["a".to_string(), "b".to_string()]
        );
        // Duplicates are one button, not two.
        assert_eq!(tile_names("tile = \"a\"\ntile = \"a\""), vec!["a".to_string()]);
    }

    #[test]
    fn test_tile_names_rejects_unsafe_values() {
        assert!(tile_names("tile = \"x onclick=alert(1)\"").is_empty());
        assert!(tile_names("tile = \"../../etc\"").is_empty());
    }

    #[test]
    fn test_render_tile_html() {
        let html = render_tile_html("test-123", "/pastebin");
        assert!(html.contains("goap-tile"));
        assert!(html.contains("test-123"));
        assert!(html.contains("📊 State"));
        assert!(html.contains("📋 Plan"));
        assert!(html.contains("🧱 Tile-Tasks"));
        assert!(html.contains("🤖 Agents"));
        assert!(html.contains("📖 Narrative"));
        assert!(html.contains("📝 Unregistered"));
        assert!(html.contains("🌐 Dashboard"));
        assert!(html.contains("goapTile"));
        // The whole point: no endpoint that would run a process on the server.
        assert!(!html.contains("/plugin/goap/"));
    }

    #[test]
    fn test_render_tile_html_escapes_ids() {
        let html = render_tile_html("a\"b<c", "/pastebin");
        assert!(html.contains("a&quot;b&lt;c"));
        assert!(!html.contains("a\"b<c"));
    }
}