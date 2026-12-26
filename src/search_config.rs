//! What a search reads: the document directories, the git roots and the chat
//! logs, plus the budgets that keep one query inside a bounded amount of work.
//!
//! The defaults come from the environment — `$SEARCH_DIRS`, `$GIT_MOUNTS` and
//! `$KANT_CHAT_LOGS` — and `$UUCP_SPOOL/search-config.json`, written from the
//! `/search-config` page, wins over them. A source is therefore added from the
//! GUI and takes effect on the next query: every read goes through [`load`],
//! and nothing here is cached across a save.

use actix_web::{web, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One search's worth of sources and the limits that bound it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchConfig {
    /// Document directories: matched by file name and by content.
    #[serde(default)]
    pub docs: Vec<String>,
    /// Git repository roots: every file under them is indexed by name, and
    /// content is read within [`Budgets::git_content_bytes`].
    #[serde(default)]
    pub git: Vec<String>,
    /// Chat and session logs: tmux captures, agent `log.jsonl`, shell output.
    #[serde(default)]
    pub chats: Vec<String>,
    #[serde(default)]
    pub budgets: Budgets,
}

/// The bounds of one query. Every one of them is editable on the page, so a
/// host that wants a deeper scan says so in the GUI rather than in a unit file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Budgets {
    /// Files the git walk indexes before it stops (names are then complete).
    pub git_max_files: usize,
    /// Files one git query may read for a content match.
    pub git_content_files: usize,
    /// Bytes one git query may read for a content match.
    pub git_content_bytes: usize,
    /// Files the chat walk may list.
    pub chat_max_files: usize,
    /// Chat files one query may read, newest first.
    pub chat_max_read: usize,
    /// Bytes one chat query may read in total.
    pub chat_max_bytes: usize,
    /// Files the document walk may look at.
    pub doc_max_files: usize,
    /// Bytes one document query may read.
    pub doc_max_bytes: usize,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            git_max_files: 200_000,
            git_content_files: 5_000,
            git_content_bytes: 64 * 1024 * 1024,
            chat_max_files: 80_000,
            chat_max_read: 400,
            chat_max_bytes: 32 * 1024 * 1024,
            doc_max_files: 20_000,
            doc_max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Where the GUI's answer is kept: beside the index it feeds.
pub fn path() -> PathBuf {
    if let Ok(explicit) = std::env::var("SEARCH_CONFIG") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(spool()).join("search-config.json")
}

fn spool() -> String {
    std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string())
}

fn home() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let path = PathBuf::from(&home);
        // A login shell's `HOME` is the account whose files are being
        // searched. The service is another account — `kant`, with
        // `HOME=/var/empty` — so only a home under `/home/` counts, and the
        // host's own account is the answer everywhere else.
        if home.starts_with("/home/") && path.is_dir() {
            return path;
        }
    }
    PathBuf::from("/home/mdupont")
}

/// Split a colon-separated environment list, dropping empty parts.
fn split(value: &str) -> Vec<String> {
    value
        .split(':')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// The chat logs of this host, when nobody has said otherwise.
///
/// Three shapes live here and all three are searched the same way: tmux pane
/// captures (`$KANT_CAPTURE_DIR`), an agent's own session logs (`log.jsonl`
/// under a manicode project, in the real home or under the theseus root), and
/// opencode's shell output. A root that does not exist is left out rather than
/// reported: the page shows what a query would actually walk.
fn default_chat_roots() -> Vec<String> {
    if let Ok(explicit) = std::env::var("KANT_CHAT_LOGS") {
        return split(&explicit);
    }
    let mut roots: Vec<String> = Vec::new();
    let mut push = |candidate: PathBuf| {
        if candidate.is_dir() {
            let text = candidate.display().to_string();
            if !roots.contains(&text) {
                roots.push(text);
            }
        }
    };

    let capture = std::env::var("KANT_CAPTURE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join("projects/tmux/logs"));
    push(capture);

    push(home().join(".local/share/opencode/shell"));
    push(home().join(".config/manicode/projects"));
    // The theseus root keeps a second copy of the same home; it holds the
    // sessions of the runs that happened inside it.
    let theseus = PathBuf::from("/mnt/data3/kant/theseus/root");
    if theseus.is_dir() {
        push(theseus.join(home().strip_prefix("/").unwrap_or(Path::new("")))
            .join(".config/manicode/projects"));
    }
    roots
}

/// What the environment would answer, for the page to show beside the file.
pub fn from_env() -> SearchConfig {
    let docs = match std::env::var("SEARCH_DIRS") {
        Ok(value) if !value.trim().is_empty() => split(&value),
        _ => vec![home().join("DOCS/search").display().to_string()],
    };
    let git = match std::env::var("GIT_MOUNTS") {
        Ok(value) if !value.trim().is_empty() => split(&value),
        _ => vec![home().join("dasl").display().to_string()],
    };
    SearchConfig {
        docs,
        git,
        chats: default_chat_roots(),
        budgets: Budgets::default(),
    }
}

/// The config in force: the file if there is one, the environment otherwise.
pub fn load() -> SearchConfig {
    let file = path();
    match std::fs::read_to_string(&file) {
        Ok(text) => match serde_json::from_str::<SearchConfig>(&text) {
            // A half-written or hand-edited file must not take search down:
            // the environment answers instead, and the page shows the file's
            // error so it can be fixed.
            Ok(config) => config,
            Err(error) => {
                log::warn!("{}: {error}; using the environment", file.display());
                from_env()
            }
        },
        Err(_) => from_env(),
    }
}

/// What is wrong with a config, before it is written anywhere.
///
/// Roots must be absolute and must not be `/` — a search rooted at `/` walks
/// the machine — and budgets are clamped to the range the page offers.
pub fn validate(config: &mut SearchConfig) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    for (name, roots) in [
        ("docs", &mut config.docs),
        ("git", &mut config.git),
        ("chats", &mut config.chats),
    ] {
        let mut seen: Vec<String> = Vec::new();
        let mut kept: Vec<String> = Vec::new();
        for root in roots.iter() {
            let root = root.trim();
            if root.is_empty() {
                continue;
            }
            let path = Path::new(root);
            if !path.is_absolute() {
                return Err(format!("{name}: '{root}' is not an absolute path"));
            }
            if root == "/" {
                return Err(format!("{name}: refusing to search the whole machine"));
            }
            if seen.iter().any(|old| old == root) {
                continue;
            }
            seen.push(root.to_string());
            if !path.is_dir() {
                notes.push(format!("{name}: {root} does not exist (saved anyway)"));
            }
            kept.push(root.to_string());
        }
        *roots = kept;
    }

    let clamp = |value: usize, low: usize, high: usize| value.clamp(low, high);
    let budgets = &mut config.budgets;
    budgets.git_max_files = clamp(budgets.git_max_files, 1_000, 2_000_000);
    budgets.git_content_files = clamp(budgets.git_content_files, 100, 500_000);
    budgets.git_content_bytes = clamp(budgets.git_content_bytes, 1024 * 1024, 4 * 1024 * 1024 * 1024);
    budgets.chat_max_files = clamp(budgets.chat_max_files, 1_000, 1_000_000);
    budgets.chat_max_read = clamp(budgets.chat_max_read, 10, 20_000);
    budgets.chat_max_bytes = clamp(budgets.chat_max_bytes, 1024 * 1024, 2 * 1024 * 1024 * 1024);
    budgets.doc_max_files = clamp(budgets.doc_max_files, 100, 500_000);
    budgets.doc_max_bytes = clamp(budgets.doc_max_bytes, 1024 * 1024, 4 * 1024 * 1024 * 1024);

    Ok(notes)
}

/// Write the config beside the index it feeds, so the next query reads it.
pub fn save(config: &SearchConfig) -> Result<(), String> {
    let file = path();
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    let parent = file
        .parent()
        .ok_or_else(|| format!("{} has no directory", file.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{text}\n")).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(())
}

/// Roots that a result's `url` may point into.
///
/// `/api/search-doc` reads the file a doc or chat hit names, so the set of
/// files it will read is exactly the set the config has asked a search to
/// read — nothing else on the host becomes readable through a search result.
pub fn readable_roots() -> Vec<PathBuf> {
    let config = load();
    config
        .docs
        .iter()
        .chain(config.chats.iter())
        .map(PathBuf::from)
        .collect()
}

/// Is `path` inside one of `roots`? Symlinks are resolved first, so a link out
/// of a root does not widen it.
pub fn under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
    roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|root| real.starts_with(&root))
            .unwrap_or(false)
    })
}

/// GET /api/search-config — the config, and what the environment would say.
pub async fn api_get() -> HttpResponse {
    let config = load();
    let defaults = from_env();
    let file = path();
    HttpResponse::Ok().json(serde_json::json!({
        "config": config,
        "defaults": defaults,
        "path": file.display().to_string(),
        "saved": file.is_file(),
        "missing": missing_roots(&config),
    }))
}

fn missing_roots(config: &SearchConfig) -> Vec<String> {
    let mut missing = Vec::new();
    for (name, roots) in [
        ("docs", &config.docs),
        ("git", &config.git),
        ("chats", &config.chats),
    ] {
        for root in roots {
            if !Path::new(root).is_dir() {
                missing.push(format!("{name}: {root}"));
            }
        }
    }
    missing
}

/// POST /api/search-config — save what the page says, and re-index from it.
///
/// The guard in front of this route already requires a session; the check is
/// repeated here so the answer names the account that changed the config, and
/// so a handler reached another way cannot skip it.
pub async fn api_post(
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<SearchConfig>,
) -> HttpResponse {
    let who = match crate::handlers::current_agent(&req, sessions.get_ref()) {
        Some(name) => name,
        None => return crate::handlers::login_required(),
    };

    let mut config = body.into_inner();
    let notes = match validate(&mut config) {
        Ok(notes) => notes,
        Err(error) => {
            return HttpResponse::BadRequest().json(serde_json::json!({ "error": error }));
        }
    };
    if let Err(error) = save(&config) {
        return HttpResponse::InternalServerError().json(serde_json::json!({ "error": error }));
    }

    // The mounts a result's link points at, and the index those links are
    // built from, both come from this file: refresh them here rather than
    // waiting for a restart that the GUI was meant to make unnecessary.
    let git_roots = config.git.clone();
    let git_files = config.budgets.git_max_files;
    crate::git_mount::get_cache().set_mounts(&git_roots);
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let (files, dirs) = crate::git_mount::warm_index(git_files);
        log::info!(
            "SEARCH CONFIG: git re-indexed {files} file(s) in {dirs} dir(s) in {:?}",
            started.elapsed()
        );
    });

    log::info!("SEARCH CONFIG: saved by {who}");
    HttpResponse::Ok().json(serde_json::json!({
        "config": config,
        "path": path().display().to_string(),
        "saved_by": who,
        "notes": notes,
        "missing": missing_roots(&config),
    }))
}

/// GET /search-config — the page that writes it.
pub async fn page() -> HttpResponse {
    let base = std::env::var("BASE_PATH").unwrap_or_default();
    let config = load();
    let defaults = from_env();
    let file = path().display().to_string();

    let rows = |name: &str, roots: &[String]| -> String {
        roots
            .iter()
            .map(|root| {
                let missing = if Path::new(root).is_dir() { "" } else { " ⚠ missing" };
                format!(
                    "<li><code>{}{missing}</code> <button data-kind=\"{name}\" data-root=\"{}\">remove</button></li>",
                    esc(root),
                    esc(root),
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let budgets = config.budgets.clone();
    let html = format!(
        r##"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Search sources — Kant Pastebin</title>
<style>
body{{font-family:monospace;max-width:960px;margin:20px auto;padding:0 15px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}}
h1,h2{{color:#0f0;border-bottom:1px solid #0f0;padding-bottom:6px}}
.nav{{background:#111;padding:10px;margin-bottom:15px;border:1px solid #0f0}}
code{{color:#8f8}}
li{{margin:4px 0}}
input[type=text],input[type=number]{{background:#111;color:#0f0;border:1px solid #0f0;padding:4px;font-family:monospace}}
button{{background:#0f0;color:#000;border:none;padding:5px 9px;cursor:pointer;font-family:monospace}}
.note{{color:#888;font-size:12px}}
.warn{{color:#ff0}}
.ok{{color:#0f0}}
table{{border-collapse:collapse;margin-top:8px}}
td,th{{border:1px solid #0f0;padding:6px 10px;text-align:left}}
</style></head>
<body>
<div class="nav"><a href="{base}/">🏠 Home</a> <a href="{base}/browse">📚 Browse</a> <a href="{base}/search">🔍 Search</a> <a href="{base}/search-config">⚙️ Sources</a></div>
<h1>⚙️ Search sources</h1>
<p class="note">What <a href="{base}/search">a query</a> reads, saved to <code>{file}</code>.
The environment (<code>$SEARCH_DIRS</code>, <code>$GIT_MOUNTS</code>, <code>$KANT_CHAT_LOGS</code>) is the
default; this file wins over it. Saving re-indexes git in the background — no restart.</p>

<h2>Documents</h2>
<ul id="list-docs">{docs_rows}</ul>
<form data-kind="docs"><input type="text" name="root" size="60" placeholder="/absolute/path/to/docs"> <button>add</button></form>
<p class="note">Default: <code>{docs_default}</code></p>

<h2>Git repositories</h2>
<ul id="list-git">{git_rows}</ul>
<form data-kind="git"><input type="text" name="root" size="60" placeholder="/absolute/path/to/repo"> <button>add</button></form>
<p class="note">Default: <code>{git_default}</code>. Every file under these roots is indexed by
name; content is read within the budget below.</p>

<h2>Chat logs</h2>
<ul id="list-chats">{chats_rows}</ul>
<form data-kind="chats"><input type="text" name="root" size="60" placeholder="/absolute/path/to/logs"> <button>add</button></form>
<p class="note">Default: <code>{chats_default}</code></p>

<h2>Budgets</h2>
<table>
<tr><th>bound</th><th>value</th><th>meaning</th></tr>
<tr><td>git max files</td><td><input type="number" data-budget="git_max_files" value="{git_max_files}"></td><td>files the git walk indexes</td></tr>
<tr><td>git content files</td><td><input type="number" data-budget="git_content_files" value="{git_content_files}"></td><td>files one query reads for a content match</td></tr>
<tr><td>git content bytes</td><td><input type="number" data-budget="git_content_bytes" value="{git_content_bytes}"></td><td>bytes one query reads for a content match</td></tr>
<tr><td>chat max files</td><td><input type="number" data-budget="chat_max_files" value="{chat_max_files}"></td><td>files the chat walk lists</td></tr>
<tr><td>chat max read</td><td><input type="number" data-budget="chat_max_read" value="{chat_max_read}"></td><td>chat files one query reads, newest first</td></tr>
<tr><td>chat max bytes</td><td><input type="number" data-budget="chat_max_bytes" value="{chat_max_bytes}"></td><td>bytes one chat query reads</td></tr>
<tr><td>doc max files</td><td><input type="number" data-budget="doc_max_files" value="{doc_max_files}"></td><td>files the document walk looks at</td></tr>
<tr><td>doc max bytes</td><td><input type="number" data-budget="doc_max_bytes" value="{doc_max_bytes}"></td><td>bytes one document query reads</td></tr>
</table>

<p style="margin-top:18px"><button id="save">Save sources</button>
<button id="reindex">Re-index git now</button>
<span id="status" class="note"></span></p>
<p class="note">Saving needs a login (<a href="{base}/login">/login</a>); an agent sends
<code>Authorization: Bearer &lt;token&gt;</code> instead of the cookie.</p>

<script>
const base = '{base}';
const state = {state_json};
const esc = s => String(s||'').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');
function render() {{
  for (const kind of ['docs','git','chats']) {{
    const ul = document.getElementById('list-' + kind);
    ul.innerHTML = state[kind].length
      ? state[kind].map(r => '<li><code>' + esc(r) + '</code> <button data-kind="' + kind + '" data-root="' + esc(r) + '">remove</button></li>').join('')
      : '<li class="warn">none — this source is not searched</li>';
  }}
  document.querySelectorAll('[data-budget]').forEach(input => {{
    input.value = state.budgets[input.dataset.budget];
  }});
}}
document.addEventListener('click', event => {{
  const button = event.target;
  if (button.tagName !== 'BUTTON') return;
  if (button.dataset.kind && button.dataset.root) {{
    state[button.dataset.kind] = state[button.dataset.kind].filter(r => r !== button.dataset.root);
    render();
  }}
}});
document.querySelectorAll('form[data-kind]').forEach(form => {{
  form.onsubmit = event => {{
    event.preventDefault();
    const root = form.root.value.trim();
    if (!root) return;
    if (!root.startsWith('/')) {{ status('a root must be an absolute path'); return; }}
    const kind = form.dataset.kind;
    if (!state[kind].includes(root)) state[kind].push(root);
    form.root.value = '';
    render();
  }};
}});
document.querySelectorAll('[data-budget]').forEach(input => {{
  input.onchange = () => {{ state.budgets[input.dataset.budget] = Number(input.value) || 0; }};
}});
function status(text, ok) {{
  const el = document.getElementById('status');
  el.textContent = text;
  el.className = ok ? 'ok' : 'warn';
}}
document.getElementById('save').onclick = async () => {{
  status('saving…');
  const res = await fetch(base + '/api/search-config', {{
    method: 'POST',
    headers: {{'Content-Type': 'application/json'}},
    body: JSON.stringify(state),
  }});
  const data = await res.json().catch(() => ({{}}));
  if (!res.ok) {{ status(data.error || ('save failed: ' + res.status)); return; }}
  const notes = (data.notes || []).concat(data.missing || []);
  status(notes.length ? ('saved by ' + data.saved_by + ' — ' + notes.join('; ')) : ('saved by ' + data.saved_by + ' — git re-indexing in the background'), !!data.saved_by);
}};
document.getElementById('reindex').onclick = async () => {{
  status('re-indexing…');
  const res = await fetch(base + '/api/git-reindex', {{method: 'POST'}});
  const data = await res.json().catch(() => ({{}}));
  status(res.ok ? ('indexed ' + ((data.stats && data.stats.cached_files) || 0) + ' file(s)') : ('re-index failed: ' + res.status), res.ok);
}};
render();
</script>
</body></html>"##,
        base = base,
        file = esc(&file),
        docs_rows = rows("docs", &config.docs),
        git_rows = rows("git", &config.git),
        chats_rows = rows("chats", &config.chats),
        docs_default = esc(&defaults.docs.join(": ")),
        git_default = esc(&defaults.git.join(": ")),
        chats_default = esc(&defaults.chats.join(": ")),
        git_max_files = budgets.git_max_files,
        git_content_files = budgets.git_content_files,
        git_content_bytes = budgets.git_content_bytes,
        chat_max_files = budgets.chat_max_files,
        chat_max_read = budgets.chat_max_read,
        chat_max_bytes = budgets.chat_max_bytes,
        doc_max_files = budgets.doc_max_files,
        doc_max_bytes = budgets.doc_max_bytes,
        state_json = serde_json::to_string(&config)
            .unwrap_or_else(|_| "{}".to_string())
            .replace("</", "<\\/"),
    );

    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html)
}

fn esc(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_absolute_and_bounded() {
        let config = from_env();
        assert!(!config.docs.is_empty());
        assert!(config.budgets.git_content_bytes >= 1024 * 1024);
        for root in config.docs.iter().chain(&config.git) {
            assert!(Path::new(root).is_absolute(), "{root} is not absolute");
        }
    }

    #[test]
    fn a_root_that_is_the_machine_is_refused() {
        let mut config = from_env();
        config.docs = vec!["/".to_string()];
        assert!(validate(&mut config).is_err());
    }

    #[test]
    fn budgets_are_clamped_to_what_the_page_offers() {
        let mut config = from_env();
        config.budgets.git_max_files = 1;
        config.budgets.chat_max_bytes = usize::MAX;
        validate(&mut config).unwrap();
        assert_eq!(config.budgets.git_max_files, 1_000);
        assert_eq!(config.budgets.chat_max_bytes, 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn an_empty_root_is_dropped_and_a_repeat_is_kept_once() {
        let mut config = from_env();
        config.chats = vec!["  ".into(), "/tmp".into(), "/tmp".into()];
        validate(&mut config).unwrap();
        assert_eq!(config.chats, vec!["/tmp".to_string()]);
    }
}
