// Restore-approval plugin — a paste that lists items to be restored and records
// the approved subset as another paste.
//
// Same reasoning as the approval tile: the web tier is a data server, so the
// paste carries the list, the tile renders it, and the only thing a button does
// is POST a decision back as a paste. Nothing here spawns, fetches, or writes.
//
// Why the list lives in the paste: a restore decision has to be readable both by
// the person ticking boxes and by whoever applies it afterwards. The paste is
// both artifacts at once, and the decision names the same rows.
//
// Format, scanned the same way `[[approval]]` is:
//
//   [[restore-approval]]
//   id = "forgejo-restore-2026-11-20"
//   question = "restore these repos?"
//   target = "/mnt/data1/forgejo/repos/mdupont"
//
//   name<TAB>gitdir<TAB>tags
//   ...
//
// Rows are tab-separated so a repository name and a path can contain anything
// else, spaces and commas included. Blank lines and `#` lines are ignored, and a
// line without a tab is header text, not a row.

use std::collections::{BTreeMap, HashMap};

use crate::plugin::{Plugin, PluginInput, PluginResult};

/// One row of the list: what to link, where from, and how to filter it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub gitdir: String,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub question: String,
    pub target: String,
    pub rows: Vec<Row>,
}

pub fn is_restore(content: &str) -> bool {
    content.contains("[[restore-approval]]")
}

/// `key = "value"` or `key: value`, first occurrence winning — the same scan the
/// approval tile uses, for the same reason: the header is prose to the human and
/// fields to the code.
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

/// Only `[A-Za-z0-9._-]` survives in an id, so nothing from a paste can escape
/// the class name or the JSON body it is placed in.
fn safe_id(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect()
}

pub fn parse(content: &str) -> Option<Request> {
    if !is_restore(content) {
        return None;
    }
    let mut rows = Vec::new();
    for line in content.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(name), Some(gitdir)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = name.trim();
        let gitdir = gitdir.trim();
        // A row is a name and a path; anything else on the line was prose.
        if name.is_empty() || !gitdir.contains('/') || name.contains(' ') && gitdir.is_empty() {
            continue;
        }
        if !name.ends_with(".git") && !gitdir.ends_with(".git") && !gitdir.contains("/.git") {
            continue;
        }
        let tags = parts
            .next()
            .map(|t| {
                t.split(|c| c == ' ' || c == ',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        rows.push(Row {
            name: name.to_string(),
            gitdir: gitdir.to_string(),
            tags,
        });
    }
    if rows.is_empty() {
        return None;
    }
    Some(Request {
        id: safe_id(&field(content, "id").unwrap_or_default()),
        question: field(content, "question")
            .unwrap_or_else(|| format!("restore {} items?", rows.len())),
        target: field(content, "target").unwrap_or_default(),
        rows,
    })
}

fn html_escape(s: &str) -> String {
    crate::view::html_escape(s)
}

/// The tile script. It is one function over every `.ra-tile` on the page rather
/// than a per-paste copy: the page renders the tile once, and a second paste on
/// the same view would otherwise redefine the handlers.
const TILE_SCRIPT: &str = r#"<script>
(function () {
  if (window.__raWired) { return; }
  window.__raWired = 1;
  var NL = String.fromCharCode(10), TAB = String.fromCharCode(9);

  function wire(root) {
    var rows = Array.prototype.slice.call(root.querySelectorAll('tbody tr'));
    var chips = Array.prototype.slice.call(root.querySelectorAll('.ra-chip'));
    var q = root.querySelector('.ra-q');
    var stat = root.querySelector('.ra-stat');
    var hdr = root.querySelector('.ra-hdr');
    var go = root.querySelector('.ra-go');
    var out = root.querySelector('.ra-out');
    var base = root.getAttribute('data-bp') || '';
    var active = {};

    function shown(tr) {
      for (var k in active) {
        if (active[k] && (' ' + tr.getAttribute('data-tags') + ' ').indexOf(' ' + k + ' ') < 0) {
          return false;
        }
      }
      var s = (q.value || '').toLowerCase();
      if (s && tr.getAttribute('data-s').indexOf(s) < 0) { return false; }
      return true;
    }
    function selected() {
      return rows.filter(function (tr) {
        var box = tr.querySelector('input');
        return box && box.checked;
      });
    }
    function refresh() {
      var vis = 0, sel = selected().length;
      rows.forEach(function (tr) {
        var ok = shown(tr);
        tr.style.display = ok ? '' : 'none';
        if (ok) { vis++; }
      });
      stat.textContent = sel + ' selected · ' + vis + ' of ' + rows.length + ' shown';
      go.disabled = sel === 0;
      var visible = rows.filter(shown);
      hdr.checked = visible.length > 0 && visible.every(function (tr) {
        return tr.querySelector('input').checked;
      });
      hdr.indeterminate = !hdr.checked && visible.some(function (tr) {
        return tr.querySelector('input').checked;
      });
    }

    rows.forEach(function (tr) {
      tr.querySelector('input').addEventListener('change', function (e) {
        tr.style.background = e.target.checked ? '#0b1a0b' : '';
        refresh();
      });
    });
    chips.forEach(function (c) {
      c.addEventListener('click', function () {
        var t = c.getAttribute('data-tag');
        active[t] = !active[t];
        c.setAttribute('aria-pressed', active[t] ? 'true' : 'false');
        refresh();
      });
    });
    q.addEventListener('input', refresh);
    hdr.addEventListener('change', function (e) {
      rows.forEach(function (tr) {
        if (!shown(tr)) { return; }
        var box = tr.querySelector('input');
        box.checked = e.target.checked;
        tr.style.background = e.target.checked ? '#0b1a0b' : '';
      });
      refresh();
    });
    root.querySelector('.ra-all').addEventListener('click', function () {
      rows.forEach(function (tr) {
        if (!shown(tr)) { return; }
        tr.querySelector('input').checked = true;
        tr.style.background = '#0b1a0b';
      });
      refresh();
    });
    root.querySelector('.ra-none').addEventListener('click', function () {
      rows.forEach(function (tr) {
        tr.querySelector('input').checked = false;
        tr.style.background = '';
      });
      refresh();
    });

    go.addEventListener('click', function () {
      var pick = selected();
      if (!pick.length) { return; }
      var lines = pick.map(function (tr) {
        return tr.getAttribute('data-name') + TAB + tr.getAttribute('data-gitdir');
      });
      var head = [
        '[[restore-approval]]',
        'id = "' + (root.getAttribute('data-id') || 'restore') + '-decision"',
        'question = "approved ' + pick.length + ' of ' + rows.length + ' items"',
        'approved = "' + new Date().toISOString() + '"',
        ''
      ].join(NL);
      var content = head + NL + lines.join(NL) + NL;
      out.style.display = 'block';
      out.textContent = 'recording ' + pick.length + ' approvals…';
      go.disabled = true;
      fetch(base + '/paste', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          title: 'restore approval ' + new Date().toISOString().slice(0, 16).replace('T', ' '),
          content: content
        })
      }).then(function (r) {
        return r.text().then(function (t) {
          if (!r.ok) { throw new Error('HTTP ' + r.status + ' ' + t.slice(0, 160)); }
          return t;
        });
      }).then(function (t) {
        var id = '';
        try { id = JSON.parse(t).id || ''; } catch (e) { }
        out.innerHTML = 'recorded ✓ <a style="color:#4af" href="' + base + '/paste/' + id + '">' + id + '</a>';
      }).catch(function (e) {
        out.textContent = 'could not record: ' + e.message;
      }).then(function () { go.disabled = false; });
    });
    refresh();
  }
  Array.prototype.forEach.call(document.querySelectorAll('.ra-tile'), wire);
})();
</script>"#;

pub fn render_tile_html(paste_id: &str, base_path: &str, req: &Request) -> String {
    let bp = html_escape(base_path.trim_end_matches('/'));
    let paste = html_escape(paste_id);
    let id = html_escape(&req.id);
    let question = html_escape(&req.question);
    let target = html_escape(&req.target);

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in &req.rows {
        for tag in &row.tags {
            *counts.entry(tag.as_str()).or_insert(0) += 1;
        }
    }
    let shown_shared = counts.get("shared").copied().unwrap_or(0);
    let mut tags: Vec<(&str, usize)> = counts.into_iter().collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let chips: String = tags
        .iter()
        .map(|(tag, n)| {
            format!(
                r#"<button class="ra-chip" data-tag="{tag}" aria-pressed="false" style="background:#111;color:#9f9;border:1px solid #0f0;border-radius:12px;padding:2px 8px;margin:0 4px 4px 0;font:inherit;font-size:11px;cursor:pointer">{tag} <span style="color:#666">{n}</span></button>"#,
                tag = html_escape(tag),
                n = n
            )
        })
        .collect();

    let mut body = String::with_capacity(req.rows.len() * 180);
    for row in &req.rows {
        let tags_attr = row.tags.join(" ");
        body.push_str(&format!(
            r#"<tr data-name="{name}" data-gitdir="{gitdir}" data-tags="{tags}" data-s="{search}">
<td style="padding:2px 6px"><input type="checkbox" aria-label="select {name}"></td>
<td style="padding:2px 6px;white-space:nowrap;color:#cfc">{name}</td>
<td style="padding:2px 6px;color:#5a5;word-break:break-all;font-size:11px">{gitdir}</td>
<td style="padding:2px 6px;color:#555;font-size:11px">{tags}</td></tr>"#,
            name = html_escape(&row.name),
            gitdir = html_escape(&row.gitdir),
            tags = html_escape(&tags_attr),
            search = html_escape(&format!("{} {}", row.name, row.gitdir).to_lowercase()),
        ));
    }

    let shared_note = if shown_shared == 0 {
        String::new()
    } else {
        format!(
            r#" · <span style="color:#ffcc00">{shown_shared} point at a git dir shared with another repo</span>"#
        )
    };
    let target_line = if target.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div style="color:#888;font-size:11px;margin-bottom:6px">links go into <code>{target}</code></div>"#
        )
    };

    format!(
        r##"<div class="ra-tile" data-bp="{bp}" data-paste="{paste}" data-id="{id}" style="background:#0f0f1a;border:1px solid #0f0;border-radius:8px;padding:14px;margin:15px 0;font-family:ui-monospace,monospace;color:#0f0">
<h3 style="color:#4cc9f0;margin:0 0 6px 0">📋 Restore approval</h3>
<div style="color:#ddd;font-size:13px;margin-bottom:4px">{question}</div>
<div style="color:#888;font-size:11px;margin-bottom:10px">approval <code>{id}</code> · {n} items{shared_note}</div>
{target_line}
<div style="margin-bottom:8px">{chips}</div>
<div style="display:flex;gap:8px;align-items:center;margin-bottom:8px;flex-wrap:wrap">
<label style="font-size:12px"><input type="checkbox" class="ra-hdr"> select all shown</label>
<input class="ra-q" type="search" placeholder="filter name or path…" autocomplete="off" style="background:#0d0d1a;color:#0f0;border:1px solid #0f0;padding:4px 6px;font:inherit;font-size:12px;min-width:220px">
<button class="ra-all" style="background:#111;color:#0f0;border:1px solid #0f0;border-radius:4px;padding:4px 10px;font:inherit;font-size:12px;cursor:pointer">select all shown</button>
<button class="ra-none" style="background:#111;color:#0f0;border:1px solid #0f0;border-radius:4px;padding:4px 10px;font:inherit;font-size:12px;cursor:pointer">clear</button>
</div>
<div style="max-height:420px;overflow:auto;border:1px solid #1a1a1a">
<table style="width:100%;border-collapse:collapse;font-size:12px">
<thead><tr><th style="width:26px"></th><th style="text-align:left;color:#4cc9f0;padding:4px 6px">item</th><th style="text-align:left;color:#4cc9f0;padding:4px 6px">restores from</th><th style="text-align:left;color:#4cc9f0;padding:4px 6px">tags</th></tr></thead>
<tbody>{body}</tbody></table></div>
<div style="display:flex;gap:10px;align-items:center;margin-top:10px;flex-wrap:wrap">
<button class="ra-go" style="background:#0a0;color:#000;border:1px solid #0f0;border-radius:4px;padding:6px 14px;font:inherit;font-size:13px;cursor:pointer">✅ Approve &amp; record selection</button>
<span class="ra-stat" style="color:#4cc9f0;font-size:12px"></span>
</div>
<pre class="ra-out" style="background:#0d0d1a;padding:8px;border-radius:4px;margin-top:8px;max-height:160px;overflow:auto;font-size:11px;display:none;white-space:pre-wrap"></pre>
{script}
</div>"##,
        bp = bp,
        paste = paste,
        id = id,
        question = question,
        n = req.rows.len(),
        shared_note = shared_note,
        target_line = target_line,
        chips = chips,
        body = body,
        script = TILE_SCRIPT,
    )
}

/// The plugin registration other tiles carry, so the registry can list this one
/// alongside the rest. Detection stays content-based, like `[[approval]]`: the
/// paste page calls `parse` directly and never goes through a verb.
pub struct RestorePlugin;

impl RestorePlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for RestorePlugin {
    fn name(&self) -> &str {
        "restore"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Restore approval — a paste that lists items to restore and records the approved subset"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let mut result = HashMap::new();
        let hit = is_restore(&content);
        result.insert("is_restore".into(), hit.to_string());
        if hit {
            if let Some(req) = parse(&content) {
                result.insert(
                    "tile_html".into(),
                    render_tile_html(
                        &input.id,
                        input.extra.get("base_path").map(|s| s.as_str()).unwrap_or(""),
                        &req,
                    ),
                );
            }
        }
        Ok(result)
    }
}
