//! Reading modes for a paste: org, wiki, notebook, chat.
//!
//! A paste is stored as text and the page has always shown it in a `<pre>`.
//! A mode is a *reading layer* chosen per view (`?mode=`), or per paste by a
//! `mode:org` keyword, or by a `#+MODE: org` / `mode: org` first line, or by
//! sniffing the text. The raw `<pre>` stays underneath, so nothing becomes
//! unreachable and the copy button keeps working.
//!
//! Two modes are interactive:
//!
//! * notebook cells run through `kant-notebook-runner` (HTTP, 127.0.0.1) —
//!   this tier does not spawn a shell.
//! * chat posts the message as a paste replying to the room, hands it to the
//!   pi agent over `kant-pi-chat` (HTTP, 127.0.0.1) in RPC mode, and posts the
//!   answer as another paste. The conversation is therefore the record, in the
//!   spool, like every other conversation here.

use crate::model::{Paste, PasteIndex};
use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::time::Duration;

pub const MODES: [(&str, &str); 4] = [
    ("org", "org"),
    ("wiki", "wiki"),
    ("notebook", "notebook"),
    ("chat", "chat"),
];

fn e(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn spool() -> String {
    env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string())
}

fn base_path() -> String {
    env::var("BASE_PATH").unwrap_or_default()
}

/// A notebook cell starts on one of these lines. `# %%` is jupytext's marker;
/// the others are accepted so an `.R` or `.lua` notebook reads the same way.
fn is_cell_marker(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("# %%")
        || t.starts_with("// %%")
        || t.starts_with("-- %%")
        || t == "%%"
        || t.starts_with("%% ")
}

fn cell_kind(header: &str) -> String {
    let h = header.trim();
    if h.is_empty() {
        return "python".to_string();
    }
    let tag = h.trim_start_matches('[').trim_end_matches(']').trim();
    if tag.is_empty() {
        "python".to_string()
    } else {
        tag.to_ascii_lowercase()
    }
}

/// Split a notebook into `(kind, text)` cells. A markdown preamble before the
/// first marker is a cell of its own, so a notebook can open with prose.
pub fn cells(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut kind = "markdown".to_string();
    let mut buf = String::new();
    let mut seen_marker = false;
    for line in body.lines() {
        if is_cell_marker(line) {
            if seen_marker || !buf.trim().is_empty() {
                out.push((kind.clone(), buf.trim_end().to_string()));
            }
            // Everything after the first `%%` is the cell's tag.
            let header = line.split("%%").nth(1).unwrap_or("");
            kind = cell_kind(header);
            buf.clear();
            seen_marker = true;
            continue;
        }
        buf.push_str(line);
        buf.push('\n');
    }
    if !buf.trim().is_empty() {
        out.push((kind, buf.trim_end().to_string()));
    }
    out
}

/// Which mode a paste is read in. `?mode=` wins, then a keyword, then a
/// directive line, then the text's own smell. `None` means the plain view.
pub fn resolve(query: Option<&str>, keywords: &[String], body: &str) -> Option<&'static str> {
    if let Some(q) = query {
        let q = q.trim().to_ascii_lowercase();
        if !q.is_empty() {
            if let Some((key, _)) = MODES.iter().find(|(k, _)| *k == q) {
                return Some(key);
            }
            // `?mode=plain` is how a reader asks for the <pre> only.
            return None;
        }
    }
    for k in keywords {
        let k = k.trim().to_ascii_lowercase();
        for prefix in ["mode:", "mode="] {
            if let Some(v) = k.strip_prefix(prefix) {
                if let Some((key, _)) = MODES.iter().find(|(m, _)| *m == v.trim()) {
                    return Some(key);
                }
            }
        }
    }
    for line in body.lines().take(8) {
        let l = line.trim().to_ascii_lowercase();
        for prefix in ["#+mode:", "mode:", "mode="] {
            if let Some(v) = l.strip_prefix(prefix) {
                let v = v.trim();
                if let Some((key, _)) = MODES.iter().find(|(m, _)| *m == v) {
                    return Some(key);
                }
            }
        }
    }
    if body.lines().any(is_cell_marker) {
        return Some("notebook");
    }
    let first = body.trim_start();
    if first.starts_with("#+") {
        return Some("org");
    }
    let orgish = body
        .lines()
        .filter(|l| l.starts_with("* "))
        .count()
        >= 2
        && (body.contains(":PROPERTIES:")
            || body.contains("SCHEDULED:")
            || body.contains("DEADLINE:")
            || body.contains("* TODO ")
            || body.contains("* DONE "));
    if orgish {
        return Some("org");
    }
    if body.contains("[[") && body.contains("]]") {
        return Some("wiki");
    }
    None
}

/// Marker lines summon a tile above the content; they are instructions to the
/// page, not part of the report, so the displayed body drops them.
/// The next steps a paste offers as actions, taken from its `@actions` block:
///
/// ```text
/// @actions
/// - close the schema item
/// - open the next one
/// ```
///
/// The block ends at a blank line or at the first line that is not an item, so
/// it can sit above ordinary prose. Each item becomes a button on the page; a
/// click posts the choice back as a reply paste, which is the only way this
/// loop reads an answer.
pub fn action_items(body: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut inside = false;
    for line in body.lines() {
        let t = line.trim();
        if t == "@actions" {
            inside = true;
            continue;
        }
        if !inside {
            continue;
        }
        match t.strip_prefix("- ") {
            Some(item) if !item.trim().is_empty() => items.push(item.trim().to_string()),
            _ => inside = false,
        }
    }
    items
}

pub fn strip_page_markers(body: &str) -> String {
    // The `@actions` block is an instruction to the page, like `@gallery`: the
    // buttons are drawn above the text, so a reader copying the paste gets the
    // steps, not the incantation and its item list.
    let mut in_actions = false;
    let drop = |line: &str| {
        let t = line.trim();
        t.starts_with("@gallery")
            || t == "[[ops-board]]"
            || t == "[[qr-forge]]"
            || t == "[[qr-telemetry]]"
            || t == "[[tile-plugins]]"
            || t == "[[zos-plugins]]"
            || t == "[[lean-ctx]]"
    };
    body.lines()
        .filter(|line| {
            let t = line.trim();
            if t == "@actions" {
                in_actions = true;
                return false;
            }
            if in_actions {
                if t.starts_with("- ") {
                    return false;
                }
                in_actions = false;
            }
            !drop(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn switch_bar(id: &str, base: &str, current: Option<&str>) -> String {
    let mut out = format!(
        "<div class=\"mode-bar\">view: <a href=\"{base}/paste/{id}?mode=plain\"{}>plain</a>",
        if current.is_none() { " class=\"on\"" } else { "" }
    );
    for (key, label) in MODES {
        out.push_str(&format!(
            " · <a href=\"{base}/paste/{id}?mode={key}\"{}>{label}</a>",
            if current == Some(key) { " class=\"on\"" } else { "" }
        ));
    }
    out.push_str("</div>");
    out
}

// ── Inline formatting ──────────────────────────────────────────────────────

fn wiki_target(target: &str, index: &HashMap<String, String>) -> Option<String> {
    let t = target.trim();
    let t = t.strip_prefix("file:").unwrap_or(t);
    let t = t.strip_suffix(".org").unwrap_or(t);
    let t = t.strip_suffix(".md").unwrap_or(t);
    index.get(&t.to_ascii_lowercase()).cloned()
}

/// Escape, then apply the links and emphasis both dialects share. Order
/// matters: links first, so a `*` inside a URL is never read as emphasis.
fn inline(s: &str, index: &HashMap<String, String>, base: &str, org: bool) -> String {
    // Code spans go first and are replaced by placeholders, so a `[[Title]]`
    // shown as an example inside backticks is not turned into a red link and a
    // `*` inside code is not read as emphasis. The placeholders are restored
    // after links and emphasis have run.
    let escaped = e(s);
    let mut codes: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut rest_spans = escaped.as_str();
    while let Some(start) = rest_spans.find('`') {
        out.push_str(&rest_spans[..start]);
        let after = &rest_spans[start + 1..];
        match after.find('`') {
            Some(end) => {
                codes.push(format!("<code>{}</code>", &after[..end]));
                out.push_str(&format!("\u{1}{}\u{1}", codes.len() - 1));
                rest_spans = &after[end + 1..];
            }
            None => {
                out.push_str(&rest_spans[start..]);
                rest_spans = "";
            }
        }
    }
    out.push_str(rest_spans);
    // [[target][label]] then [[target]]
    while let Some(start) = out.find("[[") {
        let Some(end_rel) = out[start + 2..].find("]]") else { break };
        let end = start + 2 + end_rel;
        let inner = out[start + 2..end].to_string();
        let (target, label) = match inner.split_once("][") {
            Some((t, l)) => (t.to_string(), l.to_string()),
            None => (inner.clone(), inner.clone()),
        };
        let replacement = if target.starts_with("http://") || target.starts_with("https://") {
            format!("<a href=\"{target}\">{label}</a>")
        } else if let Some(pid) = wiki_target(&target, index) {
            format!(
                "<a class=\"wikilink\" href=\"{base}/paste/{pid}?mode=wiki\">{label}</a>"
            )
        } else {
            format!(
                "<span class=\"m-missing\" title=\"no paste titled {}\">{label}</span>",
                e(&target)
            )
        };
        out.replace_range(start..end + 2, &replacement);
    }
    let _ = org;
    let mut html = emphasis(&out);
    for (n, code) in codes.iter().enumerate() {
        html = html.replace(&format!("\u{1}{n}\u{1}"), code);
    }
    html
}

/// `**strong**` and `*emphasis*`, applied only to text between tags. Running
/// it over the whole string would read the `/` in an `href` as italics (it
/// did: every wiki link came out `<em>pastebin</em>`), so the markup is split
/// into tag and text runs first.
fn emphasis(s: &str) -> String {
    let mut out = String::new();
    let mut text = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => {
                out.push_str(&emphasise_text(&text));
                text.clear();
                in_tag = true;
                out.push(ch);
            }
            '>' => {
                in_tag = false;
                out.push(ch);
            }
            _ if in_tag => out.push(ch),
            _ => text.push(ch),
        }
    }
    out.push_str(&emphasise_text(&text));
    out
}

fn emphasise_text(s: &str) -> String {
    let mut out = s.to_string();
    for (mark, tag) in [("**", "strong"), ("*", "em")] {
        let mut rebuilt = String::new();
        let mut rest = out.as_str();
        loop {
            let Some(start) = rest.find(mark) else { break };
            rebuilt.push_str(&rest[..start]);
            let after = &rest[start + mark.len()..];
            match after.find(mark) {
                Some(end) if end > 0 => {
                    rebuilt.push_str(&format!("<{tag}>"));
                    rebuilt.push_str(&after[..end]);
                    rebuilt.push_str(&format!("</{tag}>"));
                    rest = &after[end + mark.len()..];
                }
                _ => {
                    rebuilt.push_str(mark);
                    rest = after;
                }
            }
        }
        rebuilt.push_str(rest);
        out = rebuilt;
    }
    out
}

// ── Markdown (wiki pages, notebook prose) ──────────────────────────────────

pub fn markdown(body: &str, index: &HashMap<String, String>, base: &str) -> String {
    let mut out = String::from("<div class=\"md\">");
    let mut para: Vec<String> = Vec::new();
    let mut list: Option<&str> = None;
    let mut table: Vec<String> = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();

    let flush_para = |out: &mut String, para: &mut Vec<String>| {
        if para.is_empty() {
            return;
        }
        out.push_str("<p>");
        out.push_str(&para.join("<br>"));
        out.push_str("</p>");
        para.clear();
    };
    let close_list = |out: &mut String, list: &mut Option<&str>| {
        if let Some(kind) = list.take() {
            out.push_str(if kind == "ol" { "</ol>" } else { "</ul>" });
        }
    };
    let flush_table = |out: &mut String, table: &mut Vec<String>| {
        if !table.is_empty() {
            out.push_str(&table_html(table, index, base, false));
            table.clear();
        }
    };

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_code {
                out.push_str("</code></pre>");
                in_code = false;
                code_lang.clear();
            } else {
                flush_para(&mut out, &mut para);
                close_list(&mut out, &mut list);
                code_lang = rest.trim().to_string();
                let cls = if code_lang.is_empty() {
                    String::new()
                } else {
                    format!(" class=\"lang-{}\"", e(&code_lang))
                };
                out.push_str(&format!("<pre class=\"code\"><code{cls}>"));
                in_code = true;
            }
            continue;
        }
        if in_code {
            out.push_str(&e(line));
            out.push('\n');
            continue;
        }
        if trimmed.starts_with('|') {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            table.push(trimmed.to_string());
            continue;
        }
        flush_table(&mut out, &mut table);
        if trimmed.is_empty() {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            continue;
        }
        if let Some((level, text)) = heading(trimmed) {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let l = level.clamp(1, 6);
            out.push_str(&format!("<h{l}>{}</h{l}>", inline(text, index, base, false)));
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            out.push_str("<hr>");
            continue;
        }
        if let Some(text) = trimmed.strip_prefix("> ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            out.push_str(&format!(
                "<blockquote>{}</blockquote>",
                inline(text, index, base, false)
            ));
            continue;
        }
        if let Some(text) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            flush_para(&mut out, &mut para);
            if list != Some("ul") {
                close_list(&mut out, &mut list);
                out.push_str("<ul>");
                list = Some("ul");
            }
            out.push_str(&format!("<li>{}</li>", task_item(text, index, base)));
            continue;
        }
        if let Some(text) = ordered_item(trimmed) {
            flush_para(&mut out, &mut para);
            if list != Some("ol") {
                close_list(&mut out, &mut list);
                out.push_str("<ol>");
                list = Some("ol");
            }
            out.push_str(&format!("<li>{}</li>", inline(text, index, base, false)));
            continue;
        }
        para.push(inline(trimmed, index, base, false));
    }
    if in_code {
        out.push_str("</code></pre>");
    }
    flush_table(&mut out, &mut table);
    flush_para(&mut out, &mut para);
    close_list(&mut out, &mut list);
    out.push_str("</div>");
    out
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = line[hashes..].trim_start();
    if rest.is_empty() {
        return None;
    }
    Some((hashes, rest))
}

fn ordered_item(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &line[digits..];
    if rest.starts_with(". ") || rest.starts_with(") ") {
        Some(rest[2..].trim_start())
    } else {
        None
    }
}

fn task_item(text: &str, index: &HashMap<String, String>, base: &str) -> String {
    for (mark, box_) in [("[ ] ", "☐"), ("[x] ", "☑"), ("[X] ", "☑")] {
        if let Some(rest) = text.strip_prefix(mark) {
            return format!("{box_} {}", inline(rest, index, base, false));
        }
    }
    inline(text, index, base, false)
}

/// Consecutive `| a | b |` lines are one table, not one table per row. The
/// first row becomes the header; a `|---|` separator row is dropped.
fn table_html(
    rows: &[String],
    index: &HashMap<String, String>,
    base: &str,
    org: bool,
) -> String {
    let mut out = String::from("<table class=\"tbl\">");
    let mut header_done = false;
    for row in rows {
        let cells: Vec<&str> = row
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim())
            .collect();
        let separator = !cells.is_empty()
            && cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':'));
        if separator {
            continue;
        }
        let tag = if header_done { "td" } else { "th" };
        header_done = true;
        out.push_str("<tr>");
        for c in cells {
            out.push_str(&format!("<{tag}>{}</{tag}>", inline(c, index, base, org)));
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
    out
}

// ── Org ────────────────────────────────────────────────────────────────────

pub fn org(body: &str, index: &HashMap<String, String>, base: &str) -> String {
    let mut out = String::from("<div class=\"org\">");
    let mut in_src = false;
    let mut in_drawer = false;
    let mut list: Option<&str> = None;
    let mut table: Vec<String> = Vec::new();
    let mut para: Vec<String> = Vec::new();

    let flush = |out: &mut String, para: &mut Vec<String>| {
        if para.is_empty() {
            return;
        }
        out.push_str("<p>");
        out.push_str(&para.join("<br>"));
        out.push_str("</p>");
        para.clear();
    };
    let close_list = |out: &mut String, list: &mut Option<&str>| {
        if let Some(kind) = list.take() {
            out.push_str(if kind == "ol" { "</ol>" } else { "</ul>" });
        }
    };
    let flush_table = |out: &mut String, table: &mut Vec<String>| {
        if !table.is_empty() {
            out.push_str(&table_html(table, index, base, true));
            table.clear();
        }
    };

    for line in body.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("#+begin_src") || lower.starts_with("#+begin_example") {
            flush(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let lang = trimmed
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_string();
            let cls = if lang.is_empty() {
                String::new()
            } else {
                format!(" class=\"lang-{}\"", e(&lang))
            };
            out.push_str(&format!("<pre class=\"code\"><code{cls}>"));
            in_src = true;
            continue;
        }
        if lower.starts_with("#+end_src") || lower.starts_with("#+end_example") {
            out.push_str("</code></pre>");
            in_src = false;
            continue;
        }
        if in_src {
            out.push_str(&e(line));
            out.push('\n');
            continue;
        }
        if trimmed.starts_with('|') {
            flush(&mut out, &mut para);
            close_list(&mut out, &mut list);
            table.push(trimmed.to_string());
            continue;
        }
        flush_table(&mut out, &mut table);
        if lower.starts_with(":properties:") {
            in_drawer = true;
            continue;
        }
        if in_drawer {
            if lower == ":end:" {
                in_drawer = false;
            }
            continue;
        }
        if lower.starts_with("#+") {
            // Directives (`#+TITLE:`) are metadata; a `#+begin_quote` body is
            // still worth reading, so keep the block content, drop the fence.
            if lower.starts_with("#+title:") || lower.starts_with("#+author:") {
                continue;
            }
            if lower.starts_with("#+begin_quote") {
                flush(&mut out, &mut para);
                out.push_str("<blockquote>");
                continue;
            }
            if lower.starts_with("#+end_quote") {
                out.push_str("</blockquote>");
                continue;
            }
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut out, &mut para);
            close_list(&mut out, &mut list);
            continue;
        }
        if let Some((level, text)) = org_heading(trimmed) {
            flush(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let l = (level + 1).clamp(2, 6);
            out.push_str(&format!("<h{l}>{}</h{l}>", org_inline(text, index, base)));
            continue;
        }
        if trimmed.starts_with("- ") || trimmed.starts_with("+ ") {
            flush(&mut out, &mut para);
            if list != Some("ul") {
                close_list(&mut out, &mut list);
                out.push_str("<ul>");
                list = Some("ul");
            }
            out.push_str(&format!(
                "<li>{}</li>",
                org_task_item(&trimmed[2..], index, base)
            ));
            continue;
        }
        if let Some(text) = ordered_item(trimmed) {
            flush(&mut out, &mut para);
            if list != Some("ol") {
                close_list(&mut out, &mut list);
                out.push_str("<ol>");
                list = Some("ol");
            }
            out.push_str(&format!("<li>{}</li>", org_inline(text, index, base)));
            continue;
        }
        if trimmed.starts_with("-----") {
            flush(&mut out, &mut para);
            close_list(&mut out, &mut list);
            out.push_str("<hr>");
            continue;
        }
        para.push(org_inline(trimmed, index, base));
    }
    if in_src {
        out.push_str("</code></pre>");
    }
    flush_table(&mut out, &mut table);
    flush(&mut out, &mut para);
    close_list(&mut out, &mut list);
    out.push_str("</div>");
    out
}

fn org_heading(line: &str) -> Option<(usize, &str)> {
    let stars = line.chars().take_while(|c| *c == '*').count();
    if stars == 0 {
        return None;
    }
    let rest = line[stars..].trim_start();
    if rest.is_empty() {
        return None;
    }
    Some((stars, rest))
}

/// TODO / DONE / priority cookies get badges; everything else is inline text.
fn org_inline(text: &str, index: &HashMap<String, String>, base: &str) -> String {
    let mut rest = text.trim();
    let mut badge = String::new();
    for (word, cls) in [
        ("TODO", "todo"),
        ("DONE", "done"),
        ("WAITING", "todo"),
        ("CANCELLED", "done"),
    ] {
        if let Some(after) = rest.strip_prefix(word) {
            if after.starts_with(' ') {
                badge = format!("<span class=\"org-{cls}\">{word}</span> ");
                rest = after.trim_start();
                break;
            }
        }
    }
    // A priority cookie `[#A]` follows the TODO word.
    if rest.starts_with("[#") && rest.len() > 4 && rest.as_bytes()[3] == b']' {
        let p = &rest[1..3];
        if p.as_bytes()[1].is_ascii_alphabetic() {
            badge.push_str(&format!("<span class=\"org-prio\">{p}</span> "));
            rest = rest[5..].trim_start();
        }
    }
    format!("{badge}{}", inline(rest, index, base, true))
}

fn org_task_item(text: &str, index: &HashMap<String, String>, base: &str) -> String {
    for (mark, box_) in [("[/]", "◐"), ("[X]", "☑"), ("[-]", "☑"), ("[ ]", "☐")] {
        if let Some(rest) = text.trim_start().strip_prefix(mark) {
            return format!("{box_} {}", inline(rest.trim_start(), index, base, true));
        }
    }
    inline(text, index, base, true)
}

// ── Notebook ───────────────────────────────────────────────────────────────

fn notebook_html(
    id: &str,
    body: &str,
    index: &HashMap<String, String>,
    base: &str,
    signed_in: bool,
) -> String {
    let cells = cells(body);
    let mut out = String::from(
        "<div class=\"nb\"><div class=\"nb-note\">A cell starts on a line saying \
         <code># %%</code> (jupytext) or <code>%%</code>; a tag after it names the \
         language, so <code># %% [markdown]</code> is prose. Run asks \
         <code>kant-notebook-runner</code>, which executes python only.</div>",
    );
    if !signed_in {
        out.push_str(
            "<div class=\"nb-note\">Running a cell needs a session; the button is disabled \
             until you log in.</div>",
        );
    }
    // The cell number the reader sees counts code cells; the index sent back
    // is the cell's absolute position in the notebook, which is what the
    // server splits the paste into. They differ when prose comes first.
    let mut code_n = 0;
    for (index_in_body, (kind, text)) in cells.into_iter().enumerate() {
        if kind == "markdown" {
            out.push_str("<div class=\"nb-cell prose\">");
            out.push_str(&markdown(&text, index, base));
            out.push_str("</div>");
            continue;
        }
        out.push_str(&format!(
            "<div class=\"nb-cell\"><div class=\"nb-head\">In [{code_n}] · {kind_label}",
            code_n = code_n,
            kind_label = e(&kind)
        ));
        let n = index_in_body;
        if signed_in {
            out.push_str(&format!(
                " <button class=\"nb-run\" data-id=\"{}\" data-cell=\"{}\">▶ Run</button>",
                e(id),
                n
            ));
        } else {
            out.push_str(" <button class=\"nb-run\" disabled title=\"log in to run\">▶ Run</button>");
        }
        out.push_str(&format!(
            "</div><pre class=\"code\"><code>{}</code></pre><div class=\"nb-out\" data-out=\"{}\"></div></div>",
            e(&text),
            n
        ));
        code_n += 1;
    }
    if code_n == 0 {
        out.push_str("<div class=\"nb-note\">This notebook has no code cells; add a line saying <code># %% [python]</code>.</div>");
    }
    out.push_str(NB_JS);
    out.push_str("</div>");
    out
}

const NB_JS: &str = r#"<script>
(function(){
  const bp = (window.__pastebinBase || "");
  document.querySelectorAll('button.nb-run[data-id]').forEach(function(btn){
    btn.addEventListener('click', function(){
      const out = document.querySelector('.nb-out[data-out="'+btn.dataset.cell+'"]');
      btn.disabled = true; btn.textContent = '⏳ running';
      out.innerHTML = '<span class="nb-muted">…</span>';
      fetch(bp + '/api/notebook/run', {
        method:'POST', headers:{'content-type':'application/json'},
        body: JSON.stringify({id: btn.dataset.id, cell: Number(btn.dataset.cell)})
      }).then(function(r){ return r.json().then(function(j){ return [r.status, j]; }); })
        .then(function(pair){
          const status = pair[0], j = pair[1];
          if (status !== 200) { out.innerHTML = '<span class="nb-err">'+(j.error||('HTTP '+status))+'</span>'; }
          else {
            let html = '';
            if (j.stdout) html += '<pre class="stdout">'+j.stdout.replace(/[&<>]/g,function(c){return({'&':'&amp;','<':'&lt;','>':'&gt;'})[c];})+'</pre>';
            if (j.stderr) html += '<pre class="stderr">'+j.stderr.replace(/[&<>]/g,function(c){return({'&':'&amp;','<':'&lt;','>':'&gt;'})[c];})+'</pre>';
            html += '<span class="nb-muted">exit '+j.exit+' · '+(j.seconds||0).toFixed(2)+'s</span>';
            out.innerHTML = html;
          }
          btn.disabled = false; btn.textContent = '▶ Run';
        })
        .catch(function(err){ out.innerHTML = '<span class="nb-err">'+err+'</span>'; btn.disabled=false; btn.textContent='▶ Run'; });
    });
  });
})();
</script>"#;

// ── Chat ───────────────────────────────────────────────────────────────────

fn chat_html(
    id: &str,
    title: &str,
    body: &str,
    index: &[PasteIndex],
    base: &str,
    signed_in: bool,
    who: Option<&str>,
) -> String {
    let mut msgs: Vec<&PasteIndex> = index
        .iter()
        .filter(|p| p.reply_to.as_deref() == Some(id))
        .collect();
    msgs.sort_by(|a, b| a.id.cmp(&b.id));

    let mut out = String::from("<div class=\"chat\">");
    if !body.trim().is_empty() {
        out.push_str(&format!(
            "<div class=\"chat-brief\"><div class=\"chat-meta\">room · {}</div><pre class=\"chat-body\">{}</pre></div>",
            e(title),
            e(body.trim())
        ));
    }
    out.push_str(&format!(
        "<div class=\"chat-list\" id=\"chat-list\">{} message(s)</div>",
        msgs.len()
    ));
    for m in msgs {
        let author = if m.author.trim().is_empty() {
            "unknown"
        } else {
            m.author.as_str()
        };
        let content = fs::read_to_string(format!("{}/{}.txt", spool(), m.id))
            .ok()
            .map(|c| crate::handlers::paste_body(&c))
            .unwrap_or_default();
        out.push_str(&format!(
            "<div class=\"chat-msg\"><div class=\"chat-meta\">{author} · <a href=\"{base}/paste/{pid}\">{pid}</a></div><pre class=\"chat-body\">{body}</pre></div>",
            author = e(author),
            pid = e(&m.id),
            body = e(content.trim()),
        ));
    }
    out.push_str("</div>");
    if signed_in {
        out.push_str(&format!(
            r#"<div class="chat-compose">
  <textarea id="chat-input" rows="3" placeholder="message the pi agent…"></textarea>
  <div><button id="chat-send" data-id="{id}" data-who="{who}">Send to pi</button>
  <span class="chat-meta" id="chat-state"></span></div>
</div>"#,
            id = e(id),
            who = e(who.unwrap_or(""))
        ));
        out.push_str(CHAT_JS);
    } else {
        out.push_str(&format!(
            "<div class=\"chat-note\">Posting a message needs a session — <a href=\"{base}/login\">log in</a>, or post a reply paste by hand with <code>reply_to: {id}</code>.</div>",
            base = base,
            id = e(id)
        ));
    }
    out.push_str("</div>");
    out
}

const CHAT_JS: &str = r#"<script>
(function(){
  const bp = (window.__pastebinBase || "");
  const btn = document.getElementById('chat-send');
  const input = document.getElementById('chat-input');
  const state = document.getElementById('chat-state');
  const list = document.getElementById('chat-list');
  if (!btn) return;
  function esc(s){ return String(s).replace(/[&<>]/g, function(c){ return {'&':'&amp;','<':'&lt;','>':'&gt;'}[c]; }); }
  function add(author, body, pid){
    const d = document.createElement('div');
    d.className = 'chat-msg';
    d.innerHTML = '<div class="chat-meta">'+esc(author)+(pid?' · <a href="'+bp+'/paste/'+encodeURIComponent(pid)+'">'+esc(pid)+'</a>':'')+'</div><pre class="chat-body">'+esc(body)+'</pre>';
    list.appendChild(d);
    return d;
  }
  function send(){
    const text = input.value.trim();
    if (!text) return;
    btn.disabled = true; state.textContent = 'sending…';
    add('you', text, null);
    input.value = '';
    fetch(bp + '/api/chat', {
      method:'POST', headers:{'content-type':'application/json'},
      body: JSON.stringify({id: btn.dataset.id, message: text})
    }).then(function(r){ return r.json().then(function(j){ return [r.status, j]; }); })
      .then(function(pair){
        const status = pair[0], j = pair[1];
        if (status !== 200) { state.textContent = j.error || ('HTTP '+status); }
        else {
          add('pi', j.reply || '(empty)', j.reply_paste);
          state.textContent = (j.seconds ? j.seconds.toFixed(1)+'s' : '') + (j.paste ? ' · saved '+j.paste : '');
        }
        btn.disabled = false;
      })
      .catch(function(err){ state.textContent = String(err); btn.disabled = false; });
  }
  btn.addEventListener('click', send);
  input.addEventListener('keydown', function(ev){
    if (ev.key === 'Enter' && (ev.metaKey || ev.ctrlKey)) { ev.preventDefault(); send(); }
  });
})();
</script>"#;

// ── The view ───────────────────────────────────────────────────────────────

pub fn view(
    mode: &str,
    id: &str,
    title: &str,
    body: &str,
    index: &[PasteIndex],
    signed_in: bool,
    who: Option<&str>,
) -> String {
    let base = base_path();
    let titles: HashMap<String, String> = index
        .iter()
        .filter(|p| !p.title.trim().is_empty())
        .map(|p| (p.title.trim().to_ascii_lowercase(), p.id.clone()))
        .collect();
    let bar = switch_bar(id, &base, Some(mode));
    let content = match mode {
        "org" => org(body, &titles, &base),
        "wiki" => {
            let mut html = markdown(body, &titles, &base);
            let links = html.matches("class=\"wikilink\"").count();
            let missing = html.matches("class=\"m-missing\"").count();
            html.push_str(&format!(
                "<div class=\"wiki-stat\">{links} linked page(s) · {missing} missing. \
                 Incoming links are not computed; <a href=\"{base}/browse?q=\">browse</a> \
                 searches every paste for a mention.</div>"
            ));
            html
        }
        "notebook" => notebook_html(id, body, &titles, &base, signed_in),
        "chat" => chat_html(id, title, body, index, &base, signed_in, who),
        _ => String::new(),
    };
    format!("{bar}<div class=\"mode-view mode-{mode}\">{content}</div>{STYLE}")
}

const STYLE: &str = r#"<style>
.mode-bar{background:#111;border:1px solid #0f0;padding:6px 10px;margin:8px 0;font-size:13px}
.mode-bar a{color:#0ff;text-decoration:none}
.mode-bar a.on{color:#000;background:#0ff;padding:1px 6px;border-radius:3px}
.mode-view{background:#0b0b0b;border:1px solid #0f0;padding:14px 18px;margin:8px 0;color:#ddd;line-height:1.5}
.mode-view h2,.mode-view h3,.mode-view h4,.mode-view h5,.mode-view h6{color:#0f0;margin:14px 0 6px}
.mode-view a{color:#0ff}
.mode-view code{background:#1a1a1a;padding:1px 4px;border-radius:3px;color:#ff0}
.mode-view pre.code{background:#111;border-left:3px solid #0f0;padding:10px;overflow:auto}
.mode-view blockquote{border-left:3px solid #ff0;margin:8px 0;padding:4px 10px;color:#bbb}
.mode-view table.tbl{border-collapse:collapse;margin:6px 0;display:block;overflow:auto}
.mode-view td{border:1px solid #333;padding:3px 8px}
.mode-view hr{border:none;border-top:1px solid #333;margin:12px 0}
.wikilink{border-bottom:1px dotted #0ff}
.m-missing{color:#f66;border-bottom:1px dotted #f66;cursor:help}
.wiki-stat{margin-top:10px;color:#888;font-size:12px}
.org-todo{background:#ff0;color:#000;padding:0 5px;border-radius:3px;font-size:11px}
.org-done{background:#0a0;color:#000;padding:0 5px;border-radius:3px;font-size:11px}
.org-prio{color:#f90;font-size:11px}
.nb-note{color:#888;font-size:12px;margin-bottom:10px}
.nb-cell{border:1px solid #222;border-radius:6px;margin:10px 0;background:#0e0e0e}
.nb-cell.prose{padding:2px 12px}
.nb-head{padding:6px 10px;background:#141414;color:#888;font-size:12px;border-bottom:1px solid #222}
.nb-run{background:#0f0;color:#000;border:none;border-radius:4px;padding:2px 10px;cursor:pointer;font-weight:bold}
.nb-run[disabled]{background:#333;color:#888;cursor:not-allowed}
.nb-out{padding:0 10px 8px}
.nb-out pre{background:#111;padding:8px;margin:6px 0;max-height:320px;overflow:auto;white-space:pre-wrap}
.nb-out pre.stderr{color:#f88}
.nb-muted{color:#777;font-size:12px}
.nb-err{color:#f66}
.chat-brief{border-left:3px solid #0ff;padding:4px 10px;margin-bottom:10px}
.chat-msg{border-left:3px solid #0f0;padding:4px 10px;margin:8px 0;background:#0e0e0e}
.chat-meta{color:#888;font-size:12px}
.chat-body{background:transparent;border:none;padding:4px 0;max-height:none;white-space:pre-wrap;color:#ddd}
.chat-compose textarea{width:100%;background:#111;color:#ddd;border:1px solid #0f0;padding:8px;font-family:monospace}
.chat-compose button{background:#0f0;color:#000;border:none;padding:6px 14px;margin-top:6px;cursor:pointer;font-weight:bold}
.chat-compose button[disabled]{background:#333;color:#888}
.chat-note{color:#888;font-size:13px}
</style>"#;

// ── Notebook: run a cell ───────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct RunCell {
    pub id: String,
    #[serde(default)]
    pub cell: usize,
}

fn runner_base() -> String {
    env::var("NOTEBOOK_RUNNER_URL").unwrap_or_else(|_| "http://127.0.0.1:8765".to_string())
}

fn chat_base() -> String {
    env::var("PI_CHAT_URL").unwrap_or_else(|_| "http://127.0.0.1:8766".to_string())
}

/// The mutating halves of a mode take an identity, like `/paste` does.
fn gate(
    req: &HttpRequest,
    sessions: &crate::accounts::Sessions,
) -> Result<String, HttpResponse> {
    crate::handlers::current_agent(req, sessions).ok_or_else(|| {
        let base = base_path();
        HttpResponse::Unauthorized().json(json!({
            "error": "login required",
            "login": format!("{base}/login"),
        }))
    })
}

pub async fn notebook_run(
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<RunCell>,
) -> HttpResponse {
    let who = match gate(&req, sessions.get_ref()) {
        Ok(w) => w,
        Err(deny) => return deny,
    };
    let id = body.id.trim().to_string();
    if !crate::handlers::is_safe_paste_id(&id) {
        return HttpResponse::BadRequest().json(json!({"error": "invalid paste id"}));
    }
    let path = format!("{}/{}.txt", spool(), id);
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::NotFound()
                .json(json!({"error": format!("cannot read {path}: {e}")}))
        }
    };
    let body_text = crate::handlers::paste_body(&content);
    let cells = cells(&body_text);
    let Some((kind, code)) = cells.get(body.cell) else {
        return HttpResponse::BadRequest().json(json!({
            "error": format!("cell {} does not exist; this notebook has {} cell(s)", body.cell, cells.len())
        }));
    };
    if kind.as_str() == "markdown" {
        return HttpResponse::BadRequest()
            .json(json!({"error": "that cell is prose, not code"}));
    }
    if !matches!(kind.as_str(), "python" | "py" | "python3") {
        return HttpResponse::BadRequest().json(json!({
            "error": format!("the runner executes python only, not {kind}")
        }));
    }
    if code.len() > 64 * 1024 {
        return HttpResponse::BadRequest().json(json!({"error": "cell is over 64 KiB"}));
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => return HttpResponse::InternalServerError().json(json!({"error": e.to_string()})),
    };
    let url = format!("{}/run", runner_base());
    let res = match client
        .post(&url)
        .json(&json!({"code": code, "lang": "python", "who": who}))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return HttpResponse::BadGateway().json(json!({
                "error": format!("notebook runner unreachable at {url}: {e}")
            }))
        }
    };
    let status = res.status();
    match res.json::<serde_json::Value>().await {
        Ok(v) if status.is_success() => HttpResponse::Ok().json(v),
        Ok(v) => HttpResponse::BadGateway().json(json!({"error": v})),
        Err(e) => HttpResponse::BadGateway()
            .json(json!({"error": format!("runner answered {status} unreadably: {e}")})),
    }
}

// ── Chat: post a message, post the answer ──────────────────────────────────

#[derive(Deserialize)]
pub struct ChatSend {
    pub id: String,
    #[serde(default)]
    pub message: String,
}

fn find_id_by_title(spool: &str, title: &str) -> Option<String> {
    fs::read_to_string(format!("{spool}/index.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("title").and_then(|t| t.as_str()) == Some(title))
        .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()))
}

/// Post one side of a chat as a paste in the room's thread.
async fn post_message(spool: &str, room: &str, author: &str, text: &str, tag: &str) -> Option<String> {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%f");
    let title = format!("chat {tag} {stamp}");
    let paste = Paste {
        content: Some(text.to_string()),
        cid: None,
        title: Some(title.clone()),
        description: Some(text.chars().take(160).collect()),
        keywords: Some(vec!["chat".to_string(), "mode:chat-msg".to_string(), tag.to_string()]),
        reply_to: Some(room.to_string()),
    };
    if let Err(e) = crate::handlers::create_paste_as(paste, spool, Some(author)).await {
        log::warn!("chat: could not record {tag} message: {e}");
        return None;
    }
    find_id_by_title(spool, &title)
}

pub async fn chat_send(
    req: HttpRequest,
    sessions: web::Data<crate::accounts::Sessions>,
    body: web::Json<ChatSend>,
) -> HttpResponse {
    let who = match gate(&req, sessions.get_ref()) {
        Ok(w) => w,
        Err(deny) => return deny,
    };
    let room = body.id.trim().to_string();
    if !crate::handlers::is_safe_paste_id(&room) {
        return HttpResponse::BadRequest().json(json!({"error": "invalid paste id"}));
    }
    if !std::path::Path::new(&format!("{}/{}.txt", spool(), room)).is_file() {
        return HttpResponse::NotFound().json(json!({"error": "no such chat paste"}));
    }
    let message = body.message.trim().to_string();
    if message.is_empty() {
        return HttpResponse::BadRequest().json(json!({"error": "empty message"}));
    }
    if message.len() > 16 * 1024 {
        return HttpResponse::PayloadTooLarge().json(json!({"error": "message is over 16 KiB"}));
    }
    let spool = spool();
    let paste = post_message(&spool, &room, &who, &message, "you").await;

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
    {
        Ok(c) => c,
        Err(e) => return HttpResponse::InternalServerError().json(json!({"error": e.to_string()})),
    };
    let url = format!("{}/chat", chat_base());
    let started = std::time::Instant::now();
    let res = match client
        .post(&url)
        .json(&json!({"session": room, "message": message}))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return HttpResponse::BadGateway().json(json!({
                "error": format!("pi chat bridge unreachable at {url}: {e}"),
                "paste": paste,
            }))
        }
    };
    let status = res.status();
    let value: serde_json::Value = match res.json().await {
        Ok(v) => v,
        Err(e) => {
            return HttpResponse::BadGateway().json(json!({
                "error": format!("bridge answered {status} unreadably: {e}"),
                "paste": paste,
            }))
        }
    };
    if !status.is_success() {
        return HttpResponse::BadGateway().json(json!({
            "error": value.get("error").and_then(|v| v.as_str()).unwrap_or("pi chat bridge refused"),
            "paste": paste,
        }));
    }
    let reply = value
        .get("reply")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let reply_paste = if reply.is_empty() {
        None
    } else {
        post_message(&spool, &room, "pi", &reply, "pi").await
    };
    HttpResponse::Ok().json(json!({
        "reply": reply,
        "paste": paste,
        "reply_paste": reply_paste,
        "seconds": started.elapsed().as_secs_f64(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_split_on_markers() {
        let body = "# Intro\n\n# %% [python]\nprint(1)\n# %%\nprint(2)\n";
        let c = cells(body);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].0, "markdown");
        assert_eq!(c[1].0, "python");
        assert!(c[1].1.contains("print(1)"));
        assert!(c[2].1.contains("print(2)"));
    }

    #[test]
    fn mode_order() {
        let kw = vec!["mode:chat".to_string()];
        assert_eq!(resolve(None, &kw, "hi"), Some("chat"));
        assert_eq!(resolve(Some("plain"), &kw, "hi"), None);
        assert_eq!(resolve(None, &[], "* TODO a\n* DONE b\n"), Some("org"));
        assert_eq!(resolve(None, &[], "see [[Home]]"), Some("wiki"));
        assert_eq!(resolve(None, &[], "%%\ncode\n"), Some("notebook"));
    }

    #[test]
    fn links_resolve_or_flag() {
        let mut idx = HashMap::new();
        idx.insert("home".to_string(), "20260101_home".to_string());
        let html = markdown("see [[Home]] and [[Missing]]", &idx, "");
        assert!(html.contains("20260101_home?mode=wiki"));
        assert!(html.contains("m-missing"));
    }
}
