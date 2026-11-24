//! Priority queue for pastes that carry code links.
//!
//! A paste that names a GitHub repository or an IPFS object is a request to do
//! something with that code: fetch it, build it, test it. Those pastes are worth
//! more attention than the rest of the spool, so they get a queue of their own
//! (`/priority`), a tile on the paste itself, and a review gate. Nothing runs
//! until a human approves the item; approval is the only trigger, and the run
//! itself happens in a separate process (`kant-priority-worker`) inside the
//! chroot, never in the web tier.
//!
//! The state is event-sourced in two append-only journals next to the spool:
//!
//!   decisions.jsonl — written by the web tier (the human's approve/reject)
//!   runs.jsonl      — written by the worker (running, then passed/failed)
//!
//! Two writers, one reader each: the web tier and the worker run as different
//! users, so neither rewrites the other's file. The current state is the
//! reduction of those events, which also gives the audit trail a review needs:
//! who decided, when, and what the build printed.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DECISIONS: &str = "decisions.jsonl";
pub const RUNS: &str = "runs.jsonl";
pub const SCAN: &str = "scan.jsonl";
pub const LOGS: &str = "logs";

/// How much of a record the scanner reads. Links live in prose, and a paste
/// that is 5 MB of HTML has its links near the top; reading the whole spool to
/// find them would make the first `/priority` load wait on 5.8 GB of uploads.
const SCAN_READ_LIMIT: usize = 512 * 1024;

/// Files bigger than this are not scanned at all: pastes are text, uploads are
/// the large things, and an upload's bytes are not a link list.
const SCAN_SKIP_ABOVE: u64 = 4 * 1024 * 1024;

/// The directory holding the journals. `PRIORITY_DIR` wins, so a deployment can
/// put the state somewhere the web user can write without touching the spool;
/// the default is a dot-directory inside the spool, which every spool walker
/// already skips because it only ever looks at files.
pub fn state_dir(spool: &str) -> PathBuf {
    match std::env::var("PRIORITY_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => Path::new(spool).join(".priority"),
    }
}

// ── link extraction ─────────────────────────────────────────────────────────

/// One GitHub reference. `kind` says how much the paste pinned: a bare repo
/// means "whatever the default branch is now", which is a weaker claim than a
/// commit, and the queue shows the difference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubRef {
    pub repo: String,
    pub reference: Option<String>,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpfsRef {
    pub cid: String,
    pub kind: String,
}

/// One `kant-tile/1` mount document pasted as a paste.
///
/// A tile paste is not code to fetch and build: the document *is* the thing to
/// launch, so it takes its place in the queue beside a repository instead of
/// being scanned for one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileRef {
    pub name: String,
    /// builtin | cdylib | exec | http | static, as the document names it.
    pub provider: String,
    /// Where the renderer sends the request: a route, a base URL, a directory
    /// or a command, exactly as the document says.
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links {
    pub github: Vec<GithubRef>,
    pub ipfs: Vec<IpfsRef>,
    #[serde(default)]
    pub tiles: Vec<TileRef>,
}

impl Links {
    pub fn is_empty(&self) -> bool {
        self.github.is_empty() && self.ipfs.is_empty() && self.tiles.is_empty()
    }

    /// Whether this paste is asking for something to be fetched and built, or
    /// for a tile to be launched. A raw block CID (`bafkrei…`) is the content
    /// of another paste, not a tree to build, so it stays informational.
    pub fn is_candidate(&self) -> bool {
        !self.github.is_empty()
            || !self.tiles.is_empty()
            || self.ipfs.iter().any(|i| i.kind != "block")
    }

    /// Higher is more actionable. A pinned commit beats a branch because the
    /// build is reproducible; a repo beats a file link; an IPFS tree beats
    /// nothing at all.
    pub fn priority(&self) -> u32 {
        let mut score = 0;
        for gh in &self.github {
            score += match gh.kind.as_str() {
                "commit" => 40,
                "tree" | "blob" => 30,
                "pull" => 25,
                _ => 20,
            };
            if gh.reference.is_some() && gh.kind == "repo" {
                score += 5;
            }
        }
        for ip in &self.ipfs {
            score += if ip.kind == "block" { 1 } else { 15 };
        }
        // A tile is one launch, not a build; it ranks below a pinned commit and
        // above a directory CID.
        for _ in &self.tiles {
            score += 18;
        }
        score.min(100)
    }
}

/// Whether a path segment is a GitHub page rather than an owner.
fn reserved(segment: &str) -> bool {
    matches!(
        segment,
        "orgs" | "organizations" | "features" | "marketplace" | "sponsors" | "topics" | "about"
            | "pricing" | "login" | "join" | "site" | "apps" | "settings" | "notifications"
            | "explore" | "trending" | "collections" | "events" | "readme" | "security"
            | "enterprise" | "contact" | "team" | "users" | "search" | "new"
    )
}

fn clean_segment(segment: &str) -> Option<String> {
    let segment = segment
        .trim_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '~'))
        })
        .trim_end_matches(".git")
        // Trailing dots are prose ellipsis, not a repository name.
        .trim_end_matches('.');
    let ok = !segment.is_empty()
        && segment.len() <= 100
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '~'));
    if ok {
        Some(segment.to_string())
    } else {
        None
    }
}

/// Pull the `owner/repo[/kind/ref]` out of a token that mentions GitHub.
fn github_ref_from(token: &str) -> Option<GithubRef> {
    // Both `https://github.com/o/r` and the scp form `git@github.com:o/r.git`.
    let after = token
        .find("github.com/")
        .map(|at| &token[at + "github.com/".len()..])
        .or_else(|| token.find("github.com:").map(|at| &token[at + "github.com:".len()..]))?;
    let parts: Vec<&str> = after.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    if reserved(parts[0]) {
        return None;
    }
    let owner = clean_segment(parts[0])?;
    let repo = clean_segment(parts[1])?;
    let full = format!("{}/{}", owner, repo);
    let kind = parts.get(2).copied().unwrap_or("");
    let reference = parts.get(3).and_then(|r| clean_segment(r));
    match kind {
        "tree" => Some(GithubRef {
            repo: full,
            reference,
            kind: "tree".into(),
        }),
        "blob" => Some(GithubRef {
            repo: full,
            reference,
            kind: "blob".into(),
        }),
        "commit" | "commits" => Some(GithubRef {
            repo: full,
            reference,
            kind: "commit".into(),
        }),
        "pull" | "pulls" => Some(GithubRef {
            repo: full,
            reference: parts.get(3).and_then(|n| clean_segment(n)),
            kind: "pull".into(),
        }),
        _ => Some(GithubRef {
            repo: full,
            reference: None,
            kind: "repo".into(),
        }),
    }
}

fn is_base32_cid(token: &str) -> bool {
    token.len() >= 40
        && token.len() <= 130
        && token.starts_with('b')
        && token
            .chars()
            .all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c))
}

fn is_base58_cid(token: &str) -> bool {
    token.len() == 46
        && token.starts_with("Qm")
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() && !matches!(c, '0' | 'O' | 'I' | 'l'))
}

/// Split on anything that cannot be inside a URL or a CID, then classify.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '<' | '>' | ')' | '(' | ']' | '[' | '{' | '}' | '`' | ',' | ';' | '|'
            )
    })
    .filter(|t| !t.is_empty())
}

/// Every GitHub and IPFS reference in `content`, deduplicated in first-seen
/// order. The paste's own `CID:` header is not content, so callers pass the
/// body; scanning the header would make every paste reference itself.
pub fn extract(content: &str) -> Links {
    let mut links = Links::default();
    let mut seen_gh: Vec<String> = Vec::new();
    let mut seen_ipfs: Vec<String> = Vec::new();

    for token in tokens(content) {
        if token.contains("github.com") {
            if let Some(gh) = github_ref_from(token) {
                let key = format!("{}/{}/{}", gh.repo, gh.kind, gh.reference.clone().unwrap_or_default());
                if !seen_gh.contains(&key) {
                    seen_gh.push(key);
                    links.github.push(gh);
                }
            }
        }
        // `/ipfs/<cid>` anywhere, plus bare CIDs in prose.
        let cid_token = token.rsplit('/').next().unwrap_or(token);
        let cid_token = cid_token.trim_end_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || c.is_ascii_lowercase())
        });
        let is_cid = is_base32_cid(cid_token) || is_base58_cid(cid_token);
        if is_cid && !seen_ipfs.iter().any(|s| s == cid_token) {
            seen_ipfs.push(cid_token.to_string());
            let kind = if cid_token.starts_with("bafkrei") {
                "block"
            } else {
                "dir"
            };
            links.ipfs.push(IpfsRef {
                cid: cid_token.to_string(),
                kind: kind.into(),
            });
        }
    }
    links.tiles = tile_docs(content);
    links
}

/// The protocol string a tile paste carries. One constant, because a document
/// that says anything else is not a tile this binary mounts.
const TILE_PROTOCOL: &str = "kant-tile/1";

/// One `TileRef` from a parsed JSON value, or `None` when the value is not a
/// mount document.
fn tile_ref(value: &serde_json::Value) -> Option<TileRef> {
    if value.get("protocol")?.as_str()? != TILE_PROTOCOL {
        return None;
    }
    let name = value.get("name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let provider = value.get("provider")?;
    let kind = provider.get("kind")?.as_str()?;
    let detail = ["route", "base", "dir"]
        .iter()
        .find_map(|key| provider.get(*key).and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    Some(TileRef {
        name: name.to_string(),
        provider: kind.to_string(),
        detail,
    })
}

/// Every `kant-tile/1` document in `content`, in first-seen order.
///
/// A tile paste is a mount document (`docs/TILE_MOUNT_PROTOCOL.md`): JSON with
/// `protocol`, `name` and `provider`. The document is looked for anywhere in
/// the body, so a note that quotes a tile — the JSON in a fenced block under a
/// paragraph — is still a tile paste rather than a second format for the same
/// object. The check is behind a substring test so the spool scan does not pay
/// a JSON parse for every ordinary paste.
pub fn tile_docs(content: &str) -> Vec<TileRef> {
    let mut tiles = Vec::new();
    if !content.contains(TILE_PROTOCOL) {
        return tiles;
    }
    let Some(start) = content.find('{') else {
        return tiles;
    };
    // A streaming deserializer stops at the first value; trailing prose after
    // the document is not an error worth dropping the tile for.
    let stream = serde_json::Deserializer::from_str(&content[start..]).into_iter::<serde_json::Value>();
    for value in stream {
        let Ok(value) = value else { break };
        if let Some(tile) = tile_ref(&value) {
            if !tiles.iter().any(|t: &TileRef| t.name == tile.name) {
                tiles.push(tile);
            }
        }
    }
    tiles
}

// ── records ─────────────────────────────────────────────────────────────────

/// One line of `index.jsonl`, the fields the queue needs.
#[derive(Clone, Debug, Deserialize)]
struct IndexLine {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

/// A paste that carries code links, plus whatever the journals say about it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub filename: String,
    pub cid: Option<String>,
    pub timestamp: String,
    pub links: Links,
    pub priority: u32,
    /// pending | approved | rejected | running | passed | failed | unsupported | error
    pub state: String,
    pub reviewer: Option<String>,
    pub note: Option<String>,
    pub decided_at: Option<String>,
    pub runs: usize,
    pub last_run: Option<RunRecord>,
    /// The task this paste was written for, when `/xref` found one. Empty is
    /// the honest value: a paste that names no task belongs to no task, and a
    /// guess would make the queue look planned.
    #[serde(default)]
    pub task: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default)]
    pub id: String,
    /// running | passed | failed | unsupported | error
    pub state: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    /// Where the code came from: `github:owner/repo@ref` or `ipfs:<cid>`.
    #[serde(default)]
    pub source: String,
    /// The recipe that was detected: cargo/package/make/test-sh/pytest/…
    #[serde(default)]
    pub recipe: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Tail of the run's output.
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct Decision {
    id: String,
    decision: String,
    #[serde(default)]
    reviewer: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

fn read_lines(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Append one JSON line. O_APPEND means the web tier's decision and the
/// worker's run events never interleave inside a line, so neither needs a lock.
fn append_line(path: &Path, line: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
    let mut line = line.to_string();
    line.push('\n');
    file.write_all(line.as_bytes())
        .map_err(|e| format!("cannot append to {}: {}", path.display(), e))
}

/// Reduce the journals: last decision per id, last run event per id.
fn reduced(
    dir: &Path,
) -> (
    BTreeMap<String, Decision>,
    BTreeMap<String, RunRecord>,
    BTreeMap<String, usize>,
) {
    let mut decisions = BTreeMap::new();
    let mut runs: BTreeMap<String, RunRecord> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    for line in read_lines(&dir.join(DECISIONS)) {
        if let Ok(decision) = serde_json::from_str::<Decision>(&line) {
            if !decision.id.is_empty() {
                decisions.insert(decision.id.clone(), decision);
            }
        }
    }
    for line in read_lines(&dir.join(RUNS)) {
        if let Ok(run) = serde_json::from_str::<RunRecord>(&line) {
            if !run.id.is_empty() {
                // `running` and its terminal state are one run, not two: the
                // counter counts runs, the map keeps the latest event.
                if run.state != "running" {
                    *counts.entry(run.id.clone()).or_insert(0) += 1;
                }
                runs.insert(run.id.clone(), run);
            }
        }
    }
    (decisions, runs, counts)
}

fn state_of(decision: Option<&Decision>, run: Option<&RunRecord>) -> String {
    if let Some(decision) = decision {
        // A decision taken *after* the run's start is newer than the run, so it
        // wins — which is what makes approving a failed item run it again.
        // Both timestamps come from `Utc::now().to_rfc3339()`, so the comparison
        // is on the same format and offset.
        let decided = decision.at.as_deref().unwrap_or("");
        let after_run = run.map_or(true, |r| r.started_at.is_empty() || decided > r.started_at.as_str());
        if after_run {
            return match decision.decision.as_str() {
                "approve" => "approved".to_string(),
                "reject" => "rejected".to_string(),
                _ => "pending".to_string(),
            };
        }
    }
    if let Some(run) = run {
        if matches!(run.state.as_str(), "running" | "passed" | "failed" | "unsupported" | "error") {
            return run.state.clone();
        }
    }
    "pending".to_string()
}

fn item_from(
    index: &IndexLine,
    links: Links,
    decisions: &BTreeMap<String, Decision>,
    runs: &BTreeMap<String, RunRecord>,
    counts: &BTreeMap<String, usize>,
) -> Item {
    let decision = decisions.get(&index.id);
    let run = runs.get(&index.id);
    Item {
        id: index.id.clone(),
        title: index
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| index.id.clone()),
        filename: index
            .filename
            .clone()
            .unwrap_or_else(|| format!("{}.txt", index.id)),
        cid: index.cid.clone(),
        timestamp: index.timestamp.clone().unwrap_or_default(),
        priority: links.priority(),
        links,
        state: state_of(decision, run),
        reviewer: decision.and_then(|d| d.reviewer.clone()),
        note: decision.and_then(|d| d.note.clone()),
        decided_at: decision.and_then(|d| d.at.clone()),
        runs: counts.get(&index.id).copied().unwrap_or(0),
        last_run: run.cloned(),
        task: String::new(),
    }
}

// ── scanning the spool ──────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ScanSummary {
    pub scanned: usize,
    pub candidates: usize,
    pub scanned_at: String,
    pub spool: String,
}

/// The paste's content without the writer's metadata header.
///
/// The header (`Title:`, `Keywords:`, `CID:`, …) describes the paste; the body
/// is what the reader wrote, so links are only looked for there. Scanning the
/// header would make every paste reference its own CID.
pub fn body_of(bytes: &[u8]) -> &[u8] {
    // A record is laid out as
    //
    //   --- <name> ---            (banner, on some records)
    //   Title: …                  (header: `Key: value`, one per line)
    //   CID: …
    //   <blank line>
    //   the content
    //
    // The header describes the paste and includes its own `CID:`/`IPFS:` lines;
    // scanning those would make every paste a candidate for its own block. So
    // skip the banner and the header, and answer the rest.
    let text = bytes;
    let end_of = |start: usize| -> usize {
        text[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| start + p)
            .unwrap_or(text.len())
    };
    let mut offset = 0;
    let first_end = end_of(0);
    let first = &text[..first_end];
    if first.starts_with(b"--- ") && first.ends_with(b" ---") {
        offset = (first_end + 1).min(text.len());
    }
    let mut line_start = offset;
    while line_start < text.len() {
        let end = end_of(line_start);
        let line = &text[line_start..end];
        if line.is_empty() {
            offset = (end + 1).min(text.len());
            break;
        }
        // Header keys are capitalised (`Title:`, `CID:`, `Reply-To:`); a URL's
        // scheme is not, which is what keeps a body whose first line is
        // `https://…` from being mistaken for one.
        let header = line
            .split(|&b| b == b':')
            .next()
            .map(|key| {
                !key.is_empty()
                    && key.len() < 24
                    && key[0].is_ascii_uppercase()
                    && key.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .unwrap_or(false)
            && line.contains(&b':');
        if !header {
            break;
        }
        line_start = end + 1;
        offset = line_start.min(text.len());
    }
    // With no blank line, the header ran to the end: the body is empty.
    if offset >= text.len() {
        return &text[text.len()..];
    }
    &text[offset..]
}

fn text_like(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        None | Some("txt")
            | Some("md")
            | Some("html")
            | Some("htm")
            | Some("json")
            | Some("jsonl")
            | Some("toml")
            | Some("yaml")
            | Some("yml")
            | Some("nix")
            | Some("rs")
            | Some("py")
            | Some("js")
            | Some("ts")
            | Some("sh")
            | Some("lean")
            | Some("c")
            | Some("h")
            | Some("go")
            | Some("csv")
            | Some("log")
    )
}

/// Extract the links from one stored record.
pub fn links_for_record(path: &Path) -> Links {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Links::default(),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if meta.len() > SCAN_SKIP_ABOVE || !text_like(&name) {
        return Links::default();
    }
    let mut bytes = Vec::new();
    match fs::File::open(path) {
        Ok(mut file) => {
            use std::io::Read;
            let mut buf = vec![0u8; SCAN_READ_LIMIT];
            let read = file.read(&mut buf).unwrap_or(0);
            bytes.extend_from_slice(&buf[..read]);
        }
        Err(_) => return Links::default(),
    }
    let content = String::from_utf8_lossy(body_of(&bytes));
    extract(&content)
}

/// Read the spool's index and write the candidate list to `scan.jsonl`.
///
/// Cheap on purpose: it stats every record but only reads the text-shaped ones,
/// and caps each read, so a refresh is seconds rather than a walk of the whole
/// spool.
pub fn scan(spool: &str) -> Result<ScanSummary, String> {
    let index_path = Path::new(spool).join("index.jsonl");
    let text = fs::read_to_string(&index_path)
        .map_err(|e| format!("cannot read {}: {}", index_path.display(), e))?;

    let mut out = String::new();
    let mut scanned = 0usize;
    let mut candidates = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<IndexLine>(line) else {
            continue;
        };
        if entry.id.is_empty() {
            continue;
        }
        let filename = entry
            .filename
            .clone()
            .unwrap_or_else(|| format!("{}.txt", entry.id));
        let links = links_for_record(&Path::new(spool).join(&filename));
        scanned += 1;
        if !links.is_candidate() {
            continue;
        }
        candidates += 1;
        let item = item_from(
            &entry,
            links,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        out.push_str(&serde_json::to_string(&item).map_err(|e| e.to_string())?);
        out.push('\n');
    }

    let dir = state_dir(spool);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let target = dir.join(SCAN);
    let tmp = dir.join(format!("{}.tmp", SCAN));
    fs::write(&tmp, out.as_bytes()).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, &target).map_err(|e| format!("cannot rename {}: {}", target.display(), e))?;

    Ok(ScanSummary {
        scanned,
        candidates,
        scanned_at: chrono::Utc::now().to_rfc3339(),
        spool: spool.to_string(),
    })
}

fn read_scan(dir: &Path) -> Vec<Item> {
    read_lines(&dir.join(SCAN))
        .into_iter()
        .filter_map(|line| serde_json::from_str::<Item>(&line).ok())
        .collect()
}

/// Whether the cached scan is missing or older than the spool's index.
pub fn scan_is_stale(spool: &str) -> bool {
    let dir = state_dir(spool);
    let scan = dir.join(SCAN);
    let index = Path::new(spool).join("index.jsonl");
    let scan_time = match fs::metadata(&scan).and_then(|m| m.modified()) {
        Ok(time) => time,
        Err(_) => return true,
    };
    match fs::metadata(&index).and_then(|m| m.modified()) {
        Ok(index_time) => index_time > scan_time,
        Err(_) => false,
    }
}

/// The whole queue: cached scan plus journal state, strongest first.
/// The paste → task map `/xref` writes. Absent means nobody has built the
/// cross reference yet, which is not an error: the queue simply has no task
/// column until it exists.
fn tasks_of_pastes(dir: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(dir.join("xref-posts.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn items(spool: &str) -> Vec<Item> {
    let dir = state_dir(spool);
    let (decisions, runs, counts) = reduced(&dir);
    let index = index_of(spool);
    let tasks = tasks_of_pastes(&dir);
    let mut items: Vec<Item> = read_scan(&dir)
        .into_iter()
        .map(|item| {
            // The scan line already carries the links; the journals carry the
            // state. `item_from` needs the index line only for metadata, which
            // the scan already copied, so an approval reuses the scanned item.
            let mut item = item;
            let decision = decisions.get(&item.id);
            let run = runs.get(&item.id);
            item.state = state_of(decision, run);
            item.reviewer = decision.and_then(|d| d.reviewer.clone());
            item.note = decision.and_then(|d| d.note.clone());
            item.decided_at = decision.and_then(|d| d.at.clone());
            item.runs = counts.get(&item.id).copied().unwrap_or(0);
            item.last_run = run.cloned();
            item.task = tasks.get(&item.id).cloned().unwrap_or_default();
            if item.filename.is_empty() {
                if let Some(entry) = index.get(&item.id) {
                    item.filename = entry
                        .filename
                        .clone()
                        .unwrap_or_else(|| format!("{}.txt", item.id));
                }
            }
            item
        })
        .collect();
    items.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

fn index_of(spool: &str) -> BTreeMap<String, IndexLine> {
    let mut map = BTreeMap::new();
    for line in read_lines(&Path::new(spool).join("index.jsonl")) {
        if let Ok(entry) = serde_json::from_str::<IndexLine>(&line) {
            map.insert(entry.id.clone(), entry);
        }
    }
    map
}

pub fn item(spool: &str, id: &str) -> Option<Item> {
    items(spool).into_iter().find(|item| item.id == id)
}

/// The queue's entry for one paste, rescanning once if the cache predates it.
///
/// The queue is `scan.jsonl`, a cached walk of the spool, so a paste written a
/// minute ago is legitimately absent from it. One entry should not answer
/// "does not exist" about a file that is sitting in the spool: look again
/// after a scan, and only then say no.
pub fn item_fresh(spool: &str, id: &str) -> Option<Item> {
    if let Some(item) = item(spool, id) {
        return Some(item);
    }
    if !index_of(spool).contains_key(id) {
        return None;
    }
    scan(spool).ok()?;
    item(spool, id)
}

/// Record a human's decision. Returns the item as it now stands.
pub fn decide(
    spool: &str,
    id: &str,
    decision: &str,
    reviewer: &str,
    note: &str,
) -> Result<Item, String> {
    let decision = match decision {
        "approve" | "approved" => "approve",
        "reject" | "rejected" | "deny" | "denied" => "reject",
        other => return Err(format!("decision must be approve or reject, not {:?}", other)),
    };
    if id.is_empty() || id.contains('/') || id.contains("..") {
        return Err("not a paste id".to_string());
    }
    // Approval is the trigger for a build, so it cannot depend on somebody
    // having opened /priority since the paste was written: the queue here is a
    // cached scan. Rescan once if the paste is in the spool but not in the
    // cache, and if it still is not a candidate, say why — a paste whose only
    // reference is a raw block has nothing to fetch and nothing to run.
    if item(spool, id).is_none() {
        if !index_of(spool).contains_key(id) {
            return Err(format!("{} is not in the spool", id));
        }
        scan(spool)?;
        if item(spool, id).is_none() {
            return Err(format!(
                "{} has nothing to build: its only links are block content (a paste body), not a repository or a tree",
                id
            ));
        }
    }
    let dir = state_dir(spool);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let event = serde_json::json!({
        "id": id,
        "decision": decision,
        "reviewer": reviewer,
        "note": note,
        "at": chrono::Utc::now().to_rfc3339(),
    });
    append_line(&dir.join(DECISIONS), &event.to_string())?;
    item(spool, id).ok_or_else(|| format!("{} is not in the priority queue", id))
}

/// Record a worker event (running, then the terminal state).
pub fn record_run(spool: &str, run: &RunRecord) -> Result<(), String> {
    let dir = state_dir(spool);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    append_line(&dir.join(RUNS), &serde_json::to_string(run).map_err(|e| e.to_string())?)
}

pub fn log_file(spool: &str, id: &str) -> PathBuf {
    state_dir(spool).join(LOGS).join(format!("{}.log", id))
}

/// The last `limit` bytes of a run log.
pub fn log_tail(spool: &str, id: &str, limit: usize) -> Option<String> {
    let bytes = fs::read(log_file(spool, id)).ok()?;
    let start = bytes.len().saturating_sub(limit);
    Some(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

// ── rendering ───────────────────────────────────────────────────────────────

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn badge(state: &str) -> &'static str {
    match state {
        "approved" => "🟢 approved",
        "rejected" => "🔴 rejected",
        "running" => "🟡 building",
        "passed" => "✅ passed",
        "failed" => "❌ failed",
        "unsupported" => "⚪ unsupported",
        "error" => "⚠️ error",
        _ => "⚪ pending",
    }
}

/// The `/priority` page: the queue, with a filter per link kind and per state.
pub fn render_page(
    base_path: &str,
    items: &[Item],
    kind: &str,
    state: &str,
    repo: &str,
    summary: Option<&ScanSummary>,
    limit: usize,
) -> String {
    let bp = html_escape(base_path.trim_end_matches('/'));
    let filter_link = |kind_filter: &str, label: &str, current: &str| {
        let cls = if kind_filter == current { "filter on" } else { "filter" };
        format!(
            r#"<a class="{cls}" href="{bp}/priority?kind={kind_filter}&state={state}">{label}</a>"#,
            bp = bp,
            state = html_escape(state),
            cls = cls,
            kind_filter = html_escape(kind_filter),
            label = label
        )
    };
    let state_filters = ["", "pending", "approved", "passed", "failed", "rejected"]
        .iter()
        .map(|s| {
            let cls = if *s == state { "filter on" } else { "filter" };
            let label = if s.is_empty() { "any state" } else { badge(s) };
            format!(
                r#"<a class="{cls}" href="{bp}/priority?kind={kind}&state={s}">{label}</a>"#,
                bp = bp,
                kind = html_escape(kind),
                cls = cls,
                s = html_escape(s),
                label = label
            )
        })
        .collect::<Vec<_>>()
        .join(" ");

    // The queue is sorted, so a page of the strongest items is the useful page;
    // the count below says how many were left out, and the filters narrow it.
    let want_repo = repo.trim().trim_end_matches('/').to_ascii_lowercase();
    let matching: Vec<&Item> = items
        .iter()
        .filter(|item| match kind {
            "github" => !item.links.github.is_empty(),
            "ipfs" => !item.links.ipfs.is_empty(),
            "tile" => !item.links.tiles.is_empty(),
            _ => true,
        })
        .filter(|item| state.is_empty() || item.state == state)
        // `/priority?repo=owner/name` is what a `/tasks` row links: the pastes
        // that name one repository, which is the only join the task docs share.
        .filter(|item| {
            want_repo.is_empty()
                || item.links.github.iter().any(|gh| {
                    let repo = gh.repo.trim_end_matches('/').to_ascii_lowercase();
                    repo == want_repo || repo.ends_with(&format!("/{want_repo}"))
                })
        })
        .collect();
    let total = matching.len();
    let rows = matching
        .iter()
        .take(limit)
        .map(|item| render_row(&bp, item))
        .collect::<Vec<_>>()
        .join("\n");
    let shown = format!(
        "showing {} of {}{}",
        total.min(limit),
        total,
        if total > limit {
            format!(" — narrow it with a filter, or ask /api/priority?limit={} for JSON", total)
        } else {
            String::new()
        }
    );

    let summary_line = match summary {
        Some(summary) => format!(
            "{} of {} records carry code links · scanned {}",
            summary.candidates, summary.scanned, html_escape(&summary.scanned_at)
        ),
        None => format!("{} items in the queue", items.len()),
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8">
<title>Priority queue — pastes with code links</title>
<style>
body{{font-family:monospace;max-width:1100px;margin:20px auto;padding:20px;background:#0a0a0a;color:#ddd}}
a{{color:#0ff;text-decoration:none}}
h1{{color:#0f0;font-size:20px}}
.nav{{background:#111;padding:10px;margin:10px 0;border:1px solid #0f0}}
.bar{{display:flex;gap:6px;flex-wrap:wrap;align-items:center;margin:12px 0}}
.filter{{background:#161b22;color:#8b949e;border:1px solid #30363d;padding:4px 10px;border-radius:4px;font-size:12px}}
.filter.on{{background:#0f0;color:#000;border-color:#0f0}}
table{{width:100%;border-collapse:collapse;font-size:13px}}
th{{text-align:left;color:#0f0;border-bottom:1px solid #333;padding:6px;font-weight:normal}}
td{{border-bottom:1px solid #1c1c1c;padding:6px;vertical-align:top}}
.id{{color:#666;font-size:11px;word-break:break-all}}
.links a{{display:inline-block;margin-right:6px;font-size:12px}}
.gh{{color:#f05033}} .ip{{color:#00aaff}}
.pri{{color:#ffcc00}}
.pending{{color:#888}} .approved{{color:#0f0}} .passed{{color:#0f0}}
.failed{{color:#f55}} .rejected{{color:#f55}} .running{{color:#ffcc00}}
.unsupported{{color:#888}} .error{{color:#f80}}
button{{font-family:monospace;border:none;border-radius:4px;padding:4px 10px;cursor:pointer;font-size:12px}}
.approve{{background:#0a0;color:#fff}} .reject{{background:#a22;color:#fff}}
.log{{background:#0d0d1a;padding:8px;margin-top:6px;max-height:160px;overflow:auto;font-size:11px;color:#9f9;white-space:pre-wrap;display:none}}
</style></head><body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> <a href="{bp}/cids">🔗 CID refs</a> <a href="{bp}/priority">🚦 Priority</a></div>
<h1>🚦 Priority queue — pastes with GitHub and IPFS links</h1>
<div style="color:#888;font-size:12px;max-width:820px">
A paste that names a repository or an IPFS object asks for that code to be fetched, built and tested.
Nothing runs on its own: approve an item and the worker picks it up, clones or fetches it, and runs its
build and test recipe inside the chroot. The run's output is kept next to the decision.
</div>
<div class="bar">
{kind_any} {kind_github} {kind_ipfs} {kind_tile} <span style="color:#444">|</span> {state_filters}
<span style="color:#444">|</span>{repo_filter}
<button class="approve" onclick="PRIORITY.rescan('{bp}')">↻ Rescan spool</button>
<span id="scan-out" style="color:#888;font-size:12px"></span>
</div>
<div style="color:#666;font-size:12px;margin-bottom:8px">{summary_line}</div>
<table>
<thead><tr><th style="width:26%">paste</th><th>links</th><th style="width:8%">priority</th><th style="width:12%">state</th><th style="width:16%">decide</th></tr></thead>
<tbody>
{rows}
</tbody></table>
<script>
if (!window.PRIORITY) {{
  window.PRIORITY = {{
    render: function (id, data) {{
      var cell = document.getElementById('state-' + id);
      var log = document.getElementById('log-' + id);
      if (cell) {{
        cell.textContent = data.state;
        cell.className = data.state;
      }}
      if (log) {{
        if (data.last_run) {{
          log.style.display = 'block';
          var r = data.last_run;
          var head = (r.recipe || 'no recipe') + ' · ' + (r.command || '') +
            ' · exit ' + (r.exit_code === null || r.exit_code === undefined ? '—' : r.exit_code) +
            ' · ' + Math.round((r.duration_ms || 0) / 1000) + 's' +
            (r.message ? ' · ' + r.message : '');
          log.textContent = head + '\\n\\n' + (r.log || '(no output)');
        }} else {{
          log.style.display = 'none';
        }}
      }}
    }},
    get: function (id, bp) {{
      fetch(bp + '/api/priority/' + encodeURIComponent(id))
        .then(function (r) {{ return r.json(); }})
        .then(function (d) {{ window.PRIORITY.render(id, d); }})
        .catch(function () {{ }});
    }},
    decide: function (id, decision, bp) {{
      var cell = document.getElementById('state-' + id);
      if (cell) {{ cell.textContent = decision === 'approve' ? 'approving…' : 'rejecting…'; }}
      fetch(bp + '/api/priority/' + encodeURIComponent(id) + '/decide', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify({{ decision: decision, reviewer: 'web', note: '' }})
      }})
        .then(function (r) {{ return r.json(); }})
        .then(function (d) {{
          if (d.error) {{
            if (cell) {{ cell.textContent = '❌ ' + d.error; }}
            return;
          }}
          window.PRIORITY.render(id, d);
        }})
        .catch(function (e) {{ if (cell) {{ cell.textContent = '❌ ' + e; }} }});
    }},
    rescan: function (bp) {{
      var out = document.getElementById('scan-out');
      if (out) {{ out.textContent = 'scanning…'; }}
      fetch(bp + '/api/priority/scan', {{ method: 'POST' }})
        .then(function (r) {{ return r.json(); }})
        .then(function (d) {{
          if (out) {{
            out.textContent = d.error ? ('❌ ' + d.error)
              : (d.candidates + ' of ' + d.scanned + ' records carry code links');
          }}
          if (!d.error) {{ setTimeout(function () {{ location.reload(); }}, 400); }}
        }})
        .catch(function (e) {{ if (out) {{ out.textContent = '❌ ' + e; }} }});
    }}
  }};
}}
// Ask each visible item for its state once; approvals from another tab show up.
document.querySelectorAll('[data-pid]').forEach(function (el) {{
  window.PRIORITY.get(el.getAttribute('data-pid'), '{bp}');
}});
</script>
</body></html>"#,
        bp = bp,
        kind_any = filter_link("", "all links", kind),
        kind_github = filter_link("github", "🐙 github", kind),
        kind_ipfs = filter_link("ipfs", "🧩 ipfs", kind),
        kind_tile = filter_link("tile", "🧩 tiles", kind),
        state_filters = state_filters,
        repo_filter = if want_repo.is_empty() {
            String::new()
        } else {
            format!(
                r#"<a class="filter on" href="{bp}/priority?kind={kind}&state={state}">🐙 {repo} ✕</a>"#,
                bp = bp,
                kind = html_escape(kind),
                state = html_escape(state),
                repo = html_escape(&want_repo)
            )
        },
        summary_line = format!("{} · {}", summary_line, shown),
        rows = if rows.is_empty() {
            "<tr><td colspan=\"5\" style=\"color:#666\">No queue entries yet — press Rescan, or post a paste with a GitHub or IPFS link.</td></tr>".to_string()
        } else {
            rows
        }
    )
}

fn render_row(bp: &str, item: &Item) -> String {
    let id = html_escape(&item.id);
    let mut links = String::new();
    for gh in &item.links.github {
        let reference = gh
            .reference
            .as_ref()
            .map(|r| format!("@{r}"))
            .unwrap_or_default();
        links.push_str(&format!(
            r#"<a class="gh" target="_blank" href="https://github.com/{repo}">🐙 {repo}{reference}</a>"#,
            repo = html_escape(&gh.repo),
            reference = html_escape(&reference)
        ));
    }
    for ip in &item.links.ipfs {
        links.push_str(&format!(
            r#"<a class="ip" target="_blank" href="{bp}/ipfs/{cid}">🧩 {short}…</a>"#,
            bp = bp,
            cid = html_escape(&ip.cid),
            short = html_escape(&ip.cid.chars().take(14).collect::<String>())
        ));
    }
    // A tile is launched here as well as shown: the row links the mount, so a
    // reviewer can see the thing before approving it.
    // Which task the paste was written for, when `/xref` knows: the queue row
    // and the task row are the same work seen from two sides.
    let task_line = if item.task.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div style="font-size:11px;margin-top:2px"><a href="{bp}/xref?q={q}">⟶ {task}</a></div>"#,
            bp = bp,
            q = html_escape(&item.task),
            task = html_escape(&item.task)
        )
    };
    for tile in &item.links.tiles {
        links.push_str(&format!(
            r#"<a class="ip" target="_blank" href="{bp}/tile/{name}/">🧩 {name} <span style="color:#666">{kind}</span></a>"#,
            bp = bp,
            name = html_escape(&tile.name),
            kind = html_escape(&tile.provider)
        ));
    }
    let run_line = match &item.last_run {
        Some(run) => format!(
            r#"<div style="color:#555;font-size:11px;margin-top:4px">{} · {} · exit {}</div>"#,
            html_escape(&run.recipe),
            html_escape(&run.command),
            run.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "—".into())
        ),
        None => String::new(),
    };
    format!(
        r#"<tr data-pid="{id}">
<td><a href="{bp}/paste/{id}">{title}</a>{task_line}{run_line}<div class="id">{id}</div></td>
<td class="links">{links}</td>
<td class="pri">{priority}</td>
<td id="state-{id}" class="{state}">{badge}</td>
<td>
<button class="approve" onclick="PRIORITY.decide('{id}','approve','{bp}')">✅ Approve</button>
<button class="reject" onclick="PRIORITY.decide('{id}','reject','{bp}')">❌ Reject</button>
<div id="log-{id}" class="log"></div>
</td>
</tr>"#,
        id = id,
        bp = bp,
        title = html_escape(&item.title),
        task_line = task_line,
        run_line = run_line,
        links = links,
        priority = item.priority,
        state = html_escape(&item.state),
        badge = badge(&item.state),
    )
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_repo_and_a_pinned_commit() {
        let links = extract(
            "see https://github.com/erdfa/kant-pastebin and the fix in\n\
             https://github.com/erdfa/kant-pastebin/commit/9f2c1ab\n",
        );
        assert_eq!(links.github.len(), 2);
        assert_eq!(links.github[0].repo, "erdfa/kant-pastebin");
        assert_eq!(links.github[0].kind, "repo");
        assert_eq!(links.github[1].kind, "commit");
        assert_eq!(links.github[1].reference.as_deref(), Some("9f2c1ab"));
        assert!(links.priority() > 40);
    }

    #[test]
    fn finds_a_branch_and_the_scp_form() {
        let links = extract("git@github.com:foo/bar.git\nhttps://github.com/foo/bar/tree/main/src");
        assert_eq!(links.github.len(), 2);
        assert_eq!(links.github[0].repo, "foo/bar");
        assert_eq!(links.github[1].reference.as_deref(), Some("main"));
    }

    #[test]
    fn a_github_page_is_not_a_repository() {
        assert!(extract("https://github.com/features/actions").github.is_empty());
        assert!(extract("https://github.com/orgs/erdfa/people").github.is_empty());
        assert!(extract("github.com").github.is_empty());
    }

    #[test]
    fn finds_ipfs_paths_and_bare_cids() {
        let links = extract(
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi\n\
             and bafkreifokqoa4ekrdaitjqjwqbyn7tlogrrvlqdpiecblemwagnxd442jq inline",
        );
        assert_eq!(links.ipfs.len(), 2);
        assert_eq!(links.ipfs[0].kind, "dir");
        assert_eq!(links.ipfs[1].kind, "block");
        // A raw block is a paste body, not a tree: it does not make a build queue.
        assert_eq!(links.priority(), 16);
    }

    #[test]
    fn a_paste_without_links_is_not_a_candidate() {
        let links = extract("just prose about github.com without a repo");
        assert!(links.is_empty());
        assert!(!links.is_candidate());
    }

    #[test]
    fn the_same_link_twice_is_one_entry() {
        let links = extract("https://github.com/a/b\nhttps://github.com/a/b\n");
        assert_eq!(links.github.len(), 1);
    }

    #[test]
    fn a_tile_document_is_a_candidate() {
        let links = extract(
            "a tile I want launched\n\n\
             {\"protocol\":\"kant-tile/1\",\"name\":\"forgejo\",\
               \"provider\":{\"kind\":\"http\",\"base\":\"http://127.0.0.1:3000\"}}\n",
        );
        assert!(links.is_candidate());
        assert_eq!(links.tiles.len(), 1);
        assert_eq!(links.tiles[0].name, "forgejo");
        assert_eq!(links.tiles[0].provider, "http");
        assert_eq!(links.tiles[0].detail, "http://127.0.0.1:3000");
        // Between a directory CID (15) and a branch checkout (30).
        assert_eq!(links.priority(), 18);
    }

    #[test]
    fn mentioning_the_protocol_without_a_document_is_not_a_tile() {
        let links = extract("we should add a \"kant-tile/1\" mount here some day");
        assert!(links.tiles.is_empty());
        assert!(!links.is_candidate());
    }

    #[test]
    fn a_tile_with_a_hostile_name_is_still_only_a_name() {
        // The name is data; the launcher refuses anything that is not a single
        // path segment, so the extractor just carries it through.
        let links = extract(
            r#"{"protocol":"kant-tile/1","name":"../../etc","provider":{"kind":"builtin","route":"/x"}}"#,
        );
        assert_eq!(links.tiles[0].name, "../../etc");
        assert_eq!(links.tiles[0].detail, "/x");
    }

    #[test]
    fn only_the_body_is_scanned() {
        let record = b"Title: t\nCID: bafkreifokqoa4ekrdaitjqjwqbyn7tlogrrvlqdpiecblemwagnxd442jq\n\n\
                       https://github.com/a/b\n";
        let body = String::from_utf8_lossy(body_of(record)).into_owned();
        assert!(!body.contains("bafkrei"));
        assert!(body.contains("github.com/a/b"));
    }

    #[test]
    fn the_banner_and_the_description_are_not_content() {
        // The stored shape a live paste has, header and all: the paste's own
        // CID and the truncated description link must not become queue entries.
        let record = b"--- 20261115_x ---\n\
Title: t\n\
Description: code: https://github.com/octocat/Hello-World...\n\
CID: bafkreic5cxcbxuoaqfntgmzpmz7vvvl52235xgm6idufz6ryuzmjkdl4ey\n\
IPFS: bafkreic5cxcbxuoaqfntgmzpmz7vvvl52235xgm6idufz6ryuzmjkdl4ey\n\
\n\
code: https://github.com/octocat/Hello-World\n";
        let body = String::from_utf8_lossy(body_of(record)).into_owned();
        let links = extract(&body);
        assert_eq!(links.github.len(), 1, "{body}");
        assert_eq!(links.github[0].repo, "octocat/Hello-World");
        assert!(links.ipfs.is_empty(), "the paste's own CID is not a link");
    }

    #[test]
    fn a_decision_flips_the_state_and_an_approval_rearms_it() {
        let dir = std::env::temp_dir().join(format!("priority-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spool = dir.to_str().unwrap().to_string();
        std::env::set_var("PRIORITY_DIR", &spool);
        // A one-record spool with a github link, written the way the app does.
        fs::write(
            Path::new(&spool).join("index.jsonl"),
            "{\"id\":\"p1\",\"title\":\"t\",\"filename\":\"p1.txt\",\"timestamp\":\"20260101_000000\"}\n",
        )
        .unwrap();
        fs::write(
            Path::new(&spool).join("p1.txt"),
            "Title: t\n\nhttps://github.com/a/b/tree/main\n",
        )
        .unwrap();
        let summary = scan(&spool).unwrap();
        assert_eq!(summary.candidates, 1);
        assert_eq!(item(&spool, "p1").unwrap().state, "pending");

        let approved = decide(&spool, "p1", "approve", "tester", "go").unwrap();
        assert_eq!(approved.state, "approved");
        assert_eq!(approved.reviewer.as_deref(), Some("tester"));

        // The worker starts the run after the decision, so the run wins.
        let started_at = chrono::Utc::now().to_rfc3339();
        record_run(
            &spool,
            &RunRecord {
                id: "p1".into(),
                state: "passed".into(),
                started_at,
                recipe: "test-sh".into(),
                command: "sh ./test.sh".into(),
                exit_code: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(item(&spool, "p1").unwrap().state, "passed");

        decide(&spool, "p1", "reject", "tester", "no").unwrap();
        assert_eq!(item(&spool, "p1").unwrap().state, "rejected");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn approving_a_paste_written_after_the_scan_still_works() {
        let dir = std::env::temp_dir().join(format!("priority-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spool = dir.to_str().unwrap().to_string();
        std::env::set_var("PRIORITY_DIR", &spool);
        // Three records: buildable, block-only, and one not in the spool at all.
        fs::write(
            Path::new(&spool).join("index.jsonl"),
            "{\"id\":\"new\",\"filename\":\"new.txt\",\"timestamp\":\"20261124_142211\"}\n\
             {\"id\":\"blk\",\"filename\":\"blk.txt\",\"timestamp\":\"20261124_142212\"}\n",
        )
        .unwrap();
        fs::write(
            Path::new(&spool).join("new.txt"),
            "Title: t\n\nhttps://github.com/a/b/tree/main\n",
        )
        .unwrap();
        fs::write(
            Path::new(&spool).join("blk.txt"),
            "Title: t\n\nbody, referring to bafkreiailjursk7pxy6egbenhchv5aepdaiy777ql6huivib6i7gnbplhe\n",
        )
        .unwrap();
        // Nothing has scanned this spool: approval has to look, not assume.
        assert!(item(&spool, "new").is_none());
        let approved = decide(&spool, "new", "approve", "tester", "go").unwrap();
        assert_eq!(approved.state, "approved");

        let err = decide(&spool, "blk", "approve", "tester", "").unwrap_err();
        assert!(err.contains("nothing to build"), "{}", err);
        let err = decide(&spool, "missing", "approve", "tester", "").unwrap_err();
        assert!(err.contains("not in the spool"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_enormous_or_binary_file_is_not_read() {
        let dir = std::env::temp_dir().join(format!("priority-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.png");
        fs::write(&path, vec![0u8; 1024]).unwrap();
        let links = links_for_record(&path);
        assert!(links.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
