//! Composition view tile — a `composition/1` paste shown as its compile plan.
//!
//! The compiler lives in the tile service (`POST /tiles/composition`, default
//! `127.0.0.1:8870`). This module is the paste view's slot for it: it
//! recognises the protocol, posts the paste's own bytes, and splices the
//! fragment the service returns. The rule is the same one the pastebin already
//! follows for `goap`, `ghzone` and `shmem` — the web tier renders, it does not
//! build.
//!
//! Deliberately, nothing here parses TOML or Nix. A second reader in the web
//! tier would be a second answer to "is this composition valid", and the paste
//! view would then disagree with `POST /api/compose` about the same bytes. When
//! the service is down the card says so and names the endpoint; it never shows
//! an older compile as if it were this paste's.
//!
//! The response is spliced as HTML because a tile fragment *is* HTML — the same
//! trust `tile_mount`'s `http` provider extends to a mount's upstream. The base
//! URL is an operator setting (`TILE_SERVICE_URL`), never paste content.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Where the compiler answers. Loopback by default; `TILE_SERVICE_URL` moves it
/// (a chrooted deployment, a test double). The value is read per call so a test
/// can set it without a restart of anything.
pub const DEFAULT_COMPILER: &str = "http://127.0.0.1:8870";

const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const IO_TIMEOUT: Duration = Duration::from_millis(1500);
const USER_AGENT: &str = "kant-pastebin-composition";

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// True when the paste declares the composition protocol.
///
/// This is the same test the tile service uses (`compose::is_composition`): the
/// first line that is neither blank nor a `#` comment starts with `protocol` and
/// names `composition/`, or the document opens with a `[composition]` section.
/// Keeping the two identical means the view slot and the compiler agree about
/// which pastes to look at; the compiler still has the last word, and a 422 from
/// it is shown rather than swallowed.
pub fn is_composition(body: &str) -> bool {
    let body = paste_body(body);
    let first = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'));
    let by_protocol = first
        .map(|l| l.starts_with("protocol") && l.contains("composition/"))
        .unwrap_or(false);
    by_protocol || body.trim_start().starts_with("[composition]")
}

/// The paste text inside a stored spool file.
///
/// A spool file is `--- id ---`, header lines (`Title:`, `Keywords:`, …), a
/// blank line, the body, then the sheaf's RDFa footer. `/raw` cuts the header
/// and the footer before answering (`handlers::read_paste_content`). Two callers
/// hand this module different shapes: the paste view has already cut the header
/// and still carries the footer, the plugin registry hands over the whole file.
/// Both are accepted here and both end at the same bytes — otherwise one paste
/// compiles on its tile page (which fetches `/raw`) and reads as a TOML error
/// inline, which is the same paste with two answers.
fn paste_body(text: &str) -> &str {
    let mut body = text;
    if let Some(rest) = body.strip_prefix("--- ") {
        if let Some(head_end) = rest.find("\n\n") {
            let header = &rest[..head_end];
            // Only the spool's own envelope: the header always names the paste.
            if header
                .lines()
                .any(|l| l.starts_with("Title:") || l.starts_with("Keywords:"))
            {
                body = &rest[head_end + 2..];
            }
        }
    }
    match body.find("&lt;div typeof=\"erdfa:SheafSection") {
        Some(i) => body[..i].trim_end(),
        None => body,
    }
}

// ---------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Percent-encode a query value. Paste ids and base paths are already
/// restricted, but the URL is built by concatenation, so encode rather than
/// trust.
fn query_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// The card the paste view shows: a provenance line, then whatever the compiler
/// answered. The fragment carries its own border and heading, so the wrapper
/// adds none — two nested boxes read as two tiles.
fn card(paste_id: &str, provenance: &str, body: &str) -> String {
    format!(
        "<section class=\"composition-view\" data-protocol=\"composition/1\" data-paste=\"{id}\" style=\"margin:15px 0\">\n\
         <div style=\"font-family:monospace;font-size:11px;color:#666;margin:0 0 4px 2px\">{provenance}</div>\n\
         {body}\n\
         </section>\n",
        id = html_escape(paste_id),
        provenance = provenance,
        body = body
    )
}

/// The unreachable card. It names the endpoint and the error, and says what the
/// reader can do — it does not pretend the paste compiled.
fn unreachable_card(paste_id: &str, base: &str, err: &str) -> String {
    let inner = format!(
        "<div class=\"composition-tile\" style=\"background:#1a1a2e;border:1px solid #f66;border-radius:8px;padding:15px;font-family:monospace\">\n\
         <h3 style=\"color:#f66;margin:0 0 4px 0\">🧩 composition — compiler unreachable</h3>\n\
         <div style=\"color:#ccc;font-size:12px;margin-bottom:8px\">{err}</div>\n\
         <div style=\"color:#888;font-size:12px\">the view slot posts this paste to <code>{base}/tiles/composition</code>; with the tile service back, this card becomes the compile plan. Set <code>TILE_SERVICE_URL</code> if it lives elsewhere.</div>\n\
         <div style=\"color:#555;font-size:11px;margin-top:8px\">the paste itself is unchanged — <code>POST /api/compose</code> answers the same report once the service is up</div>\n\
         </div>\n",
        err = html_escape(err),
        base = html_escape(base)
    );
    card(paste_id, "view tile · composition/1", &inner)
}

/// The declined card: the compiler answered, and its answer is an error. That is
/// an honest disagreement between the view's cheap detection and the compiler's
/// parse, and it is shown with the compiler's own words.
fn declined_card(paste_id: &str, base: &str, status: u16, message: &str) -> String {
    let inner = format!(
        "<div class=\"composition-tile\" style=\"background:#1a1a2e;border:1px solid #f66;border-radius:8px;padding:15px;font-family:monospace\">\n\
         <h3 style=\"color:#f66;margin:0 0 4px 0\">🧩 composition — declined by the compiler</h3>\n\
         <div style=\"color:#ccc;font-size:12px;margin-bottom:8px\">HTTP {status} from {base}/tiles/composition</div>\n\
         <pre style=\"white-space:pre-wrap;color:#f99;font-size:12px;margin:0\">{message}</pre>\n\
         </div>\n",
        status = status,
        base = html_escape(base),
        message = html_escape(message.trim())
    );
    card(paste_id, "view tile · composition/1", &inner)
}

// ---------------------------------------------------------------------------
// The compiler call
// ---------------------------------------------------------------------------

fn compiler_base() -> String {
    std::env::var("TILE_SERVICE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_COMPILER.to_string())
}

/// `http://host:port/prefix` → (`host`, `port`, `/prefix`). A bare `host:port`
/// is accepted too, because that is what people paste into an env var.
fn parse_base(base: &str) -> Result<(String, u16, String), String> {
    let rest = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("compiler url must be http://host:port, got {:?}", base))?;
    let (authority, prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|e| format!("bad port in {:?}: {}", authority, e))?,
        ),
        None => (authority, 80u16),
    };
    if host.is_empty() {
        return Err(format!("no host in {:?}", base));
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(format!("unexpected characters in host {:?}", host));
    }
    Ok((host.to_string(), port, prefix))
}

/// One request/response over loopback with both timeouts bounded. HTTP/1.0 plus
/// `Connection: close`, so the reply is either length-delimited or closed; the
/// chunked and Content-Length cases are still handled because a service (or a
/// proxy) may answer a 1.0 request either way.
fn http_call(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    content_type: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}:{}: {}", host, port, e))?
        .collect();
    let mut last = String::new();
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = format!("connect {}: {}", addr, e),
        }
    }
    let mut stream = stream.ok_or(last)?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set timeout: {}", e))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set timeout: {}", e))?;

    let request = format!(
        "{method} {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: {ua}\r\nAccept: */*\r\nContent-Type: {ct}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
        method = method,
        path = path,
        host = host,
        ua = USER_AGENT,
        ct = content_type,
        len = body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .map_err(|e| format!("write {}:{}: {}", host, port, e))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {}:{}: {}", host, port, e))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let header_end = text
        .find("\r\n\r\n")
        .ok_or_else(|| format!("no header terminator from {}:{}{}", host, port, path))?;
    let head = text[..header_end].to_string();
    let mut reply = text[header_end + 4..].to_string();

    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("malformed status line from {}:{}{}", host, port, path))?;

    if let Some(len) = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("content-length") {
            v.trim().parse::<usize>().ok()
        } else {
            None
        }
    }) {
        if reply.len() > len {
            reply.truncate(len);
        }
    } else if head
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"))
    {
        reply = decode_chunked(&reply)?;
    }
    Ok((status, reply))
}

/// Chunked transfer decoding, for a service that answers a 1.0 request with
/// chunked framing anyway. Returns the assembled body; a truncated stream is an
/// error rather than a shorter body.
fn decode_chunked(body: &str) -> Result<String, String> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let line_end = body[i..]
            .find("\r\n")
            .ok_or_else(|| "chunked: no size line".to_string())?;
        let size_line = &body[i..i + line_end];
        let size_str = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|e| format!("chunked: bad size {:?}: {}", size_str, e))?;
        i += line_end + 2;
        if size == 0 {
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        if i + size > bytes.len() {
            return Err(format!(
                "chunked: body ends inside a chunk (wanted {} at {}, have {})",
                size,
                i,
                bytes.len()
            ));
        }
        out.extend_from_slice(&bytes[i..i + size]);
        i += size;
        if body[i..].starts_with("\r\n") {
            i += 2;
        }
    }
}

/// Post the paste to the compiler and splice its answer. One call; the caller
/// decides whether the paste is a composition at all. The URL comes from the
/// environment; [`render_inline_at`] is the same call with it supplied, which is
/// what the tests use so no test depends on another's environment.
pub fn render_inline(paste_id: &str, base_path: &str, body: &str) -> String {
    render_inline_at(&compiler_base(), paste_id, base_path, body)
}

fn render_inline_at(base: &str, paste_id: &str, base_path: &str, body: &str) -> String {
    let body = paste_body(body);
    let started = std::time::Instant::now();
    let (host, port, prefix) = match parse_base(base) {
        Ok(parts) => parts,
        Err(e) => return unreachable_card(paste_id, base, &e),
    };
    let path = format!(
        "{}/tiles/composition?paste_id={}&base_path={}",
        prefix,
        query_encode(paste_id),
        query_encode(base_path)
    );
    match http_call("POST", &host, port, &path, "text/plain; charset=utf-8", body) {
        Ok((status, reply)) if (200..300).contains(&status) => {
            let ms = started.elapsed().as_millis();
            card(
                paste_id,
                &format!(
                    "view tile · composition/1 · compiled by the tile service in {} ms · POST {}/tiles/composition",
                    ms, base
                ),
                &reply,
            )
        }
        Ok((status, reply)) => declined_card(paste_id, base, status, &reply),
        Err(e) => unreachable_card(paste_id, base, &e),
    }
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

pub struct CompositionPlugin;

impl CompositionPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for CompositionPlugin {
    fn name(&self) -> &str {
        "composition"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "composition/1 view tile — renders a tile composition as its compile plan, compiled by the tile service"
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
                let is_composition = is_composition(&content);
                result.insert("is_composition".into(), is_composition.to_string());
                if is_composition {
                    result.insert(
                        "tile_html".into(),
                        render_inline(&input.id, base_path, &content),
                    );
                }
            }
            // The report the compiler produced for these exact bytes, as JSON.
            // Proxied rather than re-derived: one parser, one answer.
            "compile" | "report" => {
                let base = compiler_base();
                let called = parse_base(&base).and_then(|(host, port, prefix)| {
                    let path = format!(
                        "{}/api/compose?paste_id={}&base_path={}",
                        prefix,
                        query_encode(&input.id),
                        query_encode(base_path)
                    );
                    // The registry hands over the whole spool file; the
                    // compiler takes paste text.
                    http_call(
                        "POST",
                        &host,
                        port,
                        &path,
                        "text/plain; charset=utf-8",
                        paste_body(&content),
                    )
                });
                match called {
                    Ok((status, reply)) => {
                        result.insert(
                            "status".into(),
                            if (200..300).contains(&status) {
                                "ok".to_string()
                            } else {
                                "error".to_string()
                            },
                        );
                        result.insert("http".into(), status.to_string());
                        result.insert("output".into(), reply);
                    }
                    Err(e) => {
                        result.insert("status".into(), "error".into());
                        result.insert(
                            "output".into(),
                            format!("❌ compiler unreachable at {}: {}", base, e),
                        );
                    }
                }
            }
            // Which delegates answer right now, measured by the compiler itself
            // (`GET /api/compiler?probe=1`) — never a table baked into this page.
            "backends" => {
                let base = compiler_base();
                let called = parse_base(&base).and_then(|(host, port, prefix)| {
                    http_call(
                        "GET",
                        &host,
                        port,
                        &format!("{}/api/compiler?probe=1", prefix),
                        "text/plain",
                        "",
                    )
                });
                match called {
                    Ok((status, reply)) => {
                        result.insert(
                            "status".into(),
                            if (200..300).contains(&status) {
                                "ok".to_string()
                            } else {
                                "error".to_string()
                            },
                        );
                        result.insert("output".into(), reply);
                    }
                    Err(e) => {
                        result.insert("status".into(), "error".into());
                        result.insert(
                            "output".into(),
                            format!("❌ compiler unreachable at {}: {}", base, e),
                        );
                    }
                }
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
    use std::net::TcpListener;
    use std::sync::mpsc;

    const PASTE: &str = "protocol = \"composition/1\"\n\n[[nix]]\nname = \"x\"\nexpr = '''{ pkgs }: pkgs.hello'''\n";

    #[test]
    fn detects_the_protocol_line() {
        assert!(is_composition(PASTE));
        // A comment and a blank line above it do not hide the declaration.
        assert!(is_composition("# what to build\n\nprotocol = \"composition/1\"\n"));
        assert!(is_composition("[composition]\nname = \"x\"\n"));
    }

    #[test]
    fn rejects_plain_text() {
        assert!(!is_composition("hello world"));
        assert!(!is_composition(""));
        // `protocol` in the body is not a declaration.
        assert!(!is_composition("notes\nprotocol = \"composition/1\"\n"));
    }

    #[test]
    fn the_spool_envelope_is_cut_before_compiling() {
        // Exactly what `/raw` answers for the same paste.
        let stored = format!(
            "--- p9 ---\nTitle: composition\nKeywords: rust\nIPFS: bafk\n\n{}\n\n&lt;div typeof=\"erdfa:SheafSection dasl:Type1\"&gt;\n&lt;/div&gt;\n",
            PASTE
        );
        assert_eq!(paste_body(&stored).trim_end(), PASTE.trim_end());
        // A body that already had the header cut is unchanged.
        assert_eq!(paste_body(PASTE), PASTE);
        // Without the envelope the marker is still page furniture.
        let with_footer = format!("{}\n\n&lt;div typeof=\"erdfa:SheafSection\"&gt;x&lt;/div&gt;", PASTE);
        assert_eq!(paste_body(&with_footer).trim_end(), PASTE.trim_end());
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(query_encode("/pastebin"), "%2Fpastebin");
        assert_eq!(query_encode("a b&c=d"), "a%20b%26c%3Dd");
    }

    #[test]
    fn base_url_parts() {
        assert_eq!(
            parse_base("http://127.0.0.1:8870").unwrap(),
            ("127.0.0.1".to_string(), 8870, String::new())
        );
        assert_eq!(
            parse_base("http://127.0.0.1:8870/").unwrap(),
            ("127.0.0.1".to_string(), 8870, String::new())
        );
        assert_eq!(
            parse_base("http://box:9000/compiler").unwrap(),
            ("box".to_string(), 9000, "/compiler".to_string())
        );
        assert!(parse_base("ftp://box").is_err());
        assert!(parse_base("http://").is_err());
        assert!(parse_base("http://bad host:1").is_err());
    }

    #[test]
    fn chunked_bodies_decode() {
        assert_eq!(decode_chunked("4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(), "Wikipedia");
        assert!(decode_chunked("9\r\nshort").is_err());
    }

    /// A one-request HTTP server: answers `response`, reports the request it saw.
    fn fake_server(response: &'static str) -> (u16, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            // Read headers, then exactly Content-Length bytes of body.
            let mut body_left: Option<usize> = None;
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
                if body_left.is_none() {
                    if let Some(pos) = find(&seen, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&seen[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().to_string()))
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        body_left = Some(len);
                        let have = seen.len() - (pos + 4);
                        if have >= len {
                            break;
                        }
                    }
                } else if let Some(left) = body_left {
                    let have = seen.len() - (find(&seen, b"\r\n\r\n").unwrap() + 4);
                    if have >= left {
                        break;
                    }
                }
            }
            tx.send(String::from_utf8_lossy(&seen).into_owned()).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        (port, rx, handle)
    }

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    fn base_for(port: u16) -> String {
        format!("http://127.0.0.1:{}", port)
    }

    #[test]
    fn the_fragment_is_spliced_and_the_body_is_the_paste() {
        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 44\r\nConnection: close\r\n\r\n<div class=\"composition-tile\">compiled</div>";
        let (port, rx, handle) = fake_server(response);
        let html = render_inline_at(&base_for(port), "p1", "/pastebin", PASTE);
        let seen = rx.recv().unwrap();
        handle.join().unwrap();

        assert!(html.contains("<div class=\"composition-tile\">compiled</div>"));
        assert!(html.contains("data-paste=\"p1\""));
        assert!(!html.contains("<script"));
        // The request: the compiler's own route, both query values, the paste
        // as the body — not a JSON envelope around it.
        assert!(seen.starts_with("POST /tiles/composition?paste_id=p1&base_path=%2Fpastebin HTTP/1.0\r\n"));
        assert!(seen.to_lowercase().contains("content-type: text/plain"));
        assert!(seen.ends_with(PASTE));
    }

    #[test]
    fn a_422_shows_the_compilers_own_words() {
        let msg = "composition: this paste is not a composition tile";
        let response = "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\ncomposition: this paste is not a composition tile";
        let (port, rx, handle) = fake_server(response);
        let html = render_inline_at(&base_for(port), "p2", "", PASTE);
        let seen = rx.recv().unwrap();
        assert!(seen.starts_with("POST /tiles/composition?paste_id=p2&base_path= HTTP/1.0\r\n"));
        handle.join().unwrap();
        assert!(html.contains("declined by the compiler"));
        assert!(html.contains("HTTP 422"));
        assert!(html.contains(msg));
    }

    #[test]
    fn no_listener_is_reported_not_invented() {
        // Port 1 on loopback: refused immediately, no blackhole wait.
        let html = render_inline_at("http://127.0.0.1:1", "p3", "/pastebin", PASTE);
        assert!(html.contains("compiler unreachable"));
        assert!(html.contains("127.0.0.1:1/tiles/composition"));
        // Nothing that reads like a compile plan.
        assert!(!html.contains("compile plan ready"));
        assert!(!html.contains("parse-nix"));
    }

    #[test]
    fn the_plugin_detects_a_stored_spool_file() {
        // The registry is handed the file, header and footer included — not the
        // body the view has already cut. Detection has to see through both.
        let stored = format!(
            "--- p4 ---\nTitle: composition/1\nKeywords: rust\n\n{}\n\n&lt;div typeof=\"erdfa:SheafSection\"&gt;x&lt;/div&gt;\n",
            PASTE
        );
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), "detect".to_string());
        let input = PluginInput {
            id: "p4".into(),
            content: stored.into_bytes(),
            mime: "text/plain".into(),
            url: "http://127.0.0.1:8090/paste/p4".into(),
            extra: extra.clone(),
        };
        let det = CompositionPlugin.execute(&input).unwrap();
        assert_eq!(det.get("is_composition").map(|s| s.as_str()), Some("true"));
        // A card is offered whatever the compiler says; the card's own contents
        // are covered above with a fake server, not through this test.
        assert!(det.contains_key("tile_html"));

        extra.insert("action".to_string(), "not-an-action".to_string());
        let bad = CompositionPlugin
            .execute(&PluginInput { extra, ..input })
            .unwrap();
        assert_eq!(bad.get("status").map(|s| s.as_str()), Some("error"));
        assert!(bad.get("error").unwrap().contains("not-an-action"));
    }

    #[test]
    fn an_extra_arg_is_rejected_rather_than_guessed() {
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), "detect".to_string());
        let input = PluginInput {
            id: "p5".into(),
            content: b"plain words".to_vec(),
            mime: "text/plain".into(),
            url: "http://127.0.0.1:8090/paste/p5".into(),
            extra,
        };
        let det = CompositionPlugin.execute(&input).unwrap();
        assert_eq!(det.get("is_composition").map(|s| s.as_str()), Some("false"));
        assert!(!det.contains_key("tile_html"));
    }

    #[test]
    fn a_body_without_the_envelope_is_detected() {
        let mut extra = HashMap::new();
        extra.insert("action".to_string(), "detect".to_string());
        let input = PluginInput {
            id: "p4".into(),
            content: PASTE.as_bytes().to_vec(),
            mime: "text/plain".into(),
            url: "http://127.0.0.1:8090/paste/p4".into(),
            extra: extra.clone(),
        };
        let det = CompositionPlugin.execute(&input).unwrap();
        assert_eq!(det.get("is_composition").map(|s| s.as_str()), Some("true"));

        extra.insert("action".to_string(), "not-an-action".to_string());
        let bad = CompositionPlugin
            .execute(&PluginInput { extra, ..input })
            .unwrap();
        assert_eq!(bad.get("status").map(|s| s.as_str()), Some("error"));
        assert!(bad.get("error").unwrap().contains("not-an-action"));
    }
}
