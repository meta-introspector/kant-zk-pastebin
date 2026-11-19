//! Forgejo tile — a repository, issue or pull request, as a view.
//!
//! The tile's job is to decide *what* a paste names and to lay out the frame;
//! the rows it puts in that frame come from `/forgejo-api/…`, which is the
//! typed layer in [`crate::forgejo`] behind a JSON endpoint. That split is the
//! point: rendering is synchronous and cheap, the forge is a network away, and
//! the token stays on the server. A tile that fetched the forge itself would
//! either block a worker or hand a browser a credential.
//!
//! What a paste may say:
//!
//! ```text
//! mdupont/kant
//! mdupont/kant#12
//! https://solana.solfunmeme.com/forgejo/mdupont/kant
//! https://solana.solfunmeme.com/forgejo/mdupont/kant/issues/12
//! https://solana.solfunmeme.com/forgejo/mdupont/kant/pulls/7
//! git@solana.solfunmeme.com:mdupont/kant.git
//! ```
//!
//! The repository is the only part of that which becomes a URL, and it is
//! validated by [`crate::forgejo::RepoRef`]; a paste chooses the row, never the
//! host.

use std::collections::HashMap;

use crate::forgejo::RepoRef;
use crate::plugin::{Plugin, PluginInput, PluginResult};

/// What a paste points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Repo(RepoRef),
    Issue(RepoRef, i64),
    Pull(RepoRef, i64),
}

impl Target {
    /// Read a target out of a paste. Only the first non-empty line is looked
    /// at: a paste may go on to explain itself, and a tile fed a paragraph
    /// should not try to name a repository out of it.
    pub fn parse(content: &str) -> Option<Self> {
        let line = content.lines().map(|l| l.trim()).find(|l| !l.is_empty())?;
        if line.len() > 512 {
            return None;
        }

        // A `#12` tail is the shortest way to name an issue.
        if let Some((repo_text, number)) = line.rsplit_once('#') {
            if let (Ok(repo), Ok(number)) = (RepoRef::parse(repo_text), number.trim().parse::<i64>())
            {
                return Some(Target::Issue(repo, number));
            }
        }

        // `/issues/12` and `/pulls/7` in a URL are the way the forge names them.
        if let Some((kind, number)) = trailing_page(line) {
            let repo = RepoRef::parse(line).ok()?;
            return Some(match kind {
                Page::Issues => Target::Issue(repo, number),
                Page::Pulls => Target::Pull(repo, number),
            });
        }

        RepoRef::parse(line).ok().map(Target::Repo)
    }

    pub fn repo(&self) -> &RepoRef {
        match self {
            Target::Repo(repo) | Target::Issue(repo, _) | Target::Pull(repo, _) => repo,
        }
    }

    pub fn number(&self) -> Option<i64> {
        match self {
            Target::Repo(_) => None,
            Target::Issue(_, n) | Target::Pull(_, n) => Some(*n),
        }
    }

    /// `owner/name` or `owner/name#12`, the identity a card shows.
    pub fn label(&self) -> String {
        match self.number() {
            Some(number) => format!("{}#{}", self.repo(), number),
            None => self.repo().to_string(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Target::Repo(_) => "repo",
            Target::Issue(_, _) => "issue",
            Target::Pull(_, _) => "pull",
        }
    }

    /// Where this target's rows are served from, relative to `BASE_PATH`.
    pub fn api(&self) -> String {
        match self {
            Target::Repo(repo) => format!("/forgejo-api/repo/{}", repo),
            Target::Issue(repo, number) => {
                format!("/forgejo-api/repo/{}/issues/{}", repo, number)
            }
            // A pull request *is* an issue row in Forgejo, and the issues
            // table is the one every deployment serves; `/pulls` is not.
            Target::Pull(repo, number) => {
                format!("/forgejo-api/repo/{}/issues/{}", repo, number)
            }
        }
    }
}

enum Page {
    Issues,
    Pulls,
}

/// `…/issues/12` or `…/pull/7` on the end of a reference.
fn trailing_page(line: &str) -> Option<(Page, i64)> {
    let parts: Vec<&str> = line.split('/').filter(|p| !p.is_empty()).collect();
    let (kind, number) = match parts.len() {
        0 | 1 => return None,
        n => (parts[n - 2], parts[n - 1]),
    };
    let number = number
        .split(|c: char| c == '?' || c == '#')
        .next()
        .and_then(|n| n.parse::<i64>().ok())?;
    match kind {
        "issues" => Some((Page::Issues, number)),
        "pulls" | "pull" => Some((Page::Pulls, number)),
        _ => None,
    }
}

pub struct ForgejoPlugin;

impl ForgejoPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for ForgejoPlugin {
    fn name(&self) -> &str {
        "forgejo"
    }
    fn version(&self) -> &str {
        "0.2.0"
    }
    fn description(&self) -> &str {
        "Forgejo tile — a repository, issue or pull request read through the typed forge layer"
    }

    /// This one renders a whole view for a paste, so it is a tile: it appears
    /// in `/tiles` and is served at `/tile/plugin/forgejo/{paste}`.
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
        let base_path = input
            .extra
            .get("base_path")
            .map(|s| s.as_str())
            .unwrap_or("");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let target = Target::parse(&content);
                result.insert("is_forgejo".into(), target.is_some().to_string());
                if let Some(target) = target {
                    result.insert("target".into(), target.label());
                    result.insert("kind".into(), target.kind().into());
                    result.insert("api".into(), target.api());
                    result.insert("html".into(), render_card(&target, base_path));
                }
            }
            // The rows are served by the API, not computed in the web tier's
            // request. Naming where they are is more useful than an error that
            // sends someone looking for a shell-out switch.
            "issues" | "prs" | "repos" | "issue" | "pull" | "repo" => {
                let target = Target::parse(&content);
                let api = target
                    .as_ref()
                    .map(|t| t.api())
                    .unwrap_or_else(|| "/forgejo-api/repos?q=".to_string());
                result.insert("status".into(), "delegated".into());
                result.insert("api".into(), api);
                result.insert(
                    "output".into(),
                    "forgejo actions are reads of the typed layer, served at /forgejo-api/…; \
                     the tile's script calls them, so no request is made here."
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
// The card
// ---------------------------------------------------------------------------

/// HTML-escape text that comes from the paste.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// A JS string literal for `text`, escaped by the JSON encoder.
fn js(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// The frame: a header naming the target, a body the script fills in, and the
/// script. Everything read from the paste goes through `esc`/`js`; everything
/// read from the forge is inserted with `textContent`, so neither can inject
/// markup.
pub fn render_card(target: &Target, base_path: &str) -> String {
    let base = base_path.trim_end_matches('/');
    let label = esc(&target.label());
    let kind = target.kind();
    let api = js(&target.api());
    let base_js = js(base);
    let label_js = js(&target.label());

    format!(
        r##"<div class="forgejo-tile" style="background:#161b22;border:1px solid #e84b3d;border-radius:8px;padding:14px;margin:14px 0;font-family:ui-monospace,SFMono-Regular,monospace">
<div class="forgejo-head" style="display:flex;gap:10px;align-items:baseline;flex-wrap:wrap">
<span style="color:#e84b3d">⚒ forgejo</span>
<a class="forgejo-link" href="#" style="color:#4cc9f0;text-decoration:none;font-weight:600">{label}</a>
<span class="forgejo-kind" style="color:#8b949e;font-size:12px">{kind}</span>
</div>
<div class="forgejo-body" style="margin-top:10px;color:#c9d1d9;font-size:13px">reading the forge…</div>
</div>
<script>
(function(){{
  var root = document.currentScript.previousElementSibling;
  var body = root.querySelector('.forgejo-body');
  var link = root.querySelector('.forgejo-link');
  var api = {base_js} + {api};
  var label = {label_js};

  function el(tag, cls, text) {{
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined && text !== null) e.textContent = String(text);
    return e;
  }}
  function line(text, color) {{
    var d = el('div', null, text);
    if (color) d.style.color = color;
    return d;
  }}
  function chips(labels) {{
    var wrap = el('div');
    (labels || []).forEach(function (l) {{
      var c = el('span', null, l.name);
      c.style.cssText = 'display:inline-block;margin:0 4px 4px 0;padding:1px 7px;border-radius:10px;font-size:11px;color:#fff;background:#' + (l.color || '888888');
      wrap.appendChild(c);
    }});
    return wrap;
  }}
  function issueLine(issue, suffix) {{
    var row = el('div');
    row.style.margin = '3px 0';
    var a = el('a', null, '#' + issue.number + ' ' + issue.title);
    a.href = issue.html_url || '#';
    a.style.color = '#4cc9f0';
    row.appendChild(a);
    if (suffix) row.appendChild(el('span', null, '  ' + suffix));
    return row;
  }}

  fetch(api, {{headers: {{'Accept': 'application/json'}}}})
    .then(function (r) {{ return r.json(); }})
    .then(function (reply) {{
      body.textContent = '';
      if (!reply.ok) {{
        body.appendChild(line('⚠ ' + (reply.error || 'the forge did not answer'), '#f85149'));
        return;
      }}
      var d = reply.data;
      if (d.repo) {{
        var repo = d.repo;
        if (repo.html_url) link.href = repo.html_url;
        if (repo.description) body.appendChild(line(repo.description));
        var issues = (d.open_issues_total !== null && d.open_issues_total !== undefined) ? d.open_issues_total : (d.open_issues || []).length;
        var pulls = (d.open_pulls_total !== null && d.open_pulls_total !== undefined) ? d.open_pulls_total : (d.open_pulls || []).length;
        var summary = issues + ' open issues \u00b7 ' + pulls + ' open pulls';
        if (repo.default_branch) summary += ' \u00b7 ' + repo.default_branch;
        if (repo.private) summary += ' \u00b7 private';
        var counts = el('div', null, summary);
        counts.style.margin = '6px 0';
        body.appendChild(counts);
        (d.open_issues || []).forEach(function (issue) {{ body.appendChild(issueLine(issue)); }});
        (d.open_pulls || []).forEach(function (pull) {{
          body.appendChild(issueLine(pull, pull.merged ? 'merged' : 'pull'));
        }});
        if (repo.html_url) {{
          var out = el('a', null, 'open on the forge →');
          out.href = repo.html_url;
          out.style.cssText = 'display:inline-block;margin-top:8px;color:#8b949e';
          body.appendChild(out);
        }}
        return;
      }}
      var issue = d.issue || d.pull;
      if (issue) {{
        if (issue.html_url) link.href = issue.html_url;
        var head = el('div');
        head.style.cssText = 'display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin-bottom:6px';
        var state = el('span', null, issue.state + (issue.merged ? ' · merged' : ''));
        state.style.cssText = 'padding:1px 8px;border-radius:10px;font-size:11px;color:#fff;background:' +
          (issue.state === 'open' ? '#238636' : (issue.merged ? '#6e40c9' : '#da3633'));
        head.appendChild(state);
        if (issue.user && issue.user.login) head.appendChild(el('span', null, '@' + issue.user.login));
        head.appendChild(chips(issue.labels));
        body.appendChild(head);
        if (issue.body) {{
          var pre = el('pre', null, issue.body);
          pre.style.cssText = 'white-space:pre-wrap;margin:8px 0;padding:8px;background:#0d1117;border-radius:4px;max-height:320px;overflow:auto';
          body.appendChild(pre);
        }}
        var discussion = (d.comments || []);
        body.appendChild(line(discussion.length + ' comment' + (discussion.length === 1 ? '' : 's'), '#8b949e'));
        discussion.slice(0, 5).forEach(function (c) {{
          var wrap = el('div');
          wrap.style.cssText = 'margin:6px 0;padding:6px 8px;border-left:2px solid #30363d';
          wrap.appendChild(el('div', null, (c.user && c.user.login ? '@' + c.user.login + ' · ' : '') + (c.created_at || '')));
          var text = el('div', null, c.body);
          text.style.whiteSpace = 'pre-wrap';
          wrap.appendChild(text);
          body.appendChild(wrap);
        }});
        return;
      }}
      body.appendChild(line('no rows in the reply', '#8b949e'));
    }})
    .catch(function (err) {{
      body.textContent = '';
      body.appendChild(line('⚠ ' + err, '#f85149'));
    }});
}})();
</script>"##,
        label = label,
        kind = kind,
        base_js = base_js,
        api = api,
        label_js = label_js,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_owner_and_name_is_a_repository() {
        let target = Target::parse("mdupont/kant").unwrap();
        assert_eq!(target.kind(), "repo");
        assert_eq!(target.label(), "mdupont/kant");
        assert_eq!(target.api(), "/forgejo-api/repo/mdupont/kant");
    }

    #[test]
    fn a_hash_tail_is_an_issue() {
        let target = Target::parse("mdupont/kant#12").unwrap();
        assert_eq!(target, Target::Issue(RepoRef::new("mdupont", "kant").unwrap(), 12));
        assert_eq!(target.kind(), "issue");
        assert_eq!(target.api(), "/forgejo-api/repo/mdupont/kant/issues/12");
    }

    #[test]
    fn a_forge_url_names_the_row_the_paste_points_at() {
        for text in [
            "https://solana.solfunmeme.com/forgejo/mdupont/kant",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant/",
        ] {
            assert_eq!(Target::parse(text).unwrap().kind(), "repo", "from {}", text);
        }

        let issue = Target::parse("https://solana.solfunmeme.com/forgejo/mdupont/kant/issues/9")
            .unwrap();
        assert_eq!(issue.number(), Some(9));
        assert_eq!(issue.kind(), "issue");

        let pull = Target::parse("https://solana.solfunmeme.com/forgejo/mdupont/kant/pulls/7")
            .unwrap();
        assert_eq!(pull, Target::Pull(RepoRef::new("mdupont", "kant").unwrap(), 7));
        assert_eq!(pull.api(), "/forgejo-api/repo/mdupont/kant/issues/7");
    }

    #[test]
    fn only_the_first_meaningful_line_is_read() {
        let target = Target::parse("\n\n  mdupont/kant#3  \n\nThis paste explains the bug.\n")
            .unwrap();
        assert_eq!(target.label(), "mdupont/kant#3");
    }

    #[test]
    fn a_paragraph_is_not_a_repository() {
        assert_eq!(Target::parse(""), None);
        assert_eq!(Target::parse("just a sentence about tiles"), None);
        assert_eq!(Target::parse("mdupont"), None);
        assert_eq!(Target::parse("../etc/passwd"), None);
    }

    #[test]
    fn the_tile_is_registered_as_a_tile() {
        assert!(ForgejoPlugin::new().is_tile());
    }

    #[test]
    fn detect_reports_what_the_paste_names_and_renders_a_frame() {
        let plugin = ForgejoPlugin::new();
        let input = PluginInput {
            id: "p1".into(),
            content: b"mdupont/kant#4".to_vec(),
            mime: "text/plain".into(),
            url: "http://host/paste/p1".into(),
            extra: HashMap::new(),
            meta: crate::plugin::PasteMeta::default(),
        };
        let result = plugin.execute(&input).unwrap();
        assert_eq!(result.get("is_forgejo").map(|s| s.as_str()), Some("true"));
        assert_eq!(result.get("target").map(|s| s.as_str()), Some("mdupont/kant#4"));
        assert_eq!(result.get("kind").map(|s| s.as_str()), Some("issue"));
        let html = result.get("html").expect("a tile renders html");
        assert!(html.contains("mdupont/kant#4"));
        assert!(html.contains("/forgejo-api/repo/mdupont/kant/issues/4"));
    }

    #[test]
    fn a_paste_that_names_nothing_renders_nothing() {
        let plugin = ForgejoPlugin::new();
        let input = PluginInput {
            id: "p1".into(),
            content: b"a note to self".to_vec(),
            mime: "text/plain".into(),
            url: "http://host/paste/p1".into(),
            extra: HashMap::new(),
            meta: crate::plugin::PasteMeta::default(),
        };
        let result = plugin.execute(&input).unwrap();
        assert_eq!(result.get("is_forgejo").map(|s| s.as_str()), Some("false"));
        assert!(!result.contains_key("html"));
    }

    #[test]
    fn actions_point_at_the_api_instead_of_pretending_to_run() {
        let plugin = ForgejoPlugin::new();
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), "issues".to_string());
        let input = PluginInput {
            id: "p1".into(),
            content: b"mdupont/kant".to_vec(),
            mime: "text/plain".into(),
            url: "http://host/paste/p1".into(),
            extra,
            meta: crate::plugin::PasteMeta::default(),
        };
        let result = plugin.execute(&input).unwrap();
        assert_eq!(result.get("status").map(|s| s.as_str()), Some("delegated"));
        assert_eq!(
            result.get("api").map(|s| s.as_str()),
            Some("/forgejo-api/repo/mdupont/kant")
        );
    }

    #[test]
    fn a_card_escapes_the_paste_and_the_script_uses_text_content() {
        // `RepoRef` refuses quotes, but the renderer must not rely on that:
        // this checks the escaping path directly.
        let card = render_card(
            &Target::Repo(RepoRef::new("mdupont", "kant").unwrap()),
            "/pastebin/",
        );
        assert!(card.contains("data") || card.contains("forgejo-tile"));
        assert!(card.contains("/pastebin\" + \"/forgejo-api/repo/mdupont/kant"));
        assert!(!card.contains("innerHTML"), "the card inserts text, not markup");
        assert_eq!(esc("<script>"), "&lt;script&gt;");
        assert_eq!(js("a\"b"), "\"a\\\"b\"");
    }
}
