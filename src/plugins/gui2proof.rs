// Gui2proof plugin — GoLive headless-browser proof tile for the pastebin.
//
// The tile renders buttons (Health / Proof / Checks / Dashboard) that call the
// gui2proof-tile HTTP API from the browser. The API runs on port 8843 (proxied
// by nginx at `<base>/gui2proof/` or on 127.0.0.1:8843). This mirrors the
// pipelight tile pattern: no process is spawned in the web tier; the browser
// calls the API directly.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

const MAX_TILE_BUTTONS: usize = 8;

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Returns true if `content` looks like a gui2proof paste.
pub fn is_gui2proof_config(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.contains("[[gui2proof]]") {
        return true;
    }
    if trimmed.contains("Gui2Proof") {
        return true;
    }
    if trimmed.contains("golive-launch") {
        return true;
    }
    false
}

/// Tile names declared in `content`, in paste order, de-duplicated.
/// Used for specific button labels if a specific tile is named.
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
/// id, base path and endpoint, so two gui2proof tiles on one page (a thread view)
/// neither collide nor double-install the handlers.
const TILE_SCRIPT: &str = r##"<script>
if (!window.gui2proofTile) {
  var gui2proofBases = {};
  window.gui2proofTile = function (id, endpoint, bp) {
    var pre = document.getElementById('gui2proof-out-' + id);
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
          pre.textContent = '❌ ' + e.message + '\n\nExpected the Gui2Proof API at ' + base
            + '.\nOn a pastebin served from 127.0.0.1:8090 that is 8843; on a public page'
            + ' nginx /gui2proof/ must proxy the gui2proof-tile service.';
        });
    };
    if (gui2proofBases[bp]) { resolve(gui2proofBases[bp]); return; }
    var local = (bp || '').replace(/\/$/, '') + '/gui2proof';
    fetch(local + '/api/health')
      .then(function (r) {
        if (!r.ok) { throw new Error('HTTP ' + r.status); }
        gui2proofBases[bp] = local;
        resolve(local);
      })
      .catch(function () {
        /* Behind nginx the same-origin path answers. On 127.0.0.1:8090 there is no
           nginx in front, and the API is loopback + CORS-open, so ask it directly. */
        gui2proofBases[bp] = 'http://127.0.0.1:8843';
        resolve(gui2proofBases[bp]);
      });
  };
}
</script>"##;

/// Render the interactive tile HTML snippet for a gui2proof paste.
/// `paste_id` scopes the output element, `base_path` is where the API is mounted.
pub fn render_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let mut html = String::with_capacity(2048);

    html.push_str(
        "<div class=\"gui2proof-tile\" style=\"background:#1a1a2e;border:1px solid #00cc88;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace\">\n",
    );
    html.push_str("<h3 style=\"color:#00ffaa;margin:0 0 6px 0\">🔐 Gui2Proof — GoLive Launch Dialog Proof</h3>\n");
    html.push_str(
        "<div style=\"margin-bottom:10px;color:#888;font-size:12px\">buttons call the Gui2Proof API — no process starts in the web tier</div>\n",
    );
    html.push_str("<div style=\"display:flex;gap:10px;flex-wrap:wrap;align-items:center\">\n");
    html.push_str(&format!(
        "<button class=\"gui2proof-btn\" style=\"background:#00cc88;color:#000\" onclick=\"gui2proofTile('{id}','/api/health','{bp}')\">🏥 Health</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"gui2proof-btn\" style=\"background:#0099cc;color:#fff\" onclick=\"gui2proofTile('{id}','/api/proof','{bp}')\">🧪 Run Proof</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"gui2proof-btn\" style=\"background:#006699;color:#fff\" onclick=\"gui2proofTile('{id}','/api/checks','{bp}')\">📋 Checks</button>\n"
    ));
    html.push_str(&format!(
        "<button class=\"gui2proof-btn\" style=\"background:#004466;color:#fff\" onclick=\"gui2proofTile('{id}','/dashboard','{bp}')\">🌐 Dashboard</button>\n"
    ));
    html.push_str("</div>\n");
    html.push_str(&format!(
        "<pre id=\"gui2proof-out-{id}\" style=\"background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap\"></pre>\n"
    ));
    html.push_str(TILE_SCRIPT);
    html.push_str("\n</div>");
    html
}

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

pub struct Gui2ProofPlugin;

impl Gui2ProofPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for Gui2ProofPlugin {
    fn name(&self) -> &str {
        "gui2proof"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Gui2Proof tile — runs the GoLive launch-dialog security proof via the Gui2Proof API"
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
                let is_gui2proof = is_gui2proof_config(&content);
                result.insert("is_gui2proof".into(), is_gui2proof.to_string());
                if is_gui2proof {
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
            "health" | "proof" | "checks" | "dashboard" => {
                let bp = input
                    .extra
                    .get("base_path")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                result.insert("status".into(), "delegated".into());
                result.insert(
                    "api".into(),
                    format!("{}/gui2proof", bp.trim_end_matches('/')),
                );
                result.insert(
                    "output".into(),
                    "Gui2Proof actions run in the gui2proof-tile service, not in the web tier: \
                     the tile's buttons call it directly and stream the proof runner's own output."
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

    const PASTE: &str = "[[gui2proof]]\ntile = \"my-tile\"\n";

    #[test]
    fn test_detect_gui2proof_toml() {
        let content = "[[gui2proof]]\ntile = \"test\"\n";
        assert!(is_gui2proof_config(content));
    }

    #[test]
    fn test_detect_gui2proof_name() {
        let content = "Gui2Proof launch dialog invariants\n";
        assert!(is_gui2proof_config(content));
    }

    #[test]
    fn test_detect_golive_launch() {
        let content = "golive-launch proof output here\n";
        assert!(is_gui2proof_config(content));
    }

    #[test]
    fn test_detect_plain_text() {
        let content = "hello world\nthis is not gui2proof";
        assert!(!is_gui2proof_config(content));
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
        assert!(html.contains("gui2proof-tile"));
        assert!(html.contains("test-123"));
        assert!(html.contains("🏥 Health"));
        assert!(html.contains("🧪 Run Proof"));
        assert!(html.contains("📋 Checks"));
        assert!(html.contains("🌐 Dashboard"));
        assert!(html.contains("gui2proofTile"));
        // The whole point: no endpoint that would run a process on the server.
        assert!(!html.contains("/plugin/gui2proof/"));
    }

    #[test]
    fn test_render_tile_html_escapes_ids() {
        let html = render_tile_html("a\"b<c", "/pastebin");
        assert!(html.contains("a&quot;b&lt;c"));
        assert!(!html.contains("a\"b<c"));
    }
}
