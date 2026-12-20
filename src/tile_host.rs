//! The live mount table: `kant-tile/1` discovery without a restart.
//!
//! `tile_mount` builds a table by reading a directory of documents and answers
//! every request from that snapshot. This module keeps the snapshot current: on
//! each request it compares a cheap fingerprint of the mount directories — the
//! mtime and existence of each directory, and the length and mtime of every
//! `*.json` in it — against the fingerprint the table was built from, and
//! rebuilds when they differ.
//!
//! Two things follow, and both are the point of the protocol rather than an
//! extra:
//!
//! - a document dropped into a mount directory is mounted on the next request,
//!   so a new tile arrives without touching the running host;
//! - `publish` writes a document into the publish directory and reloads, which
//!   is what a local server calls to announce itself (`PUT /api/tiles/{name}`).
//!
//! The fingerprint is stat-only and is checked at most once per [`RECHECK`], so
//! a busy host does not pay a directory walk per request. A change that a
//! fingerprint cannot see — a *content* change to a document whose mtime and
//! length happen to be identical, or a change to the nginx tree the generated
//! web mounts come from — is picked up by `POST /api/tiles/reload`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use actix_web::HttpRequest;

use crate::tile_mount::{self, MountDoc, MountTable, PROTOCOL};

/// How long a rebuilt table is trusted before the directories are stat-ed
/// again. Small enough that `publish` followed by a request sees the tile;
/// large enough that a page view does not walk the mount directory tree.
pub const RECHECK: Duration = Duration::from_millis(250);

/// What a fingerprint is made of. Two fingerprints are equal when no document
/// was added, removed, resized or touched since the table was built.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fingerprint {
    dirs: Vec<(String, bool, u128)>,
    documents: Vec<(String, u64, u128)>,
}

fn stamp(time: Option<SystemTime>) -> u128 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Fingerprint the mount directories the host would load.
pub fn fingerprint() -> Fingerprint {
    fingerprint_in(&tile_mount::mount_dirs())
}

/// Fingerprint an explicit directory list, so a test does not have to move the
/// process's environment to have a table of its own.
pub fn fingerprint_in(dirs: &[String]) -> Fingerprint {
    let mut seen_dirs = Vec::new();
    let mut documents = Vec::new();
    for dir in dirs {
        let path = Path::new(dir);
        let meta = std::fs::metadata(path).ok();
        seen_dirs.push((dir.clone(), meta.is_some(), stamp(meta.and_then(|m| m.modified().ok()))));
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            documents.push((
                path.display().to_string(),
                meta.len(),
                stamp(meta.modified().ok()),
            ));
        }
    }
    documents.sort();
    Fingerprint {
        dirs: seen_dirs,
        documents,
    }
}

struct State {
    table: Arc<MountTable>,
    fingerprint: Fingerprint,
    at: Instant,
}

/// The table the host answers from, kept current.
pub struct TileHost {
    state: Mutex<State>,
    /// `None` means "whatever the environment says", re-read on every reload so
    /// a publish directory created after startup joins the list. `Some(dirs)`
    /// pins the list, which is what a test and an embedded host want.
    fixed_dirs: Option<Vec<String>>,
    reloads: AtomicU64,
}

impl TileHost {
    /// Discover from `KANT_TILE_MOUNTS`, as the process starts.
    pub fn discover() -> Self {
        let dirs = tile_mount::mount_dirs();
        let table = Arc::new(MountTable::discover_in(dirs.clone()));
        Self {
            state: Mutex::new(State {
                table,
                fingerprint: fingerprint_in(&dirs),
                at: Instant::now(),
            }),
            fixed_dirs: None,
            reloads: AtomicU64::new(0),
        }
    }

    /// The directories this host watches, in load order.
    fn watch_dirs(&self) -> Vec<String> {
        match &self.fixed_dirs {
            Some(dirs) => dirs.clone(),
            None => tile_mount::mount_dirs(),
        }
    }

    /// A host over an explicit directory list. The environments the protocol
    /// names (`KANT_NGINX_TILE_DIRS`, `KANT_TILE_PUBLISH_DIR`) still decide what
    /// `discover` adds to those directories.
    pub fn with_dirs(dirs: Vec<String>) -> Self {
        let table = Arc::new(MountTable::discover_in(dirs.clone()));
        Self {
            state: Mutex::new(State {
                table,
                fingerprint: fingerprint_in(&dirs),
                at: Instant::now(),
            }),
            fixed_dirs: Some(dirs),
            reloads: AtomicU64::new(0),
        }
    }

    /// The current table. Rebuilds it if a mount document changed, at most once
    /// per [`RECHECK`] while nothing changes.
    pub fn get(&self) -> Arc<MountTable> {
        let mut state = self.state.lock().unwrap();
        if state.at.elapsed() < RECHECK {
            return Arc::clone(&state.table);
        }
        state.at = Instant::now();
        let dirs = self.watch_dirs();
        let now = fingerprint_in(&dirs);
        if now == state.fingerprint {
            return Arc::clone(&state.table);
        }
        state.fingerprint = now;
        self.rebuild_locked(&mut state, dirs)
    }

    /// Rebuild unconditionally and return the new table. This is what
    /// `publish` and `POST /api/tiles/reload` call: a document whose bytes
    /// changed without its length or mtime changing is invisible to the
    /// fingerprint, and this is the way to say "read it again".
    pub fn reload(&self) -> Arc<MountTable> {
        let mut state = self.state.lock().unwrap();
        let dirs = self.watch_dirs();
        state.at = Instant::now();
        state.fingerprint = fingerprint_in(&dirs);
        self.rebuild_locked(&mut state, dirs)
    }

    fn rebuild_locked(&self, state: &mut State, dirs: Vec<String>) -> Arc<MountTable> {
        let mut table = MountTable::discover_in(dirs);
        // A cdylib is loaded once per descriptor CID; a reload keeps the
        // libraries whose documents did not change and drops the rest.
        table.adopt_libraries(&state.table);
        let table = Arc::new(table);
        state.table = Arc::clone(&table);
        self.reloads.fetch_add(1, Ordering::Relaxed);
        log::info!(
            "tile table reloaded: {} mounts, {} errors",
            table.mounts.len(),
            table.errors.len()
        );
        table
    }

    /// How many times the table has been rebuilt since the process started.
    pub fn reloads(&self) -> u64 {
        self.reloads.load(Ordering::Relaxed)
    }

    /// Write a document into the publish directory and reload, so the tile is
    /// live before the caller's next request. Returns where it was written and
    /// what the loader made of it.
    pub fn publish(&self, doc: &MountDoc) -> Result<Published, (u16, String)> {
        if doc.protocol != PROTOCOL {
            return Err((
                400,
                format!("protocol '{}' is not {PROTOCOL}", doc.protocol),
            ));
        }
        if !tile_mount::valid_name(&doc.name) {
            return Err((
                400,
                format!(
                    "'{}' is not one URL segment: lowercase, [a-z0-9._-], starting with a letter or digit",
                    doc.name
                ),
            ));
        }
        let hydration = crate::hydration::validate(&doc.hydration);
        if !hydration.is_empty() {
            return Err((400, format!("hydration: {}", hydration.join("; "))));
        }

        let dir = tile_mount::publish_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|error| (500, format!("cannot create {}: {error}", dir.display())))?;
        let path = dir.join(format!("{}.json", doc.name));
        let temp = dir.join(format!(".{}.json.{}.tmp", doc.name, std::process::id()));
        let mut bytes =
            serde_json::to_vec_pretty(doc).map_err(|error| (400, format!("document: {error}")))?;
        bytes.push(b'\n');
        // Write then rename: a reader can see the old document or the new one,
        // never half of either.
        std::fs::write(&temp, &bytes)
            .map_err(|error| (500, format!("cannot write {}: {error}", temp.display())))?;
        std::fs::rename(&temp, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            (500, format!("cannot install {}: {error}", path.display()))
        })?;

        let table = self.reload();
        let mount = table
            .find(&doc.name)
            .ok_or_else(|| (500, format!("{} was written but did not load", path.display())))?;
        Ok(Published {
            path,
            cid: mount.cid.clone(),
            endpoint: format!("{}/tile/{}/", tile_mount::base_path(), doc.name),
            error: mount.error.clone(),
        })
    }

    /// Remove a document this host published. A document from anywhere else is
    /// left alone: `PUT` owns what `PUT` wrote, and nothing more.
    pub fn unpublish(&self, name: &str) -> Result<PathBuf, (u16, String)> {
        let path = tile_mount::publish_dir().join(format!("{name}.json"));
        if !path.is_file() {
            return Err((
                404,
                format!(
                    "nothing published as '{name}' in {} (documents elsewhere in the mount list are not ours to remove)",
                    tile_mount::publish_dir().display()
                ),
            ));
        }
        std::fs::remove_file(&path)
            .map_err(|error| (500, format!("cannot remove {}: {error}", path.display())))?;
        self.reload();
        Ok(path)
    }
}

/// What `publish` did, for the response body.
#[derive(Debug)]
pub struct Published {
    pub path: PathBuf,
    pub cid: String,
    pub endpoint: String,
    /// The loader's error, if the document is listed but not renderable. The
    /// document is kept: a broken mount is reported in `/tiles`, not hidden.
    pub error: Option<String>,
}

/// Publishing is a local act. It is refused unless the deployment set
/// `KANT_TILE_PUBLISH_TOKEN` and the caller is on the loopback address carrying
/// that token.
///
/// A published document can name an `exec` provider, which is this process's
/// privileges; that is the same power as writing to the mount directory, so the
/// endpoint must not be reachable from the network. With no token the
/// deployment has not opted in at all, and the honest path is a file in the
/// mount directory — which also needs no restart.
pub fn publish_allowed(req: &HttpRequest) -> Result<(), (u16, String)> {
    let token = std::env::var("KANT_TILE_PUBLISH_TOKEN").unwrap_or_default();
    if token.is_empty() {
        return Err((
            503,
            "publishing is disabled: set KANT_TILE_PUBLISH_TOKEN in the host's environment, or drop a *.json document in a mount directory (also picked up without a restart)".to_string(),
        ));
    }
    match req.peer_addr().map(|addr| addr.ip()) {
        Some(ip) if ip.is_loopback() => {}
        peer => {
            return Err((
                403,
                format!(
                    "publishing is a local act: peer {peer:?} is not loopback (a published document can name an exec provider)"
                ),
            ))
        }
    }
    let given = req
        .headers()
        .get("x-tile-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !same(given, &token) {
        return Err((401, "x-tile-token did not match KANT_TILE_PUBLISH_TOKEN".to_string()));
    }
    Ok(())
}

// ── Tile execution sessions ───────────────────────────────────────────────

/// The cookie a browser carries after one login with the deployment's token.
///
/// Executing a mount is the same authority as publishing one — a document names
/// a program, and the program runs as this process — so it is guarded by the
/// same secret, `KANT_TILE_PUBLISH_TOKEN`, exchanged once for this cookie.
pub const SESSION_COOKIE: &str = "kant_tile_session";

/// Long enough that a person logs in once per browser rather than once per run;
/// short enough that a cookie on a shared machine is not forever.
pub const SESSION_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `<expires>.<mac>`: no session table, and a restart keeps every cookie that
/// has not expired. The mac is keyed by the token, which is what makes it
/// unforgeable rather than merely obscure.
pub fn session_value(token: &str, expires_at: i64) -> String {
    format!("{expires_at}.{}", session_mac(token, expires_at))
}

fn session_mac(token: &str, expires_at: i64) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"kant-tile-session\0");
    hasher.update(token.as_bytes());
    hasher.update(b"\0");
    hasher.update(expires_at.to_string().as_bytes());
    format!("{:x}", hasher.finalize())
}

/// A cookie the browser can carry to the next run, or two empty strings when
/// the deployment never opted in.
pub fn login_cookie() -> (String, i64) {
    let token = exec_token();
    let expires_at = now_secs() + SESSION_LIFETIME_SECS;
    let value = session_value(&token, expires_at);
    (
        format!(
            "{SESSION_COOKIE}={value}; Path=/; Max-Age={SESSION_LIFETIME_SECS}; HttpOnly; SameSite=Strict"
        ),
        expires_at,
    )
}

pub fn logout_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict")
}

pub fn exec_token() -> String {
    std::env::var("KANT_TILE_PUBLISH_TOKEN").unwrap_or_default()
}

/// Does `given` match the deployment's token? Constant time, and an unset token
/// matches nothing rather than everything.
pub fn token_matches(given: &str) -> bool {
    let token = exec_token();
    !token.is_empty() && same(given, &token)
}

/// What a caller without any identity is told. Three ways in, and the first is
/// the ordinary one: an agent account, which anybody may create at `/account`.
pub const NEEDS_SESSION: &str = "tile execution needs an identity: log in at /login with an agent account (create one at /account — registration is open), and a script may send that account's token as `Authorization: Bearer <token>`; the deployment token (POST /api/tiles/login, or x-tile-token) still works";

/// The live agent sessions, shared with this module because a browser cookie is
/// only meaningful to the map that issued it. A bearer token needs nothing from
/// here: it is checked against the accounts file.
static AGENTS: OnceLock<crate::accounts::Sessions> = OnceLock::new();

/// Called once by `main`, with the same `Sessions` the login handlers use.
pub fn install_agents(sessions: crate::accounts::Sessions) {
    let _ = AGENTS.set(sessions);
}

/// The self-registered account behind this request, if any. An agent is its own
/// identity, so no deployment secret is involved: `Authorization: Bearer` for a
/// script, the `kant_session` cookie for a browser that logged in at `/login`.
pub fn agent_identity(req: &HttpRequest) -> Option<String> {
    if let Some(value) = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        let value = value.trim();
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .unwrap_or("")
            .trim();
        if !token.is_empty() {
            if let Some(name) = crate::accounts::agent_for_token(token) {
                return Some(name);
            }
        }
    }
    let cookie = cookie_named(req, crate::accounts::SESSION_COOKIE)?;
    AGENTS
        .get()
        .and_then(|sessions| sessions.lookup(&cookie))
}

/// Check one cookie value against the token at `now`. Pure, so the expiry and
/// tamper cases are tested without an `HttpRequest`.
pub fn session_ok(value: &str, token: &str, now: i64) -> Result<i64, (u16, String)> {
    let Some((expires, mac)) = value.split_once('.') else {
        return Err((401, NEEDS_SESSION.to_string()));
    };
    let Ok(expires_at) = expires.parse::<i64>() else {
        return Err((401, NEEDS_SESSION.to_string()));
    };
    if !same(mac.trim(), &session_mac(token, expires_at)) {
        return Err((401, NEEDS_SESSION.to_string()));
    }
    if expires_at <= now {
        return Err((401, "the tile session expired: log in again".to_string()));
    }
    Ok(expires_at)
}

fn cookie_named(req: &HttpRequest, name: &str) -> Option<String> {
    for header in req.headers().get_all("cookie") {
        let Ok(text) = header.to_str() else { continue };
        for part in text.split(';') {
            if let Some((key, value)) = part.split_once('=') {
                if key.trim() == name {
                    return Some(value.trim().to_string());
                }
            }
        }
    }
    None
}

/// May this request run a mount that executes code?
///
/// Three doors, and the first two are the deployment's: the token in
/// `x-tile-token`, or the cookie `/api/tiles/login` minted from it. The third is
/// the agent's own: an account it registered itself, carried as a bearer token
/// or as the session cookie of a browser login. Nothing about the third needs a
/// secret this host hands out.
pub fn session_allowed(req: &HttpRequest) -> Result<i64, (u16, String)> {
    let token = exec_token();
    if !token.is_empty() {
        let carried = req
            .headers()
            .get("x-tile-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !carried.is_empty() && same(carried, &token) {
            return Ok(now_secs() + SESSION_LIFETIME_SECS);
        }
        if let Some(value) = cookie_named(req, SESSION_COOKIE) {
            if let Ok(expires) = session_ok(&value, &token, now_secs()) {
                return Ok(expires);
            }
        }
    }
    match agent_identity(req) {
        Some(name) => {
            log::info!("tile execution authorised for agent {name}");
            Ok(now_secs() + SESSION_LIFETIME_SECS)
        }
        None => Err((401, NEEDS_SESSION.to_string())),
    }
}

/// Compare without revealing where two strings first differ.
fn same(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tile-host-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn document(name: &str) -> String {
        format!(r#"{{"name":"{name}","provider":{{"kind":"exec","command":["/bin/echo"]}}}}"#)
    }

    #[test]
    fn a_document_appearing_in_a_mount_directory_is_mounted_on_the_next_request() {
        let dir = scratch("appear");
        std::fs::write(dir.join("one.json"), document("one")).unwrap();
        let host = TileHost::with_dirs(vec![dir.display().to_string()]);
        assert!(host.get().find("one").is_some());
        assert!(host.get().find("two").is_none());

        std::fs::write(dir.join("two.json"), document("two")).unwrap();
        // The fingerprint is only trusted for RECHECK; past that, the new
        // document has to appear without a reload call.
        std::thread::sleep(RECHECK + Duration::from_millis(50));
        assert!(
            host.get().find("two").is_some(),
            "a new document is mounted without restarting the host"
        );
        assert_eq!(host.reloads(), 1);

        std::fs::remove_file(dir.join("one.json")).unwrap();
        std::thread::sleep(RECHECK + Duration::from_millis(50));
        assert!(host.get().find("one").is_none(), "a removed document is unmounted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fingerprint_sees_a_touched_document() {
        let dir = scratch("touch");
        std::fs::write(dir.join("a.json"), document("a")).unwrap();
        let before = fingerprint_in(&[dir.display().to_string()]);
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.join("a.json"), document("a")).unwrap();
        let after = fingerprint_in(&[dir.display().to_string()]);
        assert_ne!(before, after, "a rewritten document changes the fingerprint");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_refuses_a_document_that_is_not_this_protocol() {
        let dir = scratch("refuse");
        std::env::set_var("KANT_TILE_PUBLISH_DIR", &dir);
        let host = TileHost::with_dirs(vec![dir.display().to_string()]);
        let mut doc: MountDoc =
            serde_json::from_str(&document("x")).expect("the test document parses");
        doc.protocol = "kant-tile/2".to_string();
        let error = host.publish(&doc).expect_err("wrong protocol is refused");
        assert_eq!(error.0, 400);
        assert!(error.1.contains("kant-tile/2"));
        assert!(!dir.join("x.json").exists());
        std::env::remove_var("KANT_TILE_PUBLISH_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_that_is_not_one_segment_is_refused() {
        let dir = scratch("name");
        std::env::set_var("KANT_TILE_PUBLISH_DIR", &dir);
        let host = TileHost::with_dirs(vec![dir.display().to_string()]);
        let mut doc: MountDoc =
            serde_json::from_str(&document("x")).expect("the test document parses");
        doc.name = "../escape".to_string();
        assert_eq!(host.publish(&doc).unwrap_err().0, 400);
        std::env::remove_var("KANT_TILE_PUBLISH_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_are_compared_by_content_not_by_prefix() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
    }

    // ── execution sessions ───────────────────────────────────────────────

    const TOKEN: &str = "b8bc08e95c05b19089d238ab5cbe684f19f5ad765c6981edb3ff7c37abc9d2fd";

    #[test]
    fn a_session_minted_with_the_token_is_accepted_until_it_expires() {
        let expires = 1_800_000_000i64;
        let value = session_value(TOKEN, expires);
        assert_eq!(session_ok(&value, TOKEN, expires - 1), Ok(expires));
        let expired = session_ok(&value, TOKEN, expires + 1).expect_err("expired");
        assert_eq!(expired.0, 401);
        assert!(expired.1.contains("expired"));
    }

    #[test]
    fn a_cookie_cannot_be_forged_or_stretched_without_the_token() {
        let expires = 1_800_000_000i64;
        // Bumped expiry, untouched mac: the mac covers the expiry.
        let stretched = session_value(TOKEN, expires).replacen(
            &expires.to_string(),
            &(expires + 86_400).to_string(),
            1,
        );
        assert_eq!(session_ok(&stretched, TOKEN, expires).unwrap_err().0, 401);
        // Another deployment's token does not validate this host's cookie.
        assert_eq!(session_ok(&session_value("other", expires), TOKEN, expires).unwrap_err().0, 401);
        // Shapes that are not cookies at all.
        for junk in ["", "1800000000", "notanumber.deadbeef", "1800000000."] {
            assert_eq!(session_ok(junk, TOKEN, expires).unwrap_err().0, 401, "{junk:?}");
        }
    }

    #[test]
    fn a_missing_session_says_where_to_log_in() {
        assert!(NEEDS_SESSION.contains("/account"), "self-registration is the first door");
        assert!(NEEDS_SESSION.contains("Bearer"));
        assert!(NEEDS_SESSION.contains("x-tile-token"));
    }
}
