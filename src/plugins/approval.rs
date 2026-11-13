// Approval plugin — a paste that asks a human a question and records the answer.
//
// The tile spawns nothing, for the same reason the pipelight tile does not: the
// web tier is a data server, and the process that may act on an answer is the
// pipeline API. So the paste carries the question, the buttons call the API, and
// the API — not this page — is what a pipeline consults before it starts.
//
// Why a paste at all: a decision needs to be readable by the person deciding and
// by whoever asks later what was decided. A paste is both, it is shareable, and
// it costs no new service. `pipelight-api` writes it (`POST /api/approvals`) and
// the same file renders it here.
//
// Format, scanned rather than parsed, like `[[pipelines]]`:
//
//   [[approval]]
//   id = "ab12cd34ef56"
//   pipeline = "rust-services"
//   question = "run the ten systemd units?"
//
// Anything after the blank line is shown to the human as context and is never
// read back by this code.

use std::collections::HashMap;

use crate::plugin::{Plugin, PluginInput, PluginResult};

/// The fields a tile needs. `id` is the only required one: a paste without it is
/// not an approval, it is text that happens to mention one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub pipeline: String,
    pub question: String,
}

pub fn is_approval(content: &str) -> bool {
    content.contains("[[approval]]")
}

/// `key = "value"` anywhere after the header, first occurrence winning.
fn field(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line);
        let Some(rest) = line.strip_prefix(key) else {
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

/// Only `[A-Za-z0-9._-]` survives in an id, so nothing from a paste can escape
/// the URL or the HTML attribute it is placed in. The API re-checks the id
/// anyway; this is the cheap half of the same rule.
fn safe_id(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect()
}

pub fn parse(content: &str) -> Option<ApprovalRequest> {
    if !is_approval(content) {
        return None;
    }
    let id = safe_id(&field(content, "id")?);
    if id.is_empty() {
        return None;
    }
    Some(ApprovalRequest {
        id,
        pipeline: field(content, "pipeline").unwrap_or_default(),
        question: field(content, "question")
            .unwrap_or_else(|| "approve this request?".to_string()),
    })
}

pub fn render_tile_html(paste_id: &str, base_path: &str, req: &ApprovalRequest) -> String {
    let paste = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let id = html_escape(&req.id);
    let pipeline = html_escape(&req.pipeline);
    let question = html_escape(&req.question);
    let pipe_line = if req.pipeline.is_empty() {
        String::new()
    } else {
        format!("<code style=\"color:#0ff\">{pipeline}</code> · ")
    };
    format!(
        r##"<div class="approval-tile" style="background:#1a1a2e;border:1px solid #ffcc00;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#ffcc00;margin:0 0 6px 0">🛂 Approval requested</h3>
<div style="margin-bottom:10px;color:#ddd;font-size:14px">{question}</div>
<div style="margin-bottom:10px;color:#888;font-size:12px">{pipe_line}approval <code>{id}</code> · the buttons call the pipeline API, which is what a run consults</div>
<div style="display:flex;gap:10px;flex-wrap:wrap;align-items:center">
<button class="approval-btn" style="background:#0f0;color:#000;padding:6px 14px" onclick="apTile('{paste}','{id}','{bp}','approve')">✅ Approve</button>
<button class="approval-btn" style="background:#c33;color:#fff;padding:6px 14px" onclick="apTile('{paste}','{id}','{bp}','deny')">❌ Deny</button>
<button class="approval-btn" style="background:#2b3138;color:#ddd;padding:6px 14px" onclick="apTile('{paste}','{id}','{bp}','')">↻ State</button>
</div>
<pre id="approval-out-{paste}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:220px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
{script}
</div>"##,
        script = TILE_SCRIPT
    )
}

/// Resolves the API base the same way the pipelight tile does — try the
/// same-origin `<base>/pipeline-api`, fall back to the loopback port — because a
/// pastebin on :8090 has no nginx in front of it and the API is CORS-open.
const TILE_SCRIPT: &str = r##"<script>
if (!window.apTile) {
  var apBases = {};
  window.apTile = function (paste, id, bp, decision) {
    var pre = document.getElementById('approval-out-' + paste);
    if (!pre) { return; }
    pre.style.display = 'block';
    pre.textContent = decision ? ('⌛ recording ' + decision + ' …') : '⌛ reading state …';
    var call = function (base) {
      var url = base + '/approvals/' + encodeURIComponent(id);
      var init = { method: 'GET' };
      if (decision) {
        url += '/decide';
        init = { method: 'POST', headers: { 'Content-Type': 'application/json' },
                 body: JSON.stringify({ decision: decision }) };
      }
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
        })
        .catch(function (e) {
          pre.textContent = '❌ ' + e.message + '\n\nExpected the pipeline API at ' + base
            + '.\nOn a pastebin served from 127.0.0.1:8090 that is 8091; on a public page'
            + ' both nginx /pipeline-api/ and the pipelight-api service must be active.';
        });
    };
    if (apBases[bp]) { call(apBases[bp]); return; }
    var local = (bp || '').replace(/\/$/, '') + '/pipeline-api';
    fetch(local + '/pipelines')
      .then(function (r) {
        if (!r.ok) { throw new Error('HTTP ' + r.status); }
        apBases[bp] = local;
        call(local);
      })
      .catch(function () {
        apBases[bp] = 'http://127.0.0.1:8091/api';
        call(apBases[bp]);
      });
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

pub struct ApprovalPlugin;

impl ApprovalPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for ApprovalPlugin {
    fn name(&self) -> &str {
        "approval"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Approval tile — a paste that asks a human and records the answer via the pipeline API"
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
                result.insert("is_approval".into(), "true".into());
                result.insert("approval_id".into(), req.id.clone());
                result.insert(
                    "tile_html".into(),
                    render_tile_html(&input.id, base, &req),
                );
            }
            None => {
                result.insert("is_approval".into(), "false".into());
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASTE: &str = "[[approval]]\nid = \"ab12cd34ef56\"\npipeline = \"rust-services\"\nquestion = \"run the ten units?\"\n\ncontext here\n";

    #[test]
    fn parses_the_fields() {
        let req = parse(PASTE).expect("an approval");
        assert_eq!(req.id, "ab12cd34ef56");
        assert_eq!(req.pipeline, "rust-services");
        assert_eq!(req.question, "run the ten units?");
    }

    #[test]
    fn text_without_an_id_is_not_an_approval() {
        assert!(parse("[[approval]]\npipeline = \"x\"\n").is_none());
        assert!(parse("just a note about [[approvals]]").is_none());
    }

    #[test]
    fn an_id_cannot_escape_the_url() {
        let req = parse("[[approval]]\nid = \"../../etc/passwd\"\n").expect("an approval");
        assert_eq!(req.id, "....etcpasswd");
    }

    #[test]
    fn the_tile_shows_the_question_and_both_buttons() {
        let req = parse(PASTE).unwrap();
        let html = render_tile_html("20261113_x", "/pastebin", &req);
        assert!(html.contains("run the ten units?"));
        assert!(html.contains("'approve'"));
        assert!(html.contains("'deny'"));
        // The id is an attribute argument; the path is built in the script.
        assert!(html.contains("'ab12cd34ef56'"));
        assert!(html.contains("'/approvals/'"));
    }

    #[test]
    fn a_question_cannot_inject_html() {
        let req = parse("[[approval]]\nid = \"a1\"\nquestion = \"<script>x</script>\"\n").unwrap();
        let html = render_tile_html("p", "", &req);
        assert!(!html.contains("<script>x</script>"));
        assert!(html.contains("&lt;script&gt;"));
    }
}
