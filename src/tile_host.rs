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
use std::sync::{Arc, Mutex};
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
}
