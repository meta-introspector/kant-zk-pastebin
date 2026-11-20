//! Door rendering: a page laid out into a fixed ASCII frame.
//!
//! A door is what a BBS caller got when the board handed them to another
//! service: a fixed window, 80 columns by 20 rows, through which a program you
//! do not own showed you something. This crate is the window. It takes a URL,
//! asks one of two renderers for the page, lays the answer out, and frames it
//! so every row is the same width and nothing reflows when it is put in a
//! terminal or a `<pre>`.
//!
//! Two renderers, one window:
//!
//! * `browser` — the Obscura browser (an external binary; `OBSCURA_BIN`) is
//!   asked for its markdown dump. This is the renderer that sees a page the way
//!   a browser does, so its answer is the door's content even when it disagrees
//!   with the page's own HTML.
//! * `source` — plain HTTP over a socket, then the HTML reduced to the same
//!   markdown shape. No browser, no process, no TLS, so it reads pages on this
//!   machine fast; it is the renderer used when a page is being looked at from
//!   inside the server that serves it.
//!
//! The geometry, the markdown reduction and the two fetchers live together
//! here because the `.so` tile plugin and the pastebin process draw the same
//! door: `tiles/obscura-door` is this crate behind the tile ABI, and
//! `/door` is this crate behind an HTTP route. A second frame implementation
//! would be a second set of off-by-one bugs.
//!
//! The frame is ASCII on purpose. A wide glyph is two terminal cells, so one
//! emoji would shift every column after it and the border would stop lining up.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The window a door was written for: a BBS terminal.
pub const COLS: usize = 80;
pub const ROWS: usize = 20;

/// Where the browser lives unless `OBSCURA_BIN` says otherwise. The onboarding
/// worktree keeps the release binary in `dist/`; a deployment points this at
/// wherever the package puts it.
pub const DEFAULT_OBSCURA: &str = "/mnt/data1/time-2026/11-nov/20/obscura/dist/obscura";

/// Obscura's default settle cap is five seconds; a door is being looked at, so
/// it waits one second and takes the page as it is then.
const SETTLE_SECONDS: &str = "1";

/// How long the whole browser fetch may take before the door gives up and says
/// so instead of leaving a request hanging.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a socket read may take. A page on this machine answers in
/// milliseconds; ten seconds is a broken page, not a slow one.
const SOURCE_TIMEOUT: Duration = Duration::from_secs(10);

const MIN_COLS: usize = 40;
const MAX_COLS: usize = 200;
const MIN_ROWS: usize = 8;
const MAX_ROWS: usize = 100;

/// How far into a page a door will look. Far past any page this server has, but
/// a ceiling keeps `?skip=` from being a way to ask for arithmetic on nonsense.
const MAX_SKIP: usize = 1_000_000;

// ---------------------------------------------------------------------------
// What the door was asked to show
// ---------------------------------------------------------------------------

/// Which renderer turns a URL into text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    /// The Obscura browser, through its markdown dump.
    Browser,
    /// Plain HTTP plus an HTML-to-markdown reduction.
    Source,
}

impl Renderer {
    /// The names a door spec may use. Forgiving on purpose: a paste written by
    /// hand says `obscura`, a query string says `browser`, and both mean the
    /// same thing.
    pub fn parse(text: &str) -> Option<Renderer> {
        match text.trim().to_ascii_lowercase().as_str() {
            "browser" | "obscura" | "headless" => Some(Renderer::Browser),
            "source" | "html" | "http" | "plain" | "socket" => Some(Renderer::Source),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Renderer::Browser => "obscura",
            Renderer::Source => "source",
        }
    }
}

/// A door as asked for: which page, how big, through what.
#[derive(Clone, Debug)]
pub struct Spec {
    pub target: String,
    pub cols: usize,
    pub rows: usize,
    pub renderer: Renderer,
    /// Lines of the page to drop before the window starts. A page longer than a
    /// door is read a window at a time; without this the only part of a long
    /// page anyone can see is its top.
    pub skip: usize,
    /// The server the target lives on (`http://host:port`). A target written as
    /// a path is resolved against it, so a door served behind a proxy draws the
    /// same server it was opened from.
    pub origin: String,
    /// The paste reading the door, if any. Used only to refuse a door that
    /// would render the paste containing it.
    pub paste: Option<String>,
}

impl Spec {
    pub fn new(origin: &str, target: &str) -> Spec {
        Spec {
            target: target.to_string(),
            cols: COLS,
            rows: ROWS,
            renderer: Renderer::Browser,
            skip: 0,
            origin: origin.to_string(),
            paste: None,
        }
    }

    /// A door named by `Key: value` lines in a paste — `URL:`, `Door: 100x30`,
    /// `Renderer: source`, `From: 41`. This is the shape a paste header already
    /// has, so a door spec does not need a second syntax to be readable.
    pub fn from_fields(
        content: &str,
        origin: &str,
        paste: Option<&str>,
        default_target: &str,
    ) -> Spec {
        let mut spec = Spec::new(origin, default_target);
        spec.paste = paste.map(str::to_string);
        for line in content.lines() {
            if let Some((key, value)) = line.split_once(':') {
                spec.set(key, value);
            }
        }
        spec
    }

    /// A door named by a query string (`?url=/tiles&cols=100&rows=30`). Same
    /// keys as the paste fields, plus `width`/`height` spellings.
    pub fn from_query(pairs: &[(String, String)], origin: &str, paste: Option<&str>) -> Spec {
        let mut spec = Spec::new(origin, "/");
        spec.paste = paste.map(str::to_string);
        for (key, value) in pairs {
            spec.set(key, value);
        }
        spec
    }

    /// Apply one key. Returns whether the key was one a door understands, so a
    /// caller can tell `?cols=90` from `?colour=red`.
    pub fn set(&mut self, key: &str, value: &str) -> bool {
        let value = value.trim();
        if value.is_empty() {
            return false;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "url" | "target" | "door-url" => {
                self.target = value.to_string();
                true
            }
            // `Door: 100x30` — a door spec in one value, the way a paste names
            // its window.
            "door" => match value.split_once('x').and_then(|(c, r)| {
                Some((c.trim().parse::<usize>().ok()?, r.trim().parse::<usize>().ok()?))
            }) {
                Some((cols, rows)) => {
                    self.cols = cols.clamp(MIN_COLS, MAX_COLS);
                    self.rows = rows.clamp(MIN_ROWS, MAX_ROWS);
                    true
                }
                None => false,
            },
            "cols" | "width" => match value.parse::<usize>() {
                Ok(cols) => {
                    self.cols = cols.clamp(MIN_COLS, MAX_COLS);
                    true
                }
                Err(_) => false,
            },
            "rows" | "height" => match value.parse::<usize>() {
                Ok(rows) => {
                    self.rows = rows.clamp(MIN_ROWS, MAX_ROWS);
                    true
                }
                Err(_) => false,
            },
            // Where in the page the window starts. `Skip`/`Offset` count lines
            // already shown — the number a frame's `... N more lines` gives
            // you; `From`/`Line` is the line number a person would say out
            // loud, counting from one. Both, because a reader who just saw
            // "20 more lines" has a count, not a line number.
            "skip" | "offset" | "door-skip" => match value.parse::<usize>() {
                Ok(skip) => {
                    self.skip = skip.min(MAX_SKIP);
                    true
                }
                Err(_) => false,
            },
            "from" | "line" | "door-from" => match value.parse::<usize>() {
                Ok(line) if line > 0 => {
                    self.skip = (line - 1).min(MAX_SKIP);
                    true
                }
                _ => false,
            },
            "renderer" | "door-renderer" => match Renderer::parse(value) {
                Some(renderer) => {
                    self.renderer = renderer;
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    /// The absolute URL this door draws.
    pub fn url(&self) -> String {
        absolute(&self.origin, &self.target)
    }

    /// The path part of the target, without query or fragment.
    pub fn path(&self) -> String {
        let rest = match self.target.split_once("://") {
            Some((_, rest)) => rest,
            None => return self.target.split(['?', '#']).next().unwrap_or("/").to_string(),
        };
        match rest.find('/') {
            Some(i) => rest[i..].split(['?', '#']).next().unwrap_or("/").to_string(),
            None => "/".to_string(),
        }
    }

    /// Why this door must not be rendered, if it must not be.
    ///
    /// Two refusals, both about recursion: a paste that contains the door
    /// cannot be what the door shows, and the door page itself cannot be what a
    /// door shows, because rendering `/door` starts another door.
    pub fn refusal(&self) -> Option<String> {
        let path = self.path();
        if path == "/door" || path.starts_with("/door/") || path.starts_with("/door?") {
            return Some(format!(
                "a door cannot render the door page itself ({}): that would open a door inside a door",
                path
            ));
        }
        if let Some(paste) = &self.paste {
            let own = format!("/paste/{paste}");
            if path == own {
                return Some(format!(
                    "a door cannot render the paste that contains it ({own}); name another page with a URL: line"
                ));
            }
        }
        None
    }
}

/// `http://host:port` out of `http://host:port/paste/<id>`.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// The absolute URL a target names: a path is resolved against `origin`, a full
/// URL is taken as written.
pub fn absolute(origin: &str, target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        target.to_string()
    } else if target.starts_with('/') {
        format!("{origin}{target}")
    } else {
        format!("{origin}/{target}")
    }
}

// ---------------------------------------------------------------------------
// A rendered door
// ---------------------------------------------------------------------------

/// The door after rendering: the frame, and how it was made.
#[derive(Clone, Debug)]
pub struct Door {
    pub spec: Spec,
    pub url: String,
    pub cols: usize,
    pub rows: usize,
    /// Exactly `rows` strings of exactly `cols` columns.
    pub frame: Vec<String>,
    /// How many lines the page had before the frame clipped it.
    pub lines: usize,
    pub took_ms: u128,
    pub error: Option<String>,
}

impl Door {
    pub fn text(&self) -> String {
        self.frame.join("\n")
    }

    pub fn renderer(&self) -> &'static str {
        self.spec.renderer.name()
    }

    /// The frame's title row, trimmed of its border and padding.
    pub fn title(&self) -> String {
        self.frame
            .get(1)
            .map(|line| line.trim_matches('|').trim().to_string())
            .unwrap_or_default()
    }

    pub fn lines(&self) -> usize {
        self.lines
    }

    /// The door as a card the pastebin can put on a page. Same markup the tile
    /// plugin has always returned, now produced in one place.
    pub fn html(&self) -> String {
        let pre = html_escape(&self.text());
        let note = self
            .error
            .as_ref()
            .map(|e| {
                format!(
                    "<p class=\"door-note\" style=\"color:#e84b3d;margin:6px 0\">{}</p>",
                    html_escape(e)
                )
            })
            .unwrap_or_default();
        format!(
            "<div class=\"door-frame\">{note}<pre class=\"ascii-door\" style=\"background:#0a0a0a;color:#33ff66;padding:10px;border-radius:4px;overflow:auto;line-height:1.15;font-size:13px;margin:8px 0\">{pre}</pre><p class=\"door-note\" style=\"color:#9aa4b2;font-size:0.8rem;margin:6px 0 0 0\">rendered by <code>{renderer}</code> from <a href=\"{url}\">{url}</a> &middot; {cols}x{rows} door &middot; {took} ms</p></div>",
            note = note,
            pre = pre,
            renderer = html_escape(self.renderer()),
            url = html_escape(&self.url),
            cols = self.cols,
            rows = self.rows,
            took = self.took_ms,
        )
    }
}

/// Render a door: refuse what must not be rendered, ask the renderer, frame the
/// answer. Never fails — an error is a door with a sentence in it, because a
/// door that shows nothing is indistinguishable from a dead one.
pub fn render(spec: &Spec) -> Door {
    render_keeping_text(spec).0
}

/// A door and the page text it was drawn from.
///
/// A client that shows a frame and then lets the reader follow a link needs the
/// text as well as the frame, and fetching the page twice would be two chances
/// to see different pages. The API returns the text; the TUI keeps it. Both get
/// it from the same place the server does, so a client cannot draw a door from
/// something the server would not have drawn.
pub fn render_keeping_text(spec: &Spec) -> (Door, String) {
    let url = spec.url();
    if let Some(why) = spec.refusal() {
        return (compose_error(spec, url, &why, 0), String::new());
    }
    let started = Instant::now();
    let dumped = match spec.renderer {
        Renderer::Browser => dump_browser(&url),
        Renderer::Source => dump_source(&url),
    };
    let took = started.elapsed().as_millis();
    match dumped {
        Ok(text) => {
            let door = compose(spec, url, &text, took);
            (door, text)
        }
        Err(e) => (compose_error(spec, url, &e, took), String::new()),
    }
}

/// Lay text out into a door. Two columns of border and two of padding are not
/// available to the page, so it is laid out to `cols - 4`.
pub fn compose(spec: &Spec, url: String, text: &str, took_ms: u128) -> Door {
    let lines = door_lines(text, spec.cols.saturating_sub(4));
    let body = window(&lines, spec.skip);
    let title = title_line(spec, took_ms, false);
    let framed = frame(&title, &body, spec.cols, spec.rows);
    Door {
        spec: spec.clone(),
        url,
        cols: spec.cols,
        rows: spec.rows,
        frame: framed,
        lines: lines.len(),
        took_ms,
        error: None,
    }
}

/// The rows a door starting at `skip` shows, out of a page of `lines`.
///
/// A window that starts below the top says so with a marker row — the mirror
/// of the `... N more lines` the frame puts at the bottom, so a door in the
/// middle of a page reads as being in the middle rather than as a page that
/// starts mid-sentence. A skip past the end is not an error: it is a door with
/// one sentence saying how long the page actually is.
pub fn window(lines: &[String], skip: usize) -> Vec<String> {
    let start = skip.min(lines.len());
    let mut body = Vec::new();
    if start > 0 {
        body.push(format!("... {start} earlier lines"));
    }
    if start == lines.len() {
        // The line asked for, not the clamped one: "nothing at line 3" for a
        // request for line 501 would be a door arguing with its reader.
        body.push(format!(
            "nothing at line {}: the page is {} line(s) long",
            skip + 1,
            lines.len()
        ));
    } else {
        body.extend(lines[start..].iter().cloned());
    }
    body
}

/// A door that could not be opened. The frame is still a frame: the error is
/// the body, and the title says it was not rendered.
pub fn compose_error(spec: &Spec, url: String, why: &str, took_ms: u128) -> Door {
    let lines = vec![format!("door could not open: {why}")];
    let title = title_line(spec, took_ms, true);
    let framed = frame(&title, &lines, spec.cols, spec.rows);
    Door {
        spec: spec.clone(),
        url,
        cols: spec.cols,
        rows: spec.rows,
        frame: framed,
        lines: 0,
        took_ms,
        error: Some(why.to_string()),
    }
}

fn title_line(spec: &Spec, took_ms: u128, failed: bool) -> String {
    format!(
        "{} | {}x{} | {} | {}",
        spec.renderer.name(),
        spec.cols,
        spec.rows,
        spec.target,
        if failed {
            "not rendered".to_string()
        } else {
            format!("{took_ms} ms")
        }
    )
}

// ---------------------------------------------------------------------------
// The browser renderer
// ---------------------------------------------------------------------------

/// Ask Obscura to render `url` and return its markdown dump.
///
/// The private-network switch is set here rather than left to the caller: the
/// door only ever names the server it is served from, and a door that cannot
/// see its own machine would be furniture.
pub fn dump_browser(url: &str) -> Result<String, String> {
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
    // page that rendered in a second.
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
// The source renderer
// ---------------------------------------------------------------------------

/// The page a renderer hands to `compose`: an HTML body reduced to markdown,
/// anything else taken as it is.
///
/// Shared by the socket renderer and the local runtimes — the `door` binary and
/// the wasm module — so a page laid out in a terminal, a page laid out in a
/// browser, and a page drawn from bytes a caller already had all go through the
/// same reduction. Given the same content type and body, they cannot draw
/// different doors.
pub fn page_text(content_type: &str, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body).to_string();
    if content_type.to_ascii_lowercase().contains("html") {
        html_to_markdown(&text)
    } else {
        text
    }
}

/// Fetch `url` over plain HTTP and reduce the page to the same markdown shape
/// the browser renderer produces.
///
/// Deliberately small: one request per page, `Connection: close`, a read
/// timeout, and chunked decoding for the framing actix uses. No TLS, because
/// this renderer exists to look at pages on this machine and a browser is the
/// right tool for the open web.
pub fn dump_source(url: &str) -> Result<String, String> {
    let mut url = url.to_string();
    for _ in 0..4 {
        let (status, headers, body) = http_get(&url)?;
        if (300..400).contains(&status) {
            if let Some(location) = header(&headers, "location") {
                url = join_url(&url, &location);
                continue;
            }
        }
        if !(200..300).contains(&status) {
            return Err(format!("{url} answered HTTP {status}"));
        }
        let content_type = header(&headers, "content-type").unwrap_or_default();
        return Ok(page_text(&content_type, &body));
    }
    Err(format!("too many redirects from {url}"))
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.as_str() == name)
        .map(|(_, v)| v.clone())
}

fn join_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let (scheme, rest) = match base.split_once("://") {
        Some(parts) => parts,
        None => return location.to_string(),
    };
    let authority = rest.split('/').next().unwrap_or("");
    if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        format!("{scheme}://{authority}/{location}")
    }
}

fn http_get(url: &str) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let rest = match url.strip_prefix("http://") {
        Some(rest) => rest,
        None if url.starts_with("https://") => {
            return Err(format!(
                "the source renderer speaks plain HTTP; {url} is https, so ask for renderer=browser"
            ))
        }
        None => return Err(format!("not an http URL: {url}")),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (
            host,
            port.parse::<u16>()
                .map_err(|e| format!("bad port in {authority}: {e}"))?,
        ),
        _ => (authority, 80),
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host} has no address"))?;
    let mut stream = TcpStream::connect_timeout(&addr, SOURCE_TIMEOUT)
        .map_err(|e| format!("cannot reach {authority}: {e}"))?;
    stream
        .set_read_timeout(Some(SOURCE_TIMEOUT))
        .map_err(|e| format!("cannot set a read timeout on {authority}: {e}"))?;
    stream
        .set_write_timeout(Some(SOURCE_TIMEOUT))
        .map_err(|e| format!("cannot set a write timeout on {authority}: {e}"))?;

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: kant-door/0.1\r\nAccept: text/html, text/plain\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("sending the request to {authority}: {e}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("reading {url}: {e}"))?;
    parse_response(&raw).map_err(|e| format!("{url}: {e}"))
}

fn parse_response(raw: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("the response had no header terminator")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = &raw[split + 4..];

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {status_line}"))?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        decode_chunked(body)
    } else {
        body.to_vec()
    };
    Ok((status, headers, body))
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let line_end = match rest.windows(2).position(|w| w == b"\r\n") {
            Some(i) => i,
            None => break,
        };
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_text, 16) {
            Ok(size) => size,
            Err(_) => break,
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(rest.len());
        out.extend_from_slice(&rest[..take]);
        rest = if rest.len() >= size + 2 {
            &rest[size + 2..]
        } else {
            &[]
        };
    }
    out
}

/// HTML reduced to the lines a door can hold: headings, table rows, list
/// items, text. Scripts, styles and the document head are dropped — a page's
/// JavaScript is not part of what it shows.
pub fn html_to_markdown(html: &str) -> String {
    let html = match (html.find("<body"), html.rfind("</body>")) {
        (Some(start), Some(end)) if start < end => &html[start..end],
        _ => html,
    };

    let mut out = String::with_capacity(html.len() / 2);
    let mut skip_until: Option<String> = None;
    // Open anchors, as their destinations: `[text](href)` is the one piece of
    // markdown that survives into the text, so a client can follow a link
    // (`links`). `door_lines` strips it back to the text, so a frame is unchanged.
    let mut open_links: Vec<String> = Vec::new();
    let mut rest = html;

    while let Some(lt) = rest.find('<') {
        let text = &rest[..lt];
        if skip_until.is_none() {
            out.push_str(&decode_entities(text));
        }
        let after = &rest[lt..];

        // Comments are not content, and their insides may contain `<` or `>`.
        if after.starts_with("<!--") {
            match after.find("-->") {
                Some(end) => rest = &after[end + 3..],
                None => break,
            }
            continue;
        }

        let gt = match after.find('>') {
            Some(gt) => gt,
            None => break,
        };
        let raw_tag = &after[1..gt];
        rest = &after[gt + 1..];

        let closing = raw_tag.trim_start().starts_with('/');
        let tag = raw_tag.trim_start_matches('/').trim();
        let name = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();

        if let Some(skipping) = skip_until.clone() {
            if closing && name == skipping {
                skip_until = None;
            }
            continue;
        }

        match name.as_str() {
            "script" | "style" | "noscript" | "template" if !closing => {
                skip_until = Some(name.clone());
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if !closing => {
                let level = name[1..].parse::<usize>().unwrap_or(2).clamp(1, 6);
                out.push('\n');
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
            "a" if closing => {
                if let Some(href) = open_links.pop() {
                    out.push_str("](");
                    out.push_str(&href);
                    out.push(')');
                }
            }
            "a" => {
                match attribute(tag, "href").filter(|href| navigable(href)) {
                    Some(href) => {
                        out.push('[');
                        open_links.push(href);
                    }
                    // A link to a fragment or a mail address keeps its text and
                    // loses its destination, as every other dropped attribute.
                    None => {}
                }
            }
            "td" | "th" if !closing => {
                out.push_str(" | ");
            }
            // A row closes with the trailing pipe, so a row is `| a | b |` —
            // the markdown table row a browser dump would have.
            "tr" if closing => {
                out.push_str(" |\n");
            }
            "tr" | "li" | "p" | "div" | "section" | "article" | "header" | "footer"
            | "nav" | "ul" | "ol" | "dl" | "dt" | "dd" | "table" | "thead" | "tbody"
            | "form" | "fieldset" | "figure" | "figcaption" | "blockquote" | "pre"
            | "hr" | "br" => {
                if name == "li" && !closing {
                    out.push_str("\n- ");
                } else {
                    out.push('\n');
                }
            }
            _ => {}
        }
    }
    if skip_until.is_none() {
        out.push_str(&decode_entities(rest));
    }
    out
}

/// The path of a link, absolute or root-relative, without its query.
fn path_of(href: &str) -> &str {
    let href = match href.find("://") {
        Some(scheme) => {
            let after = &href[scheme + 3..];
            match after.find('/') {
                Some(slash) => &after[slash..],
                None => "/",
            }
        }
        None => href,
    };
    href.split(['?', '#']).next().unwrap_or(href)
}

/// Whether a destination is a page a door could be opened on.
fn navigable(href: &str) -> bool {
    !href.is_empty()
        && !href.starts_with('#')
        && !href.starts_with("mailto:")
        && !href.starts_with("javascript:")
}

/// One attribute's value from a tag's text, quoted or not.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(at) = rest.find(name) {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + name.len()..];
        let separated = before.map_or(true, |c| c.is_whitespace());
        if separated {
            let after = after.trim_start();
            if let Some(value) = after.strip_prefix('=') {
                let value = value.trim_start();
                let value = match value.chars().next() {
                    Some(quote @ ('"' | '\'')) => {
                        let body = &value[1..];
                        match body.split_once(quote) {
                            Some((inner, _)) => inner.to_string(),
                            None => body.to_string(),
                        }
                    }
                    _ => value
                        .split(|c: char| c.is_whitespace() || c == '>')
                        .next()
                        .unwrap_or("")
                        .to_string(),
                };
                return Some(decode_entities(&value));
            }
        }
        rest = after;
    }
    None
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let end = after.find(';').filter(|i| *i <= 10);
        let (decoded, consumed) = match end {
            Some(semi) => {
                let entity = &after[1..semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                match decoded {
                    Some(c) => (Some(c), semi + 1),
                    None => (None, 1),
                }
            }
            None => (None, 1),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &after[consumed..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// The frame
// ---------------------------------------------------------------------------

/// Drop everything a terminal cell cannot hold as one column: control
/// characters, emoji, accented text. A door is ASCII; keeping a glyph that
/// renders two cells wide would shift every column after it.
pub fn ascii(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .collect()
}

/// Resolve markdown into lines a door can hold: headings lose their hashes,
/// links keep their text, table rows keep their cells.
pub fn door_lines(markdown: &str, width: usize) -> Vec<String> {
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
        // browser around, and rows spent on it would push the thing being shown
        // out of the door.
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
            if cells
                .iter()
                .all(|c| c.chars().all(|ch| ch == '-' || ch == ':'))
            {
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

/// A table as fixed columns that fit the door: numbers right-aligned, text
/// left-aligned, two spaces between fields. A door shows a table by lining it
/// up, not by drawing pipes.
/// The links a page offers, in the order a reader meets them: markdown
/// destinations, absolute URLs, and root-relative paths.
///
/// A frame keeps the text of a link and drops the destination, which is right
/// for reading and useless for navigating. This is what a client uses to put
/// the destinations back — the TUI's `l`, the API's `links` — so that following
/// a link does not mean re-reading the page's HTML.
pub fn links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: &str| {
        let candidate = candidate
            .trim()
            .trim_end_matches(['.', ',', ')', ':', ';']);
        // A fragment is not a page, and a mail link is not a door. Nor is a
        // path with a placeholder in it (`/plugin/<tile>/<paste id>` in prose):
        // offering that as a link would be offering a 404.
        if candidate.len() < 2
            || candidate.starts_with('#')
            || candidate.starts_with("mailto:")
            || candidate.contains(['<', '>', '*', '{', '}'])
        {
            return;
        }
        let navigable = candidate.starts_with("http://")
            || candidate.starts_with("https://")
            || (candidate.starts_with('/') && !candidate.starts_with("//"));
        // A door cannot render the door page itself — that is a door inside a
        // door, and `Spec::refusal` says so — so it is not offered as somewhere
        // to go. Every page of this server links to it.
        let path = path_of(candidate);
        if navigable && path != "/door" && !out.iter().any(|existing| existing == candidate) {
            out.push(candidate.to_string());
        }
    };

    for line in text.lines() {
        // Markdown links: the destination is the half worth keeping.
        let mut rest = line;
        while let Some((_, after)) = rest.split_once("](") {
            match after.split_once(')') {
                Some((dest, tail)) => {
                    push(dest);
                    rest = tail;
                }
                None => break,
            }
        }
        // Bare URLs and paths, without the punctuation prose wraps them in.
        for word in line.split_whitespace() {
            let word = word.trim_matches(|c: char| "()[]<>{}\"',".contains(c));
            push(word);
        }
    }
    out
}

pub fn render_table(rows: &[Vec<String>], width: usize) -> Vec<String> {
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

    // One blank column between fields; a table wider than the door loses
    // padding before it loses content, and clips only as a last resort.
    let gap = 2;
    let fits = |w: &[usize]| w.iter().sum::<usize>() + gap * (w.len() - 1) <= width;
    if !fits(&widths) {
        for w in widths.iter_mut() {
            *w = (*w).min(24).max(6);
        }
        while !fits(&widths) {
            let widest = widths
                .iter()
                .enumerate()
                .max_by_key(|(_, w)| **w)
                .map(|(i, _)| i);
            match widest {
                Some(i) if widths[i] > 6 => widths[i] -= 1,
                _ => break,
            }
        }
    }

    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (i, width) in widths.iter().enumerate() {
                let cell = row.get(i).map(|c| c.as_str()).unwrap_or("");
                let numeric =
                    !cell.is_empty() && cell.chars().all(|c| c.is_ascii_digit() || c == '.');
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
        .map(|line| if line.chars().count() > width { clip(&line, width) } else { line })
        .collect()
}

/// Cut a line to `width` and mark that it was cut. A line that already fits is
/// returned untouched: the marker is information, and a marker on every line is
/// noise that makes a door look broken.
pub fn clip(line: &str, width: usize) -> String {
    if line.chars().count() <= width {
        return line.to_string();
    }
    let mut out: String = line.chars().take(width.saturating_sub(1)).collect();
    out.push('>');
    out
}

/// The frame itself: a border, a title line naming what is being looked at and
/// how, a rule, the page, and a bottom border — exactly `rows` rows of exactly
/// `cols` columns, so the door sits in a terminal window without reflowing.
pub fn frame(title: &str, lines: &[String], cols: usize, rows: usize) -> Vec<String> {
    let cols = cols.max(4);
    let rows = rows.max(4);
    let inner = cols - 2;
    let rule = format!("+{}+", "-".repeat(inner));
    let mut out = Vec::with_capacity(rows);
    out.push(rule.clone());
    out.push(format!("|{:<inner$}|", clip(title, inner), inner = inner));
    out.push(format!("+{}+", "-".repeat(inner)));

    let body_rows = rows.saturating_sub(4).max(1);
    let shown = lines.len().min(body_rows - usize::from(lines.len() > body_rows));
    for line in lines.iter().take(shown) {
        out.push(format!(
            "| {:<width$}|",
            clip(line, inner.saturating_sub(1)),
            width = inner.saturating_sub(1)
        ));
    }
    if lines.len() > body_rows {
        let more = format!("... {} more lines", lines.len() - shown);
        out.push(format!(
            "| {:<width$}|",
            clip(&more, inner.saturating_sub(1)),
            width = inner.saturating_sub(1)
        ));
    }
    while out.len() < rows - 1 {
        out.push(format!("|{}|", " ".repeat(inner)));
    }
    out.push(rule);
    out.truncate(rows);
    out
}

pub fn html_escape(text: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_names_its_page_and_its_door() {
        let spec = Spec::from_fields("URL: /tile/plugin/org_tile\nDoor: 100x30\n", "http://h:1", None, "/");
        assert_eq!(spec.target, "/tile/plugin/org_tile");
        assert_eq!((spec.cols, spec.rows), (100, 30));
        assert_eq!(spec.renderer, Renderer::Browser);
        assert_eq!(spec.url(), "http://h:1/tile/plugin/org_tile");
    }

    #[test]
    fn a_door_with_no_instructions_gets_the_callers_default() {
        let spec = Spec::from_fields("just prose\n", "http://h:1", None, "/tiles");
        assert_eq!(spec.target, "/tiles");
        assert_eq!((spec.cols, spec.rows), (COLS, ROWS));
        assert_eq!(spec.url(), "http://h:1/tiles");
    }

    #[test]
    fn a_query_builds_the_same_spec_as_paste_fields() {
        let pairs = vec![
            ("url".to_string(), "/paste/abc".to_string()),
            ("cols".to_string(), "100".to_string()),
            ("rows".to_string(), "30".to_string()),
            ("renderer".to_string(), "source".to_string()),
        ];
        let spec = Spec::from_query(&pairs, "http://h:1", None);
        assert_eq!(spec.target, "/paste/abc");
        assert_eq!((spec.cols, spec.rows), (100, 30));
        assert_eq!(spec.renderer, Renderer::Source);
        assert_eq!(spec.url(), "http://h:1/paste/abc");

        // A size clamps to something a terminal can hold.
        let mut small = Spec::new("http://h:1", "/");
        assert!(small.set("door", "1x999"));
        assert_eq!((small.cols, small.rows), (MIN_COLS, MAX_ROWS));
        assert!(!small.set("colour", "red"));
    }

    #[test]
    fn the_origin_comes_from_the_paste_url_not_from_a_constant() {
        assert_eq!(origin_of("http://h:1/a/b").unwrap(), "http://h:1");
        assert_eq!(origin_of("not a url"), None);
        assert_eq!(absolute("http://h:1", "/x"), "http://h:1/x");
        assert_eq!(absolute("http://h:1", "x"), "http://h:1/x");
        assert_eq!(absolute("http://h:1", "https://other/y"), "https://other/y");
    }

    #[test]
    fn a_door_refuses_the_paste_that_contains_it() {
        let spec = Spec::from_fields(
            "URL: /paste/p1\n",
            "http://h:1",
            Some("p1"),
            "/",
        );
        assert!(spec.refusal().unwrap().contains("cannot render the paste that contains it"));
    }

    #[test]
    fn a_door_refuses_the_door_page_so_it_cannot_recurse() {
        let spec = Spec::new("http://127.0.0.1:18090", "/door?url=/tiles");
        assert!(spec.refusal().unwrap().contains("door inside a door"));
        let spec = Spec::new("http://127.0.0.1:18090", "http://127.0.0.1:18090/door");
        assert!(spec.refusal().is_some());
        assert_eq!(spec.path(), "/door");
        let spec = Spec::new("http://127.0.0.1:18090", "/doors-are-fine");
        assert!(spec.refusal().is_none());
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
        let spool = lines.iter().find(|l| l.starts_with("kant/spool")).unwrap();
        let tmp = lines.iter().find(|l| l.starts_with("data/tmp")).unwrap();
        assert_eq!(spool.trim_end().len(), tmp.trim_end().len());
    }

    #[test]
    fn a_line_that_fits_is_not_marked_as_clipped() {
        assert_eq!(clip("short", 20), "short");
        assert_eq!(clip("exactly-twenty-chars", 20), "exactly-twenty-chars");
        assert_eq!(
            clip("this line is far too long for the door", 20),
            "this line is far to>"
        );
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
        assert!(framed[4..19].iter().all(|l| l.starts_with('|')));
    }

    #[test]
    fn non_ascii_is_dropped_rather_than_counted_wrong() {
        let lines = door_lines("## \u{1F9EC} Chroot activity\n\ncaf\u{e9} \u{2014} ok", 76);
        assert!(lines.iter().any(|l| l == "Chroot activity"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "caf ok"), "{lines:?}");
    }

    #[test]
    fn html_becomes_the_same_markdown_a_browser_would_dump() {
        let html = "<html><head><title>Tiles</title><style>body{color:red}</style></head>\
<body><nav><a href=\"/\">Home</a> <a href=\"/browse\">Browse</a></nav>\
<h1>Tiles &amp; doors</h1>\
<p>Each tile renders a paste.</p>\
<table><tr><th>tile</th><th>targets</th></tr><tr><td>org_tile</td><td>native</td></tr></table>\
<script>var secret = 1;</script></body></html>";
        let md = html_to_markdown(html);
        assert!(md.contains("# Tiles & doors"), "{md}");
        assert!(md.contains("| tile | targets |"), "{md}");
        assert!(md.contains("| org_tile | native |"), "{md}");
        assert!(!md.contains("secret"), "a door does not show a page's JavaScript: {md}");
        assert!(!md.contains("color:red"), "nor its stylesheet: {md}");
        assert!(!md.contains("Tiles</title>"), "nor its title twice: {md}");
    }

    #[test]
    fn the_source_renderer_reads_a_page_without_a_browser() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = "<html><body><h2>Tiles</h2>\
<table><tr><th>name</th><th>targets</th></tr>\
<tr><td>org_tile</td><td>native</td></tr></table></body></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });

        let text = dump_source(&format!("http://127.0.0.1:{port}/tiles")).unwrap();
        server.join().unwrap();
        assert!(text.contains("Tiles"), "{text}");
        assert!(text.contains("| org_tile | native |"), "{text}");
        let lines = door_lines(&text, 76);
        assert!(lines.iter().any(|l| l.starts_with("org_tile")), "{lines:?}");
    }

    #[test]
    fn https_and_missing_browsers_are_sentences_not_panics() {
        let https = dump_source("https://example.com/").unwrap_err();
        assert!(https.contains("renderer=browser"), "{https}");

        std::env::set_var("OBSCURA_BIN", "/nonexistent/obscura-for-tests");
        let missing = dump_browser("http://127.0.0.1:1/x").unwrap_err();
        std::env::remove_var("OBSCURA_BIN");
        assert!(missing.contains("no obscura at"), "{missing}");
    }

    #[test]
    fn an_error_is_a_door_with_a_sentence_in_it() {
        let spec = Spec::new("http://127.0.0.1:1", "/nope");
        let door = compose_error(&spec, spec.url(), "connection refused", 3);
        assert_eq!(door.frame.len(), ROWS);
        assert!(door.frame.iter().all(|l| l.chars().count() == COLS));
        assert!(door.text().contains("door could not open: connection refused"));
        let html = door.html();
        assert!(html.contains("ascii-door"), "{html}");
        assert!(html.contains("door could not open"), "{html}");
    }

    #[test]
    fn a_composed_door_names_its_renderer_and_its_page() {
        let spec = Spec::new("http://h:1", "/tiles");
        let door = compose(&spec, spec.url(), "## Tiles\n\n| a | 1 |\n", 12);
        assert_eq!(door.title(), "obscura | 80x20 | /tiles | 12 ms");
        assert!(door.text().contains("Tiles"));
        assert_eq!(door.lines(), 2);
    }

    #[test]
    fn a_door_can_start_below_the_top_of_a_long_page() {
        let spec = Spec::new("http://h:1", "/long");
        let mut body = String::new();
        for i in 1..=100 {
            body.push_str(&format!("line {i}\n\n"));
        }
        let page = compose(&spec, spec.url(), &body, 1);
        assert_eq!(page.lines(), 100);
        assert!(page.text().contains("line 1"), "{page}", page = page.text());
        assert!(!page.text().contains("earlier lines"));

        let mut spec = Spec::new("http://h:1", "/long");
        assert!(spec.set("from", "41"));
        assert_eq!(spec.skip, 40);
        let middle = compose(&spec, spec.url(), &body, 1);
        let text = middle.text();
        assert!(text.contains("... 40 earlier lines"), "{text}");
        assert!(text.contains("line 41"), "{text}");
        assert!(!text.contains("| line 40 "), "{text}");
        // Whichever window is shown, the frame is the frame.
        assert_eq!(middle.frame.len(), ROWS);
        assert!(middle.frame.iter().all(|l| l.chars().count() == COLS));
        // A skip given as a count and a start given as a line number agree.
        let mut counted = Spec::new("http://h:1", "/long");
        assert!(counted.set("skip", "40"));
        assert_eq!(counted.skip, spec.skip);
        assert!(counted.set("offset", "0"));
        assert_eq!(counted.skip, 0);
        assert!(!counted.set("from", "0"), "line numbers start at one");
    }

    #[test]
    fn a_paste_can_name_the_window_it_wants() {
        let spec = Spec::from_fields(
            "URL: /long\nDoor: 100x30\nFrom: 21\n",
            "http://h:1",
            None,
            "/",
        );
        assert_eq!(spec.skip, 20);
        assert_eq!((spec.cols, spec.rows), (100, 30));
    }

    #[test]
    fn a_skip_past_the_end_is_a_sentence_about_the_page() {
        let spec = Spec::new("http://h:1", "/short");
        let mut spec = spec;
        spec.skip = 500;
        let door = compose(&spec, spec.url(), "# a\n\n# b\n", 0);
        let text = door.text();
        assert!(text.contains("nothing at line 501"), "{text}");
        assert!(text.contains("the page is 2 line(s) long"), "{text}");
        assert!(door.error.is_none(), "looking past the end is not a failure");
        assert_eq!(door.frame.len(), ROWS);
    }

    #[test]
    fn a_window_is_the_page_with_the_lines_before_it_marked() {
        let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
        assert_eq!(window(&lines, 0), lines);
        let mid = window(&lines, 3);
        assert_eq!(mid[0], "... 3 earlier lines");
        assert_eq!(mid[1], "l3");
        assert_eq!(mid.len(), 1 + 7);
        assert_eq!(window(&lines, 10)[0], "... 10 earlier lines");
        assert_eq!(window(&lines, 99).len(), 2);
    }

    #[test]
    fn a_link_keeps_its_destination_in_the_text_and_loses_it_in_the_frame() {
        let html = r##"<body><p>see <a href="/tiles">the tiles</a> and <a href="#top">top</a></p></body>"##;
        let markdown = html_to_markdown(html);
        assert!(markdown.contains("[the tiles](/tiles)"), "{markdown}");
        assert!(!markdown.contains("#top"), "{markdown}");
        assert_eq!(links(&markdown), vec!["/tiles".to_string()]);
        // What the frame shows is the text of the link, not its markdown.
        let lines = door_lines(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("see the tiles and top")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("/tiles")), "{lines:?}");
    }

    #[test]
    fn an_attribute_is_read_quoted_or_not() {
        assert_eq!(attribute(r#"a href="/x" class="y""#, "href"), Some("/x".to_string()));
        assert_eq!(attribute(r#"a href='/x'"#, "href"), Some("/x".to_string()));
        assert_eq!(attribute("a href=/x", "href"), Some("/x".to_string()));
        assert_eq!(attribute("a class=x", "href"), None);
    }

    #[test]
    fn a_pages_links_are_the_half_a_frame_drops() {
        let text = "# Tiles\n\n- [tiles](/tiles) and [pastes](/browse?tab=paste)\n- see http://example.com/x, then /paste/abc.\n- [top](#top) and [mail](mailto:a@b)\n- derivation: NAND) then (/nand) is a path like any other\n";
        assert_eq!(
            links(text),
            vec![
                "/tiles".to_string(),
                "/browse?tab=paste".to_string(),
                "http://example.com/x".to_string(),
                "/paste/abc".to_string(),
                // A bare path in prose is offered too: a reader who can see
                // where it goes should be able to go there.
                "/nand".to_string(),
            ]
        );
        // Paths and URLs are the same door; a repeated one is offered once.
        assert_eq!(links("/tiles /tiles [x](/tiles)"), vec!["/tiles".to_string()]);
        // The door page itself is the one page a door refuses to draw.
        assert_eq!(
            links("[door](/door?url=/tiles) /door /door/client /tiles"),
            vec!["/door/client".to_string(), "/tiles".to_string()]
        );
        assert!(links("no links here").is_empty());
    }

    #[test]
    fn the_text_a_door_was_drawn_from_comes_back_with_it() {
        let spec = Spec::new("http://h:1", "/p");
        let (door, text) = render_keeping_text(&spec);
        // Nothing is listening on this origin: the door is a sentence, and the
        // text is empty rather than a page that was never fetched.
        assert!(door.error.is_some());
        assert!(text.is_empty());
    }
}
