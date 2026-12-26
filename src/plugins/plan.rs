// Plan plugin — a paste that names the plan tile gets its controls.
//
// The plan surface (`/tile/plan/`) already answers `/api/state`,
// `/api/schedule`, `/api/surface` and `/api/start`. A paste that carries
//
//   [[plan]]
//   mount = "plan"
//
// renders the same four actions here, so the plan can be read and driven from
// the paste that records it instead of only from the tile page. Nothing runs in
// this process: every button is a fetch against the plan service, exactly like
// the approval tile's buttons call the pipeline API.
//
// The gate does not move. `start` is the plan service's own check — it answers
// 409 until the approval it scheduled has been approved — and `schedule` reuses
// an open approval rather than minting a second question. This card cannot
// approve anything, and it is not a way around `start`.

use std::collections::HashMap;

use crate::plugin::{Plugin, PluginInput, PluginResult};

/// The fields a card needs. `mount` is the only one worth reading: it names the
/// tile service, and the API path follows from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanRequest {
    pub mount: String,
}

pub fn is_plan(content: &str) -> bool {
    content.contains("[[plan]]")
}

/// `key = "value"` anywhere in the paste, first occurrence winning.
fn field(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line);
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':')) else {
            continue;
        };
        let value = rest.trim().trim_end_matches(',').trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Only `[A-Za-z0-9._-]` survives, so a paste cannot point the card at another
/// host or escape the path it is placed in.
fn safe_mount(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect()
}

pub fn parse(content: &str) -> Option<PlanRequest> {
    if !is_plan(content) {
        return None;
    }
    let mount = safe_mount(&field(content, "mount").unwrap_or_else(|| "plan".into()));
    if mount.is_empty() {
        return None;
    }
    Some(PlanRequest { mount })
}

pub fn render_tile_html(paste_id: &str, base_path: &str, req: &PlanRequest) -> String {
    let paste = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let mount = html_escape(&req.mount);
    format!(
        r##"<div class="plan-tile" style="background:#101a2e;border:1px solid #2b6cb0;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#63b3ed;margin:0 0 6px 0">🗺️ Plan tile</h3>
<div style="margin-bottom:10px;color:#ddd;font-size:14px">mount <code style="color:#0ff">{mount}</code> — statuses, the schedule gate and the build button are the plan service's; each button below calls it. Nothing runs here.</div>
<div style="margin-bottom:10px;color:#888;font-size:12px">Schedule reuses an open approval instead of asking twice · Start answers 409 until that approval is approved</div>
<div style="display:flex;gap:10px;flex-wrap:wrap;align-items:center">
<button class="plan-btn" style="background:#2b3138;color:#ddd;padding:6px 14px" onclick="pnTile('{paste}','state','{mount}','{bp}')">↻ State</button>
<button class="plan-btn" style="background:#d69e2e;color:#000;padding:6px 14px" onclick="pnTile('{paste}','schedule','{mount}','{bp}')">🗓 Schedule</button>
<button class="plan-btn" style="background:#3182ce;color:#fff;padding:6px 14px" onclick="pnTile('{paste}','surface','{mount}','{bp}')">📄 Surface</button>
<button class="plan-btn" style="background:#0f0;color:#000;padding:6px 14px" onclick="pnTile('{paste}','start','{mount}','{bp}')">▶ Start</button>
</div>
<pre id="plan-out-{paste}" style="background:#0b1220;padding:10px;border-radius:4px;margin-top:10px;max-height:260px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
{script}
</div>"##,
        script = TILE_SCRIPT
    )
}

/// Two bases, tried in order: the page's own prefix (`<base>/tile/<mount>/api`,
/// which nginx routes to the tile) and the loopback port the tile listens on —
/// a pastebin on :8090 has no nginx in front of it. A 404 means this base has no
/// route, so the next one is tried; any other answer is the plan service's own
/// (including the 409 from Start) and is shown rather than retried.
const TILE_SCRIPT: &str = r##"<script>
if (!window.pnTile) {
  window.pnTile = function (paste, action, mount, bp) {
    var pre = document.getElementById('plan-out-' + paste);
    if (!pre) { return; }
    pre.style.display = 'block';
    pre.textContent = '⌛ ' + action + ' …';
    var bases = [(bp || '').replace(/\/$/, '') + '/tile/' + encodeURIComponent(mount) + '/api',
                 'http://127.0.0.1:8121/api'];
    var show = function (t) {
      var text = t;
      try { text = JSON.stringify(JSON.parse(t), null, 2); } catch (e) { }
      pre.textContent = text;
    };
    var call = function (i) {
      if (i >= bases.length) {
        pre.textContent = '❌ no plan API answered at ' + bases.join(' or ')
          + '\n\nExpected the plan tile service (kant-tile-plan) on 8121.';
        return;
      }
      var url = bases[i] + '/' + action;
      var init = { method: action === 'state' ? 'GET' : 'POST',
                   headers: { 'Content-Type': 'application/json' } };
      if (action !== 'state') { init.body = '{}'; }
      fetch(url, init)
        .then(function (r) {
          if (r.status === 404) { call(i + 1); return null; }
          return r.text().then(function (t) {
            if (!r.ok) { show(t.trim()); throw new Error('__shown__'); }
            return t;
          });
        })
        .then(function (t) { if (t !== null) { show(t); } })
        .catch(function (e) {
          if (e && e.message === '__shown__') { return; }
          call(i + 1);
        });
    };
    call(0);
  };
}
</script>"##;

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub struct PlanPlugin;

impl PlanPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for PlanPlugin {
    fn name(&self) -> &str {
        "plan"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Plan tile — a paste that names the plan mount and drives it through its API"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let mut result = HashMap::new();
        match parse(&content) {
            Some(req) => {
                let base = input
                    .extra
                    .get("base_path")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                result.insert("is_plan".into(), "true".into());
                result.insert("plan_mount".into(), req.mount.clone());
                result.insert(
                    "tile_html".into(),
                    render_tile_html(&input.id, base, &req),
                );
            }
            None => {
                result.insert("is_plan".into(), "false".into());
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_alone_names_the_plan_mount() {
        let req = parse("read this\n\n[[plan]]\n").expect("a plan card");
        assert_eq!(req.mount, "plan");
    }

    #[test]
    fn text_without_the_marker_is_not_a_plan() {
        assert!(parse("the plan tile is at /tile/plan/").is_none());
    }

    #[test]
    fn a_mount_cannot_escape_the_path() {
        let req = parse("[[plan]]\nmount = \"../../etc\"\n").expect("a plan card");
        assert_eq!(req.mount, "....etc");
    }

    #[test]
    fn the_card_carries_the_four_actions() {
        let req = parse("[[plan]]\n").unwrap();
        let html = render_tile_html("20261202_x", "/pastebin", &req);
        for action in ["'state'", "'schedule'", "'surface'", "'start'"] {
            assert!(html.contains(action), "missing {action}");
        }
        // The API base is built from the page prefix and the mount, not baked in.
        assert!(html.contains("'/tile/' + encodeURIComponent(mount) + '/api'"));
    }
}
