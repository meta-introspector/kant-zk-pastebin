//! Obscura door — a zos tile plugin that renders a page in the Obscura browser
//! and dumps what it rendered into an 80×20 ASCII door.
//!
//! The pastebin loads a `.so` that exports `tile_ping`, `tile_render` (and
//! optionally `tile_render_meta`) plus `tile_free_result`; this is that `.so`.
//! It has one job: ask Obscura for the page, and turn the page it gets back
//! into a fixed 80×20 text frame, the way a BBS door shows a service it does
//! not own.
//!
//! Why the browser decides the content: the door is not a second renderer. If
//! Obscura's text dump disagrees with the page, the door shows Obscura's
//! answer, because the point is to look at the tile *through a browser* rather
//! than to re-implement one. Obscura's markdown dump is what makes that
//! possible inside 80 columns — its plain text dump runs table cells together,
//! and its markdown dump keeps the pipes.
//!
//! The frame is ASCII on purpose. Emoji and wide glyphs are a browser's
//! business; a door is 80 columns of terminal, so anything outside ASCII is
//! dropped rather than counted as one cell and drawn as two.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where the browser lives unless `OBSCURA_BIN` says otherwise. The onboarding
/// worktree keeps the release binary in `dist/`; a deployment would point this
/// at wherever the package puts it.
const DEFAULT_OBSCURA: &str = "/mnt/data1/time-2026/11-nov/20/obscura/dist/obscura";

/// The page a door shows when the paste does not name one. Deliberately not the
/// containing paste: a paste that rendered itself through its own door would
/// fetch itself forever.
const DEFAULT_URL: &str = "/tile/plugin/chroot_activity";

/// Door geometry: 80 columns by 20 rows, the size of a terminal window a BBS
/// caller would have been given.
const COLS: usize = 80;
const ROWS: usize = 20;

/// Obscura's default settle cap is five seconds; a door is viewed, so it waits
/// for one second and takes the page as it is then.
const SETTLE_SECONDS: &str = "1";

/// How long the whole fetch may take before the door gives up and says so.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Origin used when the paste's own URL cannot supply one (no `tile_render_meta`
/// caller, or a URL with no authority).
const FALLBACK_ORIGIN: &str = "http://127.0.0.1:18090";

// ---------------------------------------------------------------------------
// The tile ABI
// ---------------------------------------------------------------------------

/// A loaded tile is alive if ping returns 1. The pastebin refuses to register a
/// `.so` that does not answer.
#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

/// One-string entry point: the paste's own content, exactly as the older tiles
/// take it.
#[no_mangle]
pub unsafe extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    render_to_c(input, std::ptr::null())
}

/// Entry point with the paste's metadata: the door needs the paste's own URL to
/// know which server it is drawing and which paste it must not fetch.
#[no_mangle]
pub unsafe extern "C" fn tile_render_meta(
    input: *const c_char,
    meta: *const c_char,
) -> *mut c_char {
    render_to_c(input, meta)
}

#[no_mangle]
pub unsafe extern "C" fn tile_free_result(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

unsafe fn render_to_c(input: *const c_char, meta: *const c_char) -> *mut c_char {
    let content = if input.is_null() {
        String::new()
    } else {
        CStr::from_ptr(input).to_string_lossy().to_string()
    };
    let meta_json = if meta.is_null() {
        String::new()
    } else {
        CStr::from_ptr(meta).to_string_lossy().to_string()
    };
    let result = render(&content, &meta_json);
    CString::new(result)
        .unwrap_or_else(|_| CString::new(r#"{"error":"result contained a NUL"}"#).unwrap())
        .into_raw()
}

// ---------------------------------------------------------------------------
// What the paste asked for
// ---------------------------------------------------------------------------

/// The door a paste asked for: which page to render, and how wide to draw it.
struct Request {
    target: String,
    cols: usize,
    rows: usize,
    /// The paste reading the door, if the caller told us — used only to refuse
    /// rendering the door's own page.
    paste: Option<String>,
    origin: String,
}

/// A header-style line in the paste body (`URL: /tile/plugin/org_tile`), the
/// same `Key: value` shape a paste header uses. Kept forgiving: a paste that
/// writes no `URL:` gets the default page rather than an error, because a door
/// with nothing to say is still a door.
fn field<'a>(content: &'a str, name: &str) -> Option<&'a str> {
    content.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            let value = value.trim();
            if value.is_empty() {
                None
            } else {
                Some(value)
            }
        } else {
            None
        }
    })
}

fn request(content: &str, meta_json: &str) -> Request {
    let meta: serde_json::Value =
        serde_json::from_str(meta_json).unwrap_or(serde_json::Value::Null);
    let paste_url = meta
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let paste_id = meta
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // `Door: 100x30` widens the frame; a paste that asks for nothing gets the
    // terminal the door was written for.
    let (cols, rows) = field(content, "Door")
        .and_then(|spec| {
            let (c, r) = spec.split_once('x')?;
            Some((c.trim().parse().ok()?, r.trim().parse().ok()?))
        })
        .unwrap_or((COLS, ROWS));
    let cols = cols.clamp(40, 200);
    let rows = rows.clamp(8, 100);

    Request {
        target: field(content, "URL").unwrap_or(DEFAULT_URL).to_string(),
        cols,
        rows,
        origin: origin_of(&paste_url).unwrap_or_else(|| FALLBACK_ORIGIN.to_string()),
        paste: paste_id,
    }
}

/// `http://host:port` out of `http://host:port/paste/<id>` — the authority the
/// door should fetch from, so a door served under a base path still draws the
/// same server.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// The absolute URL the door renders. A target given as a path is resolved
/// against the paste's own server; a full URL is taken as written.
fn absolute(origin: &str, target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        target.to_string()
    } else if target.starts_with('/') {
        format!("{origin}{target}")
    } else {
        format!("{origin}/{target}")
    }
}

// ---------------------------------------------------------------------------
// The browser
// ---------------------------------------------------------------------------

/// Ask Obscura to render `url` and return its markdown dump.
///
/// The private-network switch is set here rather than left to the caller: the
/// door only ever names the server it is served from, and a door that cannot
/// see its own machine would be furniture.
fn dump(url: &str) -> Result<String, String> {
    let bin = std::env::var("OBSCURA_BIN").unwrap_or_else(|_| DEFAULT_OBSCURA.to_string());
    if !std::path::Path::new(&bin).exists() {
        return Err(format!(
            "no obscura at {bin} (set OBSCURA_BIN to the browser binary)"
        ));
    }

    let mut child = Command::new(&bin)
        .arg("fetch")
        .args(["--dump", "markdown"])
        .args(["--wait", SETTLE_SECONDS])
        .arg(url)
        .env("OBSCURA_ALLOW_PRIVATE_NETWORK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run {bin}: {e}"))?;

    // Both pipes are drained while the browser runs. Reading only after it
    // exits deadlocks the moment it fills a pipe buffer: the child blocks
    // writing, the parent blocks waiting, and the door reports a timeout for a
    // page that rendered in a second. That was the first bug this tile had.
    let mut stdout = child.stdout.take().ok_or("obscura has no stdout")?;
    let mut stderr = child.stderr.take().ok_or("obscura has no stderr")?;
    let out_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let err_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let started = Instant::now();
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > FETCH_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("waiting for obscura: {e}")),
        }
    }

    let text = out_reader.join().unwrap_or_default();
    let errors = err_reader.join().unwrap_or_default();
    let tail = errors.lines().last().unwrap_or("no output").trim().to_string();
    if timed_out {
        return Err(format!(
            "obscura did not finish {url} in {:?} (stderr: {tail})",
            FETCH_TIMEOUT
        ));
    }
    if text.trim().is_empty() {
        return Err(format!("obscura rendered nothing for {url} (stderr: {tail})"));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// The door
// ---------------------------------------------------------------------------

/// Drop everything a terminal cell cannot hold as one column: control
/// characters, emoji, accented text. A door is ASCII; keeping a glyph that
/// renders two cells wide would shift every column after it.
fn ascii(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .collect()
}

/// Resolve the markdown Obscura produced into lines a door can hold: headings
/// lose their hashes, links keep their text, table rows keep their cells.
fn door_lines(markdown: &str, width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut table: Vec<Vec<String>> = Vec::new();

    let flush = |table: &mut Vec<Vec<String>>, out: &mut Vec<String>| {
        if table.is_empty() {
            return;
        }
        out.extend(render_table(table, width));
        table.clear();
    };

    for (i, line) in markdown.lines().enumerate() {
        let line = line.trim_end();
        // A page opens with its own navigation. That chrome exists to move a
        // browser around, and three rows of twenty spent on it would push the
        // thing being shown out of the door.
        if i == 0 && line.contains("](/browse)") {
            continue;
        }
        if line.trim_start().starts_with('|') {
            let cells: Vec<String> = line
                .trim()
                .trim_matches('|')
                .split('|')
                .map(|c| collapse(&strip_markdown(c)))
                .collect();
            // A markdown table's second row is the `---` rule, not data.
            if cells.iter().all(|c| c.chars().all(|ch| ch == '-' || ch == ':')) {
                continue;
            }
            table.push(cells);
            continue;
        }
        flush(&mut table, &mut out);
        let line = collapse(&strip_markdown(line));
        if line.is_empty() {
            continue;
        }
        out.push(line);
    }
    flush(&mut table, &mut out);
    out
}

/// Markdown syntax removed, text kept: `### x` → `x`, `[a](b)` → `a`.
fn strip_markdown(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line.trim_start_matches('#').trim_start();
    while let Some(open) = rest.find('[') {
        let after = &rest[open..];
        let (label, tail) = match (after.find(']'), after.find('(')) {
            (Some(close), Some(paren)) if paren == close + 1 => {
                let label = &after[1..close];
                match after[paren..].find(')') {
                    Some(end) => (label, &after[paren + end + 1..]),
                    None => (&after[1..], ""),
                }
            }
            _ => {
                out.push_str(&rest[..open + 1]);
                rest = &after[1..];
                continue;
            }
        };
        out.push_str(&rest[..open]);
        out.push_str(label);
        rest = tail;
    }
    out.push_str(rest);
    out.replace(['*', '`'], "")
}

fn collapse(line: &str) -> String {
    ascii(line)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A markdown table as fixed columns that fit `COLS`-style widths: numbers
/// right-aligned, text left-aligned, one blank column between fields. A door
/// shows a table by lining it up, not by drawing pipes.
fn render_table(rows: &[Vec<String>], width: usize) -> Vec<String> {
    let columns = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if columns == 0 {
        return Vec::new();
    }
    let mut widths = vec![0usize; columns];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    // One space between columns; a table wider than the door loses the widest
    // column's padding rather than its content, and clips only as a last resort.
    let gap = 2;
    let fits = |w: &[usize]| w.iter().sum::<usize>() + gap * (w.len() - 1) <= width;
    let mut budget = width;
    if !fits(&widths) {
        let sum: usize = widths.iter().sum::<usize>() + gap * (columns - 1);
        if sum > budget {
            // Shrink proportionally, but never below the longest header word.
            for w in widths.iter_mut() {
                *w = (*w).min(24).max(6);
            }
            while !fits(&widths) {
                if let Some(widest) = widths
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, w)| **w)
                    .map(|(i, _)| i)
                {
                    if widths[widest] <= 6 {
                        break;
                    }
                    widths[widest] -= 1;
                }
            }
        }
    }
    budget = budget.min(width);

    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (i, width) in widths.iter().enumerate() {
                let cell = row.get(i).map(|c| c.as_str()).unwrap_or("");
                let numeric = !cell.is_empty() && cell.chars().all(|c| c.is_ascii_digit() || c == '.');
                if i > 0 {
                    line.push_str(&" ".repeat(gap));
                }
                if numeric {
                    line.push_str(&format!("{:>width$}", cell, width = width));
                } else {
                    line.push_str(&format!("{:<width$}", cell, width = width));
                }
            }
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|line| if line.chars().count() > budget { clip(&line, budget) } else { line })
        .collect()
}

/// Cut a line to `width` and mark that it was cut. A line that already fits is
/// returned untouched: the marker is information, and a marker on every line is
/// noise that makes a door look broken.
fn clip(line: &str, width: usize) -> String {
    if line.chars().count() <= width {
        return line.to_string();
    }
    let mut out: String = line.chars().take(width.saturating_sub(1)).collect();
    out.push('>');
    out
}

/// The frame itself: a border, a title line naming what is being looked at, a
/// rule, the page, and a bottom border — exactly `rows` rows of exactly `cols`
/// columns, so the door sits in a terminal window without reflowing.
fn frame(title: &str, lines: &[String], cols: usize, rows: usize) -> Vec<String> {
    let inner = cols.saturating_sub(2);
    let rule = format!("+{}+", "-".repeat(inner));
    let mut out = Vec::with_capacity(rows);
    out.push(rule.clone());
    out.push(format!("|{:<inner$}|", clip(title, inner), inner = inner));
    out.push(format!("+{}+", "-".repeat(inner)));

    let body_rows = rows.saturating_sub(4).max(1);
    let shown = lines.len().min(body_rows - usize::from(lines.len() > body_rows));
    for line in lines.iter().take(shown) {
        out.push(format!("| {:<width$}|", clip(line, inner.saturating_sub(1)), width = inner.saturating_sub(1)));
    }
    if lines.len() > body_rows {
        let more = format!("... {} more lines", lines.len() - shown);
        out.push(format!("| {:<width$}|", clip(&more, inner.saturating_sub(1)), width = inner.saturating_sub(1)));
    }
    while out.len() < rows - 1 {
        out.push(format!("|{}|", " ".repeat(inner)));
    }
    out.push(rule);
    out.truncate(rows.max(4));
    out
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// The tile's answer, as the JSON object the pastebin reads: `html` is the
/// card, and the rest is meta the page prints under it.
fn render(content: &str, meta_json: &str) -> String {
    let req = request(content, meta_json);
    let url = absolute(&req.origin, &req.target);

    // Refuse the one page that would make the door recursive. The door is part
    // of a paste's composition, so a paste that rendered itself through its own
    // door would fetch a page that fetches it again.
    if let Some(paste) = &req.paste {
        let own = format!("/paste/{paste}");
        if req.target == own || url.ends_with(&own) {
            return serde_json::json!({
                "html": format!(
                    "<div class=\"obscura-door\"><p class=\"door-note\">A door cannot render the paste that contains it (<code>{}</code>). Name another page with a <code>URL:</code> line.</p></div>",
                    html_escape(&own)
                ),
                "door": "refused",
            })
            .to_string();
        }
    }

    let started = Instant::now();
    let dumped = dump(&url);
    let took = started.elapsed().as_millis();

    let (lines, note) = match dumped {
        // Two columns of border and two of padding are not available to the
        // page, so the page is laid out to what is left.
        Ok(markdown) => (door_lines(&markdown, req.cols.saturating_sub(4)), None),
        Err(e) => (Vec::new(), Some(e)),
    };

    let title = format!(
        "obscura | {}x{} | {} | {}",
        req.cols,
        req.rows,
        req.target,
        match &note {
            None => format!("{took} ms"),
            Some(_) => "not rendered".to_string(),
        }
    );
    let body = if let Some(err) = &note {
        vec![format!("door could not open: {err}")]
    } else {
        lines.clone()
    };
    let framed = frame(&title, &body, req.cols, req.rows);
    let pre = framed.join("\n");

    let html = format!(
        "<div class=\"obscura-door\">{note}<pre class=\"ascii-door\" style=\"background:#0a0a0a;color:#33ff66;padding:10px;border-radius:4px;overflow:auto;line-height:1.15;font-size:13px;margin:8px 0\">{pre}</pre><p class=\"door-note\" style=\"color:#9aa4b2;font-size:0.8rem;margin:6px 0 0 0\">rendered by <code>obscura</code> from <a href=\"{url}\">{url}</a> &middot; {cols}x{rows} door &middot; {took} ms</p></div>",
        note = note
            .as_ref()
            .map(|e| format!("<p class=\"door-note\" style=\"color:#e84b3d\">{}</p>", html_escape(e)))
            .unwrap_or_default(),
        pre = html_escape(&pre),
        url = html_escape(&url),
        cols = req.cols,
        rows = req.rows,
        took = took,
    );

    serde_json::json!({
        "html": html,
        "door": format!("{}x{}", req.cols, req.rows),
        "url": url,
        "took_ms": took.to_string(),
        "lines": lines.len().to_string(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_names_its_page_and_its_door() {
        let req = request("URL: /tile/plugin/org_tile\nDoor: 100x30\n", "");
        assert_eq!(req.target, "/tile/plugin/org_tile");
        assert_eq!((req.cols, req.rows), (100, 30));
        assert_eq!(req.origin, FALLBACK_ORIGIN);
    }

    #[test]
    fn a_door_with_no_instructions_shows_the_activity_tile() {
        let req = request("just prose\n", "");
        assert_eq!(req.target, DEFAULT_URL);
        assert_eq!((req.cols, req.rows), (COLS, ROWS));
    }

    #[test]
    fn the_origin_comes_from_the_paste_url_not_from_a_constant() {
        let req = request(
            "",
            r#"{"id":"p1","url":"http://127.0.0.1:18090/paste/p1"}"#,
        );
        assert_eq!(req.origin, "http://127.0.0.1:18090");
        assert_eq!(absolute(&req.origin, "/tile/x"), "http://127.0.0.1:18090/tile/x");
        assert_eq!(origin_of("http://h:1/a/b").unwrap(), "http://h:1");
        assert_eq!(origin_of("not a url"), None);
    }

    #[test]
    fn markdown_becomes_door_lines_with_tables_lined_up() {
        let md = "[Home](/)[Tiles](/tiles)\n\n### Chroot activity\n\n| region | 1 h |\n|---|---|\n| kant/spool | 7 |\n| data/tmp | 103 |\n";
        let lines = door_lines(md, 76);
        assert!(lines.iter().any(|l| l == "Chroot activity"), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.starts_with("kant/spool") && l.trim_end().ends_with('7')),
            "{lines:?}"
        );
        // Numbers are right-aligned in their column, so 7 and 103 end together.
        let spool = lines.iter().find(|l| l.starts_with("kant/spool")).unwrap();
        let tmp = lines.iter().find(|l| l.starts_with("data/tmp")).unwrap();
        assert_eq!(spool.trim_end().len(), tmp.trim_end().len());
    }

    #[test]
    fn a_line_that_fits_is_not_marked_as_clipped() {
        assert_eq!(clip("short", 20), "short");
        assert_eq!(clip("exactly-twenty-chars", 20), "exactly-twenty-chars");
        assert_eq!(clip("this line is far too long for the door", 20), "this line is far to>");
    }

    #[test]
    fn the_frame_is_exactly_rows_by_cols() {
        let body: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        let framed = frame("obscura | 80x20 | /x | 12 ms", &body, 80, 20);
        assert_eq!(framed.len(), 20);
        for line in &framed {
            assert_eq!(line.chars().count(), 80, "{line:?}");
        }
        assert!(framed[3].contains("line 0"));
        assert!(
            framed.iter().any(|l| l.contains("more lines")),
            "a door that clips says it clipped"
        );
    }

    #[test]
    fn a_page_narrower_than_the_door_is_still_a_full_frame() {
        let framed = frame("t", &["one line".to_string()], 80, 20);
        assert_eq!(framed.len(), 20);
        assert!(framed[4..19].iter().all(|l| l.trim() == "|" || l.trim().is_empty() || l.starts_with('|')));
    }

    #[test]
    fn non_ascii_is_dropped_rather_than_counted_wrong() {
        let lines = door_lines("## \u{1F9EC} Chroot activity\n\ncaf\u{e9} \u{2014} ok", 76);
        assert!(lines.iter().any(|l| l == "Chroot activity"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "caf ok"), "{lines:?}");
    }

    #[test]
    fn a_door_refuses_the_paste_that_contains_it() {
        let meta = r#"{"id":"p1","url":"http://127.0.0.1:18090/paste/p1"}"#;
        let out = render("URL: /paste/p1\n", meta);
        assert!(out.contains("cannot render the paste that contains it"), "{out}");
    }

    #[test]
    fn a_missing_browser_is_a_sentence_not_a_panic() {
        // Point at something that is not there; the door must still render.
        let meta = r#"{"id":"p2","url":"http://127.0.0.1:18090/paste/p2"}"#;
        std::env::set_var("OBSCURA_BIN", "/nonexistent/obscura-for-tests");
        let out = render("URL: /tile/plugin/org_tile\n", meta);
        std::env::remove_var("OBSCURA_BIN");
        assert!(out.contains("no obscura at"), "{out}");
        assert!(out.contains("ascii-door"), "{out}");
    }
}
