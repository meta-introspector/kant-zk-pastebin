//! 🧬 zkperf tile — the SELinux policy pipeline (record → generate → lean →
//! semodule → audit chain), browser-polled through the zone API.
//!
//! The recorded bench lives on /mnt/data1 (a read-only bind into the gh
//! chroot); the API's `/zkperf/status` lists the phase artifacts and
//! `/zkperf/verify` runs `zkperf-audit verify` against the chain. Nothing
//! here fetches server-side — the web tier stays a data server.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// The zone address the service binds in production; the tile's no-nginx
/// fallback, same value the ghzone tile falls back to.
pub const ZONE_API: &str = "http://127.64.4.1:8460";

pub struct ZkperfPlugin;

impl ZkperfPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for ZkperfPlugin {
    fn name(&self) -> &str {
        "zkperf"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "zkperf SELinux pipeline — recorded bench, generated policy, audit chain"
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
                let hit = is_zkperf(&content);
                result.insert("is_zkperf".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_zkperf_tile_html(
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

/// Content trigger: a recorded access summary, the audit chain, or the
/// tooling itself. The generated `.te` alone is not enough — that one
/// carries the selinux tile (a policy file is a policy file).
pub fn is_zkperf(content: &str) -> bool {
    content.contains("files_read")
        || content.contains("network_ports")
        || content.contains("zkperf-audit")
        || (content.contains("audit_") && content.contains(".cbor"))
}

/// The tile: the five pipeline phases computed from what the bench dir
/// actually holds, the shard list, the last recorded commitment, and a
/// verify button that runs `zkperf-audit verify` through the zone API.
pub fn render_zkperf_tile_html(base_path: &str) -> String {
    let bp_js = serde_json::to_string(base_path).unwrap_or_else(|_| "\"\"".into());
    ZKPERF_TILE_HTML
        .replace("__BP_JS__", &bp_js)
        .replace("__ZONE__", ZONE_API)
}

// Raw string, not format!: the JS is brace-dense and placeholder replacement
// keeps it readable (and lint-clean) instead of doubled braces everywhere.
const ZKPERF_TILE_HTML: &str = r###"<div class="zkperf-tile" style="background:#0d1117;border:1px solid #8957e5;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#8957e5;margin:0 0 4px 0">🧬 zkperf SELinux Pipeline <span class="zk-dot" style="color:#8b949e">○</span></h3>
<div style="color:#8b949e;font-size:12px">record → generate → lean → semodule → audit chain · <span class="zk-dir">–</span></div>
<div class="zk-status" style="font-size:12px;margin-top:6px;color:#8b949e">contacting zone …</div>
<div style="border-top:1px solid #21262d;margin-top:10px;padding-top:8px">
  <div class="zk-phases" style="font-size:12px">–</div>
  <div style="color:#8b949e;font-size:12px;margin-top:6px">shards <b class="zk-shards">–</b> · commitment <span class="zk-commit" style="color:#c9d1d9">–</span> · updated <span class="zk-age">–</span></div>
  <div class="zk-chain" style="margin-top:6px;font-size:12px;color:#8b949e;white-space:pre-wrap"></div>
</div>
<button class="zk-verify" style="background:#8957e5;color:#fff;border:none;border-radius:4px;padding:6px 12px;margin-top:8px;cursor:pointer;font-size:12px">🔐 verify chain</button>
<div class="zk-out" style="font-size:12px;margin-top:6px;color:#c9d1d9;white-space:pre-wrap"></div>
</div>
<script>
if (!window.zkperfTile) {
  window.zkperfTile = true;
  var zkBp = __BP_JS__;
  var zkBase = null;
  var zkEsc = function (s) { return String(s == null ? '' : s).replace(/[&<>"]/g, function (c) {
    return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]; }); };
  var zkResolve = function (cb) {
    if (zkBase) { cb(zkBase); return; }
    var local = (zkBp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/health')
      .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r; })
      .then(function () { zkBase = local; cb(local); })
      .catch(function () { zkBase = '__ZONE__'; cb(zkBase); });
  };
  var zkRender = function (root, data) {
    var res = (data && data.result) || {};
    root.querySelector('.zk-dot').textContent = '●';
    root.querySelector('.zk-dot').style.color = '#3fb950';
    root.querySelector('.zk-dir').textContent = res.dir || '–';
    var files = res.files || [];
    var shards = res.shards || [];
    var has = function (ext) {
      return files.some(function (f) { return f.slice(-ext.length) === ext; });
    };
    var phases = [
      ['record', files.indexOf('access.json') !== -1],
      ['generate', has('.te')],
      ['lean', has('.lean')],
      ['semodule', has('.pp')],
      ['chain', shards.length > 0]
    ];
    root.querySelector('.zk-phases').innerHTML = phases.map(function (p) {
      var color = p[1] ? '#3fb950' : '#484f58';
      var mark = p[1] ? '✓' : '○';
      return '<span style="color:' + color + '">' + mark + ' ' + p[0] + '</span>';
    }).join('  ·  ');
    root.querySelector('.zk-shards').textContent = String(shards.length);
    root.querySelector('.zk-commit').textContent = res.commitment || '–';
    root.querySelector('.zk-age').textContent = res.updated_unix
      ? new Date(res.updated_unix * 1000).toLocaleTimeString() : '–';
    root.querySelector('.zk-chain').textContent = shards.join('\n');
    root.querySelector('.zk-status').textContent = res.dir
      ? 'bench dir located' : 'no bench dir';
  };
  var zkFail = function (root, msg) {
    root.querySelector('.zk-dot').textContent = '○';
    root.querySelector('.zk-dot').style.color = '#f85149';
    root.querySelector('.zk-status').textContent = msg;
  };
  var zkTick = function () {
    zkResolve(function (base) {
      fetch(base + '/zkperf/status')
        .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r.json(); })
        .then(function (data) {
          document.querySelectorAll('.zkperf-tile').forEach(function (root) { zkRender(root, data); });
        })
        .catch(function (e) {
          document.querySelectorAll('.zkperf-tile').forEach(function (root) {
            zkFail(root, 'zone unreachable — ' + e);
          });
          zkBase = null; /* re-resolve next tick in case nginx came up */
        });
    });
  };
  zkTick();
  setInterval(zkTick, 30000);
  /* one delegated listener serves every zkperf tile on the page */
  document.addEventListener('click', function (ev) {
    var btn = ev.target && ev.target.closest ? ev.target.closest('.zk-verify') : null;
    if (!btn) { return; }
    var root = btn.closest('.zkperf-tile');
    btn.disabled = true;
    btn.textContent = '⏳ verifying…';
    zkResolve(function (base) {
      fetch(base + '/zkperf/verify', { method: 'POST' })
        .then(function (r) { return r.json(); })
        .then(function (data) {
          var res = (data && data.result) || {};
          var out = root.querySelector('.zk-out');
          if (res.compliant === true) {
            out.innerHTML = '<span style="color:#3fb950">✓ COMPLIANT — root ' +
              zkEsc(String(res.root_commitment || '').slice(0, 16)) +
              (res.total_shards != null ? ' · ' + res.total_shards + ' shards' : '') + '</span>';
          } else {
            out.innerHTML = '<span style="color:#f85149">✗ ' +
              zkEsc(res.error || data.error || ('verify rc ' + res.rc)) + '</span>';
          }
          btn.disabled = false;
          btn.textContent = '🔐 verify chain';
        })
        .catch(function (e) {
          root.querySelector('.zk-out').innerHTML =
            '<span style="color:#f85149">✗ ' + zkEsc(e) + '</span>';
          btn.disabled = false;
          btn.textContent = '🔐 verify chain';
        });
    });
  });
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
        ZkperfPlugin::new().execute(&input).unwrap()
    }

    #[test]
    fn detects_pipeline_markers() {
        assert!(is_zkperf(r#"{"files_read": [{"path": "x"}]}"#));
        assert!(is_zkperf(r#"{"network_ports": [443]}"#));
        assert!(is_zkperf("zkperf-audit verify data/bench-1"));
        assert!(is_zkperf("audit_0123456789abcdef.cbor"));
        assert!(!is_zkperf("plain policy text with neverallow in it"));
    }

    #[test]
    fn detect_action_returns_tile_only_on_match() {
        let hit = mk(r#"{"network_ports": [443]}"#, "detect");
        assert_eq!(hit.get("is_zkperf").unwrap(), "true");
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("zkperf-tile"));
        assert!(html.contains("record"));
        assert!(html.contains("verify chain"));
        assert!(!html.contains("__BP_JS__"));
        assert!(!html.contains("__ZONE__"));

        let miss = mk("plain text", "detect");
        assert_eq!(miss.get("is_zkperf").unwrap(), "false");
        assert!(!miss.contains_key("tile_html"));
    }

    #[test]
    fn tile_is_framed_for_the_zone() {
        let html = render_zkperf_tile_html(r#"/pastebin"#);
        assert!(html.contains("http://127.64.4.1:8460"));
        assert!(html.contains("/gh-api"));
        assert!(html.contains("setInterval"));
        assert!(html.contains("method: 'POST'"));
    }

    #[test]
    fn unknown_action_errors() {
        let r = mk("x", "frobnicate");
        assert_eq!(r.get("status").unwrap(), "error");
        assert!(r.get("error").unwrap().contains("frobnicate"));
    }
}
