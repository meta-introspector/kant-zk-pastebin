// View - HTML rendering for kant-pastebin
use crate::model::{PasteIndex, ThreadPost};

/// Render paste view page
pub fn render_paste(paste: &PasteIndex, content: &str, base_path: &str) -> String {
    let reply_info = if let Some(ref reply_id) = paste.reply_to {
        format!(
            r#"
<div style="background:#111;border-left:3px solid #00f;padding:10px;margin:10px 0;color:#00f">
    ↩️ In reply to: <a href="{bp}/paste/{rid}" style="color:#0ff">{rid}</a>
</div>"#,
            rid = html_escape(reply_id),
            bp = html_escape(base_path)
        )
    } else {
        String::new()
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <title>{title} - kant-pastebin</title>
    <style>
        * {{ margin: 0; padding: 0; box-sizing: border-box; }}
        body {{ background: #000; color: #0f0; font-family: monospace; padding: 20px; }}
        pre {{ background: #111; padding: 20px; border: 1px solid #0f0; overflow-x: auto; }}
        a {{ color: #0ff; text-decoration: none; margin-right: 10px; }}
        .reply-btn {{ background: #0f0; color: #000; border: none; padding: 5px 10px; cursor: pointer; margin: 5px; display: inline-block; }}
        .reply-btn:hover {{ background: #0ff; }}
    </style>
</head>
<body>
    <div><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">← Browse</a> <a href="{bp}/raw/{pid}">📄 Raw</a></div>
    <h1>{title}</h1>
    <p>ID: {pid} | {ts}</p>
    {reply}
    <a class="reply-btn" href="{bp}/?reply_to={pid}">💬 Reply</a>
    <a class="reply-btn" href="{bp}/paste/{pid}/split">✂️ Split</a>
    <button class="reply-btn" onclick="copyRaw()">📋 Copy HTML</button>
    <pre id="src">{content}</pre>
    <script>
    console.log('[pastebin][debug] render_paste id=' + {pid_js} + ' title=' + {title_js} + ' content_len=' + {content_len});
    console.log('[pastebin][debug] pre#src present=', !!document.getElementById('src'));
    console.log('[pastebin][debug] document.querySelectorAll("pre").length=', document.querySelectorAll('pre').length);
    if (!document.getElementById('src')) console.error('[pastebin][lint] missing #src pre');
    if (!document.title) console.warn('[pastebin][lint] missing <title>');
    if (!document.querySelector('meta[charset]')) console.warn('[pastebin][lint] missing charset meta');
    function copyRaw(){{
      var t=document.getElementById('src').textContent;
      navigator.clipboard.writeText(t).then(function(){{
        event.target.textContent='✅ Copied!';
        setTimeout(function(){{event.target.textContent='📋 Copy HTML'}},1500);
      }});
    }}
    </script>
</body>
</html>"#,
        title = html_escape(&paste.title),
        title_js = js_string(&paste.title),
        bp = html_escape(base_path),
        pid = html_escape(&paste.id),
        pid_js = js_string(&paste.id),
        ts = html_escape(&paste.timestamp),
        reply = reply_info,
        content = html_escape(content),
        content_len = content.len()
    )
}

/// Render paste split page
pub fn render_split_paste(paste: &PasteIndex, _content: &str, base_path: &str) -> String {
    let title = html_escape(&paste.title);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <title>Split {title} - kant-pastebin</title>
    <style>
        body {{ background: #000; color: #0f0; font-family: monospace; padding: 20px; }}
        a {{ color: #0ff; text-decoration: none; margin-right: 10px; }}
        button {{ background: #0f0; color: #000; border: none; padding: 8px 12px; cursor: pointer; margin: 5px; }}
        button:disabled {{ background: #333; color: #666; cursor: not-allowed; }}
        .nav {{ margin-bottom: 20px; }}
        select {{ background: #111; color: #0f0; border: 1px solid #0f0; padding: 6px; margin: 5px; }}
        .panel {{ background: #111; border: 1px solid #0f0; padding: 15px; margin: 15px 0; }}
        .status {{ color: #0f0; margin: 10px 0; white-space: pre-wrap; }}
        .preview {{ background: #0a0a0a; border-left: 3px solid #0ff; padding: 10px; white-space: pre-wrap; word-wrap: break-word; max-height: 360px; overflow: auto; }}
    </style>
</head>
<body>
    <div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">← Browse</a> <a href="{bp}/paste/{pid}">← Paste</a> <a href="{bp}/raw/{pid}">📄 Raw</a></div>
    <h1>✂️ Split paste: {title}</h1>
    <p>ID: {pid} | {ts}</p>
    <div class="panel">
      <div>
        <label>Chunk size: </label>
        <select id="chunkSize">
          <option value="131072">128 KB</option>
          <option value="262144">256 KB</option>
          <option value="524288">512 KB</option>
          <option value="1048576" selected>1 MB</option>
          <option value="2097152">2 MB</option>
          <option value="4194304">4 MB</option>
          <option value="8388608">8 MB</option>
        </select>
      </div>
      <div>
        <label>Boundary: </label>
        <select id="splitMode">
          <option value="line">Newline</option>
          <option value="word">Word boundary</option>
          <option value="exact" selected>Exact bytes</option>
        </select>
      </div>
      <button onclick="splitText(event)">✂️ Split</button>
      <button onclick="downloadAllChunks(event)">💾 Download ZIP</button>
      <button onclick="uploadAllChunks(event)">📤 Upload Chunks as Pastes</button>
    </div>
    <div id="status" class="status"></div>
    <div id="preview" class="panel preview" style="display:none"></div>
    <script>
    function formatSize(bytes) {{
      if (bytes >= 1048576) return (bytes / 1048576).toFixed(2) + ' MB';
      if (bytes >= 1024) return (bytes / 1024).toFixed(1) + ' KB';
      return bytes + ' B';
    }}
    function splitBody() {{
      return {{
        paste_id: '{pid}',
        chunk_size: Number(document.getElementById('chunkSize').value),
        overlap: 0,
        unit: 'byte',
        split_mode: document.getElementById('splitMode').value
      }};
    }}
    async function splitText(event) {{
      const btn = event.target;
      const status = document.getElementById('status');
      btn.disabled = true;
      btn.textContent = '⏳ Splitting server-side...';
      status.textContent = 'Splitting server-side; raw content stays out of the browser.';
      const res = await fetch('{bp}/api/split-paste', {{
        method: 'POST',
        headers: {{'Content-Type': 'application/json'}},
        body: JSON.stringify(Object.assign({{preview_chars: 500, preview_chunks: 3}}, splitBody()))
      }});
      const data = await res.json();
      if (data.error) {{ status.textContent = 'Error: ' + data.error; btn.disabled = false; btn.textContent = '✂️ Split'; return; }}
      status.textContent = 'Split complete: ' + data.chunks + ' chunks · ' + formatSize(data.total_size) + ' input · ' + formatSize(data.chunk_size) + ' chunks · ' + data.word_count + ' words · ' + data.estimated_tokens + ' estimated tokens';
      renderPreview(data.preview_chunks || []);
      btn.disabled = false;
      btn.textContent = '✂️ Split';
    }}
    function renderPreview(chunks) {{
      const box = document.getElementById('preview');
      box.style.display = 'block';
      if (!chunks.length) {{ box.textContent = 'No preview returned; use Download ZIP to get all chunk text files.'; return; }}
      box.innerHTML = chunks.map(c => '<h3>Chunk ' + (c.index + 1) + ' (' + c.byte_len + ' bytes)</h3><pre>' + escapeHtml(c.text || '') + '</pre>').join('');
    }}
    async function downloadAllChunks(event) {{
      const btn = event.target;
      const status = document.getElementById('status');
      btn.disabled = true;
      btn.textContent = '⏳ Preparing ZIP...';
      status.textContent = 'Preparing ZIP server-side.';
      const res = await fetch('{bp}/api/split-download', {{
        method: 'POST',
        headers: {{'Content-Type': 'application/json'}},
        body: JSON.stringify(splitBody())
      }});
      if (!res.ok) {{ status.textContent = 'Error: ' + await res.text(); btn.disabled = false; btn.textContent = '💾 Download ZIP'; return; }}
      const blob = await res.blob();
      const a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = 'split_chunks.zip';
      a.click();
      URL.revokeObjectURL(a.href);
      status.textContent = 'ZIP download started.';
      btn.disabled = false;
      btn.textContent = '💾 Download ZIP';
    }}
    async function uploadAllChunks(event) {{
      const btn = event.target;
      const status = document.getElementById('status');
      btn.disabled = true;
      btn.textContent = '⏳ Uploading chunks...';
      status.textContent = 'Uploading chunks as pastes.';
      const res = await fetch('{bp}/api/split-upload', {{
        method: 'POST',
        headers: {{'Content-Type': 'application/json'}},
        body: JSON.stringify(Object.assign({{title: 'split_{pid}'}}, splitBody()))
      }});
      const data = await res.json();
      if (data.error) {{ status.textContent = 'Error: ' + data.error; btn.disabled = false; btn.textContent = '📤 Upload Chunks as Pastes'; return; }}
      status.textContent = 'Opening chunk index paste...';
      window.location = '{bp}/paste/' + data.index_id;
    }}
    function escapeHtml(s) {{ return s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); }}
    </script>
</body>
</html>"#,
        title = title,
        bp = base_path,
        pid = paste.id,
        ts = paste.timestamp
    )
}

/// Render thread roots page
pub fn render_threads_page(
    base_path: &str,
    page: usize,
    total_pages: usize,
    total: usize,
    roots: &[PasteIndex],
) -> String {
    let rows = roots
        .iter()
        .map(|entry| {
            let title = if entry.title.is_empty() || entry.title == "untitled" {
                entry.description.as_deref().unwrap_or("untitled")
            } else {
                &entry.title
            };
            let cid = format!("CID: {}", entry.cid);
            let ipfs_cid = entry.ipfs_cid.as_deref().map(|c| {
                let short = if c.len() > 16 { &c[..16] } else { c };
                format!("<br><a href=\"/ipfs/{}\" target=\"_blank\">IPFS: {}</a>", c, short)
            }).unwrap_or_default();
            let tags = entry.keywords.iter().map(|k| format!("<span class=\"tag\">{}</span>", k)).collect::<Vec<_>>().join(" ");
            format!(
                r#"<div class="thread-root"><a href="{bp}/thread/{id}" target="_blank">{title}</a>
<div class="meta">{ts} · {size} bytes</div>
<div class="meta">ID: {id}</div>
{cid}{ipfs_cid}
<div class="meta">{tags}</div></div>"#,
                bp = base_path,
                id = html_escape(&entry.id),
                title = html_escape(title),
                ts = html_escape(&entry.timestamp),
                size = entry.size,
                cid = cid,
                ipfs_cid = ipfs_cid,
                tags = tags
            )
        })
        .collect::<Vec<_>>()
        .join("");

    let pager = render_thread_pager(base_path, "/threads", page, total_pages);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>Threads - kant-pastebin</title>
<style>
  body{{background:#000;color:#0f0;font-family:monospace;padding:20px}}
  a{{color:#0ff;text-decoration:none;margin-right:10px}}
  .nav{{background:#111;padding:10px;margin:10px 0;border:1px solid #0f0}}
  .thread-root{{border-bottom:1px solid #333;padding:12px 0}}
  .meta{{color:#888;font-size:12px}}
  .pager{{margin:15px 0}}
  .tag{{display:inline-block;margin:2px 4px;background:#0f3460;color:#fff;padding:2px 6px;border-radius:10px;font-size:0.8em}}
</style>
</head>
<body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/threads">𧵵 Threads</a></div>
<h1>🧵 Thread Roots</h1>
<p class="meta">{total} threads · page {page}/{total_pages}</p>
{pager}
<div id="threads">{rows}</div>
{pager}
</body>
</html>"#,
        bp = base_path,
        total = total,
        page = page,
        total_pages = total_pages,
        rows = rows,
        pager = pager
    )
}

/// Render paginated threaded view
pub fn render_thread_page(
    base_path: &str,
    thread_id: &str,
    page: usize,
    total_pages: usize,
    total: usize,
    posts: &[ThreadPost],
) -> String {
    let rows = posts
        .iter()
        .map(|post| {
            let indent = post.depth * 24;
            let reply = post
                .reply_to
                .as_ref()
                .map(|rid| format!(r#" <span class="meta">↩ {rid}</span>"#))
                .unwrap_or_default();
            let desc = post
                .description
                .as_ref()
                .map(|d| format!(r#"<div class="meta">{}</div>"#, html_escape(d)))
                .unwrap_or_default();
            let excerpt = if post.content_excerpt.is_empty() {
                String::new()
            } else {
                format!(
                    r#"<div class="excerpt">{}</div>"#,
                    html_escape(&post.content_excerpt)
                )
            };
            format!(
                r#"<article class="post" style="margin-left:{indent}px"><h2><a href="{bp}/paste/{id}">{title}</a></h2><div class="meta">{ts} · {size} bytes · ID: {id}{reply}</div>{desc}{excerpt}<button class="similar-btn" data-id="{id}">Find similar</button><div id="similar-{id}" class="similar-results"></div></article>"#,
                bp = base_path,
                id = html_escape(&post.id),
                title = html_escape(&post.title),
                ts = html_escape(&post.timestamp),
                size = post.size,
                reply = reply,
                desc = desc,
                excerpt = excerpt,
                indent = indent
            )
        })
        .collect::<Vec<_>>()
        .join("");

    let pager = render_thread_pager(
        base_path,
        &format!("/thread/{}", thread_id),
        page,
        total_pages,
    );

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>Thread - kant-pastebin</title>
<style>
body{{background:#000;color:#0f0;font-family:monospace;padding:20px}}
a{{color:#0ff;text-decoration:none;margin-right:10px}}
.nav{{background:#111;padding:10px;margin:10px 0;border:1px solid #0f0}}
.post{{border-left:3px solid #0f0;border-bottom:1px solid #333;padding:12px;margin:12px 0;background:#080808}}
.meta{{color:#888;font-size:12px}}
.excerpt{{color:#0a0;white-space:pre-wrap;word-wrap:break-word;margin:8px 0}}
.pager{{margin:15px 0}}
.similar-btn{{background:#0f0;color:#000;border:none;padding:5px 8px;cursor:pointer;margin-top:5px}}
.similar-results{{margin:8px 0}}
.similar-item{{border-left:2px solid #0ff;padding-left:8px;margin:6px 0}}
</style>
</head>
<body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/threads">🧵 Threads</a> <a href="{bp}/paste/{tid}">Paste</a> <a href="{bp}/thread/{tid}/export">Export</a> <a href="{bp}/raw/{tid}">Raw</a></div>
<h1>🧵 Thread</h1>
<p class="meta">ID: {tid} · {total} posts · page {page}/{total_pages}</p>
{pager}
<div id="thread">{rows}</div>
{pager}
<script>
function esc(s) {{ return String(s || '').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;'); }}
document.querySelectorAll('.similar-btn').forEach(btn => {{
  btn.onclick = async () => {{
    const id = btn.dataset.id;
    const box = document.getElementById('similar-' + id);
    box.textContent = 'Searching...';
    const res = await fetch('{bp}/api/similar/' + encodeURIComponent(id) + '?limit=5');
    const data = await res.json();
    const results = data.results || [];
    if (!results.length) {{ box.textContent = 'No similar posts found.'; return; }}
    box.innerHTML = results.map(r => '<div class="similar-item"><a href="' + esc(r.url) + '">' + esc(r.title || r.id) + '</a> <span class="meta">score ' + Number(r.score || 0).toFixed(1) + ' · ' + esc(r.timestamp) + '</span><div class="excerpt">' + esc(r.excerpt || '') + '</div></div>').join('');
  }};
}});
</script>
</body>
</html>"#,
        bp = base_path,
        tid = html_escape(thread_id),
        total = total,
        page = page,
        total_pages = total_pages,
        rows = rows,
        pager = pager
    )
}

fn render_thread_pager(base_path: &str, path: &str, page: usize, total_pages: usize) -> String {
    let mut parts = Vec::new();
    if page > 1 {
        parts.push(format!(
            r#"<a href="{bp}{path}?page={}">← Prev</a>"#,
            page - 1,
            bp = base_path
        ));
    }
    parts.push(format!(
        r#"<span class="meta">Page {page}/{total_pages}</span>"#
    ));
    if page < total_pages {
        parts.push(format!(
            r#"<a href="{bp}{path}?page={}">Next →</a>"#,
            page + 1,
            bp = base_path
        ));
    }
    parts.join(" ")
}

/// Render search page
pub fn render_search(base_path: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>Search - kant-pastebin</title>
<style>
body {{ background:#000;color:#0f0;font-family:monospace;padding:20px; }}
a {{ color:#0ff;text-decoration:none;margin-right:10px; }}
input, select, button {{ background:#111;color:#0f0;border:1px solid #0f0;padding:8px;margin:5px; }}
button {{ background:#0f0;color:#000;cursor:pointer; }}
button:disabled {{ background:#333;color:#666;cursor:not-allowed; }}
.result {{ border-bottom:1px solid #333;padding:10px 0; }}
.excerpt {{ color:#8f8;color:#0a0;white-space:pre-wrap; }}
.meta {{ color:#888;font-size:12px; }}
.selected {{ background:#0f0;color:#000; }}
.badge {{ color:#0ff; }}
label {{ margin-right:12px;cursor:pointer; }}
</style>
</head>
<body>
<div><a href="{}/">🏠 Home</a> <a href="{}/browse">📚 Browse</a> <a href="{}/api/search">🔍 API</a> <a href="{}/search-config">⚙️ Sources</a></div>
<h1>🔍 Search</h1>
<form id="searchForm">
  <input id="q" placeholder="Search query" style="width:500px">
  <select id="mode"><option value="phrase">Phrase</option><option value="all">All terms</option><option value="any">Any term</option></select>
  <select id="scope"><option value="all">All</option><option value="metadata">Metadata only</option><option value="content">Content only</option></select>
  <button type="submit">Search</button>
</form>
<div id="sources" style="margin-top:6px">
  <label><input type="checkbox" id="src-paste" checked> pastes</label>
  <label><input type="checkbox" id="src-doc" checked> docs</label>
  <label><input type="checkbox" id="src-git" checked> git</label>
  <label><input type="checkbox" id="src-chat" checked> chat logs</label>
  <a href="{}/search-config" class="meta">configure roots</a>
</div>
<div id="status"></div>
<div id="toolbar" style="display:none;margin-top:10px">
  <button id="selectVisible">Select Visible</button>
  <button id="clearSelected">Clear</button>
  <button id="bundleSelected">Bundle Selected as Paste</button>
  <button id="chunkSelected">Chunk Selected as Deduped Pastes</button>
</div>
<div id="results"></div>
<script>
let selected = new Set();
function esc(s) {{ return String(s || '').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); }}
async function doSearch() {{
  const q = document.getElementById('q').value.trim();
  if (!q) return;
  const mode = document.getElementById('mode').value;
  const scope = document.getElementById('scope').value;
  const sources = ['paste','doc','git','chat'].filter(n => document.getElementById('src-' + n).checked);
  if (!sources.length) {{ document.getElementById('status').textContent = 'pick a source'; return; }}
  localStorage.setItem('search-sources', sources.join(','));
  document.getElementById('status').textContent = 'Searching...';
  const res = await fetch('{}/api/search?q=' + encodeURIComponent(q) + '&mode=' + mode + '&scope=' + scope + '&sources=' + encodeURIComponent(sources.join(',')) + '&limit=100');
  const data = await res.json();
  const counts = data.counts ? Object.entries(data.counts).map(([k,v]) => k + ':' + v).join('  ') : '';
  document.getElementById('status').textContent = data.total + ' results  ' + counts + (data.truncated ? '  — budget reached, more may exist' : '');
  document.getElementById('toolbar').style.display = 'block';
  const out = document.getElementById('results');
  out.innerHTML = '';
  (data.results || []).forEach((r, i) => {{
    const div = document.createElement('div');
    div.className = 'result';
    // Only a paste can be bundled or chunked: those routes read paste ids,
    // so a doc, git or chat hit is a link and never a checkbox.
    const source = r.source || 'paste';
    const selectable = source === 'paste';
    div.innerHTML = (selectable
        ? '<input type="checkbox" data-id="' + esc(r.id) + '" data-source="' + esc(source) + '"> '
        : '<span class="badge">[' + esc(source) + ']</span> ') +
      '<a href="' + esc(r.url) + '">' + esc(r.title || r.id) + '</a> ' +
      '<span class="meta">[' + esc(r.match_type) + '] ' + esc(r.timestamp) + ' ' + esc(r.size) + ' bytes</span><br>' +
      '<div class="excerpt">' + esc(r.excerpt) + '</div>';
    const cb = div.querySelector('input');
    if (cb) cb.onchange = () => {{ if (cb.checked) selected.add(cb.dataset.id); else selected.delete(cb.dataset.id); }};
    out.appendChild(div);
  }});
}}
['paste','doc','git','chat'].forEach(n => {{
  document.getElementById('src-' + n).onchange = () => {{
    const on = ['paste','doc','git','chat'].filter(m => document.getElementById('src-' + m).checked);
    localStorage.setItem('search-sources', on.join(','));
  }};
}});
{{ const saved = localStorage.getItem('search-sources');
   if (saved !== null) {{ const on = saved.split(','); ['paste','doc','git','chat'].forEach(n => {{ document.getElementById('src-' + n).checked = on.includes(n); }}); }} }}
document.getElementById('searchForm').onsubmit = e => {{ e.preventDefault(); doSearch(); }};
document.getElementById('selectVisible').onclick = () => {{
  document.querySelectorAll('#results input[type=checkbox]').forEach(cb => {{ cb.checked = true; selected.add(cb.dataset.id); }});
}};
document.getElementById('clearSelected').onclick = () => {{ selected.clear(); document.querySelectorAll('#results input[type=checkbox]').forEach(cb => cb.checked = false); }};
document.getElementById('bundleSelected').onclick = async () => {{
  const ids = Array.from(selected).filter(Boolean);
  if (!ids.length) return;
  const btn = document.getElementById('bundleSelected');
  btn.disabled = true;
  document.getElementById('status').textContent = 'Bundling...';
  btn.textContent = 'Bundling...';
  const res = await fetch('{}/api/search-results-bundle', {{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{results:Array.from(selected).map(id => ({{id}})), title:'search bundle: ' + document.getElementById('q').value}})}});
  const data = await res.json();
  if (data.url) {{
    document.getElementById('status').textContent = 'Opening bundle...';
    window.location = data.url.startsWith('/paste/') ? '{}/' + data.url.slice(1) : data.url;
  }}
  else {{ alert('Bundle error: ' + (data.error || 'unknown')); btn.disabled = false; btn.textContent = 'Bundle Selected as Paste'; }}
}};
document.getElementById('chunkSelected').onclick = async () => {{
  const ids = Array.from(selected).filter(Boolean);
  if (!ids.length) return;
  const btn = document.getElementById('chunkSelected');
  const chunkSize = Number(prompt('Chunk bytes per paste', '250000'));
  btn.disabled = true;
  document.getElementById('status').textContent = 'Deduplicating lines and chunking...';
  const res = await fetch('{}/api/search-results-chunks', {{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{results:ids.map(id => ({{id}})), title:'search chunks: ' + document.getElementById('q').value, chunk_size:Number.isFinite(chunkSize) && chunkSize > 0 ? chunkSize : 250000, overlap:0}})}});
  const data = await res.json();
  if (data.url) {{
    document.getElementById('status').textContent = 'Opening chunk manifest...';
    window.location = data.url.startsWith('/paste/') ? '{}/' + data.url.slice(1) : data.url;
  }}
  else {{ alert('Chunk error: ' + (data.error || 'unknown')); btn.disabled = false; btn.textContent = 'Chunk Selected as Deduped Pastes'; }}
}};
</script>
</body>
</html>"#,
        base_path, base_path, base_path, base_path, base_path, base_path, base_path, base_path,
        base_path, base_path
    )
}

/// Render preview page with code execution
pub fn render_preview(id: &str, content: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <title>Preview: {id}</title>
    <style>
        body {{ background: #000; color: #0f0; font-family: monospace; padding: 20px; }}
        pre {{ background: #111; padding: 20px; border: 1px solid #0f0; }}
    </style>
</head>
<body>
    <h1>Preview: {id}</h1>
    <pre>{content}</pre>
</body>
</html>"#,
        id = id,
        content = html_escape(content)
    )
}

/// Escape text for an HTML text node or a quoted attribute value.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Encode `s` as a JavaScript string literal, quotes included.
///
/// `<` and `>` are written as `\u003c`/`\u003e` so a paste containing
/// `</script>` cannot close the surrounding script element. Callers that embed
/// the result in an HTML attribute must still run it through [`html_escape`],
/// because the literal's own quotes would otherwise end the attribute.
pub fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `/ipfs` — pastes that carry an IPFS CID, with local availability.
pub fn render_ipfs_index(index: &crate::ipfs_index::IpfsIndex, base_path: &str, query: &str) -> String {
    let rows = if index.posts.is_empty() {
        "<tr><td colspan=\"6\" class=\"empty\">No pastes with an IPFS CID matched.</td></tr>"
            .to_string()
    } else {
        index
            .posts
            .iter()
            .map(|p| {
                let title = if p.title.is_empty() { &p.id } else { &p.title };
                let badge = if p.available {
                    format!(
                        "<span class=\"ok\">✓ {} B</span>",
                        p.block_bytes.unwrap_or(0)
                    )
                } else {
                    "<span class=\"miss\">✗ not in local repo</span>".to_string()
                };
                // The preview iframe loads /ipfs/{cid}; it is sandboxed there so
                // a pasted document cannot script this origin.
                format!(
                    r#"<tr>
<td class="ts">{ts}</td>
<td><a href="{bp}/paste/{id}">{title}</a></td>
<td class="cid"><a href="{bp}/ipfs/{cid}" title="open stored block">{cid_short}…</a></td>
<td>{size}</td>
<td>{badge}</td>
<td><button class="preview" data-cid="{cid}" onclick="openPreview(this.dataset.cid)">Preview</button></td>
</tr>"#,
                    ts = html_escape(&p.timestamp),
                    bp = base_path,
                    id = html_escape(&p.id),
                    title = html_escape(title),
                    cid = html_escape(&p.ipfs_cid),
                    cid_short = html_escape(&p.ipfs_cid.chars().take(14).collect::<String>()),
                    size = p.size,
                    badge = badge
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>IPFS index - kant-pastebin</title>
<style>
body {{ background:#000;color:#0f0;font-family:monospace;padding:20px; }}
a {{ color:#0ff;text-decoration:none; }}
h1 {{ font-size:20px;margin-bottom:5px; }}
.summary {{ color:#888;margin-bottom:15px; }}
form {{ margin:10px 0 20px; }}
input {{ background:#111;color:#0f0;border:1px solid #0f0;padding:6px;width:320px; }}
button {{ background:#0f0;color:#000;border:none;padding:6px 12px;cursor:pointer; }}
table {{ border-collapse:collapse;width:100%;font-size:13px; }}
th, td {{ border-bottom:1px solid #333;padding:6px 8px;text-align:left;vertical-align:top; }}
th {{ color:#0ff; }}
.ts {{ color:#888;white-space:nowrap; }}
.cid {{ font-size:12px; }}
.ok {{ color:#0f0; }} .miss {{ color:#f55; }}
.empty {{ color:#888; }}
.preview {{ background:#0ff;color:#000;border:none;padding:2px 8px;cursor:pointer;font-size:12px; }}
#previewModal {{ position:fixed;inset:0;background:#000d;display:none;z-index:2000;padding:4vh 4vw; }}
#previewModal.open {{ display:block; }}
#previewBar {{ display:flex;justify-content:space-between;align-items:center;color:#0f0;margin-bottom:6px; }}
#previewFrame {{ width:100%;height:86vh;border:1px solid #0f0;background:#fff; }}
</style>
</head>
<body>
<div><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/search">🔍 Search</a> <a href="{bp}/cids">🔗 CID references</a></div>
<h1>IPFS index</h1>
<div class="summary">
  {posts} of {matched} matching pastes carry a fetchable block here;
  {matched} matched, {scanned} rows scanned from {source}.
</div>
<form method="get" action="{bp}/ipfs">
  <input type="search" name="q" value="{query}" placeholder="filter by title, paste id or CID" autofocus>
  <button type="submit">Filter</button>
  <a href="{bp}/ipfs">Clear</a>
</form>
<table>
<thead><tr><th>Paste</th><th>Title</th><th>IPFS CID</th><th>Bytes</th><th>Block</th><th></th></tr></thead>
<tbody>
{rows}
</tbody>
</table>
<div id="previewModal" role="dialog" aria-label="IPFS preview">
  <div id="previewBar"><span id="previewCid"></span><button onclick="closePreview()">✕ Close</button></div>
  <iframe id="previewFrame" title="IPFS block preview" sandbox="" referrerpolicy="no-referrer"></iframe>
</div>
<script>
// sandbox="" (above) is the guard: no scripts, no same-origin access, no
// top-level navigation. Do not add allow-scripts or allow-same-origin.
function openPreview(cid) {{
  var modal = document.getElementById('previewModal');
  var frame = document.getElementById('previewFrame');
  document.getElementById('previewCid').textContent = cid; frame.src = '{bp}/ipfs/' + encodeURIComponent(cid);
  frame.srcdoc = '<!doctype html><meta charset="utf-8"><body style="font:13px monospace;padding:12px">loading…</body>';
  frame.src = '{bp}/ipfs/' + encodeURIComponent(cid);
  modal.classList.add('open');
}}
function closePreview() {{
  var modal = document.getElementById('previewModal');
  document.getElementById('previewFrame').removeAttribute('src');
  modal.classList.remove('open');
}}
document.addEventListener('keydown', function (e) {{ if (e.key === 'Escape') closePreview(); }});
</script>
</body>
</html>"#,
        bp = base_path,
        query = html_escape(query),
        posts = index.posts.iter().filter(|p| p.available).count(),
        matched = index.matched,
        scanned = index.scanned,
        source = index.source,
        rows = rows
    )
}
