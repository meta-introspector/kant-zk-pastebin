//! 🛡️ selinux tile — the host policy store's loaded modules, browser-polled
//! through the zone API.
//!
//! `/var/lib/selinux` is root-only and `github-actions-api` runs as mdupont
//! inside the gh chroot (which does not bind the store), so a root-side
//! helper (`/usr/local/bin/selinux-status-snapshot`) materializes
//! `semodule -l` + `/etc/selinux/config` into the API's state dir as
//! `selinux-status.json`. This tile's JS polls the API's `/selinux/status`;
//! nothing here fetches server-side — the web tier stays a data server.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// The zone address the service binds in production; the tile's no-nginx
/// fallback, same value the ghzone tile falls back to.
pub const ZONE_API: &str = "http://127.64.4.1:8460";

/// The house modules — the ones this deployment installed (gh zone policy,
/// zkperf-generated bench policy, kagenti agent policy). Highlighted in the
/// tile; everything else in the store renders dim.
const HOUSE: [&str; 3] = ["gh_zone", "github_actions_api_bench", "kagenti_agents"];

pub struct SelinuxPlugin;

impl SelinuxPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for SelinuxPlugin {
    fn name(&self) -> &str {
        "selinux"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "SELinux policy store — loaded modules and enforcement, live from the zone API"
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
                let hit = is_selinux(&content);
                result.insert("is_selinux".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_selinux_tile_html(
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

/// Content trigger: a policy file, a build invocation, or the marker.
pub fn is_selinux(content: &str) -> bool {
    content.contains("neverallow")
        || content.contains("policy_module(")
        || content.contains("checkmodule")
        || content.contains("selinux://")
}

/// The tile: enforcement state, module count, and chips for the house
/// modules (✓ loaded / ✗ missing) plus a dim sample of the rest. Polls the
/// zone API every 30s — the store changes only when someone installs.
pub fn render_selinux_tile_html(base_path: &str) -> String {
    let bp_js = serde_json::to_string(base_path).unwrap_or_else(|_| "\"\"".into());
    let house_js = serde_json::to_string(&HOUSE).unwrap_or_else(|_| "[]".into());
    SELINUX_TILE_HTML
        .replace("__BP_JS__", &bp_js)
        .replace("__ZONE__", ZONE_API)
        .replace("__HOUSE__", &house_js)
}

// Raw string, not format!: the JS is brace-dense and placeholder replacement
// keeps it readable (and lint-clean) instead of doubled braces everywhere.
const SELINUX_TILE_HTML: &str = r###"<div class="selinux-tile" style="background:#0d1117;border:1px solid #d29922;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#d29922;margin:0 0 4px 0">🛡️ SELinux Policy Store <span class="ss-dot" style="color:#8b949e">○</span></h3>
<div style="color:#8b949e;font-size:12px">semodule -l snapshot via zone API · updated <span class="ss-age">–</span></div>
<div class="ss-status" style="font-size:12px;margin-top:6px;color:#8b949e">contacting zone …</div>
<div style="border-top:1px solid #21262d;margin-top:10px;padding-top:8px">
  <div style="color:#8b949e;font-size:12px">enforcement <b class="ss-enf">–</b> · policy <b class="ss-pol">–</b> · modules <b class="ss-count">–</b></div>
  <div class="ss-chips" style="margin-top:6px;font-size:12px;line-height:1.9"></div>
</div>
</div>
<script>
if (!window.selinuxTile) {
  window.selinuxTile = true;
  var ssBp = __BP_JS__;
  var ssBase = null;
  var ssHouse = __HOUSE__;
  var ssEsc = function (s) { return String(s == null ? '' : s).replace(/[&<>"]/g, function (c) {
    return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]; }); };
  var ssResolve = function (cb) {
    if (ssBase) { cb(ssBase); return; }
    var local = (ssBp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/health')
      .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r; })
      .then(function () { ssBase = local; cb(local); })
      .catch(function () { ssBase = '__ZONE__'; cb(ssBase); });
  };
  var ssRender = function (root, data) {
    var res = (data && data.result) || {};
    if (res.available === false) {
      root.querySelector('.ss-dot').textContent = '○';
      root.querySelector('.ss-dot').style.color = '#d29922';
      root.querySelector('.ss-status').textContent =
        'no snapshot — ' + (res.error || 'run selinux-status-snapshot');
      return;
    }
    root.querySelector('.ss-dot').textContent = '●';
    root.querySelector('.ss-dot').style.color = '#3fb950';
    root.querySelector('.ss-status').textContent = 'snapshot live';
    var enf = String(res.enforcing_config || '?');
    var enfEl = root.querySelector('.ss-enf');
    enfEl.textContent = enf === 'enforcing' ? 'enforcing' : enf + ' (not enforcing)';
    enfEl.style.color = enf === 'enforcing' ? '#3fb950' : '#d29922';
    root.querySelector('.ss-pol').textContent = res.policy || '?';
    var mods = res.modules || [];
    root.querySelector('.ss-count').textContent =
      String(res.module_count != null ? res.module_count : mods.length);
    root.querySelector('.ss-age').textContent = res.updated_unix
      ? new Date(res.updated_unix * 1000).toLocaleTimeString() : '–';
    var chips = ssHouse.map(function (m) {
      var loaded = mods.indexOf(m) !== -1;
      var color = loaded ? '#3fb950' : '#f85149';
      var mark = loaded ? '✓' : '✗';
      return '<span title="' + ssEsc(m) + '" style="display:inline-block;background:#161b22;border:1px solid ' +
        color + ';color:' + color + ';border-radius:10px;padding:1px 7px;margin:0 4px 4px 0">' +
        mark + ' ' + ssEsc(m) + '</span>';
    }).join('');
    var others = mods.filter(function (m) { return ssHouse.indexOf(m) === -1; });
    var shown = others.slice(0, 10);
    chips += shown.map(function (m) {
      return '<span style="display:inline-block;background:#161b22;border:1px solid #30363d;color:#8b949e;border-radius:10px;padding:1px 7px;margin:0 4px 4px 0">' +
        ssEsc(m) + '</span>';
    }).join('');
    if (others.length > shown.length) {
      chips += '<span style="color:#8b949e"> +' + (others.length - shown.length) + ' more</span>';
    }
    root.querySelector('.ss-chips').innerHTML = chips;
  };
  var ssFail = function (root, msg) {
    root.querySelector('.ss-dot').textContent = '○';
    root.querySelector('.ss-dot').style.color = '#f85149';
    root.querySelector('.ss-status').textContent = msg;
  };
  var ssTick = function () {
    ssResolve(function (base) {
      fetch(base + '/selinux/status')
        .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r.json(); })
        .then(function (data) {
          document.querySelectorAll('.selinux-tile').forEach(function (root) { ssRender(root, data); });
        })
        .catch(function (e) {
          document.querySelectorAll('.selinux-tile').forEach(function (root) {
            ssFail(root, 'zone unreachable — ' + e);
          });
          ssBase = null; /* re-resolve next tick in case nginx came up */
        });
    });
  };
  ssTick();
  setInterval(ssTick, 30000);
}
</script>"###;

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
        SelinuxPlugin::new().execute(&input).unwrap()
    }

    #[test]
    fn detects_policy_markers() {
        assert!(is_selinux("neverallow domain self:capability sys_admin;"));
        assert!(is_selinux("policy_module(kagenti_agents, 1.0.0)"));
        assert!(is_selinux("checkmodule -M -m -o x.mod x.te"));
        assert!(is_selinux("selinux://modules/gh_zone"));
        assert!(!is_selinux("nothing policy-like here"));
    }

    #[test]
    fn detect_action_returns_tile_only_on_match() {
        let hit = mk("neverallow x y:z w;", "detect");
        assert_eq!(hit.get("is_selinux").unwrap(), "true");
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("selinux-tile"));
        assert!(html.contains("gh_zone"));
        assert!(html.contains("github_actions_api_bench"));
        assert!(html.contains("kagenti_agents"));
        // the placeholders must all be substituted — a stray __ZONE__ would
        // make the fallback fetch literally "__ZONE__/health"
        assert!(!html.contains("__BP_JS__"));
        assert!(!html.contains("__ZONE__"));
        assert!(!html.contains("__HOUSE__"));

        let miss = mk("plain text", "detect");
        assert_eq!(miss.get("is_selinux").unwrap(), "false");
        assert!(!miss.contains_key("tile_html"));
    }

    #[test]
    fn tile_is_framed_for_the_zone_and_never_fetches_server_side() {
        let html = render_selinux_tile_html(r#"/pastebin"#);
        assert!(html.contains("http://127.64.4.1:8460"));
        assert!(html.contains("/gh-api"));
        assert!(html.contains("setInterval"));
    }

    #[test]
    fn unknown_action_errors() {
        let r = mk("x", "frobnicate");
        assert_eq!(r.get("status").unwrap(), "error");
        assert!(r.get("error").unwrap().contains("frobnicate"));
    }
}
