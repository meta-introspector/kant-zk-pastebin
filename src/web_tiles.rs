//! Web tiles — every web surface in the nginx tree, mounted as a tile.
//!
//! The host has two nginx trees that are, in effect, its inventory of web
//! tiles:
//!
//!   - `services.d/*.conf` — one file per upstream service;
//!   - `locations.d/*.conf` — one file per mounted web surface (the DASL tile
//!     dashboards, the blaze tile pages, the trackers).
//!
//! Each `location` in those trees is a tile already: it has a route, a
//! renderer, and a completion state. This module reads the trees at startup and
//! turns each one into the same `kant-tile/1` document a hand-written mount
//! uses, so nothing about a tile changes when it moves from nginx to the
//! pastebin:
//!
//!   - a `proxy_pass` location becomes an `http` mount — the pastebin is the
//!     **client**, and `/tile/<name>/` reaches the same upstream nginx fronts;
//!   - an `alias`/`root` location becomes a `static` mount — the pastebin is
//!     the **server**, serving that directory itself.
//!
//! Nothing is written to disk: the tree is parsed on every start, so a new
//! nginx service is a tile at the next restart and a removed one is gone. A
//! mounting decision that cannot be made (a `$variable` upstream, a named
//! location, a self-proxy) is reported as a note, never silently dropped.
//!
//! `/web-tiles` is the catalog: every surface, its route, its upstream, whether
//! that upstream is listening now, and the pastebin mount that reaches it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use actix_web::{web, HttpRequest, HttpResponse};

use crate::hydration::{Slot, Status};
use crate::tile_mount::{MountDoc, Provider};

/// The two live trees, in the order the page lists them.
pub const DEFAULT_DIRS: [&str; 2] = ["/etc/nginx/services.d", "/etc/nginx/locations.d"];

/// An `http` mount is a reverse proxy in front of a real service; nginx gives
/// those upstreams 60–120 s, so the mount does not impose a 3 s window.
const HTTP_TIMEOUT_MS: u64 = 30_000;
const STATIC_TIMEOUT_MS: u64 = 5_000;
const MAX_NAME: usize = 64;
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

// ── The nginx fragment format ───────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    text: String,
    line: usize,
}

/// Split a config fragment into words, `{`, `}` and `;`.
///
/// `#` starts a comment only at the start of a word, which is where nginx
/// starts one; quotes group a value that contains spaces (the inline `return
/// 200 '<html>…'` pages), and the quotes are not part of the value.
fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut line = 1usize;
    let mut word_line = 1usize;
    let mut chars = text.chars().peekable();

    let flush = |word: &mut String, tokens: &mut Vec<Token>, line: usize| {
        if !word.is_empty() {
            tokens.push(Token {
                text: std::mem::take(word),
                line,
            });
        }
    };

    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                flush(&mut word, &mut tokens, word_line);
                line += 1;
                word_line = line;
            }
            c if c.is_whitespace() => {
                flush(&mut word, &mut tokens, word_line);
                word_line = line;
            }
            '#' if word.is_empty() => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        line += 1;
                        word_line = line;
                        break;
                    }
                }
            }
            '{' | '}' | ';' => {
                flush(&mut word, &mut tokens, word_line);
                tokens.push(Token {
                    text: c.to_string(),
                    line,
                });
                word_line = line;
            }
            '"' | '\'' => {
                let quote = c;
                while let Some(c) = chars.next() {
                    if c == '\n' {
                        line += 1;
                    }
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            if next == quote || next == '\\' {
                                word.push(next);
                                continue;
                            }
                            word.push('\\');
                            word.push(next);
                            continue;
                        }
                    }
                    if c == quote {
                        break;
                    }
                    word.push(c);
                }
                word_line = line;
            }
            c => word.push(c),
        }
    }
    flush(&mut word, &mut tokens, word_line);
    tokens
}

#[derive(Debug, Clone)]
struct Directive {
    name: String,
    args: Vec<String>,
    line: usize,
    children: Vec<Directive>,
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn block(&mut self, top: bool) -> Result<Vec<Directive>, String> {
        let mut out = Vec::new();
        while let Some(token) = self.peek() {
            if token.text == "}" {
                if top {
                    return Err(format!("line {}: unexpected '}}'", token.line));
                }
                self.at += 1;
                return Ok(out);
            }
            let start = token.clone();
            self.at += 1;
            let mut args = Vec::new();
            loop {
                let Some(next) = self.peek() else {
                    return Err(format!(
                        "line {}: '{}' is not terminated",
                        start.line, start.text
                    ));
                };
                match next.text.as_str() {
                    ";" => {
                        self.at += 1;
                        out.push(Directive {
                            name: start.text,
                            args,
                            line: start.line,
                            children: Vec::new(),
                        });
                        break;
                    }
                    "{" => {
                        self.at += 1;
                        let children = self.block(false)?;
                        out.push(Directive {
                            name: start.text,
                            args,
                            line: start.line,
                            children,
                        });
                        break;
                    }
                    "}" => {
                        return Err(format!(
                            "line {}: '{}' has neither ';' nor '{{'",
                            start.line, start.text
                        ))
                    }
                    other => {
                        args.push(other.to_string());
                        self.at += 1;
                    }
                }
            }
        }
        if top {
            Ok(out)
        } else {
            Err("a block is not closed at end of file".to_string())
        }
    }
}

fn parse(text: &str) -> Result<Vec<Directive>, String> {
    Parser {
        tokens: tokenize(text),
        at: 0,
    }
    .block(true)
}

// ── Surfaces ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tree {
    Services,
    Locations,
}

impl Tree {
    pub fn tag(self) -> &'static str {
        match self {
            Tree::Services => "services",
            Tree::Locations => "locations",
        }
    }

    fn of(dir: &Path) -> Tree {
        if dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains("location"))
        {
            Tree::Locations
        } else {
            Tree::Services
        }
    }
}

/// What a location does with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Reverse-proxied to `base`; the pastebin is the client.
    Proxy { base: String },
    /// Served from `dir` by this binary; the pastebin is the server.
    Static { dir: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surface {
    /// The nginx location path, e.g. `/dasl-tiles/libipld/`.
    pub route: String,
    pub line: usize,
    pub target: Target,
    /// The upstream is this same service: the surface is already served here,
    /// so it is catalogued but not mounted through itself.
    pub self_proxy: bool,
}

impl Surface {
    fn provider(&self) -> Provider {
        match &self.target {
            Target::Proxy { base } => Provider::Http {
                base: base.clone(),
                timeout_ms: HTTP_TIMEOUT_MS,
            },
            Target::Static { dir } => Provider::Static {
                dir: dir.clone(),
                index: "index.html".to_string(),
            },
        }
    }

    fn kind(&self) -> &'static str {
        match self.target {
            Target::Proxy { .. } => "http",
            Target::Static { .. } => "static",
        }
    }

    fn detail(&self) -> String {
        match &self.target {
            Target::Proxy { base } => base.clone(),
            Target::Static { dir } => dir.clone(),
        }
    }

    fn port(&self) -> Option<u16> {
        match &self.target {
            Target::Proxy { base } => url_port(base),
            Target::Static { .. } => None,
        }
    }
}

/// The location's path, without its modifier (`=`, `^~`, `~`, `~*`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    /// A path prefix the mount's own path can be appended to.
    Path(String),
    /// A regular expression: nginx rewrites from its captures, which a mount
    /// cannot replay, so it is reported rather than mounted wrong.
    Regex(String),
    /// A named location (`@name`), reachable only by an internal redirect.
    Named,
}

fn location_route(args: &[String]) -> Option<Route> {
    let mut args = args;
    let mut regex = false;
    if matches!(args.first().map(String::as_str), Some("~") | Some("~*")) {
        regex = true;
        args = &args[1..];
    } else if matches!(args.first().map(String::as_str), Some("=") | Some("^~")) {
        args = &args[1..];
    }
    let route = args.first()?;
    if route.starts_with('@') {
        return Some(Route::Named);
    }
    if regex {
        return Some(Route::Regex(route.clone()));
    }
    if route.contains('$') {
        return None;
    }
    Some(Route::Path(route.clone()))
}

/// A nested location's path is absolute in nginx (it is matched against the
/// whole request URI), so the parent is only a prefix for a relative path,
/// which nginx itself would refuse.
fn join_route(prefix: &str, route: &str) -> String {
    if prefix.is_empty() || route.starts_with('/') {
        return route.to_string();
    }
    format!("{}/{route}", prefix.trim_end_matches('/'))
}

/// `host:port` of an http(s) URL; port defaults from the scheme.
fn url_port(url: &str) -> Option<u16> {
    let rest = url.split("://").nth(1)?;
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit('@').next()?;
    if let Some((_, port)) = authority.rsplit_once(':') {
        if let Ok(port) = port.parse::<u16>() {
            return Some(port);
        }
    }
    match url.split("://").next() {
        Some("https") => Some(443),
        Some("http") => Some(80),
        _ => None,
    }
}

fn authority_of(url: &str) -> Option<&str> {
    let rest = url.split("://").nth(1)?;
    Some(rest.split('/').next()?.rsplit('@').next()?)
}

fn is_loopback(url: &str) -> bool {
    let Some(authority) = authority_of(url) else {
        return false;
    };
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty())
        .map(|(host, _)| host)
        .unwrap_or(authority);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

/// One location's target, from its own directives.
fn surface_of(directive: &Directive, route: String, self_port: Option<u16>) -> Option<Surface> {
    let child = |name: &str| directive.children.iter().find(|c| c.name == name);

    if let Some(proxy) = child("proxy_pass") {
        let value = proxy.args.first()?;
        if !value.starts_with("http://") && !value.starts_with("https://") {
            return None;
        }
        if value.contains('$') {
            return None;
        }
        // A location that proxies to this process is safe to catalogue and
        // pointless to mount: the pastebin already answers that route.
        let self_proxy = self_port.is_some() && is_loopback(value) && url_port(value) == self_port;
        return Some(Surface {
            route,
            line: directive.line,
            target: Target::Proxy {
                base: value.trim_end_matches('/').to_string(),
            },
            self_proxy,
        });
    }

    if let Some(alias) = child("alias") {
        let dir = alias.args.first()?;
        if !dir.starts_with('/') || dir.contains('$') {
            return None;
        }
        return Some(Surface {
            route,
            line: directive.line,
            target: Target::Static {
                dir: dir.trim_end_matches('/').to_string(),
            },
            self_proxy: false,
        });
    }

    if let Some(root) = child("root") {
        let dir = root.args.first()?;
        if !dir.starts_with('/') || dir.contains('$') {
            return None;
        }
        // `root` keeps the location's own path below the directory; `alias`
        // replaces it. Folding it in here makes both one `static` mount.
        let suffix = route.trim_matches('/');
        let dir = if suffix.is_empty() {
            dir.trim_end_matches('/').to_string()
        } else {
            format!("{}/{}", dir.trim_end_matches('/'), suffix)
        };
        return Some(Surface {
            route,
            line: directive.line,
            target: Target::Static { dir },
            self_proxy: false,
        });
    }

    None
}

fn walk(
    directives: &[Directive],
    prefix: &str,
    self_port: Option<u16>,
    out: &mut Vec<Surface>,
    skipped: &mut Vec<String>,
) {
    for directive in directives {
        if directive.name == "location" {
            let Some(route) = location_route(&directive.args) else {
                continue;
            };
            let route = match route {
                Route::Path(route) => join_route(prefix, &route),
                Route::Regex(pattern) => {
                    skipped.push(format!(
                        "line {}: location ~ {} not mounted (nginx rewrites from its captures)",
                        directive.line, pattern
                    ));
                    continue;
                }
                Route::Named => continue,
            };
            if let Some(surface) = surface_of(directive, route.clone(), self_port) {
                out.push(surface);
            }
            walk(&directive.children, &route, self_port, out, skipped);
        } else if !directive.children.is_empty() {
            // `server { location … }` and `if (…) { … }` both live here.
            walk(&directive.children, prefix, self_port, out, skipped);
        }
    }
}

/// Every mountable surface in one config fragment, in document order, with the
/// locations that could not be mounted and why.
pub fn scan(
    text: &str,
    self_port: Option<u16>,
) -> Result<(Vec<Surface>, Vec<String>), String> {
    let directives = parse(text)?;
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    walk(&directives, "", self_port, &mut out, &mut skipped);
    Ok((out, skipped))
}

/// Every mountable surface in one config fragment, in document order.
pub fn surfaces(text: &str, self_port: Option<u16>) -> Result<Vec<Surface>, String> {
    scan(text, self_port).map(|(surfaces, _)| surfaces)
}

// ── Names ───────────────────────────────────────────────────────────────────

/// A mount name fragment: lowercase, `[a-z0-9._-]`, no leading/trailing `.`
/// or `-`, at most `max` bytes.
pub fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in text.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            last_dash = false;
        } else if c == '.' || c == '_' {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let out = out.trim_matches(|c| c == '-' || c == '.').to_string();
    let mut truncated = out;
    if truncated.len() > max {
        truncated.truncate(max);
        while truncated.ends_with('-') || truncated.ends_with('.') {
            truncated.pop();
        }
    }
    truncated
}

fn with_suffix(base: &str, n: usize) -> String {
    let suffix = format!("-{n}");
    let room = MAX_NAME.saturating_sub(suffix.len());
    let mut head = base.to_string();
    if head.len() > room {
        head.truncate(room);
        while head.ends_with('-') || head.ends_with('.') {
            head.pop();
        }
    }
    format!("{head}{suffix}")
}

/// One name per surface of a file.
///
/// A file with one surface is that surface (`forgejo.conf` → `forgejo`). A file
/// with several is a namespace, so no surface gets the bare name: `zone42.conf`
/// → `zone42.hf`, `zone42.game`, … and a `location /` becomes `<file>.root`.
/// A mount named after a file must not silently mean one of its locations.
fn names_for(stem: &str, routes: &[String]) -> Vec<String> {
    let base = {
        let base = slug(stem, MAX_NAME);
        if base.is_empty() {
            "web".to_string()
        } else {
            base
        }
    };
    if routes.len() == 1 {
        return vec![base];
    }
    let mut used = BTreeSet::new();
    routes
        .iter()
        .map(|route| {
            let mut route_slug = slug(&route.trim_matches('/').replace('/', "."), 40);
            if let Some(rest) = route_slug.strip_prefix(&format!("{base}.")) {
                route_slug = rest.to_string();
            }
            if route_slug.is_empty() || route_slug == base {
                route_slug = "root".to_string();
            }
            let candidate = format!("{base}.{route_slug}");
            let first = if candidate.len() > MAX_NAME {
                with_suffix(&candidate, 2)
            } else {
                candidate
            };
            unique(first, &mut used)
        })
        .collect()
}

/// The first free name for a surface: two trees can name the same file, and a
/// mount name is one namespace for the whole host.
fn unique(candidate: String, taken: &mut BTreeSet<String>) -> String {
    if taken.insert(candidate.clone()) {
        return candidate;
    }
    let mut n = 2;
    loop {
        let attempt = with_suffix(&candidate, n);
        if taken.insert(attempt.clone()) {
            return attempt;
        }
        n += 1;
    }
}

// ── Generation ──────────────────────────────────────────────────────────────

/// One row of the catalog, and the provenance of one generated mount.
#[derive(Debug, Clone)]
pub struct WebTile {
    pub name: String,
    pub title: String,
    pub tree: Tree,
    pub route: String,
    pub file: PathBuf,
    pub line: usize,
    pub kind: &'static str,
    pub detail: String,
    pub port: Option<u16>,
    /// The upstream is not on this host; a loopback probe says nothing about it.
    pub remote: bool,
    /// A mount document already owns this name, so this surface's mount was not
    /// added (the document is the decision).
    pub shadowed: bool,
    /// The upstream is this service; it is already served here.
    pub self_proxy: bool,
}

#[derive(Debug, Default)]
pub struct Generated {
    pub docs: Vec<MountDoc>,
    pub tiles: Vec<WebTile>,
    pub notes: Vec<String>,
}

/// The trees to read: `KANT_NGINX_TILE_DIRS` (colon-separated) or the two live
/// trees. An explicit list replaces the default so a deployment can pin its set.
pub fn dirs() -> Vec<String> {
    if let Ok(value) = std::env::var("KANT_NGINX_TILE_DIRS") {
        return value
            .split(':')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
    }
    DEFAULT_DIRS.iter().map(|dir| dir.to_string()).collect()
}

fn self_port() -> Option<u16> {
    let bind = std::env::var("BIND_ADDR").ok()?;
    bind.rsplit_once(':')?.1.parse().ok()
}

/// Read the trees and build one mount document per surface.
pub fn generated() -> Generated {
    generated_in(&dirs(), self_port(), true)
}

/// `report_missing` is false in tests and for a caller-supplied tree: an absent
/// directory there is the caller's business, but an absent *live* tree is a
/// deployment that did not happen and must say so.
pub fn generated_in(dirs: &[String], self_port: Option<u16>, report_missing: bool) -> Generated {
    let mut generated = Generated::default();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for dir in dirs {
        let path = Path::new(dir);
        let tree = Tree::of(path);
        if !path.is_dir() {
            if report_missing {
                generated
                    .notes
                    .push(format!("nginx tree not found: {dir}"));
            }
            continue;
        }
        let mut files: Vec<PathBuf> = match std::fs::read_dir(path) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("conf"))
                .collect(),
            Err(error) => {
                generated
                    .notes
                    .push(format!("cannot read {dir}: {error}"));
                continue;
            }
        };
        files.sort();
        for file in files {
            generated.file(&file, tree, self_port, &mut taken);
        }
    }
    generated
}

impl Generated {
    fn file(
        &mut self,
        file: &Path,
        tree: Tree,
        self_port: Option<u16>,
        taken: &mut BTreeSet<String>,
    ) {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) => {
                self.notes
                    .push(format!("{}: {error}", file.display()));
                return;
            }
        };
        let (surfaces, skipped) = match scan(&text, self_port) {
            Ok(scanned) => scanned,
            Err(error) => {
                self.notes
                    .push(format!("{}: {error}", file.display()));
                return;
            }
        };
        for note in skipped {
            self.notes.push(format!("{}: {note}", file.display()));
        }
        if surfaces.is_empty() {
            return;
        }
        let stem = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("web");
        let routes: Vec<String> = surfaces.iter().map(|s| s.route.clone()).collect();
        let names = names_for(stem, &routes);
        for (surface, name) in surfaces.into_iter().zip(names) {
            let name = unique(name, taken);
            self.push(file, tree, surface, name);
        }
    }

    fn push(&mut self, file: &Path, tree: Tree, surface: Surface, name: String) {
        let title = format!("🌐 {}", surface.route);
        let description = format!(
            "nginx {} · {} {} · {file}:{}",
            tree.tag(),
            &surface.route,
            surface.kind(),
            line = surface.line,
            file = file.display()
        );
        let evidence = vec![format!(
            "{}:{} location {} → {}",
            file.display(),
            surface.line,
            surface.route,
            surface.detail()
        )];
        let mut hydration = vec![Slot {
            id: "nginx".to_string(),
            status: Status::Declared,
            evidence,
            note: String::new(),
        }];
        if surface.kind() == "static" {
            hydration.push(Slot {
                id: "interface".to_string(),
                status: Status::Deployed,
                evidence: vec![format!("served by this binary from {}", surface.detail())],
                note: String::new(),
            });
        }
        let remote = match &surface.target {
            Target::Proxy { base } => !is_loopback(base),
            Target::Static { .. } => false,
        };
        self.tiles.push(WebTile {
            name: name.clone(),
            title: title.clone(),
            tree,
            route: surface.route.clone(),
            file: file.to_path_buf(),
            line: surface.line,
            kind: surface.kind(),
            detail: surface.detail(),
            port: surface.port(),
            remote,
            shadowed: false,
            self_proxy: surface.self_proxy,
        });
        if surface.self_proxy {
            // Already answered by this process at its own route; a mount here
            // would only forward to itself.
            return;
        }
        self.docs.push(MountDoc {
            protocol: crate::tile_mount::PROTOCOL.to_string(),
            name,
            title,
            version: "0.1.0".to_string(),
            description,
            provider: surface.provider(),
            a11y: Vec::new(),
            tags: vec![
                "web".to_string(),
                "nginx".to_string(),
                tree.tag().to_string(),
                "generated".to_string(),
            ],
            source: file.display().to_string(),
            hydration,
            // A generated proxy mount forwards to an upstream that answers its
            // own auth; this host runs nothing of its own for it.
            auth: None,
            forward_auth: false,
        });
    }
}

// ── Catalog HTTP surface ────────────────────────────────────────────────────

fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

fn escape(text: &str) -> String {
    crate::priority::html_escape(text)
}

async fn probe(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// Map every port once, then answer each tile from that map.
async fn probe_ports(tiles: &[WebTile]) -> BTreeMap<u16, bool> {
    let ports: BTreeSet<u16> = tiles
        .iter()
        .filter(|tile| !tile.remote)
        .filter_map(|tile| tile.port)
        .collect();
    let checks: Vec<(u16, bool)> = futures::future::join_all(ports.into_iter().map(|port| async move {
        (port, probe(port).await)
    }))
    .await;
    checks.into_iter().collect()
}

fn static_ready(dir: &str) -> bool {
    Path::new(dir).is_dir()
}

/// `GET /api/web-tiles[?probe=1]` — the nginx web tiles as JSON.
pub async fn api(
    query: web::Query<BTreeMap<String, String>>,
    host: web::Data<crate::tile_host::TileHost>,
) -> HttpResponse {
    let table = host.get();
    let probe = query.get("probe").map(String::as_str) == Some("1");
    let ports = if probe {
        probe_ports(&table.web_tiles).await
    } else {
        BTreeMap::new()
    };
    let tiles: Vec<serde_json::Value> = table
        .web_tiles
        .iter()
        .map(|tile| {
            let reachable = match tile.kind {
                "http" if tile.self_proxy => Some(true),
                "http" if !tile.remote => ports.get(&tile.port.unwrap_or(0)).copied(),
                "http" => None,
                _ => Some(static_ready(&tile.detail)),
            };
            serde_json::json!({
                "name": tile.name,
                "title": tile.title,
                "tree": tile.tree.tag(),
                "route": tile.route,
                "file": tile.file.display().to_string(),
                "line": tile.line,
                "kind": tile.kind,
                "target": tile.detail,
                "port": tile.port,
                "remote": tile.remote,
                "shadowed": tile.shadowed,
                "self": tile.self_proxy,
                "reachable": reachable,
                "probed": probe && !tile.remote && !tile.self_proxy,
                "mount": if tile.shadowed || tile.self_proxy {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(format!("{}/tile/{}/", base_path(), tile.name))
                },
            })
        })
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "protocol": crate::tile_mount::PROTOCOL,
        "probed": probe,
        "tiles": tiles,
    }))
}

/// `GET /web-tiles` — every web surface in the nginx tree, mounted.
pub async fn page(
    req: HttpRequest,
    query: web::Query<BTreeMap<String, String>>,
    host: web::Data<crate::tile_host::TileHost>,
) -> HttpResponse {
    let table = host.get();
    let bp = base_path();
    let base_url = crate::handlers::normalized_base_url(&req, &bp);
    let probed = query.get("probe").map(String::as_str) == Some("1");
    let ports = if probed {
        probe_ports(&table.web_tiles).await
    } else {
        BTreeMap::new()
    };

    let mut rows = String::new();
    for tile in &table.web_tiles {
        let status = match tile.kind {
            "http" if tile.self_proxy => "<span class=\"up\">● self</span>".to_string(),
            "http" if tile.remote => "<span class=\"dim\">remote</span>".to_string(),
            "http" => {
                let port = tile.port.unwrap_or(0);
                match ports.get(&port) {
                    Some(true) => format!("<span class=\"up\">● :{port}</span>"),
                    Some(false) => format!("<span class=\"down\">○ :{port}</span>"),
                    None => format!("<span class=\"dim\">? :{port}</span>"),
                }
            }
            _ => {
                if static_ready(&tile.detail) {
                    "<span class=\"up\">● dir</span>".to_string()
                } else {
                    "<span class=\"down\">○ dir</span>".to_string()
                }
            }
        };
        let name = escape(&tile.name);
        let label = if tile.self_proxy {
            format!("{name}<div class=\"dim\">served by this binary at its own route</div>")
        } else if tile.shadowed {
            format!(
                "{name}<div class=\"dim\">not mounted: a mount document owns this name</div>"
            )
        } else {
            format!("<a href=\"{bp}/tile/{name}/\">{name}</a>")
        };
        rows.push_str(&format!(
            "<tr><td>{label}\
             <div class=\"dim\">{title}</div></td>\
             <td><code>{route}</code>\
             <div class=\"dim\">{file}:{line}</div></td>\
             <td><span class=\"kind\">{kind}</span>\
             <div class=\"path\">{target}</div></td>\
             <td>{status}</td></tr>",
            title = escape(&tile.title),
            route = escape(&tile.route),
            file = escape(&tile.file.display().to_string()),
            line = tile.line,
            kind = tile.kind,
            target = escape(&tile.detail),
            status = status,
        ));
    }
    if rows.is_empty() {
        rows.push_str(
            "<tr><td colspan=\"4\" class=\"dim\">no nginx surfaces: set KANT_NGINX_TILE_DIRS \
             to the trees to read</td></tr>",
        );
    }

    let notes = if table.notes.is_empty() {
        String::new()
    } else {
        let items: String = table
            .notes
            .iter()
            .map(|note| format!("<li>{}</li>", escape(note)))
            .collect();
        format!("<h2>Notes</h2><ul class=\"dim\">{items}</ul>")
    };

    let probe_link = if probed {
        format!("<a href=\"{bp}/web-tiles\">stop probing</a>")
    } else {
        format!("<a href=\"{bp}/web-tiles?probe=1\">probe upstreams</a>")
    };

    let body = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Web tiles</title>
<style>
body{{font-family:monospace;max-width:1200px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}} a:hover{{text-decoration:underline}}
h1{{color:#0f0}} h2{{color:#ffcc00;font-size:1em;margin-top:28px}}
table{{width:100%;border-collapse:collapse}}
th,td{{text-align:left;vertical-align:top;padding:8px 10px;border-bottom:1px solid #1c2b1c}}
th{{color:#8b949e;font-weight:normal;border-bottom:1px solid #2c4a2c}}
.dim{{color:#888;font-size:0.85em}}
.path{{color:#0a0;font-size:0.8em;word-break:break-all;margin-top:2px}}
.kind{{border:1px solid #4cc9f0;color:#4cc9f0;padding:0 5px;font-size:0.85em}}
.up{{color:#0f0}} .down{{color:#f66}}
</style></head><body>
<div><a href="{bp}/">🏠 Home</a> <a href="{bp}/tiles">🧩 Tile mounts</a> \
<a href="{bp}/api/web-tiles">📦 as JSON</a> {probe_link}</div>
<h1>🌐 Web tiles</h1>
<p class="dim">{count} web surface(s) read from the live nginx tree at startup.
An <code>http</code> surface is mounted as a client mount that reaches the same
upstream; a <code>static</code> surface is served by this binary itself.
<div class="dim">probe: {probe_state}. A probe is a 250 ms TCP connect to the
upstream, done only when asked — "listed" is not "reachable".</div></p>
<table>
<tr><th style="width:28%">mount</th><th style="width:34%">nginx location</th>\
<th style="width:28%">renderer</th><th>upstream</th></tr>
{rows}
</table>
{notes}
<p class="dim">Each row is also a <code>kant-tile/1</code> mount: 
<code>GET {base}/tile/&lt;name&gt;/</code>. The documents are generated from the
config, never written, so the tree is the only source of truth.</p>
</body></html>"#,
        bp = bp,
        count = table.web_tiles.len(),
        probe_state = if probed { "on" } else { "off" },
        probe_link = probe_link,
        rows = rows,
        notes = notes,
        base = base_url.trim_end_matches('/'),
    );
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICES: &str = r#"
# a comment with a proxy_pass http://127.0.0.1:1/ in it
location /forgejo/ {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
}

location /twitterstorm/kpi/ {
    proxy_pass http://127.0.0.1:3313/;
}
location /twitterstorm/report/ {
    alias /var/www/solana.solfunmeme.com/report/;
}
"#;

    #[test]
    fn every_proxying_and_static_location_is_a_surface() {
        let surfaces = surfaces(SERVICES, None).expect("parse");
        assert_eq!(surfaces.len(), 3);
        assert_eq!(
            surfaces[0].target,
            Target::Proxy {
                base: "http://127.0.0.1:3000".into()
            }
        );
        assert_eq!(surfaces[1].route, "/twitterstorm/kpi/");
        assert_eq!(
            surfaces[2].target,
            Target::Static {
                dir: "/var/www/solana.solfunmeme.com/report".into()
            }
        );
    }

    #[test]
    fn a_server_block_is_walked_and_nested_locations_keep_their_prefix() {
        let text = r#"
server {
    server_name example.test;
    location /app/ {
        proxy_pass http://127.0.0.1:9000/;
        location /app/deep/ {
            proxy_pass http://127.0.0.1:9001/;
        }
    }
}
"#;
        let surfaces = surfaces(text, None).expect("parse");
        let routes: Vec<&str> = surfaces.iter().map(|s| s.route.as_str()).collect();
        assert_eq!(routes, vec!["/app/", "/app/deep/"]);
    }

    #[test]
    fn location_modifiers_are_not_part_of_the_route() {
        let text = "location ^~ /dasl-tiles/libipld/ { proxy_pass http://127.0.0.1:18011/; }\n\
                    location = /health { proxy_pass http://127.0.0.1:9000/health; }\n";
        let surfaces = surfaces(text, None).expect("parse");
        assert_eq!(surfaces[0].route, "/dasl-tiles/libipld/");
        assert_eq!(surfaces[1].route, "/health");
    }

    #[test]
    fn a_self_proxy_is_catalogued_but_not_mounted() {
        let text = "location /tile/ipfs/ { proxy_pass http://127.0.0.1:8090/tile/ipfs/; }\n";
        let mine = surfaces(text, Some(8090)).expect("parse");
        assert_eq!(mine.len(), 1);
        assert!(mine[0].self_proxy);

        let another = surfaces(text, Some(8091)).expect("parse");
        assert_eq!(another.len(), 1);
        assert!(!another[0].self_proxy);
    }

    #[test]
    fn a_variable_upstream_is_refused_not_guessed() {
        let text = "location /x/ { proxy_pass http://$backend:8080/; }\n";
        assert!(surfaces(text, None).expect("parse").is_empty());
    }

    #[test]
    fn root_folds_the_location_path_in_and_alias_does_not() {
        let text = "location /proofs/ { root /var/www/site; }\n\
                    location /static/ { alias /srv/files/; }\n";
        let surfaces = surfaces(text, None).expect("parse");
        assert_eq!(
            surfaces[0].target,
            Target::Static {
                dir: "/var/www/site/proofs".into()
            }
        );
        assert_eq!(
            surfaces[1].target,
            Target::Static {
                dir: "/srv/files".into()
            }
        );
    }

    #[test]
    fn names_are_the_file_for_one_surface_and_file_plus_route_for_many() {
        let one = names_for("forgejo", &["/forgejo/".to_string()]);
        assert_eq!(one, vec!["forgejo"]);

        let many = names_for(
            "zone42",
            &[
                "/zone42/lmfdb/".to_string(),
                "/zone42/hf/".to_string(),
                "/zone42/game/".to_string(),
            ],
        );
        assert_eq!(
            many,
            vec!["zone42.lmfdb", "zone42.hf", "zone42.game"]
        );
        for name in &many {
            assert!(crate::tile_mount::valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_multi_surface_file_is_a_namespace_with_no_bare_name() {
        let names = names_for(
            "dashboard",
            &[
                "/dashboard/ebpf".to_string(),
                "/dashboard/search".to_string(),
            ],
        );
        assert_eq!(names, vec!["dashboard.ebpf", "dashboard.search"]);

        // The root location is the file's index, and says so.
        let root = names_for(
            "control-node",
            &["/".to_string(), "/health".to_string()],
        );
        assert_eq!(root, vec!["control-node.root", "control-node.health"]);
    }

    #[test]
    fn a_name_taken_by_another_tree_gets_a_deterministic_suffix() {
        let mut taken: BTreeSet<String> = BTreeSet::new();
        assert_eq!(unique("pastebin-beta".into(), &mut taken), "pastebin-beta");
        assert_eq!(
            unique("pastebin-beta".into(), &mut taken),
            "pastebin-beta-2"
        );
        assert!(crate::tile_mount::valid_name("pastebin-beta-2"));
    }

    #[test]
    fn a_regex_location_is_reported_not_mounted_wrong() {
        let text = "location ~ ^/golive/(?<branch>.*)$ {\n    proxy_pass http://127.0.0.1:38888/;\n}\n\
                    location /golive/ { proxy_pass http://127.0.0.1:38888/; }\n";
        let (surfaces, skipped) = scan(text, None).expect("parse");
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].route, "/golive/");
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("rewrites"), "{:?}", skipped);
    }

    #[test]
    fn names_are_unique_bounded_and_valid() {
        let routes: Vec<String> = (0..12).map(|i| format!("/very/long/path/{i}/")).collect();
        let names = names_for(
            "golive-branch-buffy-account-health-fail-closed-20261009",
            &routes,
        );
        let unique: BTreeSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        for name in &names {
            assert!(name.len() <= MAX_NAME, "{name}");
            assert!(crate::tile_mount::valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_broken_fragment_is_an_error_not_a_partial_table() {
        assert!(surfaces("location /x/ { proxy_pass http://127.0.0.1:1/; ", None).is_err());
        assert!(surfaces("location /x/ { proxy_pass http://127.0.0.1:1/ }", None).is_err());
    }

    #[test]
    fn the_generator_reads_a_tree_and_reports_a_missing_one() {
        let dir = std::env::temp_dir().join(format!("kant-web-tiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("demo.conf"),
            "location /demo/ { proxy_pass http://127.0.0.1:12345/; }\n",
        )
        .expect("write");

        std::fs::write(
            dir.join("self.conf"),
            "location /self/ { proxy_pass http://127.0.0.1:12346/; }\n",
        )
        .expect("write");

        let generated = generated_in(&[dir.display().to_string()], Some(12346), true);
        assert_eq!(generated.docs.len(), 1, "a self proxy is not mounted");
        assert_eq!(generated.docs[0].name, "demo");
        assert_eq!(generated.docs[0].provider.kind(), "http");
        assert_eq!(generated.tiles.len(), 2);
        assert!(generated.tiles.iter().any(|tile| tile.self_proxy));
        let demo = generated
            .tiles
            .iter()
            .find(|tile| tile.name == "demo")
            .expect("demo tile");
        assert_eq!(demo.port, Some(12345));

        let missing = generated_in(&["/nonexistent/nginx-tree".to_string()], None, true);
        assert!(missing.docs.is_empty());
        assert_eq!(missing.notes.len(), 1);

        let quiet = generated_in(&["/nonexistent/nginx-tree".to_string()], None, false);
        assert!(quiet.notes.is_empty());

        std::fs::remove_dir_all(&dir).expect("rm");
    }
}
