// GitHub refs — the paste-side half of the GitHub tile.
//
// Scanning a paste for github.com links is data work, so it lives here and runs
// when a paste is *viewed*, like the pipelight and approval tiles: pastes
// written before this change get working buttons too. What the buttons do does
// not live here — no process spawns and no request is made from this crate.
// Every button POSTs to the gh-actions API (a separate binary, fronted by
// nginx at `<base>/gh-api/`, asked directly on 127.0.0.1:8460 when there is no
// nginx in front). That is the same split the pipelight tile draws: the web
// tier is a data server, the action tier is a process that opted into acting.
//
// Everything a paste contributes — owner, repo, number, worktree name, branch —
// passes `is_safe_component` / `is_safe_branch` first, so nothing here can
// escape the HTML attribute, the URL, or the argv of the git command the API
// will one day build from it.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// A paste with two hundred links is a wall, not a control. Refs beyond this
/// many are kept out of the tile; nothing else reads them, so they are simply
/// not actionable.
pub const MAX_TILE_REFS: usize = 12;

// ---------------------------------------------------------------------------
// Refs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Issue,
    Pull,
    Repo,
}

impl RefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RefKind::Issue => "issue",
            RefKind::Pull => "pull",
            RefKind::Repo => "repo",
        }
    }

    /// Parse the `kind` field the tile and the API both send over the wire.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "issue" | "issues" => Some(RefKind::Issue),
            "pull" | "pr" | "pulls" => Some(RefKind::Pull),
            "repo" | "repository" => Some(RefKind::Repo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRef {
    pub owner: String,
    pub repo: String,
    pub kind: RefKind,
    /// `None` for a repo-level ref (`github.com/owner/repo`).
    pub number: Option<u32>,
}

impl GitHubRef {
    /// Stable identity for the record store: two pastes naming the same issue
    /// are one record, and an issue and a PR with the same number are not.
    pub fn key(&self) -> String {
        match self.number {
            Some(n) => format!("{}/{}#{}-{}", self.owner, self.repo, self.kind.as_str(), n),
            None => format!("{}/{}#repo", self.owner, self.repo),
        }
    }

    pub fn url(&self) -> String {
        match (self.kind, self.number) {
            (RefKind::Issue, Some(n)) => {
                format!("https://github.com/{}/{}/issues/{}", self.owner, self.repo, n)
            }
            (RefKind::Pull, Some(n)) => {
                format!("https://github.com/{}/{}/pull/{}", self.owner, self.repo, n)
            }
            _ => format!("https://github.com/{}/{}", self.owner, self.repo),
        }
    }

    pub fn label(&self) -> String {
        match self.number {
            Some(n) => format!("{}/{}#{}", self.owner, self.repo, n),
            None => format!("{}/{}", self.owner, self.repo),
        }
    }
}

// ---------------------------------------------------------------------------
// Validation — the one rule both halves of the tile share
// ---------------------------------------------------------------------------

/// True for one path component a paste supplied: `[A-Za-z0-9._-]`, no `..`,
/// not empty, not absurdly long, not starting with a dot. An owner, a repo, a
/// worktree name and a slug all answer to this — it is what keeps a paste from
/// becoming `../../etc/passwd` by the time it reaches a filesystem or a git
/// argv.
pub fn is_safe_component(s: &str) -> bool {
    if s.is_empty() || s.len() > 100 {
        return false;
    }
    if s.starts_with('.') || s.ends_with('.') || s.starts_with('-') {
        return false;
    }
    if s.contains("..") {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A branch may carry `/` (that is what makes `feat/x` a branch), so it is a
/// sequence of safe components — plus the rules git itself cares about:
/// no empty segment, no leading `-`, no `..` anywhere.
pub fn is_safe_branch(s: &str) -> bool {
    if s.is_empty() || s.len() > 120 {
        return false;
    }
    if s.starts_with('-') || s.starts_with('/') || s.ends_with('/') {
        return false;
    }
    if s.contains("//") || s.contains("..") {
        return false;
    }
    s.split('/').all(is_safe_component)
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn is_host_boundary(c: u8) -> bool {
    !(c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

/// The path stops wherever a URL stops reading: a delimiter, whitespace, or
/// the bracket a link sits inside in markdown.
fn path_end(c: char) -> bool {
    c.is_whitespace() || matches!(c, '/' | '?' | '#' | ')' | '"' | '\'' | '<' | '>' | ']' | '}' | ',')
}

fn segment(content: &str, from: usize) -> Option<(String, usize)> {
    let rest = &content[from..];
    let end = rest.find(path_end).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let raw = &rest[..end];
    Some((raw.to_string(), from + end))
}

/// Pull every GitHub issue/PR/repo reference out of `content`, in order,
/// de-duplicated, capped at `MAX_TILE_REFS`.
///
/// A scanner rather than a URL parser on purpose: a paste is free text that
/// *mentions* links — markdown, commit messages, issue bodies pasted verbatim —
/// and the only three shapes that matter are
/// `github.com/owner/repo`, `…/issues/N`, `…/pull/N`. The scheme is optional,
/// `www.` is allowed, and `gist.github.com` is deliberately not a host we know,
/// so a gist link does not turn into a repository named after its author.
pub fn parse_refs(content: &str) -> Vec<GitHubRef> {
    let mut out: Vec<GitHubRef> = Vec::new();
    if !content.contains("github.com/") {
        return out;
    }
    let mut from = 0usize;
    while let Some(rel) = content[from..].find("github.com/") {
        let marker = from + rel; // index of `g` in `github.com/`
                                // Walk back over the host label: `www.github.com` is a host we accept,
                                // `gist.github.com` and `notgithub.com` are not, and the walk is what
                                // tells them apart (the marker itself matches inside all three).
        let mut host_start = marker;
        while host_start > 0 && !is_host_boundary(content.as_bytes()[host_start - 1]) {
            host_start -= 1;
        }
        let host = &content[host_start..marker];
        from = marker + "github.com/".len();
        if !matches!(host, "" | "www.") {
            continue;
        }
        // owner/repo
        let Some((owner, p1)) = segment(content, from) else {
            continue;
        };
        if content.as_bytes().get(p1) != Some(&b'/') {
            continue; // `github.com/owner` alone is not a repo
        }
        let Some((mut repo, p2)) = segment(content, p1 + 1) else {
            continue;
        };
        if let Some(stripped) = repo.strip_suffix(".git") {
            repo = stripped.to_string();
        }
        if repo.is_empty() || !is_safe_component(&owner) || !is_safe_component(&repo) {
            continue;
        }
        // Optional `/issues/N` or `/pull/N`. A number that exists but cannot be
        // a number (`/issues/0`, a hundred digits) rejects the ref outright —
        // degrading it to a repo link would attach records to the wrong thing.
        let mut kind = RefKind::Repo;
        let mut number = None;
        let mut rejected = false;
        let tail = &content[p2..];
        for (prefix, k) in [("/issues/", RefKind::Issue), ("/pull/", RefKind::Pull)] {
            let Some(rest) = tail.strip_prefix(prefix) else {
                continue;
            };
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                break; // `/issues` or `/issues/` — a list page, keep the repo ref
            }
            match digits.parse::<u32>() {
                Ok(n) if n > 0 => {
                    kind = k;
                    number = Some(n);
                }
                _ => rejected = true,
            }
            break;
        }
        if rejected {
            continue;
        }
        let candidate = GitHubRef {
            owner: owner.clone(),
            repo: repo.clone(),
            kind,
            number,
        };
        if out.iter().any(|r| r.key() == candidate.key()) {
            continue;
        }
        if out.len() >= MAX_TILE_REFS {
            break;
        }
        out.push(candidate);
    }
    out
}

pub fn is_github_refs(content: &str) -> bool {
    content.contains("github.com/") && !parse_refs(content).is_empty()
}

// ---------------------------------------------------------------------------
// Tile HTML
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

/// The tile's script, emitted once per page. Two tiles on one page (a thread
/// view) neither collide nor double-install the handlers; every call passes its
/// own paste id and base path, and the API base is resolved once per base path
/// — same-origin `<base>/gh-api` first, the gh zone (127.64.4.1:8460, the
/// chrooted API's own address) when there is no nginx in front, exactly like
/// the pipelight tile resolves the pipeline API.
/// A call that fails retries on a backoff (network error, 5xx, 429) and drops
/// the cached base first, so a card that went red while the API was restarting
/// turns green on its own instead of waiting for the next click.
const TILE_SCRIPT: &str = r##"<script>
if (!window.ghTile) {
  // Four tries after the first: 0.4 + 0.9 + 1.8 + 3.6 s, comfortably more than
  // a service restart takes, and short enough to stay in one click's patience.
  var ghRetryDelays = [400, 900, 1800, 3600];
  // A base is re-probed this often, so restoring nginx (or starting the zone
  // API) is picked up without a reload.
  var ghBaseTtl = 30000;
  var ghBases = {};
  var ghNow = function () { return new Date().getTime(); };
  var ghResolve = function (bp, cb, force) {
    var key = bp || '';
    var hit = ghBases[key];
    if (hit && !force && (ghNow() - hit.at) < ghBaseTtl) { cb(hit.base); return; }
    var local = (bp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/health')
      .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r.text(); })
      .then(function () { ghBases[key] = { base: local, at: ghNow() }; cb(local); })
      .catch(function () {
        // An https page cannot reach the http zone fallback at all (mixed
        // content is blocked before the request leaves), and behind nginx the
        // same-origin path is the only base that can work. Retrying a base the
        // browser refuses to contact just hides which side is broken, so on
        // https keep the same-origin path and let the retry watch it come back.
        var fallback = location.protocol === 'https:' ? local : 'http://127.64.4.1:8460';
        ghBases[key] = { base: fallback, at: ghNow() };
        cb(fallback);
      });
  };
  // Worth trying again only if the request never landed or the far side said
  // "not now": a 400/404/409 is the API answering us, and retrying will not
  // change the answer.
  var ghRetryable = function (status) {
    return !status || status === 408 || status === 425 || status === 429 || status >= 500;
  };
  var ghPost = function (pre, bp, op, payload, attempt, tried) {
    attempt = attempt || 0;
    tried = tried || [];
    pre.style.display = 'block';
    if (attempt === 0) { pre.textContent = '⌛ ' + op + ' …'; }
    ghResolve(bp, function (base) {
      // Every base an attempt actually used: the give-up text names all of
      // them, because "asked 127.64.4.1" alone hides that the https proxy
      // was tried first and is usually the one that should work.
      if (tried.indexOf(base) === -1) { tried.push(base); }
      var status = 0;
      fetch(base + '/' + op, { method: 'POST', headers: { 'Content-Type': 'application/json' },
                              body: JSON.stringify(payload) })
        .then(function (r) {
          status = r.status;
          return r.text().then(function (t) {
            if (!r.ok) {
              var body = t.trim();
              // An error page is not a diagnostic: nginx's 502 body is a page
              // of HTML, and printing it would bury the one fact that matters.
              if (body.charAt(0) === '<') {
                body = (r.status === 502 || r.status === 503 || r.status === 504)
                  ? 'the proxy is up and the API behind it is not'
                  : 'an HTML error page instead of JSON';
              } else if (body.length > 300) {
                body = body.slice(0, 300) + '…';
              }
              var err = new Error('HTTP ' + r.status + ' — ' + body);
              err.status = r.status;
              throw err;
            }
            return t;
          });
        })
        .then(function (t) {
          var text = t;
          try { text = JSON.stringify(JSON.parse(t), null, 2); } catch (e) { }
          pre.textContent = (attempt ? '✅ recovered after ' + attempt + ' retr'
            + (attempt === 1 ? 'y' : 'ies') + '\n\n' : '') + text;
        })
        .catch(function (e) {
          var st = e.status || status;
          if (attempt < ghRetryDelays.length && ghRetryable(st)) {
            // The base may be the thing that died (nginx reload, zone API
            // restart): forget it so the retry probes again from scratch.
            if (!st) { delete ghBases[bp || '']; }
            var wait = ghRetryDelays[attempt];
            pre.textContent = '⌛ ' + op + ' … retry ' + (attempt + 1) + '/'
              + ghRetryDelays.length + ' in ' + wait + ' ms · ' + e.message;
            setTimeout(function () { ghPost(pre, bp, op, payload, attempt + 1, tried); }, wait);
            return;
          }
          pre.textContent = '❌ ' + e.message + (attempt
              ? '\n\nGave up after ' + attempt + ' retr' + (attempt === 1 ? 'y' : 'ies')
                + ' (' + ghRetryDelays.slice(0, attempt).join(', ') + ' ms).'
              : '')
            + '\n\nAsked the gh-actions API at ' + base
            + (tried.length > 1 ? ' (tried ' + tried.join(', then ') + ')' : '')
            + (base.indexOf('http://127.64.4.1') === 0
              ? '.\nOn 127.0.0.1:8090 there is no nginx in front, so the fallback is the'
                + ' loopback port; behind nginx, location /gh-api/ must proxy to it.'
              : '.\nThat is this page\'s own /gh-api path: nginx proxies it to the chrooted'
                + ' API, so check both the proxy and the service behind it.');
        });
    });
  };
  window.ghTile = function (id, bp, op, owner, repo, kind, number) {
    var pre = document.getElementById('gh-out-' + id);
    if (!pre) { return; }
    var payload = { owner: owner, repo: repo, kind: kind };
    // The onclick attribute hands the number over as a string literal — parse
    // it here so the API sees a JSON number, not "35".
    if (number !== '' && number !== undefined && number !== null) {
      var n = Number(number);
      if (!isNaN(n)) { payload.number = n; }
    }
    var proj = document.getElementById('gh-proj-' + id);
    if (proj && proj.value) { payload.project = proj.value; }
    ghPost(pre, bp, op, payload);
  };
  // The record store, fetched once per base: what the prefill uses to fill
  // the form with the real project and the pulled branch.
  var ghStates = {};
  window.ghState = function (bp, cb) {
    var key = bp || '';
    if (Object.prototype.hasOwnProperty.call(ghStates, key)) { cb(ghStates[key]); return; }
    var local = (bp || '').replace(/\/$/, '') + '/gh-api';
    fetch(local + '/state')
      .then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status); } return r.json(); })
      .then(function (j) {
        var recs = (j && j.result && j.result.records) || (j && j.records) || [];
        ghStates[key] = recs;
        cb(recs);
      })
      .catch(function () { ghStates[key] = null; cb(null); });
  };
  // The default slug for a ref — what the 🔀 button names its branch — so the
  // worktree form starts from a name that exists (or is about to).
  window.ghSlug = function (r) {
    if (r.number === null || r.number === undefined) {
      return 'gh-' + r.kind + '-' + r.owner + '-' + r.repo;
    }
    return (r.kind === 'pull' ? 'gh-pr-' : 'gh-issue-') + r.number;
  };
  window.ghCtl = function (id, bp, op) {
    var pre = document.getElementById('gh-out-' + id);
    if (!pre) { return; }
    var val = function (suffix) {
      var el = document.getElementById('gh-' + suffix + '-' + id);
      return el ? el.value.trim() : '';
    };
    // The form may still be blank (state never answered, fields cleared):
    // derive from the paste's refs rather than posting a 400. owner/repo
    // steer the worktree at the mirror of *this* repo — not the pastebin's
    // own checkout — and let the record attach itself.
    var refs = (window.ghRefsById || {})[id] || [];
    var name = val('wt'), branch = val('branch');
    if (refs.length) {
      var d = window.ghSlug(refs[0]);
      if (!name) { name = d; }
      if (!branch) { branch = d; }
    }
    var payload = { project: val('proj'), name: name, branch: branch, suite: val('suite') };
    if (refs.length) {
      payload.owner = refs[0].owner;
      payload.repo = refs[0].repo;
    }
    ghPost(pre, bp, op, payload);
  };
}
</script>"##;

/// Render the interactive tile for the GitHub refs a paste contains.
/// `paste_id` scopes the output element, `base_path` is where nginx mounts the
/// pastebin (and, with `/gh-api/`, the action API).
/// The per-tile prefill: the form starts filled — derived from the paste's
/// refs offline, so a click never posts blank fields, then upgraded from the
/// record store when it answers (the real project, the pulled branch).
/// Fields the user edits are flagged and never touched again.
fn prefill_script(id: &str, bp: &str, refs: &[GitHubRef]) -> String {
    let refs_js = serde_json::to_string(
        &refs
            .iter()
            .map(|r| {
                serde_json::json!({
                    "owner": &r.owner,
                    "repo": &r.repo,
                    "kind": r.kind.as_str(),
                    "number": r.number,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    format!(
        r##"<script>
(function () {{
  var id = "{id}", bp = "{bp}";
  var refs = {refs_js};
  window.ghRefsById = window.ghRefsById || {{}};
  window.ghRefsById[id] = refs;
  var el = function (s) {{ return document.getElementById(s + '-' + id); }};
  var mark = function (e) {{
    if (!e) {{ return; }}
    e.addEventListener('input', function () {{ e.dataset.ghAuto = ''; }});
  }};
  var wt = el('gh-wt'), br = el('gh-branch'), pj = el('gh-proj');
  mark(wt); mark(br); mark(pj);
  if (pj) {{ pj.dataset.ghAuto = '1'; }}
  if (refs.length && window.ghSlug) {{
    var d = window.ghSlug(refs[0]);
    if (wt && !wt.value) {{ wt.value = d; wt.dataset.ghAuto = '1'; }}
    if (br && !br.value) {{ br.value = d; br.dataset.ghAuto = '1'; }}
  }}
  if (!window.ghState || !refs.length) {{ return; }}
  var keyOf = function (r) {{
    return r.owner + '/' + r.repo + '#' +
      (r.number === null || r.number === undefined ? 'repo' : r.kind + '-' + r.number);
  }};
  window.ghState(bp, function (recs) {{
    window.ghPrefillDone = id;
    if (!recs || !recs.length) {{ return; }}
    var hit = null;
    for (var i = 0; i < refs.length && !hit; i++) {{
      var k = keyOf(refs[i]);
      for (var j = 0; j < recs.length; j++) {{
        if (recs[j].key === k) {{ hit = recs[j]; break; }}
      }}
    }}
    if (!hit) {{ return; }}
    if (pj && pj.dataset.ghAuto && hit.project) {{ pj.value = hit.project; }}
    if (br && br.dataset.ghAuto && hit.branch) {{ br.value = hit.branch; }}
    if (wt && wt.dataset.ghAuto && hit.branch) {{ wt.value = hit.branch; }}
  }});
}})();
</script>
"##,
        id = id,
        bp = bp,
        refs_js = refs_js,
    )
}

pub fn render_tile_html(paste_id: &str, base_path: &str, refs: &[GitHubRef]) -> String {
    let id = html_escape(paste_id);
    let bp = html_escape(base_path.trim_end_matches('/'));
    let mut html = String::with_capacity(4096 + refs.len() * 320);

    html.push_str(
        "<div class=\"github-tile\" style=\"background:#0d1117;border:1px solid #58a6ff;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace\">\n",
    );
    html.push_str("<h3 style=\"color:#58a6ff;margin:0 0 6px 0\">🐙 GitHub — issues &amp; PRs</h3>\n");
    html.push_str(
        "<div style=\"margin-bottom:10px;color:#8b949e;font-size:12px\">fetch · attach to a project · pull the branch · open a task · cut a worktree · test it — every button calls the gh-actions API, nothing runs in the web tier</div>\n",
    );
    html.push_str(
        "<div style=\"display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:8px\">",
    );
    html.push_str(&format!(
        "<label style=\"color:#8b949e;font-size:12px\">project <input id=\"gh-proj-{id}\" value=\"global\" size=\"10\" style=\"background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:4px;padding:2px 6px\"></label>"
    ));
    html.push_str(&format!(
        "<label style=\"color:#8b949e;font-size:12px\">worktree <input id=\"gh-wt-{id}\" size=\"12\" placeholder=\"name\" style=\"background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:4px;padding:2px 6px\"></label>"
    ));
    html.push_str(&format!(
        "<label style=\"color:#8b949e;font-size:12px\">branch <input id=\"gh-branch-{id}\" size=\"14\" placeholder=\"branch\" style=\"background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:4px;padding:2px 6px\"></label>"
    ));
    html.push_str(&format!(
        "<label style=\"color:#8b949e;font-size:12px\">suite <select id=\"gh-suite-{id}\" style=\"background:#161b22;color:#c9d1d9;border:1px solid #30363d;border-radius:4px;padding:2px 6px\"><option>quick</option><option>unit</option><option>build</option><option>lib</option><option>e2e</option></select></label>"
    ));
    html.push_str(&format!(
        "<button class=\"gh-btn\" style=\"background:#21262d;color:#c9d1d9;border:1px solid #30363d;padding:4px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghCtl('{id}','{bp}','state')\">📄 State</button>"
    ));
    html.push_str(&format!(
        "<button class=\"gh-btn\" style=\"background:#238636;color:#fff;border:none;padding:4px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghCtl('{id}','{bp}','worktree')\">🥾 Worktree</button>"
    ));
    html.push_str(&format!(
        "<button class=\"gh-btn\" style=\"background:#8957e5;color:#fff;border:none;padding:4px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghCtl('{id}','{bp}','test')\">🧪 Test</button>"
    ));
    html.push_str("</div>\n");

    for r in refs {
        let owner = html_escape(&r.owner);
        let repo = html_escape(&r.repo);
        let kind = r.kind.as_str();
        let label = html_escape(&r.label());
        let number: String = r.number.map(|n| n.to_string()).unwrap_or_default();
        html.push_str(
            "<div style=\"display:flex;gap:8px;flex-wrap:wrap;align-items:center;background:#161b22;border:1px solid #30363d;border-radius:4px;padding:6px 8px;margin:4px 0\">",
        );
        html.push_str(&format!(
            "<code style=\"color:#58a6ff\">{label}</code> <small style=\"color:#8b949e\">{kind}</small>"
        ));
        html.push_str(&format!(
            "<button class=\"gh-btn\" style=\"background:#1f6feb;color:#fff;border:none;padding:3px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghTile('{id}','{bp}','fetch','{owner}','{repo}','{kind}','{number}')\">🔍 Fetch</button>"
        ));
        html.push_str(&format!(
            "<button class=\"gh-btn\" style=\"background:#21262d;color:#c9d1d9;border:1px solid #30363d;padding:3px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghTile('{id}','{bp}','attach','{owner}','{repo}','{kind}','{number}')\">📎 Attach</button>"
        ));
        html.push_str(&format!(
            "<button class=\"gh-btn\" style=\"background:#238636;color:#fff;border:none;padding:3px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghTile('{id}','{bp}','task','{owner}','{repo}','{kind}','{number}')\">📋 Task</button>"
        ));
        if r.kind == RefKind::Pull {
            html.push_str(&format!(
                "<button class=\"gh-btn\" style=\"background:#a371f7;color:#fff;border:none;padding:3px 10px;border-radius:4px;cursor:pointer\" onclick=\"ghTile('{id}','{bp}','pull','{owner}','{repo}','{kind}','{number}')\">🔀 Pull branch</button>"
            ));
        }
        html.push_str("</div>\n");
    }

    html.push_str(&format!(
        "<pre id=\"gh-out-{id}\" style=\"background:#0d1117;padding:10px;border-radius:4px;margin-top:10px;max-height:320px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap\"></pre>\n"
    ));
    html.push_str(TILE_SCRIPT);
    html.push_str(&prefill_script(&id, &bp, refs));
    html.push_str("\n</div>");
    html
}

// ---------------------------------------------------------------------------
// Plugin — the /plugin/github/{id} view of the same parse
// ---------------------------------------------------------------------------

pub struct GitHubPlugin;

impl GitHubPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for GitHubPlugin {
    fn name(&self) -> &str {
        "github"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "GitHub issues & PRs — fetch, attach, pull, task, worktree via the gh-actions API"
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
                let refs = parse_refs(&content);
                result.insert("is_github".into(), (!refs.is_empty()).to_string());
                result.insert("refs".into(), refs.len().to_string());
                if !refs.is_empty() {
                    let bp = input
                        .extra
                        .get("base_path")
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    result.insert(
                        "tile_html".into(),
                        render_tile_html(&input.id, bp, &refs),
                    );
                }
            }
            // The action exists; it just is not this process's to perform —
            // same answer, same reason as the pipelight tile.
            "fetch" | "attach" | "task" | "pull" | "worktree" | "test" | "state" => {
                let bp = input
                    .extra
                    .get("base_path")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                result.insert("status".into(), "delegated".into());
                result.insert(
                    "api".into(),
                    format!("{}/gh-api", bp.trim_end_matches('/')),
                );
                result.insert(
                    "output".into(),
                    "github actions run in the gh-actions API, not in the web tier: \
                     the tile's buttons call it directly."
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

    #[test]
    fn parses_issue_link_with_scheme() {
        let refs = parse_refs("see https://github.com/erdfa/kant/issues/42 for details");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].owner, "erdfa");
        assert_eq!(refs[0].repo, "kant");
        assert_eq!(refs[0].kind, RefKind::Issue);
        assert_eq!(refs[0].number, Some(42));
        assert_eq!(refs[0].url(), "https://github.com/erdfa/kant/issues/42");
    }

    #[test]
    fn parses_pr_link_without_scheme_and_with_junk_after() {
        let refs = parse_refs("github.com/meta-introspector/kant-zk-pastebin/pull/35/files");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, RefKind::Pull);
        assert_eq!(refs[0].number, Some(35));
    }

    #[test]
    fn parses_repo_level_link() {
        let refs = parse_refs("https://github.com/a/b");
        assert_eq!(refs, vec![GitHubRef {
            owner: "a".into(),
            repo: "b".into(),
            kind: RefKind::Repo,
            number: None,
        }]);
        // .git is a clone suffix, not part of the repo name.
        assert_eq!(parse_refs("https://github.com/a/b.git")[0].repo, "b");
        // www. is the same host.
        assert_eq!(parse_refs("https://www.github.com/a/b")[0].owner, "a");
    }

    #[test]
    fn gist_and_foreign_hosts_are_not_github_refs() {
        assert!(parse_refs("https://gist.github.com/someone/abc123").is_empty());
        assert!(parse_refs("https://notgithub.com/a/b").is_empty());
        assert!(parse_refs("https://github.com.evil.example/a/b").is_empty());
    }

    #[test]
    fn comment_fragments_and_list_pages_do_not_invent_numbers() {
        // A comment anchor belongs to the issue it hangs off.
        let refs = parse_refs("github.com/a/b/issues/7#issuecomment-999");
        assert_eq!(refs[0].number, Some(7));
        // List pages are not a single ref.
        assert_eq!(parse_refs("github.com/a/b/pulls")[0].kind, RefKind::Repo);
        assert!(parse_refs("github.com/a/b/issues")[0].number.is_none());
    }

    #[test]
    fn zero_and_overflowing_numbers_are_rejected() {
        assert!(parse_refs("github.com/a/b/issues/0").is_empty());
        assert!(parse_refs("github.com/a/b/issues/99999999999999999999").is_empty());
    }

    #[test]
    fn unsafe_owners_and_repos_never_reach_the_tile() {
        assert!(parse_refs("github.com/../etc/passwd").is_empty());
        assert!(parse_refs("github.com/a b/c").is_empty());
        assert!(parse_refs("github.com/.hidden/repo").is_empty());
    }

    #[test]
    fn refs_dedupe_and_cap() {
        let two_same = parse_refs("github.com/a/b/issues/1 and github.com/a/b/issues/1");
        assert_eq!(two_same.len(), 1);
        let mut many = String::new();
        for n in 0..40 {
            many.push_str(&format!("github.com/a/b/issues/{}\n", n + 1));
        }
        assert_eq!(parse_refs(&many).len(), MAX_TILE_REFS);
    }

    #[test]
    fn component_and_branch_validation() {
        assert!(is_safe_component("owner-name_1.2"));
        assert!(!is_safe_component(""));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("a..b"));
        assert!(!is_safe_component(".hidden"));
        assert!(!is_safe_component("has space"));

        assert!(is_safe_branch("feat/github-tile"));
        assert!(is_safe_branch("main"));
        assert!(!is_safe_branch("-leading-dash"));
        assert!(!is_safe_branch("a//b"));
        assert!(!is_safe_branch("../escape"));
        assert!(!is_safe_branch("trailing/"));
        assert!(!is_safe_branch("has space"));
    }

    #[test]
    fn tile_retries_a_transient_failure_and_reprobes_the_base() {
        let refs = parse_refs("github.com/a/b/pull/3");
        let html = render_tile_html("20261114_x", "/pastebin", &refs);
        // A bounded backoff ladder, so one click survives a service restart.
        assert!(html.contains("var ghRetryDelays = [400, 900, 1800, 3600]"));
        assert!(html.contains("ghPost(pre, bp, op, payload, attempt + 1, tried)"));
        // The give-up text names every base tried, not just the last.
        assert!(html.contains("tried ' + tried.join(', then ')"));
        // Transient answers retry; the API saying no (400/404) does not.
        assert!(html.contains("status === 429") && html.contains("status >= 500"));
        // A network failure means the base itself may be gone: forget it so the
        // retry probes same-origin and the zone again instead of reusing a dead
        // choice, and let a cached choice expire.
        assert!(html.contains("delete ghBases[bp || '']"));
        assert!(html.contains("ghBaseTtl"));
        // On https a retry must not chase the http zone (mixed content blocks
        // it before it is sent): the same-origin path is kept instead.
        assert!(html.contains("location.protocol === 'https:' ? local"));
        // And an HTML error body is summarised, not dumped into the card.
        assert!(html.contains("'the proxy is up and the API behind it is not'"));
        // Recovery is visible in the output, not silent.
        assert!(html.contains("✅ recovered after "));
    }

    #[test]
    fn tile_has_buttons_that_call_the_action_api() {
        let refs = parse_refs("github.com/a/b/pull/3");
        let html = render_tile_html("20261114_x", "/pastebin", &refs);
        assert!(html.contains("github-tile"));
        assert!(html.contains("a/b#3"));
        assert!(html.contains("🔍 Fetch"));
        assert!(html.contains("🔀 Pull branch"));
        assert!(html.contains("ghTile"));
        assert!(html.contains("ghCtl"));
        assert!(html.contains("'/gh-api'"));
        // The whole point: no endpoint that would run a process on the server.
        assert!(!html.contains("/plugin/github/"));
    }

    #[test]
    fn tile_prefills_the_form_from_refs_and_state() {
        let refs = parse_refs("github.com/meta-introspector/kant-zk-pastebin/pull/35");
        let html = render_tile_html("20261115_x", "/pastebin", &refs);
        // the refs reach the page so the form can derive offline…
        assert!(html.contains("window.ghRefsById"));
        assert!(html.contains("\"owner\":\"meta-introspector\""));
        assert!(html.contains("\"number\":35"));
        // …ghSlug/ghState fill and upgrade the inputs, and a blank form
        // still posts a complete payload (no more "needs name and branch").
        assert!(html.contains("window.ghSlug"));
        assert!(html.contains("window.ghState"));
        assert!(html.contains("ghAuto"));
        assert!(html.contains("payload.owner"));
        assert!(html.contains("gh-pr-"));
    }

    #[test]
    fn tile_offers_pull_only_for_pulls() {
        let issue = render_tile_html("p", "", &parse_refs("github.com/a/b/issues/3"));
        assert!(!issue.contains("Pull branch"));
        let repo = render_tile_html("p", "", &parse_refs("github.com/a/b"));
        assert!(!repo.contains("Pull branch"));
        assert!(repo.contains("🔍 Fetch"));
    }

    #[test]
    fn tile_escapes_everything_a_paste_supplied() {
        let html = render_tile_html("a\"b<c", "/pastebin", &[]);
        assert!(html.contains("a&quot;b&lt;c"));
        assert!(!html.contains("a\"b<c"));
    }

    #[test]
    fn plugin_detects_and_delegates() {
        let mk = |content: &str, action: &str| {
            let input = PluginInput {
                id: "p1".into(),
                content: content.as_bytes().to_vec(),
                mime: "text/plain".into(),
                url: "http://x/paste/p1".into(),
                extra: [("action".to_string(), action.to_string())].into_iter().collect(),
            };
            GitHubPlugin::new().execute(&input).unwrap()
        };
        let det = mk("github.com/a/b/issues/9", "detect");
        assert_eq!(det.get("is_github").map(|s| s.as_str()), Some("true"));
        assert!(det.get("tile_html").unwrap().contains("github-tile"));

        let none = mk("no links here", "detect");
        assert_eq!(none.get("is_github").map(|s| s.as_str()), Some("false"));

        let del = mk("github.com/a/b/pull/1", "pull");
        assert_eq!(del.get("status").map(|s| s.as_str()), Some("delegated"));
        assert!(del.get("api").unwrap().ends_with("/gh-api"));
    }
}
