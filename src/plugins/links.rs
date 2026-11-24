//! Links tile — the code links a paste carries, and the review gate over them.
//!
//! A paste that names a GitHub repository or an IPFS object is asking for that
//! code to be fetched, built and tested. This tile is where the human decides
//! that, on the paste itself, instead of in a queue page they would have to go
//! find. It is the same queue entry as `/priority`: both read and write the
//! event journals in `crate::priority`, so a decision here shows up there and
//! vice versa.
//!
//! Like the approval and pipelight tiles, the buttons only call the web API.
//! Building runs in `kant-priority-worker` inside the chroot; a paste view is
//! not allowed to start a process.

use std::collections::HashMap;

use crate::plugin::{Plugin, PluginInput, PluginResult};
use crate::priority::{self, html_escape, Item, Links};

pub struct LinksPlugin;

impl LinksPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for LinksPlugin {
    fn name(&self) -> &str {
        "links"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "GitHub/IPFS links tile — show the code links and the build approval state"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let body = String::from_utf8_lossy(priority::body_of(input.content.as_slice()));
        let links = priority::extract(&body);
        let mut result = HashMap::new();
        result.insert("is_links".into(), links.is_candidate().to_string());
        result.insert(
            "github".into(),
            serde_json::to_string(&links.github).unwrap_or_default(),
        );
        result.insert(
            "ipfs".into(),
            serde_json::to_string(&links.ipfs).unwrap_or_default(),
        );
        result.insert("priority".into(), links.priority().to_string());
        // `id` is the paste id in every other tile, so the paste's own state is
        // looked up by it; `content` is not re-read here because the web tier
        // already passed the bytes.
        result.insert(
            "tile_html".into(),
            render_tiles(
                &input.id,
                input.extra.get("base_path").map(|s| s.as_str()).unwrap_or(""),
                &links,
                None,
            ),
        );
        Ok(result)
    }
}

/// The two cards. `state` is the queue entry when the caller has one; the paste
/// view does, `/plugin/links/{id}` does not and renders the same shape without a
/// state line rather than pretending the item is pending.
pub fn render_tiles(paste_id: &str, base_path: &str, links: &Links, state: Option<&Item>) -> String {
    if links.is_empty() {
        return String::new();
    }
    let id = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let github = links
        .github
        .iter()
        .map(|gh| {
            let reference = gh.reference.as_deref().unwrap_or("");
            let label = if reference.is_empty() {
                gh.repo.clone()
            } else {
                format!("{} ({})", gh.repo, reference)
            };
            format!(
                r#"<div style="margin:3px 0"><a target="_blank" style="color:#f05033" href="https://github.com/{repo}">🐙 {label}</a>
<span style="color:#666;font-size:11px"> · {kind} · clone <code>https://github.com/{repo}.git</code></span></div>"#,
                repo = html_escape(&gh.repo),
                label = html_escape(&label),
                kind = html_escape(&gh.kind)
            )
        })
        .collect::<Vec<_>>()
        .join("");
    let ipfs = links
        .ipfs
        .iter()
        .map(|ip| {
            format!(
                r#"<div style="margin:3px 0"><a target="_blank" style="color:#00aaff" href="{bp}/ipfs/{cid}">🧩 {cid}</a>
<span style="color:#666;font-size:11px"> · {kind}</span></div>"#,
                bp = bp,
                cid = html_escape(&ip.cid),
                kind = html_escape(&ip.kind)
            )
        })
        .collect::<Vec<_>>()
        .join("");

    // A paste whose only references are raw blocks carries content, not a tree:
    // the scanner never queues it, so approving it can only fail. Offer the
    // gate where a build is possible, and say why when it is not.
    let buildable = links.is_candidate();
    let (state_label, state_class, run_line) = match state {
        Some(item) => {
            let run = match &item.last_run {
                Some(run) => format!(
                    r#"<div style="color:#888;font-size:11px;margin-top:6px">{} · <code>{}</code> · exit {} · {}s{}</div>"#,
                    html_escape(&run.recipe),
                    html_escape(&run.command),
                    run.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "—".into()),
                    run.duration_ms / 1000,
                    run.message
                        .as_ref()
                        .map(|m| format!(" · {}", html_escape(m)))
                        .unwrap_or_default()
                ),
                None => String::new(),
            };
            (item.state.clone(), item.state.clone(), run)
        }
        None if buildable => ("not queued".to_string(), "pending".to_string(), String::new()),
        None => (
            "nothing to build".to_string(),
            "pending".to_string(),
            String::new(),
        ),
    };
    let log = match state.and_then(|i| i.last_run.as_ref()).and_then(|r| r.log.clone()) {
        Some(log) => format!(
            r#"<pre id="links-log-{id}" style="background:#0d0d1a;color:#9f9;padding:8px;border-radius:4px;margin-top:6px;max-height:220px;overflow:auto;font-size:11px;white-space:pre-wrap;display:none">{}</pre>"#,
            html_escape(&log)
        ),
        None => format!(r#"<pre id="links-log-{id}" style="display:none"></pre>"#, id = id),
    };

    format!(
        r##"<div class="links-tile" style="background:#12121e;border:1px solid #ffcc00;border-radius:8px;padding:14px;margin:15px 0;font-family:monospace">
<h3 style="color:#ffcc00;margin:0 0 8px 0">🚦 Code links · priority build queue</h3>
{github_block}
{ipfs_block}
<div style="margin-top:8px;color:#aaa;font-size:12px">
priority <b style="color:#ffcc00">{priority}</b> · state <span id="links-state-{paste}" class="{state_class}" style="color:#ffcc00">{state_label}</span>
</div>
{run_line}
<div style="display:flex;gap:10px;flex-wrap:wrap;margin-top:8px">
{gates}<button style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="linkLog('{paste}')">📜 Log</button>
<button id="links-copy-{paste}" style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="linkLogCopy('{paste}')">📋 Copy</button>
</div>
{log}
<div style="color:#666;font-size:11px;margin-top:6px">{hint}</div>
<script>
if (!window.linkTile) {{
  window.linkTile = function (paste, bp, decision) {{
    var state = document.getElementById('links-state-' + paste);
    var pre = document.getElementById('links-log-' + paste);
    if (state) {{ state.textContent = decision ? ('recording ' + decision + '…') : 'reading…'; }}
    var url = bp + '/api/priority/' + encodeURIComponent(paste) + (decision ? '/decide' : '');
    var init = {{ method: decision ? 'POST' : 'GET' }};
    if (decision) {{
      init.headers = {{ 'Content-Type': 'application/json' }};
      init.body = JSON.stringify({{ decision: decision, reviewer: 'paste', note: '' }});
    }}
    fetch(url, init)
      .then(function (r) {{
        return r.text().then(function (t) {{
          if (!r.ok) {{
            // The server's reason, not a JSON blob: "nothing to build" is an
            // answer, `HTTP 400 — {{"error":…}}` reads like a bug.
            var msg = t.trim().slice(0, 300);
            try {{ var j = JSON.parse(t); if (j.error) {{ msg = j.error; }} }} catch (e) {{}}
            throw new Error(msg);
          }}
          return JSON.parse(t);
        }});
      }})
      .then(function (d) {{
        if (d.error) {{ throw new Error(d.error); }}
        if (state) {{
          state.textContent = d.state || 'pending';
          state.className = d.state || 'pending';
          state.style.color = d.state === 'failed' || d.state === 'rejected' ? '#f55'
            : d.state === 'passed' ? '#0f0' : '#ffcc00';
        }}
        if (pre && d.last_run) {{
          pre.style.display = 'block';
          pre.textContent = d.last_run.recipe + ' · ' + d.last_run.command +
            ' · exit ' + d.last_run.exit_code + '\\n\\n' + (d.last_run.log || '(no output)');
        }}
      }})
      .catch(function (e) {{
        if (state) {{ state.textContent = '❌ ' + e.message; state.style.color = '#f55'; }}
      }});
  }};
  window.linkLog = function (paste) {{
    var pre = document.getElementById('links-log-' + paste);
    if (!pre) {{ return; }}
    pre.style.display = pre.style.display === 'block' ? 'none' : 'block';
  }};
  window.linkLogCopy = function (paste) {{
    var pre = document.getElementById('links-log-' + paste);
    var btn = document.getElementById('links-copy-' + paste);
    if (!pre) {{ return; }}
    if (pre.style.display !== 'block') {{ pre.style.display = 'block'; }}
    var text = pre.textContent || '';
    var flash = function (label) {{
      if (!btn) {{ return; }}
      var old = btn.textContent;
      btn.textContent = label;
      setTimeout(function () {{ btn.textContent = old; }}, 1500);
    }};
    if (!text) {{ flash('no log yet'); return; }}
    var fallback = function () {{
      var ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      var ok = false;
      try {{ ok = document.execCommand('copy'); }} catch (e) {{}}
      document.body.removeChild(ta);
      flash(ok ? '✓ Copied' : '✗ copy failed');
    }};
    if (navigator.clipboard && navigator.clipboard.writeText) {{
      navigator.clipboard.writeText(text).then(function () {{ flash('✓ Copied'); }}, fallback);
    }} else {{
      fallback();
    }}
  }};
}}
</script>
</div>"##,
        paste = id,
        gates = if buildable {
            format!(
                r#"<button style="background:#0f0;color:#000;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="linkTile('{paste}','{bp}','approve')">✅ Approve build</button>
<button style="background:#c33;color:#fff;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="linkTile('{paste}','{bp}','reject')">❌ Reject</button>
<button style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="linkTile('{paste}','{bp}','')">↻ State</button>"#,
                paste = id,
                bp = bp
            )
        } else {
            // Nothing to approve, so nothing to press: a block CID is the body
            // of another paste, and the worker has no tree to fetch from it.
            String::new()
        },
        hint = if buildable {
            "approval is the trigger: the worker fetches the code and runs its build/test recipe in the chroot. approving again re-runs."
        } else {
            "nothing to build here: the only references are IPFS blocks (paste bodies), not a repository or a tree. To build something, link the commit or tree it lives in — a block CID is content, not code."
        },
        github_block = if github.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div style="background:#1a1210;border-left:3px solid #f05033;padding:8px;margin-bottom:8px"><b style="color:#f05033">GitHub</b>{github}</div>"#
            )
        },
        ipfs_block = if ipfs.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div style="background:#101a1f;border-left:3px solid #00aaff;padding:8px"><b style="color:#00aaff">IPFS</b>{ipfs}</div>"#
            )
        },
        priority = links.priority(),
        state_class = html_escape(&state_class),
        state_label = html_escape(&state_label),
        run_line = run_line,
        log = log,
    )
}

/// The paste view calls this so the tile only appears for a paste that has
/// code links.
pub fn links_for(content: &[u8]) -> Links {
    let body = priority::body_of(content);
    priority::extract(&String::from_utf8_lossy(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_with_a_repo_gets_the_tile() {
        let links = links_for(b"Title: t\n\nfix in https://github.com/a/b/commit/deadbeef\n");
        assert!(links.is_candidate());
        let html = render_tiles("p1", "/pastebin", &links, None);
        assert!(html.contains("github.com/a/b"));
        assert!(html.contains("deadbeef"));
        assert!(html.contains("/api/priority/"));
        assert!(html.contains("Approve build"));
        // The page must not offer to run anything itself.
        assert!(!html.contains("/plugin/"));
    }

    #[test]
    fn a_paste_whose_only_reference_is_a_block_offers_nothing_to_approve() {
        let links = links_for(
            b"Title: t\n\nsee also bafkreiailjursk7pxy6egbenhchv5aepdaiy777ql6huivib6i7gnbplhe\n",
        );
        assert!(!links.is_empty());
        assert!(!links.is_candidate());
        let html = render_tiles("p1", "/pastebin", &links, None);
        // The card exists — the block is worth linking — but it promises no build.
        assert!(!html.contains("Approve build"));
        // No button wired to `linkTile`, so nothing can post a decision for it.
        assert!(!html.contains("linkTile('p1'"));
        assert!(html.contains("nothing to build"));
    }

    #[test]
    fn a_paste_with_only_its_own_cid_gets_no_tile() {
        let links = links_for(
            b"Title: t\nCID: bafkreifokqoa4ekrdaitjqjwqbyn7tlogrrvlqdpiecblemwagnxd442jq\n\nprose\n",
        );
        assert!(!links.is_candidate());
        assert!(render_tiles("p1", "", &links, None).is_empty());
    }

    #[test]
    fn a_paste_id_cannot_inject_html() {
        let links = links_for(b"https://github.com/a/b\n");
        let html = render_tiles("p'1<script>x</script>", "", &links, None);
        assert!(!html.contains("p'1<script>x</script>"));
        assert!(html.contains("p&#x27;1&lt;script&gt;"));
    }

    #[test]
    fn a_link_with_a_script_fragment_is_not_a_repository() {
        let links = links_for(b"https://github.com/a/<script>x</script>\n");
        assert!(links.github.is_empty());
    }
}
