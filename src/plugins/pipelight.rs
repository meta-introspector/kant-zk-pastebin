// Pipelight plugin — interactive pipeline tile for the pastebin.
//
// This crate must not spawn a process from a tile action, and pipelight has no
// `serve` subcommand to ask instead, so every click used to be answered with
// "no shell-out allowed" and the tile was decoration. The tile therefore does no
// work itself: it renders one click per pipeline named in the paste and lets the
// *browser* call the pipeline API (system-manager's scripts/pipelight-api.py,
// fronted by nginx at `<base>/pipeline-api/`). Three things that buys, worth not
// undoing later:
//
//   * a run takes minutes; if the server made the call it would hold an actix
//     worker for the whole build, one paste view at a time;
//   * the API's allowlist — not this view — decides what may be started, so a
//     paste cannot widen its own permissions by being posted and viewed;
//   * the tile is rendered when a paste is *viewed*, so pastes written before
//     this change get working buttons too.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// A tile with fifty buttons is a wall, not a control. Pastes beyond this many
/// pipelines keep their content and the API can still start them by name.
const MAX_TILE_PIPELINES: usize = 12;

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Returns true if `content` looks like a pipelight pipeline definition.
pub fn is_pipelight_config(content: &str) -> bool {
    let trimmed = content.trim();
    // TOML: [[pipelines]] header
    if trimmed.contains("[[pipelines]]") {
        return true;
    }
    // TOML: [pipelines.] section (alternate single-section style)
    if trimmed.contains("[pipelines]") {
        return true;
    }
    // YAML: pipelines: at root
    if trimmed.starts_with("pipelines:") {
        return true;
    }
    // HCL: pipelines { block
    if trimmed.contains("pipelines {") {
        return true;
    }
    // TypeScript: import/export with pipeline references
    if trimmed.contains("pipelight")
        && (trimmed.contains("export default") || trimmed.contains("pipeline"))
    {
        return true;
    }
    false
}

/// Pipeline names declared in `content`, in paste order, de-duplicated.
///
/// A scanner rather than a TOML parse on purpose: the paste may be TOML, YAML,
/// HCL or TypeScript, the pastebin depends on a parser for none of them, and the
/// name is only ever used to build a request the API re-checks against its own
/// allowlist. A name guessed wrong costs a 404 in the tile; it cannot cause a
/// run. Only `[A-Za-z0-9._-]` survives, so nothing here can break out of the
/// HTML attribute or the URL it is placed in.
pub fn pipeline_names(content: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line);
        let Some(rest) = line.strip_prefix("name") else {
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
        if names.len() >= MAX_TILE_PIPELINES {
            break;
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Tile HTML generation
// ---------------------------------------------------------------------------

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

/// The tile's script, emitted once per page. Every button passes its own paste
/// id, base path and pipeline name, so two Pipelight tiles on one page (a thread
/// view) neither collide nor double-install the handlers.
const TILE_SCRIPT: &str = r##"<script>
if (!window.plTile) {
  var plBases = {};
  window.plTile = function (id, action, name, bp) {
    var pre = document.getElementById('pipelight-out-' + id);
    if (!pre) { return; }
    pre.style.display = 'block';
    pre.textContent = '⌛ ' + action + (name ? ' ' + name : '') + ' …';
    var resolve = function (base) {
      var url = base + '/pipelines' + (name ? '/' + encodeURIComponent(name) : '');
      var init = { method: 'GET' };
      if (action === 'run') { url += '/run'; init.method = 'POST'; }
      if (action === 'logs') { url += '/logs'; }
      fetch(url, init)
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
          if (action === 'run') { window.plPoll(id, base, name, 0); }
        })
        .catch(function (e) {
          pre.textContent = '❌ ' + e.message + '\n\nExpected the pipeline API at ' + base
            + '.\nOn a pastebin served from 127.0.0.1:8090 that is 8091; on a public page'
            + ' both nginx /pipeline-api/ and the pipelight-api service must be active.';
        });
    };
    if (plBases[bp]) { resolve(plBases[bp]); return; }
    var local = (bp || '').replace(/\/$/, '') + '/pipeline-api';
    fetch(local + '/pipelines')
      .then(function (r) {
        if (!r.ok) { throw new Error('HTTP ' + r.status); }
        plBases[bp] = local;
        resolve(local);
      })
      .catch(function () {
        /* Behind nginx the same-origin path answers. On 127.0.0.1:8090 there is no
           nginx in front, and the API is loopback + CORS-open, so ask it directly. */
        plBases[bp] = 'http://127.0.0.1:8091/api';
        resolve(plBases[bp]);
      });
  };
  window.plPoll = function (id, base, name, n) {
    var pre = document.getElementById('pipelight-out-' + id);
    if (!pre) { return; }
    if (n > 90) {
      pre.textContent += '\n\n(stopped polling after 3 minutes — 📜 Logs shows the rest)';
      return;
    }
    setTimeout(function () {
      fetch(base + '/pipelines/' + encodeURIComponent(name) + '/logs')
        .then(function (r) {
          /* Ask for the text first: a front that is not installed answers with an
             empty 404, and r.json() on that reports "Unexpected end of JSON
             input" — a parser complaint that says nothing about the real fault. */
          return r.text().then(function (t) {
            if (!r.ok) { throw new Error('HTTP ' + r.status + (t.trim() ? ' — ' + t.trim() : '')); }
            try { return JSON.parse(t); } catch (e) { throw new Error('not JSON: ' + t.slice(0, 200)); }
          });
        })
        .then(function (d) {
          var head = name + ' — ' + d.state
            + (d.exit === undefined || d.exit === null ? '' : ' (exit ' + d.exit + ')');
          pre.textContent = head + '\n\n' + (d.output || '(no output yet)')
            + (d.artifact ? '\n\n--- artifact ---\n' + d.artifact : '');
          if (d.state === 'running') { window.plPoll(id, base, name, n + 1); }
        })
        .catch(function (e) {
          pre.textContent += '\n❌ poll ' + name + ': ' + e.message
            + '\n   (asked ' + base + ') If that is 404, no nginx location is proxying'
            + ' /pipeline-api/ to the job API on 8091 yet.';
        });
    }, 2000);
  };
}
</script>"##;

/// Render the interactive tile HTML snippet for a pipelight pipeline config.
/// `paste_id` scopes the output element, `base_path` is where the API is mounted,
/// `names` are the pipelines this paste declares (see `pipeline_names`).
pub fn render_tile_html(paste_id: &str, base_path: &str, names: &[String]) -> String {
    let id = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let mut html = String::with_capacity(2048 + names.len() * 260);

    html.push_str(
        "<div class=\"pipelight-tile\" style=\"background:#1a1a2e;border:1px solid #0f0;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace\">\n",
    );
    html.push_str("<h3 style=\"color:#0ff;margin:0 0 6px 0\">🔷 Pipelight Pipeline</h3>\n");
    html.push_str(
        "<div style=\"margin-bottom:10px;color:#888;font-size:12px\">buttons call the pipeline API — no process starts in the web tier</div>\n",
    );
    html.push_str("<div style=\"display:flex;gap:10px;flex-wrap:wrap;align-items:center\">\n");
    html.push_str(&format!(
        "<button class=\"pipelight-btn\" style=\"background:#0f0;color:#000\" onclick=\"plTile('{id}','list','','{bp}')\">🔄 Pipelines</button>\n"
    ));
    for name in names {
        let n = html_escape(name);
        html.push_str(&format!(
            "<span style=\"display:inline-flex;gap:6px;align-items:center;background:#0d0d1a;border:1px solid #333;border-radius:4px;padding:4px 8px\"><code style=\"color:#0ff\">{n}</code><button class=\"pipelight-btn\" style=\"background:#ff6600;color:#fff;padding:4px 10px\" onclick=\"plTile('{id}','run','{n}','{bp}')\">▶ Run</button><button class=\"pipelight-btn\" style=\"background:#9933ff;color:#fff;padding:4px 10px\" onclick=\"plTile('{id}','logs','{n}','{bp}')\">📜</button></span>\n"
        ));
    }
    if names.is_empty() {
        html.push_str(
            "<span style=\"color:#888;font-size:12px\">no pipeline is named in this paste; 🔄 Pipelines lists what the API can run</span>\n",
        );
    }
    html.push_str(&format!(
        "</div>\n<pre id=\"pipelight-out-{id}\" style=\"background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap\"></pre>\n"
    ));
    html.push_str(TILE_SCRIPT);
    html.push_str("\n</div>");
    html
}

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

pub struct PipelightPlugin;

impl PipelightPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for PipelightPlugin {
    fn name(&self) -> &str {
        "pipelight"
    }
    fn version(&self) -> &str {
        "0.2.0"
    }
    fn description(&self) -> &str {
        "Interactive pipelight pipeline tile — starts pipelines via the pipeline API"
    }

    /// A pipeline paste renders a whole view, so the plugin is a tile and is
    /// served at `/tile/plugin/pipelight/{paste}` as well as in the paste.
    fn is_tile(&self) -> bool {
        true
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
                let is_pipelight = is_pipelight_config(&content);
                result.insert("is_pipelight".into(), is_pipelight.to_string());
                if is_pipelight {
                    let bp = input
                        .extra
                        .get("base_path")
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    let card = render_tile_html(&input.id, bp, &pipeline_names(&content));
                    result.insert("html".into(), card.clone());
                    result.insert("tile_html".into(), card);
                }
            }
            // Not an error: the action exists, it just is not this process's to
            // perform. Saying so (and naming where) is more useful than a bare
            // "disabled", which is what sent people looking for a shell-out flag.
            "list" | "status" | "logs" | "run" => {
                let bp = input
                    .extra
                    .get("base_path")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                result.insert("status".into(), "delegated".into());
                result.insert(
                    "api".into(),
                    format!("{}/pipeline-api/pipelines", bp.trim_end_matches('/')),
                );
                result.insert(
                    "output".into(),
                    "pipelight actions run in the pipeline API, not in the web tier: \
                     the tile's buttons call it directly and stream the run's own logs."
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

    const PASTE: &str = "[[pipelines]]\nname = \"chroot-status\"\nsteps = []\n\n[[pipelines]]\nname = \"chroot-unloop\"\nsteps = []\n";

    #[test]
    fn test_detect_toml_pipelines() {
        let content = "[[pipelines]]\nname = \"test\"\n";
        assert!(is_pipelight_config(content));
    }

    #[test]
    fn test_detect_yaml_pipelines() {
        let content = "pipelines:\n  - name: test\n    steps: []\n";
        assert!(is_pipelight_config(content));
    }

    #[test]
    fn test_detect_hcl_pipelines() {
        let content = "pipelines {\n  name = \"test\"\n}";
        assert!(is_pipelight_config(content));
    }

    #[test]
    fn test_detect_ts_pipelight() {
        let content = r#"import type { Config } from "https://deno.land/x/pipelight/mod.ts";
const config: Config = { pipelines: [ { name: "test", steps: [] } ] };
export default config;"#;
        assert!(is_pipelight_config(content));
    }

    #[test]
    fn test_detect_plain_text() {
        let content = "hello world\nthis is not a pipeline";
        assert!(!is_pipelight_config(content));
    }

    #[test]
    fn test_pipeline_names_toml_and_yaml() {
        assert_eq!(
            pipeline_names(PASTE),
            vec!["chroot-status".to_string(), "chroot-unloop".to_string()]
        );
        assert_eq!(
            pipeline_names("pipelines:\n  - name: chroot-verify\n"),
            vec!["chroot-verify".to_string()]
        );
        // Duplicates are one button, not two.
        assert_eq!(pipeline_names("name = \"a\"\nname = \"a\""), vec!["a".to_string()]);
    }

    #[test]
    fn test_pipeline_names_rejects_unsafe_values() {
        // Anything that could escape an attribute or a URL path is not a name.
        assert!(pipeline_names("name = \"x onclick=alert(1)\"").is_empty());
        assert!(pipeline_names("name = \"../../etc\"").is_empty());
        assert!(pipeline_names("names = \"a\"").is_empty());
        assert!(pipeline_names("hello").is_empty());
    }

    #[test]
    fn test_render_tile_html() {
        let names = vec!["chroot-status".to_string()];
        let html = render_tile_html("test-123", "/pastebin", &names);
        assert!(html.contains("pipelight-tile"));
        assert!(html.contains("test-123"));
        assert!(html.contains("chroot-status"));
        assert!(html.contains("▶ Run"));
        assert!(html.contains("plTile"));
        assert!(html.contains("window.plPoll"));
        // The whole point: no endpoint that would run a process on the server.
        assert!(!html.contains("/plugin/pipelight/"));
    }

    #[test]
    fn test_render_tile_html_escapes_ids() {
        let html = render_tile_html("a\"b<c", "/pastebin", &[]);
        assert!(html.contains("a&quot;b&lt;c"));
        assert!(!html.contains("a\"b<c"));
    }
}
