//! kant-microsite — a dependency-free HTTP server for public Kant microsites.
//!
//! Each generated microsite is a directory containing `index.html` and its
//! self-contained JS/WASM closure (`scripts/build-microsite.mjs` produces it
//! under `dist/microsite/`). This server puts them on one origin, with:
//!
//!   GET /health             -> { ok, service, pages }
//!   GET /                   -> an index of built microsites
//!   GET /<slug>/...         -> that microsite's files
//!   GET /microsite/<slug>/  -> the same, so an edge prefix also works
//!
//! It is deliberately std-only: `cargo build --release` inside this directory
//! needs no registry, and the systemd unit is one small binary. The chat
//! itself is served by the existing relay (Cloudflare Worker or
//! `server/relay.mjs`); this process only serves the public pages.
//!
//! Environment:
//!   KANT_MICROSITE_DIR   directory holding <slug>/index.html (default: dist/microsite)
//!   KANT_MICROSITE_BIND  listen address (default: 127.0.0.1:8097)
//!
//! CLI flags `--dir PATH` and `--bind ADDR` override the environment.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path};
use std::thread;
use std::time::Duration;

const MAX_HEAD: usize = 16 * 1024;

fn main() {
    let mut root = env::var("KANT_MICROSITE_DIR").unwrap_or_else(|_| "dist/microsite".to_string());
    let mut bind = env::var("KANT_MICROSITE_BIND").unwrap_or_else(|_| "127.0.0.1:8097".to_string());

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    root = v.clone();
                }
            }
            "--bind" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    bind = v.clone();
                }
            }
            "-h" | "--help" => {
                println!(
                    "kant-microsite [--dir PATH] [--bind ADDR]\n\n\
                     Serves public Kant microsite bundles. Env: KANT_MICROSITE_DIR, KANT_MICROSITE_BIND."
                );
                return;
            }
            other => {
                eprintln!("kant-microsite: unknown argument {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let root = match fs::canonicalize(&root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kant-microsite: cannot open directory {root}: {e}");
            std::process::exit(1);
        }
    };
    if !root.is_dir() {
        eprintln!("kant-microsite: {} is not a directory", root.display());
        std::process::exit(1);
    }

    let listener = match TcpListener::bind(&bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("kant-microsite: cannot bind {bind}: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "kant-microsite listening on http://{bind} root={}",
        root.display()
    );

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let root = root.clone();
                thread::spawn(move || {
                    if let Err(e) = handle(stream, &root) {
                        eprintln!("kant-microsite: request error: {e}");
                    }
                });
            }
            Err(e) => eprintln!("kant-microsite: accept error: {e}"),
        }
    }
}

fn handle(mut stream: TcpStream, root: &Path) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_HEAD {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(());
    }

    let head = String::from_utf8_lossy(&buf);
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");

    if method != "GET" && method != "HEAD" {
        return respond(
            &mut stream,
            405,
            "text/plain; charset=utf-8",
            b"method not allowed\n",
            method == "HEAD",
        );
    }
    let is_head = method == "HEAD";

    let path_only = raw_target.split(['?', '#']).next().unwrap_or("/");
    let decoded = match percent_decode(path_only) {
        Some(p) => p,
        None => {
            return respond(
                &mut stream,
                400,
                "text/plain; charset=utf-8",
                b"bad path\n",
                is_head,
            )
        }
    };

    if decoded == "/health" || decoded == "/health/" {
        let pages = discover_pages(root);
        let list: Vec<String> = pages.iter().map(|p| json_escape(p)).collect();
        let body = format!(
            "{{\"ok\":true,\"service\":\"kant-microsite\",\"pages\":[{}]}}\n",
            list.iter()
                .map(|p| format!("\"{p}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        return respond(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
            is_head,
        );
    }

    if decoded == "/" || decoded == "" {
        let body = index_html(&discover_pages(root));
        return respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            body.as_bytes(),
            is_head,
        );
    }

    let rel = match safe_relative(&decoded) {
        Some(r) => r,
        None => {
            return respond(
                &mut stream,
                400,
                "text/plain; charset=utf-8",
                b"bad path\n",
                is_head,
            )
        }
    };
    // `/microsite/<slug>/...` is the same tree as `/<slug>/...`, so the
    // bundle works both at its own root and behind an edge prefix.
    let rel = if rel.first().map(|s| s.as_str()) == Some("microsite") && rel.len() > 1 {
        rel[1..].to_vec()
    } else {
        rel
    };
    if rel.is_empty() {
        let body = index_html(&discover_pages(root));
        return respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            body.as_bytes(),
            is_head,
        );
    }

    let mut target = root.to_path_buf();
    for part in &rel {
        target.push(part);
    }
    if target.is_dir() {
        target.push("index.html");
    }
    let resolved = match fs::canonicalize(&target) {
        Ok(p) => p,
        Err(_) => {
            return respond(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"not found\n",
                is_head,
            )
        }
    };
    if !resolved.starts_with(root) || !resolved.is_file() {
        return respond(
            &mut stream,
            404,
            "text/plain; charset=utf-8",
            b"not found\n",
            is_head,
        );
    }
    // Public invite limits come from the bundle's manifest.json. One GET of
    // the slug's index page is one use; the page is refused once the use
    // count or the expiry is reached. Assets do not count.
    let is_page = resolved.file_name().and_then(|n| n.to_str()) == Some("index.html")
        && (rel.len() == 1 || (rel.len() == 2 && rel[1] == "index.html"));
    if is_page {
        if let Err(reason) = use_invite(root, &rel[0], now_unix(), !is_head) {
            return respond(
                &mut stream,
                410,
                "text/plain; charset=utf-8",
                format!("{reason}\n").as_bytes(),
                is_head,
            );
        }
    }
    let bytes = match fs::read(&resolved) {
        Ok(b) => b,
        Err(_) => {
            return respond(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"not found\n",
                is_head,
            )
        }
    };
    let ctype = content_type(&resolved);
    respond(&mut stream, 200, ctype, &bytes, is_head)
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        410 => "Gone",
        _ => "Error",
    };
    let cache = if content_type.starts_with("text/html") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         content-type: {content_type}\r\n\
         content-length: {}\r\n\
         cache-control: {cache}\r\n\
         access-control-allow-origin: *\r\n\
         x-content-type-options: nosniff\r\n\
         connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read one non-negative number out of a generated manifest.json. The server
/// is std-only and only needs these two fields, so this looks for the quoted
/// key and parses the digits after the colon.
fn manifest_number(text: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\"");
    let Some(at) = text.find(&needle) else {
        return 0;
    };
    let rest = &text[at + needle.len()..];
    let Some(colon) = rest.find(':') else {
        return 0;
    };
    let rest = rest[colon + 1..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct InviteLimit {
    max_uses: u64,
    expires_unix: u64,
}

fn invite_limit(root: &Path, slug: &str) -> InviteLimit {
    let text = fs::read_to_string(root.join(slug).join("manifest.json")).unwrap_or_default();
    InviteLimit {
        max_uses: manifest_number(&text, "inviteMaxUses"),
        expires_unix: manifest_number(&text, "inviteExpiresUnix"),
    }
}

/// Check one page view against the invite limit and count it when `count`.
/// Returns the refusal reason when the page is closed.
fn use_invite(root: &Path, slug: &str, now: u64, count: bool) -> Result<(), &'static str> {
    let lim = invite_limit(root, slug);
    if lim.expires_unix > 0 && now >= lim.expires_unix {
        return Err("this invite link has expired");
    }
    if lim.max_uses == 0 {
        return Ok(());
    }
    let dir = root.join(".invite-uses");
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("kant-microsite: cannot create {}: {e}", dir.display());
        return Err("this invite link cannot be counted");
    }
    let path = dir.join(format!("{slug}.count"));
    let used: u64 = fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if used >= lim.max_uses {
        return Err("this invite link reached its use limit");
    }
    if count {
        if let Err(e) = fs::write(&path, format!("{}\n", used + 1)) {
            eprintln!("kant-microsite: cannot write {}: {e}", path.display());
            return Err("this invite link cannot be counted");
        }
    }
    Ok(())
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let b = (hi * 16 + lo) as u8;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Turn a URL path into normal components, refusing dot-dot, backslashes,
/// absolute prefixes and other escapes before any filesystem call.
fn safe_relative(path: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains('\\') || part.contains('\0') {
            return None;
        }
        if Path::new(part).components().any(|c| !matches!(c, Component::Normal(_))) {
            return None;
        }
        out.push(part.to_string());
    }
    Some(out)
}

fn discover_pages(root: &Path) -> Vec<String> {
    let mut pages = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("index.html").is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if !name.starts_with('.') {
                        pages.push(name.to_string());
                    }
                }
            }
        }
    }
    pages.sort();
    pages
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn index_html(pages: &[String]) -> String {
    let mut list = String::new();
    if pages.is_empty() {
        list.push_str("<p>No microsites built yet. Run <code>node scripts/build-microsite.mjs --all</code> first.</p>");
    } else {
        list.push_str("<ul>");
        for page in pages {
            let esc = html_escape(page);
            list.push_str(&format!(
                "<li><a href=\"/{esc}/\">/{esc}/</a> — <a href=\"/{esc}/manifest.json\">manifest.json</a></li>"
            ));
        }
        list.push_str("</ul>");
    }
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Kant public microsites</title><style>\
         body{{font-family:ui-monospace,monospace;max-width:52rem;margin:2rem auto;padding:0 1rem;background:#070b0d;color:#d9f7e6}}\
         a{{color:#6fffe0}}li{{margin:.35rem 0}}</style></head><body>\
         <h1>Kant public microsites</h1>\
         <p>Public pages with content, IPFS provenance, and a self-certifying chat room invite.</p>\
         {list}<p><a href=\"/health\">/health</a></p></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("kant-microsite-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(root: &Path, slug: &str, body: &str) {
        let dir = root.join(slug);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), body).unwrap();
    }

    #[test]
    fn manifest_numbers_are_read_and_missing_ones_are_zero() {
        let text = r#"{"slug":"x","inviteMaxUses":3,"inviteExpiresUnix":1797600000,"files":["a"]}"#;
        assert_eq!(manifest_number(text, "inviteMaxUses"), 3);
        assert_eq!(manifest_number(text, "inviteExpiresUnix"), 1797600000);
        assert_eq!(manifest_number(text, "missing"), 0);
        assert_eq!(manifest_number("{}", "inviteMaxUses"), 0);
    }

    #[test]
    fn use_limit_counts_page_views_and_refuses_the_next_one() {
        let root = scratch("uses");
        manifest(&root, "demo", r#"{"slug":"demo","inviteMaxUses":2,"inviteExpiresUnix":0}"#);
        assert_eq!(use_invite(&root, "demo", 100, true), Ok(()));
        assert_eq!(use_invite(&root, "demo", 100, true), Ok(()));
        assert_eq!(
            use_invite(&root, "demo", 100, true),
            Err("this invite link reached its use limit")
        );
        // A HEAD-style probe that is not counted still sees the closed page.
        assert_eq!(
            use_invite(&root, "demo", 100, false),
            Err("this invite link reached its use limit")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expiry_refuses_at_and_after_the_deadline() {
        let root = scratch("expiry");
        manifest(&root, "demo", r#"{"slug":"demo","inviteMaxUses":0,"inviteExpiresUnix":1000}"#);
        assert_eq!(use_invite(&root, "demo", 999, true), Ok(()));
        assert_eq!(
            use_invite(&root, "demo", 1000, true),
            Err("this invite link has expired")
        );
        assert_eq!(
            use_invite(&root, "demo", 2000, false),
            Err("this invite link has expired")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bundle_without_limits_is_always_open() {
        let root = scratch("nolimit");
        manifest(&root, "demo", r#"{"slug":"demo"}"#);
        for _ in 0..5 {
            assert_eq!(use_invite(&root, "demo", 1, true), Ok(()));
        }
        assert!(!root.join(".invite-uses").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
