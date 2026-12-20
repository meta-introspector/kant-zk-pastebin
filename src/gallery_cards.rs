//! Gallery cards — the one renderer behind `/gallery`, the `@gallery` inline
//! tile and the `gallery` cdylib.
//!
//! Kept free of actix and of `crate::model` so `tiles/gallery-tile` compiles
//! this same file with `#[path = ...]` and serves the same cards from a `.so`:
//! a change to a card is a change to all three, not three changes to agree.
//!
//! Two directories are read and nothing is written — the enrichment tree
//! (`NFT_DIR`) and the spool (`UUCP_SPOOL`: media files plus `index.jsonl`).

use chrono::{DateTime, Utc};
use std::{collections::HashMap, env, fs, path::PathBuf, time::SystemTime};

/// The two fields of a spool index row these cards use. `model::PasteIndex`
/// carries more; reading only these keeps the module usable outside the binary
/// (the cdylib has no `crate::model`).
#[derive(Debug, serde::Deserialize)]
struct IndexEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The enrichment directory and the spool, resolved in one place so the page
/// and the `@gallery` tile cannot show two different galleries.
pub fn nft_dir() -> String {
    env::var("NFT_DIR")
        .unwrap_or_else(|_| "/mnt/data1/time-2026/03-march/13/nft_enriched".to_string())
}

pub fn spool_dir() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp/pastebin".to_string())
}

/// One card per enrichment directory, in directory order.
pub fn nft_cards(base_path: &str) -> Vec<String> {
    let nft_dir = nft_dir();
    let mut items = Vec::new();
    if let Ok(entries) = fs::read_dir(&nft_dir) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let qid = entry.file_name().to_string_lossy().to_string();
            let meta_path = entry.path().join("metadata.rdfa");
            let mut meta = HashMap::new();
            if let Ok(content) = fs::read_to_string(&meta_path) {
                for line in content.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        meta.insert(k.to_string(), v.to_string());
                    }
                }
            }
            let name = meta.get("name").cloned().unwrap_or_else(|| qid.clone());
            let desc = meta.get("description").cloned().unwrap_or_default();
            let html_cid = meta.get("ipfs_html_cid").cloned().unwrap_or_default();
            let nft_cid = meta.get("ipfs_nft_cid").cloned().unwrap_or_default();
            let dir_cid = meta.get("ipfs_dir_cid").cloned().unwrap_or_default();
            let witness = meta.get("witness").cloned().unwrap_or_default();
            let has_image = entry.path().join("source.jpg").exists();

            let img_html = if has_image {
                format!(
                    r#"<a href="{bp}/pad/?carrier={bp}/gallery/img/{qid}" title="Open in eRDFa Pad"><img src="{bp}/gallery/img/{qid}" loading="lazy" decoding="async" style="max-width:200px;max-height:150px;border-radius:4px" alt="{name}"></a>"#,
                    bp = base_path, qid = qid, name = html_escape(&name)
                )
            } else {
                r#"<div style="width:200px;height:150px;background:#222;display:flex;align-items:center;justify-content:center;border-radius:4px">🖼️</div>"#.to_string()
            };

            items.push(format!(
                r#"<div style="background:#1a1a1a;padding:15px;border-radius:8px;display:flex;gap:15px;align-items:start">
{img_html}
<div>
<h3 style="color:#0ff;margin:0"><a href="{bp}/ipfs/{hcid}">{name}</a></h3>
<p style="color:#999;margin:5px 0">{desc}</p>
<p style="font-size:12px;color:#666">
<a href="https://www.wikidata.org/wiki/{qid}">{qid}</a>
{nft_link}{dir_link}
</p>
<code style="font-size:10px;color:#555">{witness}</code>
</div></div>"#,
                bp = base_path,
                hcid = html_cid,
                name = name,
                desc = desc,
                qid = qid,
                nft_link = if nft_cid.is_empty() { String::new() } else { format!(r#"| <a href="{}/ipfs/{}">NFT</a>"#, base_path, nft_cid) },
                dir_link = if dir_cid.is_empty() { String::new() } else { format!(r#"| <a href="{}/ipfs/{}">IPFS Dir</a>"#, base_path, dir_cid) },
                witness = &witness[..witness.len().min(16)],
            ));
        }
    }
    items
}

/// One card per media file in the spool, newest first. `time_filter` and
/// `cat_filter` are the page's own values; an unknown value means "all".
pub fn media_cards(base_path: &str, time_filter: &str, cat_filter: &str) -> Vec<String> {
    media_cards_inner(base_path, time_filter, cat_filter, false)
}

fn media_cards_inner(
    base_path: &str,
    time_filter: &str,
    cat_filter: &str,
    selectable: bool,
) -> Vec<String> {
    let uucp_dir = spool_dir();
    let now = Utc::now();
    let time_cutoff = match time_filter {
        "today" => now - chrono::Duration::days(1),
        "week" => now - chrono::Duration::weeks(1),
        "month" => now - chrono::Duration::days(30),
        _ => DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
    };
    let time_cutoff_ts: SystemTime = time_cutoff.into();

    let results_dir = format!("{}/svg2anim-results", uucp_dir);
    let mut render_map: HashMap<String, (String, String)> = HashMap::new();
    if let Ok(entries) = fs::read_dir(&results_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
            if ext != "png" && ext != "gif" { continue; }
            let stem_with_ext = name.split_once('_').map(|(_, rest)| rest).unwrap_or(&name);
            let stem = stem_with_ext.rsplit_once('.').map(|(s, _)| s).unwrap_or(stem_with_ext);
            render_map.insert(stem.to_string(), (ext, name));
        }
    }

    let media_exts = ["png", "jpg", "jpeg", "gif", "svg", "webp", "mp4", "webm"];
    let mut media_tuples: Vec<(String, String, String, String, usize, String, SystemTime, PathBuf, Option<(String, String)>)> = Vec::new();
    let mut media_items_html = Vec::new();
    if let Ok(entries) = fs::read_dir(&uucp_dir) {
        let index_file = format!("{}/index.jsonl", uucp_dir);
        let index: Vec<IndexEntry> = fs::read_to_string(&index_file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();

        let mut media_entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();

        for entry in media_entries {
            let name = entry.file_name().to_string_lossy().to_string();
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
            if !media_exts.contains(&ext.as_str()) { continue; }
            if cat_filter != "all" {
                let cat = match ext.as_str() {
                    "svg" => "svg",
                    "png" | "jpg" | "jpeg" | "webp" => "image",
                    "gif" => "gif",
                    "mp4" | "webm" => "video",
                    _ => continue,
                };
                if cat_filter != cat { continue; }
            }
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name).to_string();
            let title = index.iter().find(|e| e.id == stem).map(|e| &e.title).cloned().unwrap_or_else(|| stem.clone());
            let mime = match ext.as_str() {
                "svg" => "image/svg+xml",
                "gif" => "image/gif",
                "png" | "jpg" | "jpeg" | "webp" => "image",
                "mp4" | "webm" => "video",
                _ => "file",
            };
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let mtime = entry.metadata().and_then(|m| m.modified()).ok().unwrap_or(std::time::UNIX_EPOCH);

            if mtime < time_cutoff_ts { continue; }

            let pretty_size = if size > 1_000_000 { format!("{:.1}MB", size as f64 / 1_000_000.0) } else { format!("{:.1}KB", size as f64 / 1_000.0) };

            let render_info = render_map.get(&stem).cloned();
            media_tuples.push((stem, ext.to_string(), title, mime.to_string(), size as usize, pretty_size, mtime, entry.path(), render_info));
        }

        media_tuples.sort_by(|(_, _, _, _, _, _, a_mtime, _, _), (_, _, _, _, _, _, b_mtime, _, _)| b_mtime.cmp(a_mtime));
    }

    for (stem, ext, title, mime, size, pretty_size, mtime, entry_path, render_info) in media_tuples {
        let ts = chrono::DateTime::<chrono::Utc>::from(mtime).format("%Y-%m-%d %H:%M").to_string();

        let preview = if mime == "video" {
            format!(r#"<video src="{bp}/file/{stem}" style="max-width:200px;max-height:150px;border-radius:4px" controls></video>"#, bp = base_path, stem = stem)
        } else if ext == "svg" {
            let svg_obj = format!(r#"<object data="{bp}/file/{stem}" type="image/svg+xml" style="max-width:200px;max-height:150px;border-radius:4px;background:#fff"><a href="{bp}/file/{stem}">{title}</a></object>"#, bp = base_path, stem = stem, title = html_escape(&title));
            match render_info {
                Some((ref render_ext, ref render_name)) => {
                    let render_url = format!("{bp}/render/{render_name}", bp = base_path, render_name = html_escape(render_name));
                    let render_label = match render_ext.as_str() {
                        "png" => "PNG",
                        "gif" => "GIF",
                        _ => "Render",
                    };
                    format!(r#"<div style="display:flex;gap:5px;align-items:start">
<div style="flex:1;text-align:center"><div style="font-size:10px;color:#0ff;margin-bottom:2px">SVG</div>{svg_obj}</div>
<div style="flex:1;text-align:center"><div style="font-size:10px;color:#0ff;margin-bottom:2px">{render_label}</div><a href="{render_url}"><img src="{render_url}" style="max-width:200px;max-height:150px;border-radius:4px" alt="{title}"></a></div>
</div><a href="{bp}/svg2anim/{stem}" style="font-size:11px;color:#0f0" onclick="return confirm('Regenerate animation?')">🔄 Re-render</a>"#,
                        bp = base_path,
                        stem = stem,
                        svg_obj = svg_obj,
                        render_label = render_label,
                        render_url = render_url,
                        title = html_escape(&title))
                }
                None => {
                    format!(r#"<a href="{bp}/paste/{stem}">{svg_obj}</a><br><a href="{bp}/svg2anim/{stem}" style="font-size:11px;color:#0f0" onclick="return confirm('Generate animation from this SVG?')">🎬 Render Animation</a>"#, bp = base_path, stem = stem, svg_obj = svg_obj)
                }
            }
        } else {
            format!(r#"<a href="{bp}/pad/?carrier={bp}/file/{stem}" title="Open in eRDFa Pad"><img src="{bp}/file/{stem}" loading="lazy" decoding="async" style="max-width:200px;max-height:150px;border-radius:4px" alt="{title}"></a>"#, bp = base_path, stem = stem, title = html_escape(&title))
        };

        let picker = if selectable {
            format!(
                r#"<label class="print-pick" style="display:flex;align-items:center;justify-content:center;gap:5px;font-size:11px;color:#0ff;margin-bottom:6px;cursor:pointer"><input type="checkbox" class="print-check" aria-label="Select {} for printing"> <span>select for print</span></label>"#,
                html_escape(&title)
            )
        } else {
            String::new()
        };
        media_items_html.push(format!(
            r#"<div class="gallery-card" data-id="{id}" style="background:#1a1a1a;padding:10px;border-radius:8px;text-align:center">
{picker}
{preview}
<div class="card-title" style="font-size:12px;color:#0ff;margin-top:5px">{title}</div>
<div class="card-meta" style="font-size:10px;color:#666">{ts} · {pretty_size} · {ext}</div>
</div>"#,
            id = html_escape(&stem),
            picker = picker,
            preview = preview,
            title = html_escape(&title),
            ts = ts,
            pretty_size = pretty_size,
            ext = ext,
        ));
    }
    media_items_html
}

// ---------------------------------------------------------------------------
// The `@gallery` marker
// ---------------------------------------------------------------------------

/// Cards shown per section in a tile. The page shows everything; a paste shows
/// enough to recognise the gallery and says how many more there are.
pub const MAX_CARDS: usize = 8;

pub const TIMES: [&str; 4] = ["all", "today", "week", "month"];
pub const CATS: [&str; 5] = ["all", "svg", "image", "gif", "video"];

/// `@gallery` as a word on a line of its own, optionally followed by filters.
pub fn is_gallery(content: &str) -> bool {
    content.lines().any(|line| {
        let line = line.trim();
        line.strip_prefix("@gallery")
            .map(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            .unwrap_or(false)
    })
}

/// The filters a paste asks for. An unknown word is ignored rather than
/// refused: a typo should still show the gallery, not an error where a tile
/// was expected.
pub fn filters(content: &str) -> (String, String) {
    let mut time = "all".to_string();
    let mut cat = "all".to_string();
    for word in content.split_whitespace() {
        if let Some(v) = word.strip_prefix("time=") {
            if TIMES.contains(&v) {
                time = v.to_string();
            }
        }
        if let Some(v) = word.strip_prefix("cat=") {
            if CATS.contains(&v) {
                cat = v.to_string();
            }
        }
    }
    (time, cat)
}

// ---------------------------------------------------------------------------
// The page and the tile
// ---------------------------------------------------------------------------

/// The whole gallery page: every card, the filter links, the nav.
///
/// `GET /gallery` serves this and the `gallery` mount serves it at its root, so
/// the page and the tile are one renderer and one set of filters.
const PRINT_CSS: &str = r#"
.gallery-toolbar{display:flex;flex-wrap:wrap;gap:8px;align-items:center;margin:0 0 12px 0;padding:10px;background:#1a1a1a;border:1px solid #0ff;border-radius:8px;position:sticky;top:0;z-index:5}
.gallery-toolbar button{background:#112;color:#0ff;border:1px solid #0ff;border-radius:6px;padding:6px 10px;cursor:pointer;font:inherit}
.gallery-toolbar button:disabled{opacity:.4;cursor:default}
.gallery-toolbar #printSelected{background:#0ff;color:#000;font-weight:600}
.gallery-card.is-picked{outline:2px solid #0ff;outline-offset:2px}
@media print{
  @page{margin:10mm}
  body{background:#fff!important;color:#000!important;max-width:none!important;margin:0!important;padding:0!important}
  .nav,.nft-section,h1,h2,.gallery-filters,.gallery-toolbar,.print-pick,.card-meta{display:none!important}
  .gallery-grid{display:grid!important;grid-template-columns:repeat(2,1fr)!important;gap:8mm!important}
  .gallery-card{background:#fff!important;color:#000!important;border:1px solid #999!important;border-radius:0!important;padding:4mm!important;break-inside:avoid;page-break-inside:avoid}
  .gallery-card.print-unselected{display:none!important}
  .gallery-card.is-picked{outline:none!important}
  .gallery-card img,.gallery-card object{max-width:100%!important;max-height:105mm!important;border-radius:0!important}
  .gallery-card video{display:none!important}
  .card-title,.gallery-card a{color:#000!important}
  .card-title{font-size:10pt!important;margin-top:2mm!important}
}
"#;

const PRINT_SCRIPT: &str = r#"<script>
(function(){
  var checks = Array.prototype.slice.call(document.querySelectorAll('.print-check'));
  var cards = Array.prototype.slice.call(document.querySelectorAll('.gallery-card'));
  var btn = document.getElementById('printSelected');
  var all = document.getElementById('selectAll');
  var clear = document.getElementById('clearSelected');
  var count = document.getElementById('printCount');
  if (!btn || !checks.length) return;
  function picked(){ return checks.filter(function(c){ return c.checked; }); }
  function sync(){
    var n = picked().length;
    cards.forEach(function(card){
      var cb = card.querySelector('.print-check');
      card.classList.toggle('is-picked', !!(cb && cb.checked));
    });
    btn.disabled = n === 0;
    btn.textContent = n ? ('🖨️ Print selected (' + n + ')') : '🖨️ Print selected';
    if (count) count.textContent = n ? (n + ' selected') : (checks.length + ' media items — tick what to print');
  }
  function applyPrintFilter(){
    var has = picked().length > 0;
    cards.forEach(function(card){
      var cb = card.querySelector('.print-check');
      card.classList.toggle('print-unselected', !!(has && cb && !cb.checked));
    });
  }
  checks.forEach(function(c){ c.addEventListener('change', sync); });
  if (all) all.addEventListener('click', function(){ checks.forEach(function(c){ c.checked = true; }); sync(); });
  if (clear) clear.addEventListener('click', function(){ checks.forEach(function(c){ c.checked = false; }); sync(); });
  btn.addEventListener('click', function(){ applyPrintFilter(); window.print(); });
  window.addEventListener('beforeprint', applyPrintFilter);
  window.addEventListener('afterprint', function(){ cards.forEach(function(c){ c.classList.remove('print-unselected'); }); });
  sync();
})();
</script>"#;

pub fn render_page(base_path: &str, time_filter: &str, cat_filter: &str) -> String {
    let items = nft_cards(base_path);
    let media_items_html = media_cards_inner(base_path, time_filter, cat_filter, true);
    let nft_count = items.len();
    let media_count = media_items_html.len();

    let filters = format!(
        r#"<div class="gallery-filters" style="margin:10px 0">
<strong>Time:</strong>
<a href="{bp}/gallery?time=all&cat={cat}" style="color:#0ff">All</a> |
<a href="{bp}/gallery?time=today&cat={cat}" style="color:#0ff">Today</a> |
<a href="{bp}/gallery?time=week&cat={cat}" style="color:#0ff">This Week</a> |
<a href="{bp}/gallery?time=month&cat={cat}" style="color:#0ff">This Month</a>
&nbsp;&nbsp;
<strong>Type:</strong>
<a href="{bp}/gallery?time={time}&cat=all" style="color:#0ff">All</a> |
<a href="{bp}/gallery?time={time}&cat=svg" style="color:#0ff">SVG</a> |
<a href="{bp}/gallery?time={time}&cat=image" style="color:#0ff">Image</a> |
<a href="{bp}/gallery?time={time}&cat=video" style="color:#0ff">Video</a>
</div>"#,
        bp = base_path,
        cat = cat_filter,
        time = time_filter,
    );

    let media_html = if media_items_html.is_empty() {
        String::new()
    } else {
        format!(r#"<h2>📁 Media Uploads</h2>
<p style="color:#999">{media_count} files</p>
{filters}
<div class="gallery-toolbar">
<button type="button" id="printSelected" disabled>🖨️ Print selected</button>
<button type="button" id="selectAll">Select all</button>
<button type="button" id="clearSelected">Clear</button>
<span id="printCount" style="color:#999;font-size:12px">{media_count} media items — tick what to print</span>
</div>
<div class="gallery-grid" id="media-gallery" style="display:grid;grid-template-columns:repeat(auto-fill,minmax(220px,1fr));gap:10px">{items}</div>"#,
            media_count = media_count,
            filters = filters,
            items = media_items_html.join("\n"),
        )
    };

    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Gallery</title>
<style>
body{{font-family:system-ui,sans-serif;max-width:1000px;margin:0 auto;padding:20px;background:#111;color:#eee}}
a{{color:#0ff;text-decoration:none}}
.nav{{background:#1a1a1a;padding:10px;margin-bottom:20px;border-radius:8px}}
.nav a{{margin-right:15px}}
h1,h2{{color:#0ff}}
{print_css}
</style></head><body>
<div class="nav">
<a href="{bp}/">🏠 Home</a>
<a href="{bp}/browse">📚 Browse</a>
<a href="{bp}/gallery">🖼️ Gallery</a>
<a href="{bp}/api/version">📋 Version</a>
</div>
<h1>🖼️ Gallery</h1>
{nft_section}
{media_section}
</body></html>"#,
        bp = base_path,
        print_css = PRINT_CSS,
        nft_section = if nft_count > 0 {
            format!("<div class=\"nft-section\"><h2>🏛️ NFT Enrichments</h2><p style=\"color:#999\">{count} entities</p><div style=\"display:flex;flex-direction:column;gap:10px\">{items}</div></div>",
                count = nft_count,
                items = items.join("\n"),
            )
        } else { String::new() },
        media_section = media_html,
    )
    .replace("</body>", &format!("{PRINT_SCRIPT}\n</body>"))
}

fn cards_section(heading: &str, cards: &[String], base_path: &str) -> String {
    if cards.is_empty() {
        return String::new();
    }
    let shown: String = cards.iter().take(MAX_CARDS).cloned().collect::<Vec<_>>().join("\n");
    let more = if cards.len() > MAX_CARDS {
        format!(
            "<div style=\"color:#999;font-size:11px;margin-top:6px\">… {} more at <a href=\"{}/gallery\" style=\"color:#0ff\">/gallery</a></div>",
            cards.len() - MAX_CARDS,
            html_escape(base_path)
        )
    } else {
        String::new()
    };
    format!(
        "<h4 style=\"color:#0ff;margin:12px 0 6px 0\">{heading} ({})</h4>\
         <div style=\"display:grid;grid-template-columns:repeat(auto-fill,minmax(200px,1fr));gap:10px\">{shown}</div>{more}",
        cards.len()
    )
}

/// The tile for one paste. `content` is the paste's own text, which is where
/// the filters come from; `base_path` is what the links have to carry so the
/// tile works under a proxy prefix.
pub fn render_tile_html(paste_id: &str, base_path: &str, content: &str) -> String {
    render_tile(paste_id, base_path, content).0
}

/// [`render_tile_html`], plus the counts it already had to compute. Split out so
/// a caller does not walk both directories a second time to report sizes.
pub fn render_tile(paste_id: &str, base_path: &str, content: &str) -> (String, usize, usize) {
    let bp = html_escape(base_path.trim_end_matches('/'));
    let id = html_escape(paste_id);
    let (time, cat) = filters(content);

    // The cards put the base path into `href`/`src` attributes themselves, so
    // they get the escaped form: this is the one place a path could otherwise
    // break out of an attribute.
    let nfts = nft_cards(&bp);
    let media = media_cards(&bp, &time, &cat);

    let chip = |label: &str, href: String, on: bool| {
        format!(
            "<a href=\"{href}\" style=\"color:{fg};background:{bg};border-radius:4px;padding:2px 7px;font-size:11px;text-decoration:none\">{label}</a>",
            fg = if on { "#000" } else { "#0ff" },
            bg = if on { "#0ff" } else { "#112" },
        )
    };
    let mut time_chips = String::new();
    for t in TIMES {
        time_chips.push_str(&chip(
            t,
            format!("{bp}/gallery?time={t}&amp;cat={cat}"),
            t == time,
        ));
        time_chips.push(' ');
    }
    let mut cat_chips = String::new();
    for c in CATS {
        cat_chips.push_str(&chip(
            c,
            format!("{bp}/gallery?time={time}&amp;cat={c}"),
            c == cat,
        ));
        cat_chips.push(' ');
    }

    let body = format!(
        "{nft}{media}{empty}",
        nft = cards_section("🏛️ NFT enrichments", &nfts, &bp),
        media = cards_section("📁 Media uploads", &media, &bp),
        empty = if nfts.is_empty() && media.is_empty() {
            format!(
                "<div style=\"color:#999;font-size:12px\">Nothing matches <code>time={time} cat={cat}</code> — try <a href=\"{bp}/gallery\" style=\"color:#0ff\">the unfiltered page</a>.</div>"
            )
        } else {
            String::new()
        },
    );

    let html = format!(
        "<div class=\"gallery-tile\" data-paste=\"{id}\" style=\"background:#111;border:1px solid #0ff;border-radius:8px;padding:15px;margin:15px 0\">\
<h3 style=\"color:#0ff;margin:0 0 4px 0\">🖼️ Gallery</h3>\
<div style=\"color:#888;font-size:12px;margin-bottom:8px\">time: <code>{time}</code> · type: <code>{cat}</code> — write <code>@gallery cat=svg time=week</code> in a paste to change this</div>\
<div style=\"margin-bottom:10px\">{time_chips}</div>\
<div style=\"margin-bottom:10px\">{cat_chips}</div>\
{body}\
<div style=\"margin-top:10px\"><a href=\"{bp}/gallery?time={time}&amp;cat={cat}\" style=\"color:#0ff;font-size:12px\">Open the full gallery →</a></div>\
</div>"
    );
    (html, nfts.len(), media.len())
}
