//! 🐙 gh-zone tile — live status preview of the chrooted GitHub action API.
//!
//! The deployment this tile fronts: `github-actions-api` runs inside the
//! `chroot-gh` rootfs (systemd `RootDirectory=`), bound to the gh zone
//! `127.64.4.1:8460` (with ULA `fd00:64:4::1` alongside), hardened with the
//! house systemd sandboxing pattern + an AppArmor profile.
//!
//! Like the github tile, the browser does all the talking: this HTML resolves
//! `<base>/gh-api` (nginx → zone) first and falls back to the zone address
//! when there is no nginx in front. Nothing here fetches server-side — the
//! web tier stays a data server.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// The zone address the service binds in production; the tile's no-nginx
/// fallback, same value the github tile falls back to.
pub const ZONE_API: &str = "http://127.64.4.1:8460";

pub struct GhZonePlugin;

impl GhZonePlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for GhZonePlugin {
    fn name(&self) -> &str {
        "ghzone"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "GitHub zone — live status preview of the chrooted action API"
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
                let hit = is_ghzone(&content);
                result.insert("is_ghzone".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_ghzone_tile_html(
                            input.extra.get("base_path").map(|s| s.as_str()).unwrap_or(""),
                        ),
                    );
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

/// Content-trigger per the tile system: a paste that names the zone, the ULA,
/// or the `gh-zone://` marker gets the status tile.
pub fn is_ghzone(content: &str) -> bool {
    content.contains("127.64.4.1")
        || content.contains("fd00:64:4")
        || content.contains("gh-zone://")
}

/// The tile: status dot, version, and a live preview of the record store
/// (title / branch / worktree / task per record), auto-refreshed every 5s.
pub fn render_ghzone_tile_html(base_path: &str) -> String {
    format!(
        r##"<div class="ghzone-tile" style="background:#0d1117;border:1px solid #3fb950;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#3fb950;margin:0 0 4px 0">🐙 GitHub Zone <span class="gz-dot" style="color:#8b949e">○</span></h3>
<div style="color:#8b949e;font-size:12px">chrooted action API · 127.64.4.1:8460 · fd00:64:4::1 · <span class="gz-ver"></span></div>
<div class="gz-status" style="font-size:12px;margin-top:6px;color:#8b949e">contacting zone …</div>
<div style="border-top:1px solid #21262d;margin-top:10px;padding-top:8px">
  <div style="color:#8b949e;font-size:12px">records <b class="gz-count">–</b> · updated <span class="gz-age">–</span></div>
  <div class="gz-preview" style="margin-top:6px;font-size:12px;color:#c9d1d9;white-space:pre-wrap">…</div>
</div>
<a class="gz-link" href="#" target="_blank" rel="noopener" style="display:inline-block;margin-top:8px;font-size:12px;color:#58a6ff">state json ↗</a>
</div>
<script>
if (!window.ghZoneTile) {{
  window.ghZoneTile = true;
  var gzBp = {bp_js};
  var gzBase = null;
  var gzEsc = function (s) {{ return String(s == null ? '' : s).replace(/[&<>"]/g, function (c) {{
    return {{ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }}[c]; }}); }};
  var gzResolve = function (cb) {{
    if (gzBase) {{ cb(gzBase); return; }}
    var local = (gzBp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/health')
      .then(function (r) {{ if (!r.ok) {{ throw new Error('HTTP ' + r.status); }} return r; }})
      .then(function () {{ gzBase = local; cb(local); }})
      .catch(function () {{ gzBase = '{zone}'; cb(gzBase); }});
  }};
  var gzRender = function (root, data) {{
    // The API wraps everything under "result": status + result.records.
    var res = (data && data.result) || {{}};
    var recs = res.records || [];
    root.querySelector('.gz-dot').textContent = '●';
    root.querySelector('.gz-dot').style.color = '#3fb950';
    root.querySelector('.gz-ver').textContent = 'live';
    root.querySelector('.gz-status').textContent =
      'healthy · ' + (res.state_file || 'state');
    root.querySelector('.gz-count').textContent = String(recs.length);
    root.querySelector('.gz-age').textContent = new Date().toLocaleTimeString();
    root.querySelector('.gz-link').href = gzBase + '/state';
    var lines = recs.slice(0, 6).map(function (r) {{
      var head = '▪ ' + gzEsc(r.title || r.key);
      if (r.number != null) head += '  #' + r.number;
      var bits = [];
      if (r.branch) bits.push('branch ' + gzEsc(r.branch));
      if (r.worktree) bits.push('worktree ' + gzEsc(r.worktree));
      if (r.task) bits.push('task ' + gzEsc(r.task));
      return bits.length ? head + '\n   ' + bits.join(' · ') : head;
    }});
    if (recs.length > 6) {{ lines.push('… +' + (recs.length - 6) + ' more'); }}
    root.querySelector('.gz-preview').textContent =
      lines.length ? lines.join('\n') : 'no records yet — attach a PR in a github tile';
  }};
  var gzFail = function (root, msg) {{
    root.querySelector('.gz-dot').textContent = '○';
    root.querySelector('.gz-dot').style.color = '#f85149';
    root.querySelector('.gz-ver').textContent = '';
    root.querySelector('.gz-status').textContent = msg;
  }};
  var gzTick = function () {{
    gzResolve(function (base) {{
      fetch(base + '/state')
        .then(function (r) {{ if (!r.ok) {{ throw new Error('HTTP ' + r.status); }} return r.json(); }})
        .then(function (data) {{
          document.querySelectorAll('.ghzone-tile').forEach(function (root) {{ gzRender(root, data); }});
        }})
        .catch(function (e) {{
          document.querySelectorAll('.ghzone-tile').forEach(function (root) {{
            gzFail(root, 'zone unreachable — ' + e);
          }});
          gzBase = null; /* re-resolve next tick in case nginx came up */
        }});
    }});
  }};
  gzTick();
  setInterval(gzTick, 5000);
}}
</script>"##,
        bp_js = serde_json::to_string(base_path).unwrap_or_else(|_| "\"\"".into()),
        zone = ZONE_API,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginInput;
    use std::collections::HashMap;

    fn mk(content: &str, action: &str) -> HashMap<String, String> {
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), action.to_string());
        let input = PluginInput {
            id: "t".into(),
            content: content.as_bytes().to_vec(),
            mime: String::new(),
            url: String::new(),
            extra,
        };
        GhZonePlugin::new().execute(&input).unwrap()
    }

    #[test]
    fn detects_zone_markers() {
        assert!(is_ghzone("talk to 127.64.4.1:8460 please"));
        assert!(is_ghzone("the ULA is fd00:64:4::1"));
        assert!(is_ghzone("gh-zone://status"));
        assert!(!is_ghzone("nothing zone-like here"));
    }

    #[test]
    fn detect_action_returns_tile_only_on_match() {
        let hit = mk("see 127.64.4.1", "detect");
        assert_eq!(hit.get("is_ghzone").unwrap(), "true");
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("ghzone-tile"));
        assert!(html.contains("GitHub Zone"));

        let miss = mk("plain paste", "detect");
        assert_eq!(miss.get("is_ghzone").unwrap(), "false");
        assert!(miss.get("tile_html").is_none());
    }

    #[test]
    fn fallback_is_the_zone_address() {
        let html = render_ghzone_tile_html("");
        assert!(html.contains(ZONE_API));
        assert!(html.contains("127.64.4.1:8460"));
    }

    #[test]
    fn base_path_is_json_encoded_not_interpolated() {
        let html = render_ghzone_tile_html(r#"/pastebin""#);
        // The base path lands inside a JS string literal, escaped.
        assert!(html.contains(r#"var gzBp = "/pastebin\"";"#));
    }

    #[test]
    fn unknown_action_errors() {
        let r = mk("x", "frobnicate");
        assert_eq!(r.get("status").unwrap(), "error");
    }
}
