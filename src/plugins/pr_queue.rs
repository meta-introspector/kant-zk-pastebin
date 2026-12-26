//! 📋 PR queue tile — the ranked PRs, and a way to make GitHub test one.
//!
//! The triage module reads every open PR and ranks it; this is the card that
//! shows that queue in a paste and turns a row into an action. Two writes are
//! possible, both behind a button and both named before they happen:
//!
//! 1. **Dispatch** a workflow on a PR's branch (`workflow_dispatch`). The
//!    workflow is not guessed here: the API picks the one that already ran on
//!    the head commit, or the row's select supplies a name.
//! 2. **Re-triage** the repos the last queue was built from, so the row's
//!    verdict catches up with the run that was just queued.
//!
//! Like every other tile in this tree the browser does the talking: the card
//! resolves `<base>/gh-api` (nginx → zone) and falls back to the zone address
//! only when there is no nginx in front. Nothing here fetches server-side.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// Same fallback the github and ghzone tiles use.
pub const ZONE_API: &str = "http://127.64.4.1:8460";

pub struct PrQueuePlugin;

impl PrQueuePlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for PrQueuePlugin {
    fn name(&self) -> &str {
        "pr-queue"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "PR queue — ranked open PRs, Actions verdict, security read, dispatch"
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
                let hit = is_pr_queue(&content);
                result.insert("is_pr_queue".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_pr_queue_tile_html(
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

/// A marker rather than a word: the card is for a page that is *about* the
/// queue, and "PR" or "queue" alone would draw it on most pastes.
pub fn is_pr_queue(content: &str) -> bool {
    content.contains("[[pr-queue]]") || content.contains("pr-queue://")
}

/// The card: a load button, the ranked rows, and a dispatch button per row.
///
/// Rendering is deliberately plain text + buttons; the row's numbers come from
/// the queue JSON and are written into the DOM with `textContent`, so a PR title
/// with `<script>` in it cannot become one.
pub fn render_pr_queue_tile_html(base_path: &str) -> String {
    format!(
        r##"<div class="prq-tile" style="background:#0d1117;border:1px solid #8957e5;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#a371f7;margin:0 0 4px 0">📋 PR queue <span class="prq-dot" style="color:#8b949e">○</span></h3>
<div style="color:#8b949e;font-size:12px">every open PR · GitHub's Actions verdict · security read · priority · dispatch</div>
<div class="prq-status" style="font-size:12px;margin-top:6px;color:#8b949e">not loaded yet</div>
<div class="prq-actions" style="margin-top:8px;display:flex;gap:8px;flex-wrap:wrap">
  <button class="prq-load" style="background:#8957e5;color:#fff;border:0;border-radius:4px;padding:5px 10px;cursor:pointer">📋 Load queue</button>
  <button class="prq-triage" style="background:#21262d;color:#c9d1d9;border:1px solid #30363d;border-radius:4px;padding:5px 10px;cursor:pointer">🔁 Re-triage last repos</button>
</div>
<div class="prq-rows" style="margin-top:10px"></div>
<pre class="prq-out" style="display:none;background:#010409;border:1px solid #21262d;border-radius:4px;padding:8px;font-size:11px;white-space:pre-wrap;max-height:240px;overflow:auto"></pre>
</div>
<script>
if (!window.prQueueTile) {{
  window.prQueueTile = true;
  var prqBp = {bp_js};

  var prqBase = null;
  var prqRepos = [];
  var prqQueue = [];

  var prqEsc = function (s) {{
    return String(s == null ? '' : s).replace(/[&<>"]/g, function (c) {{
      return {{ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }}[c];
    }});
  }};

  // Same resolution the github/ghzone cards do, and the same rule about https:
  // an https page cannot reach the http zone at all (mixed content), so behind
  // nginx the same-origin /gh-api path is the only base worth asking.
  var prqResolve = function (cb) {{
    if (prqBase) {{ cb(prqBase); return; }}
    var local = (prqBp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/health')
      .then(function (r) {{ if (!r.ok) {{ throw new Error('HTTP ' + r.status); }} return r; }})
      .then(function () {{ prqBase = local; cb(local); }})
      .catch(function () {{
        prqBase = location.protocol === 'https:' ? local : '{zone}';
        cb(prqBase);
      }});
  }};

  var prqRoot = function () {{ return document.querySelector('.prq-tile'); }};
  var prqSay = function (msg, colour) {{
    var root = prqRoot(); if (!root) {{ return; }}
    var s = root.querySelector('.prq-status');
    s.textContent = msg;
    s.style.color = colour || '#8b949e';
  }};
  var prqOut = function (text) {{
    var pre = prqRoot().querySelector('.prq-out');
    pre.style.display = 'block';
    pre.textContent = text;
  }};

  var prqJson = function (r) {{
    return r.text().then(function (t) {{
      var body = t;
      try {{ body = JSON.parse(t); }} catch (e) {{}}
      if (!r.ok) {{
        var m = (body && body.error) || (body && body.message) || t.slice(0, 200);
        var err = new Error('HTTP ' + r.status + ' — ' + m);
        err.status = r.status;
        throw err;
      }}
      return body;
    }});
  }};

  var prqCiColour = function (state) {{
    return state === 'pass' ? '#3fb950' : state === 'fail' ? '#f85149'
      : state === 'pending' ? '#d29922' : '#8b949e';
  }};

  var prqRow = function (item, i) {{
    var row = document.createElement('div');
    row.className = 'prq-row';
    row.style.cssText = 'border-top:1px solid #21262d;padding:8px 0;font-size:12px';
    var head = document.createElement('div');
    head.style.color = '#c9d1d9';
    // `[33]` not `#33`: the priority sits next to a real PR number and must not
    // read as one.
    head.textContent = '[' + item.priority + ']  ' + item.owner + '/' + item.repo + ' #'
      + item.number + '  ' + (item.title || '');
    var meta = document.createElement('div');
    meta.style.color = '#8b949e';
    var ci = (item.tests && item.tests.state) || 'none';
    var sev = (item.security || []).map(function (f) {{ return f.severity + ':' + f.kind; }});
    meta.textContent = 'actions ' + ci
      + ' (' + ((item.tests && item.tests.passed) || 0) + '✓ '
      + ((item.tests && item.tests.failed) || 0) + '✗ '
      + ((item.tests && item.tests.pending) || 0) + '⏳)'
      + ' · ready ' + (item.execution_ready ? 'yes' : 'no')
      + ' · branch ' + (item.branch || '?')
      + (item.head_repo && item.head_repo !== item.base_repo
          ? ' (fork ' + item.head_repo + ' → re-run)' : '')
      + (sev.length ? ' · ' + sev.join(', ') : ' · no security finding');
    var actions = document.createElement('div');
    actions.style.marginTop = '4px';
    actions.style.display = 'flex';
    actions.style.gap = '6px';
    actions.style.flexWrap = 'wrap';

    var go = document.createElement('button');
    go.textContent = '▶ Dispatch';
    go.style.cssText = 'background:#1f6feb;color:#fff;border:0;border-radius:4px;padding:3px 8px;cursor:pointer;font-size:11px';
    go.onclick = function () {{ prqDispatch(item, go); }};
    actions.appendChild(go);

    var link = document.createElement('a');
    link.href = item.url || '#';
    link.target = '_blank';
    link.rel = 'noopener';
    link.textContent = 'PR ↗';
    link.style.cssText = 'color:#58a6ff;font-size:11px;padding:3px 0';
    actions.appendChild(link);

    row.appendChild(head);
    row.appendChild(meta);
    row.appendChild(actions);
    return row;
  }};

  var prqRender = function (data) {{
    var root = prqRoot(); if (!root) {{ return; }}
    prqQueue = (data && data.queue) || [];
    prqRepos = ((data && data.repos) || []).map(function (r) {{ return r.owner + '/' + r.repo; }});
    var rows = root.querySelector('.prq-rows');
    rows.textContent = '';
    prqQueue.forEach(function (item, i) {{ rows.appendChild(prqRow(item, i)); }});
    if (!prqQueue.length) {{
      var empty = document.createElement('div');
      empty.style.cssText = 'font-size:12px;color:#8b949e';
      empty.textContent = (data && data.available === false)
        ? 'no queue yet — press Re-triage to build one'
        : 'the queue is empty';
      rows.appendChild(empty);
    }}
    var dot = root.querySelector('.prq-dot');
    dot.textContent = '●'; dot.style.color = '#a371f7';
    var when = (data && data.generated_at) || '';
    prqSay(prqQueue.length + ' PRs · built ' + when
      + (prqRepos.length ? ' · ' + prqRepos.join(' ') : ''), '#a371f7');
    var errs = (data && data.errors) || [];
    if (errs.length) {{ prqOut('some repos could not be read:\n- ' + errs.join('\n- ')); }}
  }};

  var prqLoad = function () {{
    prqSay('reading the last queue …');
    prqResolve(function (base) {{
      fetch(base + '/pr-queue')
        .then(prqJson)
        .then(function (data) {{ prqRender((data && data.result) || data); }})
        .catch(function (e) {{ prqSay('queue unavailable — ' + e.message, '#f85149'); }});
    }});
  }};

  var prqTriage = function () {{
    prqSay('reading every open PR (two GitHub requests each) …', '#d29922');
    prqResolve(function (base) {{
      // No repos: the API falls back to the repos its record store has touched.
      // When a queue was already loaded, ask for exactly the repos it names, so
      // pressing this button never silently widens what is being read.
      var body = prqRepos.length ? {{ repos: prqRepos, max_prs: 10 }} : {{ max_prs: 10 }};
      var t0 = Date.now();
      fetch(base + '/triage', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify(body)
      }})
        .then(prqJson)
        .then(function (data) {{
          prqRender((data && data.result) || data);
          prqSay('triaged ' + prqQueue.length + ' PRs in '
            + ((Date.now() - t0) / 1000).toFixed(1) + 's', '#a371f7');
        }})
        .catch(function (e) {{
          prqSay('triage failed — ' + e.message, '#f85149');
          // A failed probe means nginx or the zone moved; re-resolve next time.
          if (!e.status) {{ prqBase = null; }}
        }});
    }});
  }};

  var prqDispatch = function (item, btn) {{
    var what = (item.owner + '/' + item.repo + '#' + item.number);
    if (!window.confirm('Dispatch a GitHub Actions run on ' + what + ' (branch ' + item.branch + ')?\n\n' + item.title)) {{
      return;
    }}
    var label = btn.textContent;
    btn.disabled = true;
    btn.textContent = '⏳ dispatching';
    prqSay('dispatching on ' + item.branch + ' …', '#d29922');
    prqResolve(function (base) {{
      fetch(base + '/dispatch', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify({{
          owner: item.owner, repo: item.repo,
          branch: item.branch, sha: item.sha,
          head_repo: item.head_repo
        }})
      }})
        .then(prqJson)
        .then(function (data) {{
          var r = (data && data.result) || data;
          // A fork PR cannot be dispatched, so the API re-runs its existing run;
          // the label says which happened rather than calling both "dispatch".
          if (r.already_running) {{
            btn.textContent = '⏳ already running';
            btn.style.background = '#9e6a03';
            prqSay('run ' + ((r.run && r.run.id) || '?') + ' is already queued or running '
              + 'on ' + (r.ref || item.branch), '#d29922');
            if (r.run && r.run.url) {{ prqOut('in flight: ' + r.run.url
              + '\nits checks replace the old verdict when it finishes — re-triage then.'); }}
            return;
          }}
          var reran = r.strategy === 'rerun';
          btn.textContent = reran ? '✅ re-running' : '✅ queued';
          btn.style.background = '#238636';
          prqSay((reran ? 're-ran run ' + ((r.run && r.run.id) || '?') : 'dispatched '
              + (r.workflow || '?')) + ' on ' + (r.ref || item.branch)
            + ' — ' + (r.why || ''), '#3fb950');
          if (r.run && r.run.url) {{
            prqOut('run queued: ' + r.run.id + ' ' + r.run.status + '\n' + r.run.url);
          }} else {{
            prqOut('GitHub accepted the dispatch but the run list has not caught up yet.'
              + '\nRe-triage in a moment to see it.');
          }}
        }})
        .catch(function (e) {{
          btn.disabled = false;
          btn.textContent = label;
          prqSay('dispatch failed — ' + e.message, '#f85149');
          // No canned advice: the API's message already says which check failed
          // (scope, trigger, already running), and a generic hint beside a
          // specific error is how the wrong fix gets applied.
          prqOut('dispatch failed: ' + e.message);
        }});
    }});
  }};

  var prqWire = function () {{
    var root = prqRoot(); if (!root) {{ setTimeout(prqWire, 200); return; }}
    if (root.dataset.wired) {{ return; }}
    root.dataset.wired = '1';
    root.querySelector('.prq-load').onclick = prqLoad;
    root.querySelector('.prq-triage').onclick = prqTriage;
    prqLoad();
  }};
  prqWire();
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
        PrQueuePlugin::new().execute(&input).unwrap()
    }

    #[test]
    fn detects_the_queue_marker_only() {
        assert!(is_pr_queue("look:\n[[pr-queue]]\n"));
        assert!(is_pr_queue("open pr-queue://now"));
        assert!(!is_pr_queue("a paste about PRs in a queue"));
    }

    #[test]
    fn detect_action_returns_a_tile_only_on_match() {
        let hit = mk("[[pr-queue]]", "detect");
        assert_eq!(hit.get("is_pr_queue").unwrap(), "true");
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("prq-tile"));
        assert!(html.contains("PR queue"));
        let miss = mk("plain", "detect");
        assert_eq!(miss.get("is_pr_queue").unwrap(), "false");
        assert!(miss.get("tile_html").is_none());
    }

    #[test]
    fn the_tile_can_dispatch_and_triage() {
        let html = render_pr_queue_tile_html("/pastebin");
        assert!(html.contains("prq-load"));
        assert!(html.contains("'› Dispatch'") || html.contains("▶ Dispatch"));
        assert!(html.contains("/dispatch"));
        assert!(html.contains("/triage"));
        // A dispatch is a write on a real branch: it asks first.
        assert!(html.contains("window.confirm("));
        // A fork row sends its head repo so the API re-runs instead of dispatching.
        assert!(html.contains("head_repo: item.head_repo"));
        assert!(html.contains("'✅ re-running' : '✅ queued'"));
        // "already running" is not an error and must not be shown as one.
        assert!(html.contains("r.already_running"));
    }

    #[test]
    fn rows_are_built_with_textcontent_not_innerhtml() {
        let html = render_pr_queue_tile_html("");
        // The title is PR-controlled text; it must never be parsed as HTML.
        assert!(html.contains("head.textContent ="));
        assert!(!html.contains("innerHTML"));
    }

    #[test]
    fn base_path_is_json_encoded() {
        let html = render_pr_queue_tile_html(r#"/pastebin""#);
        assert!(html.contains(r#"var prqBp = "/pastebin\""#));
    }

    #[test]
    fn an_https_page_keeps_the_same_origin_base() {
        let html = render_pr_queue_tile_html("/pastebin");
        assert!(html.contains("location.protocol === 'https:' ? local"));
        assert!(html.contains(ZONE_API));
    }

    #[test]
    fn unknown_action_errors() {
        assert_eq!(mk("x", "frobnicate").get("status").unwrap(), "error");
    }
}
