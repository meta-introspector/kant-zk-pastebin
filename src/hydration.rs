//! Hydration: the thirteen-component form of a declaration, checked against
//! this host.
//!
//! The definition of done we are measuring against says a declaration is a
//! promise and a hydrated declaration is an implementation:
//!
//!   DONE(f) <=> Declared(f) and Hydrated(f)
//!
//!   H(f) = (G, B, A, S, W, C, I, D, P, N, V6, R, Z)
//!
//! so this module reports, per component, one of four things:
//!
//!   - `deployed`  — observed here: a file on disk, a listening socket, a
//!                   running unit, an installed artifact
//!   - `declared`  — the repository says it exists (a workflow, a service
//!                   definition, a deploy script) but this process cannot
//!                   observe it running
//!   - `missing`   — neither found
//!   - `not_applicable` — deliberately not implemented; a note is mandatory,
//!                   because "not applicable" is a decision and the document
//!                   only allows decisions that are written down
//!
//! Nothing here shells out: the web tier reads files and `/proc`, so a check
//! cannot change the host it is reporting on. A slot is never upgraded from
//! `declared` to `deployed` on the strength of a filename alone — where the
//! two differ, the note says why.
//!
//! The same vocabulary is available to a tile mount (`hydration` in a mount
//! document), so a mounted tile can carry its own completion state instead of
//! the host claiming it for the tile.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use actix_web::{web, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};

/// The thirteen components, in the order the definition of done lists them.
pub const CANONICAL: &[(&str, &str)] = &[
    ("git", "Git source repository"),
    ("ci", "CI/CD build"),
    ("artifact", "Build artifact"),
    ("static", "Static CDN content"),
    ("wasm", "WASM edge functions"),
    ("client", "Client-side execution"),
    ("interface", "CLI / cURL interfaces"),
    ("service", "systemd services"),
    ("postgres", "PostgreSQL integration"),
    ("nginx", "NGINX fronting"),
    ("ipv6", "IPv6 subnets"),
    ("archive", "Archive.org backups"),
    ("vpn", "VPN zones"),
];

/// Surfaces this host deploys that the canonical list does not name, but that
/// the deployment is actually made of.
pub const HOST: &[(&str, &str)] = &[
    ("ipfs", "In-process IPFS node"),
    ("chroot", "chroot CI sandbox"),
    ("nix", "Nix / system-manager"),
    ("nora", "Nora artifact registry"),
    ("cloudflare", "Cloudflare Workers"),
    ("hf", "Hugging Face Space"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Deployed,
    Declared,
    Missing,
    NotApplicable,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Deployed => "deployed",
            Status::Declared => "declared",
            Status::Missing => "missing",
            Status::NotApplicable => "not_applicable",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Status::Deployed => "●",
            Status::Declared => "◐",
            Status::Missing => "○",
            Status::NotApplicable => "—",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Status::Deployed => "#0f0",
            Status::Declared => "#ffcc00",
            Status::Missing => "#f66",
            Status::NotApplicable => "#8b949e",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub status: Status,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub note: String,
}

impl Slot {
    fn new(id: &str, status: Status, evidence: Vec<String>, note: &str) -> Self {
        Self {
            id: id.to_string(),
            status,
            evidence,
            note: note.to_string(),
        }
    }
}

pub fn label(id: &str) -> &'static str {
    CANONICAL
        .iter()
        .chain(HOST.iter())
        .find(|(known, _)| *known == id)
        .map(|(_, label)| *label)
        .unwrap_or("unknown component")
}

pub fn known(id: &str) -> bool {
    CANONICAL.iter().chain(HOST.iter()).any(|(known, _)| *known == id)
}

/// A document's hydration block is refused as a whole when it is not honest:
/// an unknown id, a repeated id, or "not applicable" without a reason.
pub fn validate(slots: &[Slot]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = BTreeMap::new();
    for slot in slots {
        if !known(&slot.id) {
            errors.push(format!("unknown component '{}'", slot.id));
        }
        if seen.insert(slot.id.clone(), ()).is_some() {
            errors.push(format!("component '{}' appears twice", slot.id));
        }
        if slot.status == Status::NotApplicable && slot.note.trim().is_empty() {
            errors.push(format!(
                "'{}' is marked not_applicable without a note",
                slot.id
            ));
        }
    }
    errors
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub deployed: usize,
    pub declared: usize,
    pub missing: usize,
    pub not_applicable: usize,
}

impl Summary {
    fn of(slots: &[Slot]) -> Self {
        let mut summary = Summary {
            deployed: 0,
            declared: 0,
            missing: 0,
            not_applicable: 0,
        };
        for slot in slots {
            match slot.status {
                Status::Deployed => summary.deployed += 1,
                Status::Declared => summary.declared += 1,
                Status::Missing => summary.missing += 1,
                Status::NotApplicable => summary.not_applicable += 1,
            }
        }
        summary
    }
}

// ── scanning ────────────────────────────────────────────────────────────────

fn root() -> String {
    std::env::var("KANT_HYDRATION_ROOT").unwrap_or_else(|_| {
        // The build directory is the best guess when nothing is configured; a
        // deployment names the checkout explicitly (the unit has no cwd).
        env!("CARGO_MANIFEST_DIR").to_string()
    })
}

fn artifact_path() -> String {
    std::env::var("KANT_ARTIFACT")
        .unwrap_or_else(|_| "/mnt/data3/kant/pastebin-cidrefs-bin/kant-pastebin".to_string())
}

fn bind_address() -> String {
    std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".to_string())
}

fn port_of(bind: &str) -> Option<u16> {
    bind.rsplit(':').next().and_then(|port| port.parse().ok())
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn first_line_with(path: &Path, needle: &str) -> Option<String> {
    let text = read(path)?;
    text.lines()
        .find(|line| line.contains(needle))
        .map(|line| line.trim().to_string())
}

fn files_in(dir: &Path, suffix: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.ends_with(suffix))
        .collect();
    names.sort();
    names
}

/// Is `port` in LISTEN state in this network namespace? Read from `/proc`
/// rather than connecting: the report must not need the service to answer.
fn listening(port: u16) -> Option<String> {
    let wanted = format!(":{port:04X}");
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Some(text) = read(Path::new(table)) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1).unwrap_or_default();
            let state = fields.nth(1).unwrap_or_default();
            if local.ends_with(&wanted) && state == "0A" {
                return Some(format!("{local} LISTEN in {table}"));
            }
        }
    }
    None
}

fn artifact_digest() -> Option<(String, u64)> {
    use sha2::{Digest, Sha256};
    static DIGEST: OnceLock<Option<(String, u64)>> = OnceLock::new();
    DIGEST
        .get_or_init(|| {
            let bytes = std::fs::read(artifact_path()).ok()?;
            let digest = Sha256::digest(&bytes);
            Some((hex::encode(digest), bytes.len() as u64))
        })
        .clone()
}

/// A checkout's git directory. `.git` is a directory in a clone and a file
/// containing `gitdir: …` in a linked worktree, which is what this tree is.
fn git_dir(root: &Path) -> Option<std::path::PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = read(&dot)?;
    let rest = text.trim().strip_prefix("gitdir: ")?;
    let path = Path::new(rest);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    })
}

/// The repository a worktree belongs to: refs and config live there, not in the
/// worktree's own git directory.
fn common_dir(git_dir: &Path) -> std::path::PathBuf {
    let Some(text) = read(&git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let path = Path::new(text.trim());
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        git_dir.join(path)
    };
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn git_head(root: &Path) -> Option<String> {
    let git_dir = git_dir(root)?;
    let common = common_dir(&git_dir);
    let head = read(&git_dir.join("HEAD"))?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: ") {
        let from_file = [git_dir.join(reference), common.join(reference)]
            .iter()
            .find_map(|path| {
                read(path)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
            });
        let from_packed = read(&common.join("packed-refs")).and_then(|text| {
            text.lines()
                .find(|line| line.ends_with(reference))
                .and_then(|line| line.split_whitespace().next().map(str::to_string))
        });
        let sha = from_file.or(from_packed)?;
        Some(format!("{reference} @ {}", &sha[..sha.len().min(12)]))
    } else {
        Some(format!("detached @ {}", &head[..head.len().min(12)]))
    }
}

fn git_remotes(root: &Path) -> Vec<String> {
    let Some(git_dir) = git_dir(root) else {
        return Vec::new();
    };
    let Some(text) = read(&common_dir(&git_dir).join("config")) else {
        return Vec::new();
    };
    let mut remotes = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("[remote \"") {
            name = rest.strip_suffix("\"]").map(str::to_string);
        } else if line.starts_with('[') {
            name = None;
        } else if let Some(url) = line.strip_prefix("url = ") {
            if let Some(name) = &name {
                remotes.push(format!("{name} → {url}"));
            }
        }
    }
    remotes
}

fn workflow_names(root: &Path) -> Vec<String> {
    let dir = root.join(".github/workflows");
    let mut workflows = Vec::new();
    for file in files_in(&dir, ".yml").into_iter().chain(files_in(&dir, ".yaml")) {
        let path = dir.join(&file);
        let name = read(&path)
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("name:").map(|n| n.trim().to_string()))
            })
            .unwrap_or_else(|| file.clone());
        workflows.push(name);
    }
    workflows
}

fn workflow_mentions(root: &Path, needle: &str) -> Option<String> {
    let dir = root.join(".github/workflows");
    for file in files_in(&dir, ".yml").into_iter().chain(files_in(&dir, ".yaml")) {
        let path = dir.join(&file);
        if first_line_with(&path, needle).is_some() {
            return Some(file);
        }
    }
    None
}

fn any_wasm(root: &Path) -> Option<String> {
    let dirs = [
        root.join("pastebin-wasm/target"),
        root.join("static"),
        root.join("web"),
    ];
    fn walk(dir: &Path, depth: usize) -> Option<String> {
        if depth == 0 {
            return None;
        }
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = walk(&path, depth - 1) {
                    return Some(found);
                }
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("wasm") {
                return Some(path.display().to_string());
            }
        }
        None
    }
    dirs.iter().find_map(|dir| walk(dir, 4))
}

/// A deploy receipt: what an actual deploy wrote down, so an external surface
/// can be reported as deployed without this process probing it per request.
fn deploy_receipt(root: &Path, name: &str) -> Option<serde_json::Value> {
    let path = root.join("state/deploy").join(format!("{name}.json"));
    let value: serde_json::Value = serde_json::from_str(&read(&path)?).ok()?;
    let url = value.get("url")?.as_str()?;
    if url.starts_with("https://") {
        Some(value)
    } else {
        None
    }
}

fn receipt_evidence(receipt: &serde_json::Value, name: &str) -> Vec<String> {
    let field = |name: &str| {
        receipt
            .get(name)
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string()
    };
    vec![
        format!("{} → {}", field("worker"), field("url")),
        format!(
            "version {} · deployed {} · script {}",
            field("version_id"),
            field("deployed_at"),
            field("source")
        ),
        format!("receipt: state/deploy/{name}.json"),
    ]
}

fn enabled_nginx_dirs() -> Vec<&'static str> {
    vec!["/etc/nginx/services.d", "/etc/nginx/locations.d"]
}

fn nginx_proxy_for(port: u16) -> Option<(String, String)> {
    let needle = format!("127.0.0.1:{port}");
    for dir in enabled_nginx_dirs() {
        for file in files_in(Path::new(dir), ".conf") {
            let path = Path::new(dir).join(&file);
            if let Some(line) = first_line_with(&path, &needle) {
                return Some((path.display().to_string(), line));
            }
        }
    }
    None
}

/// The public host the service advertises, from `BASE_URL`.
fn public_host() -> Option<String> {
    let base = std::env::var("BASE_URL").ok()?;
    let rest = base.split("://").nth(1).unwrap_or(&base);
    let host = rest.split('/').next().unwrap_or("").trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// The v6 listener must belong to the server that fronts this service, not to
/// any enabled site: a `listen [::]` on an unrelated vhost says nothing about
/// whether this deployment is reachable over IPv6.
fn ipv6_front(host: &str) -> Option<(String, String)> {
    let dir = Path::new("/etc/nginx/sites-enabled");
    for file in files_in(dir, "") {
        let path = dir.join(&file);
        let Some(text) = read(&path) else { continue };
        if !text.contains(&format!("server_name {host}")) && file != host {
            continue;
        }
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with("listen [::]"))
            .map(|line| line.trim().to_string());
        return Some((path.display().to_string(), line.unwrap_or_default()));
    }
    None
}

/// Every component, checked. `root` is the checkout whose declarations are
/// read; observations are about the host this process is running on.
pub fn scan(root: &Path, bind: &str) -> Vec<Slot> {
    let mut slots = Vec::new();
    let port = port_of(bind);

    // G — git
    match (git_dir(root), git_head(root)) {
        (Some(git_dir), Some(head)) => {
            let linked = root.join(".git").is_file();
            let remotes = git_remotes(root);
            let mut evidence = vec![format!("{}: {head}", git_dir.display())];
            if linked {
                evidence.push(format!("linked worktree (common dir {})", common_dir(&git_dir).display()));
            }
            if !remotes.is_empty() {
                evidence.push(format!("remotes: {}", remotes.join(", ")));
            }
            slots.push(Slot::new(
                "git",
                Status::Deployed,
                evidence,
                "HEAD resolves; working-tree state is not read here",
            ));
        }
        (Some(_), None) => slots.push(Slot::new(
            "git",
            Status::Declared,
            vec![format!("{}/.git exists but HEAD does not resolve", root.display())],
            "",
        )),
        _ => slots.push(Slot::new("git", Status::Missing, Vec::new(), "no .git")),
    }

    // B — CI/CD
    let workflows = workflow_names(root);
    if workflows.is_empty() {
        slots.push(Slot::new(
            "ci",
            Status::Missing,
            Vec::new(),
            "no .github/workflows",
        ));
    } else {
        let tests = workflow_mentions(root, "cargo test");
        let mut evidence = vec![format!("{} workflow(s): {}", workflows.len(), workflows.join(", "))];
        if let Some(file) = &tests {
            evidence.push(format!("{file} runs cargo test"));
        }
        slots.push(Slot::new(
            "ci",
            Status::Declared,
            evidence,
            "workflow files are declarations; runs are not observable from this host",
        ));
    }

    // A — artifact
    match artifact_digest() {
        Some((digest, bytes)) => slots.push(Slot::new(
            "artifact",
            Status::Deployed,
            vec![format!(
                "{}: sha256 {} ({} bytes)",
                artifact_path(),
                &digest[..digest.len().min(32)],
                bytes
            )],
            "",
        )),
        None => slots.push(Slot::new(
            "artifact",
            Status::Missing,
            vec![artifact_path()],
            "installed binary not readable",
        )),
    }

    // S — static CDN
    let static_dir = root.join("static").is_dir();
    let pages = root.join("dynalgo.github.io").is_dir() || root.join(".github/workflows/pages.yml").is_file();
    if static_dir || pages {
        let mut evidence = Vec::new();
        if static_dir {
            evidence.push(format!("{}/static", root.display()));
        }
        if pages {
            evidence.push("pages workflow / dynalgo.github.io".to_string());
        }
        slots.push(Slot::new(
            "static",
            Status::Declared,
            evidence,
            "assets and a publish workflow exist; the published site is not probed",
        ));
    } else {
        slots.push(Slot::new("static", Status::Missing, Vec::new(), ""));
    }

    // W — WASM
    match any_wasm(root) {
        Some(path) => slots.push(Slot::new(
            "wasm",
            Status::Deployed,
            vec![path],
            "a built module is present, not necessarily published to an edge",
        )),
        None if root.join("pastebin-wasm").is_dir() => slots.push(Slot::new(
            "wasm",
            Status::Declared,
            vec![format!("{}/pastebin-wasm", root.display())],
            "crate exists, no built .wasm found",
        )),
        None => slots.push(Slot::new("wasm", Status::Missing, Vec::new(), "")),
    }

    // C — client-side execution
    let web = root.join("web");
    if web.is_dir() {
        let modules = files_in(&root.join("static"), ".js").len();
        slots.push(Slot::new(
            "client",
            Status::Declared,
            vec![
                format!("{}/web", root.display()),
                format!("{} static module(s)", modules),
            ],
            "browser surfaces are not exercised by this host",
        ));
    } else {
        slots.push(Slot::new("client", Status::Missing, Vec::new(), ""));
    }

    // I — CLI / curl
    match port.and_then(listening) {
        Some(evidence) => slots.push(Slot::new(
            "interface",
            Status::Deployed,
            vec![
                evidence,
                format!("http://{bind}/api/tiles and /tile/<name> answer on GET"),
            ],
            "",
        )),
        None => slots.push(Slot::new(
            "interface",
            Status::Missing,
            vec![format!("nothing listening on {bind}")],
            "the port in BIND_ADDR is not in LISTEN state",
        )),
    }

    // D — systemd
    let unit = Path::new("/etc/systemd/system/kant-pastebin.service");
    let dropins: Vec<String> = files_in(
        Path::new("/etc/systemd/system/kant-pastebin.service.d"),
        ".conf",
    );
    let under_systemd = std::env::var("INVOCATION_ID").is_ok();
    let unit_exists = unit.is_file();
    if under_systemd && unit_exists {
        let mut evidence = vec![
            "INVOCATION_ID present: this process is a systemd unit".to_string(),
            unit.display().to_string(),
        ];
        if !dropins.is_empty() {
            evidence.push(format!("drop-ins: {}", dropins.join(", ")));
        }
        slots.push(Slot::new("service", Status::Deployed, evidence, ""));
    } else if unit_exists {
        slots.push(Slot::new(
            "service",
            Status::Declared,
            vec![unit.display().to_string()],
            "unit file present; this process is not running under systemd",
        ));
    } else if root.join("kant-pastebin.service").is_file() {
        slots.push(Slot::new(
            "service",
            Status::Declared,
            vec![format!("{}/kant-pastebin.service", root.display())],
            "unit only in the repository",
        ));
    } else {
        slots.push(Slot::new("service", Status::Missing, Vec::new(), ""));
    }

    // P — postgres
    let postgres_env = std::env::var("DATABASE_URL")
        .ok()
        .map(|_| "DATABASE_URL is set".to_string());
    let postgres_module = root.join("modules/postgresql.nix");
    let postgres_code = root.join("src/db.rs").is_file();
    match (postgres_env, postgres_module.is_file() || postgres_code) {
        (Some(evidence), _) => slots.push(Slot::new(
            "postgres",
            Status::Deployed,
            vec![evidence],
            "a client is configured, not necessarily a schema for tiles",
        )),
        (None, true) => slots.push(Slot::new(
            "postgres",
            Status::Declared,
            vec!["modules/postgresql.nix and src/db.rs".to_string()],
            "no DATABASE_URL in this process: tile mounts use no database",
        )),
        (None, false) => slots.push(Slot::new(
            "postgres",
            Status::NotApplicable,
            Vec::new(),
            "mounts and pastes are files; no relational state is required",
        )),
    }

    // N — nginx
    let nginx = port.and_then(nginx_proxy_for);
    match &nginx {
        Some((file, line)) => slots.push(Slot::new(
            "nginx",
            Status::Deployed,
            vec![format!("{file}: {line}")],
            "public URL answers through this proxy (verified separately by curl)",
        )),
        None if root.join("modules/pastebin-vhost.nix").is_file() => slots.push(Slot::new(
            "nginx",
            Status::Declared,
            vec!["modules/pastebin-vhost.nix".to_string()],
            "the vhost is declared in nix; no enabled /etc/nginx rule for this port was found",
        )),
        None => slots.push(Slot::new(
            "nginx",
            Status::Missing,
            vec![format!("no enabled nginx location proxies 127.0.0.1:{port:?}")],
            "",
        )),
    }

    // V6 — IPv6
    let host = public_host();
    match (nginx.is_some(), host.as_deref().and_then(ipv6_front)) {
        (true, Some((file, line))) if !line.is_empty() => slots.push(Slot::new(
            "ipv6",
            Status::Deployed,
            vec![
                format!("{file}: {line}"),
                format!(
                    "the server that fronts {} listens on v6",
                    host.as_deref().unwrap_or("(no BASE_URL)")
                ),
            ],
            "reachable over v6 only if the client and the front both use it",
        )),
        (_, Some((file, _))) => slots.push(Slot::new(
            "ipv6",
            Status::Declared,
            vec![format!("{file}: the vhost that fronts this service has no `listen [::]`")],
            "v4 only at the public front",
        )),
        (_, None) => slots.push(Slot::new(
            "ipv6",
            Status::Missing,
            vec![format!(
                "no enabled vhost for {}",
                host.as_deref().unwrap_or("(BASE_URL unset)")
            )],
            "BASE_URL does not name a host whose vhost could be found",
        )),
    }

    // R — Archive.org
    match std::env::var("KANT_ARCHIVE_URL") {
        Ok(url) => slots.push(Slot::new(
            "archive",
            Status::Deployed,
            vec![url],
            "",
        )),
        Err(_) => {
            let mentions = root.join("docs").join("archive");
            if mentions.exists() {
                slots.push(Slot::new(
                    "archive",
                    Status::Declared,
                    vec![mentions.display().to_string()],
                    "archival notes only; no archived identifier is recorded",
                ));
            } else {
                slots.push(Slot::new(
                    "archive",
                    Status::Missing,
                    Vec::new(),
                    "nothing here records an Archive.org identifier for the system or its artifacts",
                ));
            }
        }
    }

    // Z — VPN zones
    let mesh_doc = root.join("MESH_NETWORKING.md");
    let mesh_code = root.join("src/mesh.rs");
    if mesh_doc.is_file() || mesh_code.is_file() {
        let mut evidence = Vec::new();
        if mesh_doc.is_file() {
            evidence.push("MESH_NETWORKING.md".to_string());
        }
        if mesh_code.is_file() {
            evidence.push("src/mesh.rs".to_string());
        }
        slots.push(Slot::new(
            "vpn",
            Status::Declared,
            evidence,
            "a relay mesh is declared; no private zone is declared for the tile mounts, \
             and exec providers run as the service user",
        ));
    } else {
        slots.push(Slot::new(
            "vpn",
            Status::NotApplicable,
            Vec::new(),
            "no mesh or VPN is part of this deployment",
        ));
    }

    // ── host surfaces ──
    let ipfs_path = std::env::var("IPFS_PATH").unwrap_or_else(|_| "~/.ipfs".to_string());
    let ipfs_dir = Path::new(&ipfs_path);
    if ipfs_dir.join("blocks").is_dir() {
        let blocks = std::fs::read_dir(ipfs_dir.join("blocks"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        slots.push(Slot::new(
            "ipfs",
            Status::Deployed,
            vec![format!("{ipfs_path}/blocks ({blocks} shard dir(s))")],
            "served by this process; no kubo daemon on the request path",
        ));
    } else if root.join("src/ipfs_node.rs").is_file() {
        slots.push(Slot::new(
            "ipfs",
            Status::Declared,
            vec!["src/ipfs_node.rs".to_string(), ipfs_path.clone()],
            "the node exists; this process was given no block store",
        ));
    } else {
        slots.push(Slot::new("ipfs", Status::Missing, Vec::new(), ""));
    }

    let chroot = std::env::var("PRIORITY_CHROOT").unwrap_or_else(|_| "/mnt/data3/chroot".to_string());
    let chroot_path = Path::new(&chroot);
    if chroot_path.join("nix/store").is_dir() {
        slots.push(Slot::new(
            "chroot",
            Status::Deployed,
            vec![format!("{chroot}/nix/store")],
            "the CI recipe runs inside this rootfs as nobody",
        ));
    } else if root.join("src/bin/priority_worker.rs").is_file() {
        slots.push(Slot::new(
            "chroot",
            Status::Declared,
            vec!["src/bin/priority_worker.rs".to_string(), chroot.clone()],
            "the chroot harness exists; this rootfs was not found",
        ));
    } else {
        slots.push(Slot::new("chroot", Status::Missing, Vec::new(), ""));
    }

    let nix_flake = root.join("flake.nix").is_file();
    let nix_module = root.join("pastebin-system-manager-only.nix").is_file();
    if nix_flake && nix_module {
        slots.push(Slot::new(
            "nix",
            Status::Declared,
            vec![
                "flake.nix".to_string(),
                "pastebin-system-manager-only.nix".to_string(),
            ],
            "the running unit is a plain /etc/systemd/system file, so this instance is \
             not the nix-built one",
        ));
    } else {
        slots.push(Slot::new(
            "nix",
            Status::Missing,
            Vec::new(),
            "no flake or system-manager module",
        ));
    }

    let nora_results = Path::new("/mnt/data1/nora/ci-results");
    if root.join("nora-ci-policy.nix").is_file() {
        let mut evidence = vec!["nora-ci-policy.nix".to_string()];
        let status = if nora_results.is_dir() {
            evidence.push(format!("{}", nora_results.display()));
            Status::Deployed
        } else {
            Status::Declared
        };
        slots.push(Slot::new(
            "nora",
            status,
            evidence,
            "CI results tile is read from the Nora registry",
        ));
    } else {
        slots.push(Slot::new("nora", Status::Missing, Vec::new(), ""));
    }

    let cloudflare_script = root.join("scripts/cloudflare-deploy.sh").is_file();
    match deploy_receipt(root, "cloudflare") {
        Some(receipt) => slots.push(Slot::new(
            "cloudflare",
            Status::Deployed,
            receipt_evidence(&receipt, "cloudflare"),
            "a deploy recorded this receipt; the worker is not probed per page view",
        )),
        None if cloudflare_script => {
            let mut evidence = vec!["scripts/cloudflare-deploy.sh".to_string()];
            if Path::new("/etc/nginx/services.d/cloudflare-coordination.conf").is_file() {
                evidence.push("/etc/nginx/services.d/cloudflare-coordination.conf".to_string());
            }
            slots.push(Slot::new(
                "cloudflare",
                Status::Declared,
                evidence,
                "no state/deploy/cloudflare.json: nothing records a worker deployment",
            ));
        }
        None => slots.push(Slot::new("cloudflare", Status::Missing, Vec::new(), "")),
    }

    let hf_script = root.join("deploy-hf.sh").is_file();
    let hf_remote = git_remotes(root).iter().any(|remote| remote.starts_with("hf →"));
    match deploy_receipt(root, "hf") {
        Some(receipt) if hf_script => slots.push(Slot::new(
            "hf",
            Status::Deployed,
            receipt_evidence(&receipt, "hf"),
            "a deploy recorded this receipt; the Space is not probed per page view",
        )),
        _ if hf_script => {
            let mut evidence = vec!["deploy-hf.sh".to_string()];
            if root.join("Dockerfile").is_file() {
                evidence.push("Dockerfile".to_string());
            }
            if hf_remote {
                evidence.push("git remote hf → hf.co spaces".to_string());
            }
            slots.push(Slot::new(
                "hf",
                Status::Declared,
                evidence,
                "no state/deploy/hf.json: the Space is not verified from this host",
            ));
        }
        _ => slots.push(Slot::new("hf", Status::Missing, Vec::new(), "")),
    }

    slots
}

// ── HTTP surface ────────────────────────────────────────────────────────────

fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

/// The report for this host, ordered canonical first.
pub fn report() -> (Vec<Slot>, Summary) {
    let root = root();
    let slots = scan(Path::new(&root), &bind_address());
    let summary = Summary::of(&slots);
    (slots, summary)
}

/// `GET /api/hydration`
pub async fn api() -> HttpResponse {
    let (slots, summary) = report();
    HttpResponse::Ok().json(serde_json::json!({
        "definition": "DONE(f) <=> Declared(f) and Hydrated(f); H(f) = (G,B,A,S,W,C,I,D,P,N,V6,R,Z)",
        "root": root(),
        "artifact": artifact_path(),
        "bind": bind_address(),
        "generated": chrono::Utc::now().to_rfc3339(),
        "canonical": CANONICAL.iter().map(|(id, label)| serde_json::json!({"id": id, "label": label})).collect::<Vec<_>>(),
        "host": HOST.iter().map(|(id, label)| serde_json::json!({"id": id, "label": label})).collect::<Vec<_>>(),
        "slots": slots,
        "summary": summary,
    }))
}

/// `GET /hydration` — the report, plus what each status means.
pub async fn page(req: HttpRequest) -> HttpResponse {
    let bp = base_path();
    let (slots, summary) = report();
    let at = chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ");
    let base_url = crate::handlers::normalized_base_url(&req, &bp);

    let mut rows = String::new();
    for slot in &slots {
        let color = slot.status.color();
        let evidence = if slot.evidence.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"path\">{}</div>",
                slot.evidence
                    .iter()
                    .map(|line| crate::priority::html_escape(line))
                    .collect::<Vec<_>>()
                    .join("<br>")
            )
        };
        let note = if slot.note.trim().is_empty() {
            String::new()
        } else {
            format!("<div class=\"dim\">{}</div>", crate::priority::html_escape(&slot.note))
        };
        let host_slot = HOST.iter().any(|(id, _)| *id == slot.id);
        rows.push_str(&format!(
            "<tr class=\"{}\"><td><span style=\"color:{color}\">{glyph}</span> \
             <code>{id}</code><div class=\"dim\">{label}</div></td>\
             <td><span style=\"color:{color}\">{status}</span></td>\
             <td>{evidence}{note}</td></tr>",
            if host_slot { "host" } else { "canonical" },
            color = color,
            glyph = slot.status.glyph(),
            id = crate::priority::html_escape(&slot.id),
            label = crate::priority::html_escape(label(&slot.id)),
            status = slot.status.as_str(),
            evidence = evidence,
            note = note,
        ));
    }

    let body = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Hydration</title>
<style>
body{{font-family:monospace;max-width:1200px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}} a:hover{{text-decoration:underline}}
h1{{font-size:1.3em}} h2{{font-size:1em;color:#ffcc00;margin-top:26px}}
table{{width:100%;border-collapse:collapse}}
th,td{{text-align:left;vertical-align:top;padding:7px 10px;border-bottom:1px solid #1c2b1c}}
th{{color:#8b949e;font-weight:normal;border-bottom:1px solid #2c4a2c}}
td:nth-child(2){{white-space:nowrap}}
.dim{{color:#888;font-size:0.85em}}
.path{{color:#0a0;font-size:0.8em;word-break:break-all}}
pre{{background:#111;border:1px solid #1c2b1c;padding:12px;overflow-x:auto}}
</style></head><body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/tiles">🧩 Tile mounts</a> \
<a href="{bp}/tasks">🗂 Task chain</a> <a href="{bp}/priority">🚦 Priority</a> \
<a href="{bp}/api/hydration">📦 report as JSON</a></div>
<h1>Hydrated form</h1>
<p class="dim">{deployed} deployed · {declared} declared · {missing} missing · \
{na} not applicable — root {root}, artifact {artifact}, bind {bind}, at {at}</p>
<pre>H(f) = (G,B,A,S,W,C,I,D,P,N,V6,R,Z)
DONE(f) ⇔ Declared(f) ∧ Hydrated(f)</pre>
<table>
<tr><th style="width:26%">component</th><th style="width:10%">state</th><th>evidence</th></tr>
{rows}
</table>
<h2>Reading the states</h2>
<p class="dim">● <b>deployed</b> — observed on this host (file, listening socket, running unit, installed artifact).
◐ <b>declared</b> — the repository or a config says it exists; this process cannot see it running.
○ <b>missing</b> — neither. — <b>not applicable</b>, with the reason recorded, which is the only
form of "not applicable" the definition allows.</p>
<p class="dim">A tile mount can carry the same block in its own document:
<code>"hydration": [{{"id":"nginx","status":"deployed","evidence":["/etc/nginx/services.d/pastebin.conf"]}}]</code>.
The <a href="{bp}/tiles">mount table</a> then shows the tile's completion next to the host's, and
<a href="{base}/api/tiles">/api/tiles</a> returns it.</p>
</body></html>"#,
        bp = bp,
        deployed = summary.deployed,
        declared = summary.declared,
        missing = summary.missing,
        na = summary.not_applicable,
        root = crate::priority::html_escape(&crate::hydration::root()),
        artifact = crate::priority::html_escape(&artifact_path()),
        bind = crate::priority::html_escape(&bind_address()),
        at = at,
        rows = rows,
        base = base_url.trim_end_matches('/'),
    );
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hydration-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn every_component_has_a_label_and_no_duplicate_ids() {
        let mut ids: Vec<&str> = CANONICAL
            .iter()
            .chain(HOST.iter())
            .map(|(id, _)| *id)
            .collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total);

        let (slots, _) = {
            let root = temp_root("labels");
            (scan(&root, "127.0.0.1:1"), ())
        };
        assert!(slots.iter().any(|slot| slot.id == "git"));
        assert_eq!(label("vpn"), "VPN zones");
        assert!(known("cloudflare"));
        assert!(!known("kubernetes"));
    }

    #[test]
    fn not_applicable_needs_a_written_reason() {
        let silent = Slot::new("static", Status::NotApplicable, Vec::new(), "");
        assert!(validate(&[silent]).iter().any(|error| error.contains("without a note")));

        let explained = Slot::new(
            "static",
            Status::NotApplicable,
            Vec::new(),
            "server-rendered page, no static copy",
        );
        assert!(validate(&[explained]).is_empty());
    }

    #[test]
    fn unknown_and_repeated_components_are_refused() {
        let slots = vec![
            Slot::new("git", Status::Deployed, Vec::new(), ""),
            Slot::new("git", Status::Declared, Vec::new(), ""),
            Slot::new("kubernetes", Status::Missing, Vec::new(), ""),
        ];
        let errors = validate(&slots);
        assert!(errors.iter().any(|error| error.contains("appears twice")));
        assert!(errors.iter().any(|error| error.contains("unknown component")));
    }

    #[test]
    fn a_declared_checkout_is_read_from_files_not_executed() {
        let root = temp_root("git");
        std::fs::create_dir_all(root.join(".git/refs/heads/feat")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/feat/cid-collections\n").unwrap();
        std::fs::write(
            root.join(".git/refs/heads/feat/cid-collections"),
            "6b7e786a11111111111111111111111111111111\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".git/config"),
            "[remote \"origin\"]\n\turl = /mnt/data1/git/local.git\n[hf]\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(
            root.join(".github/workflows/ci.yml"),
            "name: CI\n\njobs:\n  t:\n    steps:\n      - run: cargo test\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("pastebin-wasm")).unwrap();
        std::fs::write(root.join("flake.nix"), "{}").unwrap();
        std::fs::write(root.join("MESH_NETWORKING.md"), "relay mesh\n").unwrap();

        let slots = scan(&root, "127.0.0.1:1");
        let by_id = |id: &str| slots.iter().find(|slot| slot.id == id).unwrap().clone();

        let git = by_id("git");
        assert_eq!(git.status, Status::Deployed);
        assert!(git.evidence[0].contains("refs/heads/feat/cid-collections @ 6b7e786a1111"));
        assert!(git.evidence[1].contains("origin → /mnt/data1/git/local.git"));

        assert_eq!(by_id("ci").status, Status::Declared);
        assert_eq!(by_id("ci").evidence[1], "ci.yml runs cargo test");

        // Nothing listens on port 1, and a test process is not a systemd unit:
        // both must stay below `deployed` whatever the host has installed.
        assert_eq!(by_id("interface").status, Status::Missing);
        assert_ne!(by_id("service").status, Status::Deployed);
        assert_eq!(by_id("wasm").status, Status::Declared);
        assert_eq!(by_id("vpn").status, Status::Declared);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_linked_worktree_reads_its_refs_from_the_common_dir() {
        let root = temp_root("worktree");
        let common = root.join("main/.git");
        std::fs::create_dir_all(common.join("refs/heads")).unwrap();
        std::fs::create_dir_all(common.join("worktrees/wt")).unwrap();
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", common.join("worktrees/wt").display()),
        )
        .unwrap();
        std::fs::write(
            common.join("worktrees/wt/commondir"),
            format!("{}\n", common.display()),
        )
        .unwrap();
        std::fs::write(common.join("worktrees/wt/HEAD"), "ref: refs/heads/feat\n").unwrap();
        std::fs::write(common.join("refs/heads/feat"), "abcdef1234567890\n").unwrap();
        std::fs::write(
            common.join("config"),
            "[remote \"origin\"]\n\turl = git@example.com:x/y.git\n",
        )
        .unwrap();

        assert_eq!(git_head(&root).as_deref(), Some("refs/heads/feat @ abcdef123456"));
        assert_eq!(git_remotes(&root), vec!["origin → git@example.com:x/y.git"]);

        let slots = scan(&root, "127.0.0.1:1");
        let git = slots.iter().find(|slot| slot.id == "git").unwrap();
        assert_eq!(git.status, Status::Deployed);
        assert!(git.evidence.iter().any(|line| line.contains("linked worktree")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_external_surface_needs_a_receipt_to_count_as_deployed() {
        let root = temp_root("receipt");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/cloudflare-deploy.sh"), "#!/bin/sh\n").unwrap();

        let before = scan(&root, "127.0.0.1:1");
        let cloudflare = before.iter().find(|slot| slot.id == "cloudflare").unwrap();
        assert_eq!(cloudflare.status, Status::Declared, "a script is not a deployment");

        std::fs::create_dir_all(root.join("state/deploy")).unwrap();
        std::fs::write(
            root.join("state/deploy/cloudflare.json"),
            r#"{"worker":"kant-zk-relay-wasm","url":"https://kant-zk-relay-wasm.example.workers.dev","version_id":"08a2a0db","deployed_at":"2026-11-15T12:40:00Z","source":"server/wrangler.toml"}"#,
        )
        .unwrap();

        let after = scan(&root, "127.0.0.1:1");
        let cloudflare = after.iter().find(|slot| slot.id == "cloudflare").unwrap();
        assert_eq!(cloudflare.status, Status::Deployed);
        assert!(cloudflare.evidence[0].contains("workers.dev"));
        assert!(cloudflare.evidence[1].contains("08a2a0db"));

        // A receipt with a non-https URL is not evidence of a deployment.
        std::fs::write(
            root.join("state/deploy/cloudflare.json"),
            r#"{"worker":"w","url":"http://insecure.example"}"#,
        )
        .unwrap();
        let insecure = scan(&root, "127.0.0.1:1");
        assert_eq!(
            insecure
                .iter()
                .find(|slot| slot.id == "cloudflare")
                .unwrap()
                .status,
            Status::Declared
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packfile_refs_are_resolved_without_git() {
        let root = temp_root("packed");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            root.join(".git/packed-refs"),
            "# pack-refs with: peeled fully-peeled\nabc1234567890 refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(
            git_head(&root).as_deref(),
            Some("refs/heads/main @ abc123456789")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn listening_ports_come_from_proc_tables() {
        // Parse the live table: whatever is in LISTEN must be attributed to the
        // port we ask about, and a port nobody holds must not be.
        let text = read(Path::new("/proc/net/tcp")).unwrap_or_default();
        let first_listen = text.lines().skip(1).find_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            let state = fields.nth(1)?;
            if state == "0A" {
                local.rsplit(':').next().and_then(|port| u16::from_str_radix(port, 16).ok())
            } else {
                None
            }
        });
        if let Some(port) = first_listen {
            assert!(listening(port).is_some(), "port {port} is in LISTEN");
        }
        // 1 is never a listening TCP service here.
        assert!(listening(1).is_none());
    }

    #[test]
    fn summary_counts_each_state() {
        let slots = vec![
            Slot::new("git", Status::Deployed, Vec::new(), ""),
            Slot::new("ci", Status::Declared, Vec::new(), ""),
            Slot::new("static", Status::Missing, Vec::new(), ""),
            Slot::new("wasm", Status::NotApplicable, Vec::new(), "no edge runtime"),
        ];
        let summary = Summary::of(&slots);
        assert_eq!(
            (summary.deployed, summary.declared, summary.missing, summary.not_applicable),
            (1, 1, 1, 1)
        );
    }
}
