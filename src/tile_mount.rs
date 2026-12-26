//! Tile mounts — `kant-tile/1`, the protocol that turns the pastebin into a
//! tile mounting application.
//!
//! A mount is one JSON document (`tile.json`) in a mounts directory. It names a
//! tile and says who renders it:
//!
//!   - `builtin` — a surface this binary already serves; the mount table is the
//!     catalog entry, `/tile/<name>` redirects to its route.
//!   - `cdylib`  — a `.so` with the tile C ABI the pastebin already loads:
//!     `tile_ping`, `tile_render(request_json) -> json`, `tile_free_result`.
//!     With `"op": "<name>"` the same provider speaks the zos plugin ABI
//!     instead (`zos_plugin_init`, `zos_plugin_invoke(op, request)`), so a
//!     plugin the registry already indexes mounts without a second binary.
//!   - `exec`    — any program: request JSON on stdin, response on stdout.
//!   - `http`    — an upstream base URL, reverse-proxied under `/tile/<name>/`.
//!
//! The point is that a zos plugin does not need a Rust link against this crate
//! or a change here to become a tile; it needs to answer the request JSON. The
//! full spec, including how a `zos_plugin_*` cdylib adopts it, is
//! `docs/TILE_MOUNT_PROTOCOL.md`.
//!
//! Everything a mount can reach is named by its document: the request supplies
//! a mount name and a path below it, never a program or an upstream. Path
//! segments are checked before they are joined to anything, so `..` cannot walk
//! out of the mount's own namespace.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use actix_web::{web, HttpRequest, HttpResponse};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::tile_host::TileHost;

pub const PROTOCOL: &str = "kant-tile/1";

const BASE64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 3_000;

fn default_protocol() -> String {
    PROTOCOL.to_string()
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// One mount document. `provider` decides who renders the tile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountDoc {
    #[serde(default = "default_protocol")]
    pub protocol: String,
    /// Empty only on the way in: `PUT /api/tiles/<name>` takes the name from
    /// the path when the document omits it, and a document loaded from a mount
    /// directory without one is refused by [`valid_name`].
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub provider: Provider,
    /// The six coordinates the zos plugins already carry; kept so a tile and a
    /// plugin are the same object under two names.
    #[serde(default)]
    pub a11y: Vec<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Where the tile came from, for the page's provenance line.
    #[serde(default)]
    pub source: String,
    /// The tile's own completion state, in the vocabulary of `/hydration`. A
    /// mount may not mark a component `not_applicable` without a reason.
    #[serde(default)]
    pub hydration: Vec<crate::hydration::Slot>,
    /// `"session"` makes even a GET to this mount need a tile session, for a
    /// mount whose read is itself an act. Absent is not written, so a document
    /// that never needed this keeps its CID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// `true` hands the caller's credential to this mount.
    ///
    /// A tile that acts for the reader — scheduling a build, posting a paste —
    /// has to reach the service enforcing the decision with the credential this
    /// host just checked. Only a document that says so gets it: forwarding a
    /// session cookie to every upstream a page happens to mount would widen one
    /// login into many, and absent is not written, so every existing document
    /// keeps its CID.
    #[serde(default, skip_serializing_if = "is_false")]
    pub forward_auth: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl MountDoc {
    /// Does this request need a session?
    ///
    /// The boundary is the action, not the provider: a mount that runs code is
    /// rendering a view when it is read and acting when it is written to, so a
    /// `GET` stays public and a `POST` needs the session. Every actuator is a
    /// `POST` by construction, and every one of the view-only script tiles in
    /// the mount directories keeps answering the pages that inline it. A
    /// document that says `"auth": "session"` asks for the stricter rule — its
    /// read is an act too.
    pub fn needs_session(&self, method: &actix_web::http::Method) -> bool {
        if !self.provider.runs_code() {
            return false;
        }
        let read = matches!(
            method,
            &actix_web::http::Method::GET | &actix_web::http::Method::HEAD
        );
        !read || self.auth.as_deref() == Some("session")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provider {
    /// Served by this binary at `route` (e.g. `/tile/ipfs`).
    Builtin { route: String },
    /// A cdylib. Without `op` it exports the tile C ABI; with `op` it is a zos
    /// plugin and the request goes to `zos_plugin_invoke(op, request)`.
    Cdylib {
        path: String,
        /// The operation a plugin mount calls. An absent `op` is not written,
        /// so every mount that existed before the plugin ABI keeps its CID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op: Option<String>,
    },
    /// A program: request JSON on stdin, response JSON (or plain body) on stdout.
    Exec {
        command: Vec<String>,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
    },
    /// An HTTP upstream, mounted below `/tile/<name>/`.
    Http {
        base: String,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
    },
    /// A directory this binary serves itself: the mount is the server.
    Static {
        dir: String,
        #[serde(default = "default_index")]
        index: String,
    },
}

impl Provider {
    pub fn kind(&self) -> &'static str {
        match self {
            Provider::Builtin { .. } => "builtin",
            Provider::Cdylib { .. } => "cdylib",
            Provider::Exec { .. } => "exec",
            Provider::Http { .. } => "http",
            Provider::Static { .. } => "static",
        }
    }

    /// Does answering this mount run code on this host? `exec` spawns the
    /// program the document names and `cdylib` dlopens it, both as this
    /// process; the rest serve a route, bytes or a proxied upstream. These two
    /// are what a session guards — see [`crate::tile_host::session_allowed`].
    pub fn runs_code(&self) -> bool {
        matches!(self, Provider::Exec { .. } | Provider::Cdylib { .. })
    }

    /// The one-line "who renders this" the page shows.
    pub fn detail(&self) -> String {
        match self {
            Provider::Builtin { route } => route.clone(),
            Provider::Cdylib { path, op } => match op {
                Some(op) => format!("{path} · op {op}"),
                None => path.clone(),
            },
            Provider::Exec { command, .. } => command.join(" "),
            Provider::Http { base, .. } => base.clone(),
            Provider::Static { dir, .. } => dir.clone(),
        }
    }
}

fn default_index() -> String {
    "index.html".to_string()
}

/// The protocol request. This is the whole contract a renderer sees.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileRequest {
    pub protocol: String,
    pub mount: String,
    pub method: String,
    /// Path below the mount, without a leading slash. Empty means the root.
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub body: Option<String>,
    /// The caller's credentials, carried through to the mount unchanged.
    ///
    /// A tile that acts for the reader (scheduling a build, posting a paste)
    /// has to speak to the service that enforces the decision with the same
    /// credential the pastebin just checked — otherwise every press arrives
    /// anonymous and the answer is "missing or wrong token". Only the three
    /// headers that name a person travel, and they never reach a process
    /// provider: the envelope is serialized without this field.
    #[serde(default, skip_serializing)]
    pub headers: BTreeMap<String, String>,
}

impl TileRequest {
    pub fn new(
        mount: &str,
        method: &str,
        path: &str,
        query: BTreeMap<String, String>,
        body: Option<String>,
    ) -> Self {
        Self {
            protocol: PROTOCOL.to_string(),
            mount: mount.to_string(),
            method: method.to_string(),
            path: path.to_string(),
            query,
            body,
            headers: BTreeMap::new(),
        }
    }

    /// Attach the credentials of whoever made the request.
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }
}

/// The headers that say *who* is asking, and nothing else.
///
/// `authorization` covers a bearer token from `/api/login`, `x-agent-token` an
/// agent's registry token, and `cookie` the browser session. Everything else
/// (host, content-type, forwarding) belongs to the hop, not to the reader, and
/// is rebuilt on the way out.
pub fn caller_credentials(req: &HttpRequest) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for name in ["authorization", "x-agent-token", "cookie"] {
        if let Some(value) = req.headers().get(name).and_then(|v| v.to_str().ok()) {
            if !value.is_empty() {
                headers.insert(name.to_string(), value.to_string());
            }
        }
    }
    headers
}

/// The protocol response, either as JSON on stdout or as the fields of the
/// interpreted output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileResponse {
    #[serde(default = "ok_status")]
    pub status: u16,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    /// A body that is not text — an image, a PDF — base64-encoded, with
    /// `content_type` naming what the bytes are. A tile cannot put arbitrary
    /// bytes in `body`, because a JSON string is UTF-8. When this is set the
    /// bytes are served as they are and `body` is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_base64: Option<String>,
}

fn ok_status() -> u16 {
    200
}

fn default_content_type() -> String {
    "text/html; charset=utf-8".to_string()
}

impl TileResponse {
    pub fn html(body: String) -> Self {
        Self {
            status: 200,
            content_type: "text/html; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            body,
            body_base64: None,
        }
    }

    pub fn json(body: serde_json::Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json".to_string(),
            headers: BTreeMap::new(),
            body: serde_json::to_string_pretty(&body).unwrap_or_default(),
            body_base64: None,
        }
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            body: format!("{message}\n"),
            body_base64: None,
        }
    }
}

/// A mount as the host holds it: the document, its content address, where the
/// document was read from, and any load error (a cdylib that did not load still
/// appears in the table, with the reason).
pub struct Mount {
    pub doc: MountDoc,
    pub cid: String,
    pub origin: PathBuf,
    pub error: Option<String>,
}

impl Mount {
    pub fn endpoint(&self) -> String {
        format!("/tile/{}", self.doc.name)
    }

    /// What `/tile/<name>` answers: a redirect for a builtin, otherwise the
    /// mount's own renderer.
    pub fn builtin_route(&self) -> Option<&str> {
        match &self.doc.provider {
            Provider::Builtin { route } => Some(route.as_str()),
            _ => None,
        }
    }
}

impl std::fmt::Debug for Mount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mount")
            .field("name", &self.doc.name)
            .field("cid", &self.cid)
            .field("error", &self.error)
            .finish()
    }
}

/// All mounts, discovered once at startup. Cdylibs are loaded on first render
/// and cached here, so a broken library is reported rather than retried on
/// every request.
pub struct MountTable {
    pub mounts: Vec<Mount>,
    pub dirs: Vec<String>,
    pub errors: Vec<String>,
    /// Mounting decisions that were not made (a variable upstream, a name a
    /// document already owns), kept apart from load errors so `/tiles` can
    /// say "skipped" without claiming a mount is broken.
    pub notes: Vec<String>,
    /// The nginx web surfaces the generated mounts came from.
    pub web_tiles: Vec<crate::web_tiles::WebTile>,
    /// What each descriptor's library was read out of, so a rebuilt `.so` is
    /// noticed and reloaded instead of answered from cache until a restart.
    libraries: Mutex<BTreeMap<String, LoadedLibrary>>,
}

/// What a `.so` looked like when it was loaded.
///
/// dlopen keys an open library by device and inode, and both `install` and `cp`
/// rewrite a file in place without changing either — so a rebuilt library keeps
/// answering with the code that was mapped first until the process restarts.
/// The stamp is how a reload notices; [`content_copy`] is how the new bytes get
/// a file identity of their own to be loaded under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        })
    }
}

/// A library the table is answering from, and the file it was read out of.
struct LoadedLibrary {
    stamp: Option<FileStamp>,
    lib: Arc<libloading::Library>,
    /// The private copy the handle was opened from. A mapped file can be
    /// unlinked without disturbing the mapping, so a copy is removed once
    /// nothing answers from it and the code already running is unaffected.
    copy: Option<PathBuf>,
    /// Optional ZOS plugin predicates probed at load time.
    has_search: bool,
    has_find: bool,
    has_index: bool,
}

impl LoadedLibrary {
    fn load(path: &str, stamp: Option<FileStamp>) -> Result<Self, String> {
        let probe_predicates = |lib: &libloading::Library| -> (bool, bool, bool) {
            let has_search = unsafe {
                lib.get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_search")
            }
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);
            let has_find = unsafe {
                lib.get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_find")
            }
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);
            let has_index = unsafe {
                lib.get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_index")
            }
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);
            (has_search, has_find, has_index)
        };

        // Load a copy, not the mount's own path: an in-place rewrite keeps the
        // inode, and dlopen would return the library that is already mapped —
        // the restart-until-now behaviour this replaces.
        if let Some(copy) = content_copy(Path::new(path)) {
            match unsafe { libloading::Library::new(&copy) } {
                Ok(lib) => {
                    let (has_search, has_find, has_index) = probe_predicates(&lib);
                    if has_search || has_find || has_index {
                        log::info!(
                            "ZOS plugin {} predicates: search={} find={} index={}",
                            path, has_search, has_find, has_index
                        );
                    }
                    return Ok(Self {
                        stamp,
                        lib: Arc::new(lib),
                        copy: Some(copy),
                        has_search,
                        has_find,
                        has_index,
                    });
                }
                Err(error) => {
                    log::warn!("tile copy {:?} did not load: {error}", copy);
                    let _ = std::fs::remove_file(&copy);
                }
            }
        }
        // No copy could be made (a read-only or full cache directory, or a
        // file that vanished): load the path itself, and accept that a rebuild
        // in place will not be seen until this entry is dropped.
        let lib = unsafe { libloading::Library::new(path) }
            .map_err(|error| format!("load {path}: {error}"))?;
        let (has_search, has_find, has_index) = probe_predicates(&lib);
        Ok(Self {
            stamp,
            lib: Arc::new(lib),
            copy: None,
            has_search,
            has_find,
            has_index,
        })
    }
}

/// Where reloaded libraries are kept: `KANT_TILE_LIB_CACHE`, else a directory in
/// the process's temporary space.
fn cache_dir() -> PathBuf {
    match std::env::var("KANT_TILE_LIB_CACHE") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => std::env::temp_dir().join("kant-tile-libs"),
    }
}

/// Copy a `.so` to a name derived from its own bytes, and return that path.
///
/// Content-addressed rather than stamp-addressed on purpose: two loads of the
/// same bytes share one copy, a rebuild gets a new file, and nothing depends on
/// a clock that can repeat. `None` means no copy was possible and the caller
/// should fall back to loading the original path.
fn content_copy(path: &Path) -> Option<PathBuf> {
    content_copy_in(&cache_dir(), path)
}

/// [`content_copy`] into an explicit directory. The tests use their own, so a
/// copy they assert on cannot be pruned by a server sharing the default one.
fn content_copy_in(dir: &Path, path: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    let name = path.file_name()?.to_str()?;
    std::fs::create_dir_all(dir).ok()?;
    let copy = dir.join(format!(
        "{name}-{}.so",
        hex::encode(&digest[..8])
    ));
    if copy.is_file() {
        return Some(copy);
    }
    // Written under a temporary name and renamed, so a reader never opens half
    // a library.
    let staging = dir.join(format!(".{name}.{}.tmp", hex::encode(&digest[..8])));
    std::fs::write(&staging, &bytes).ok()?;
    std::fs::rename(&staging, &copy).ok()?;
    Some(copy)
}

impl MountTable {
    /// The first loaded ZOS plugin library that declares the search
    /// predicate. `/api/search` uses this to route a search to a ZOS
    /// plugin that can answer it.
    pub fn zos_search_library(&self) -> Option<Arc<libloading::Library>> {
        if let Ok(libraries) = self.libraries.lock() {
            for (_, loaded) in libraries.iter() {
                if loaded.has_search {
                    return Some(Arc::clone(&loaded.lib));
                }
            }
        }
        None
    }

    /// Discover from `KANT_TILE_MOUNTS` (colon-separated), defaulting to
    /// `./tiles/mounts` when that directory exists, then add one mount per web
    /// surface in the nginx tree.
    ///
    /// A document always wins over a generated mount: the tree describes what
    /// nginx fronts, and a document is a decision someone made about one of
    /// those surfaces. The collision is reported, not resolved silently.
    pub fn discover() -> Self {
        Self::discover_in(mount_dirs())
    }

    /// Discover from an explicit list, in load order: a document in an earlier
    /// directory wins a name, and the web surfaces are added last. The host
    /// passes the list it also fingerprints, so what a table was built from and
    /// what is watched for change cannot disagree.
    pub fn discover_in(dirs: Vec<String>) -> Self {
        let mut table = Self::empty(dirs.clone());
        for dir in &dirs {
            table.load_dir(Path::new(dir));
        }
        table.load_web_tiles();
        table
    }

    fn load_web_tiles(&mut self) {
        let mut generated = crate::web_tiles::generated();
        self.notes.extend(generated.notes);
        self.web_tiles = generated.tiles;
        for doc in generated.docs {
            if self.mounts.iter().any(|mount| mount.doc.name == doc.name) {
                if let Some(tile) = self
                    .web_tiles
                    .iter_mut()
                    .find(|tile| tile.name == doc.name)
                {
                    tile.shadowed = true;
                }
                self.notes.push(format!(
                    "web tile '{}' skipped: a mount document already owns that name",
                    doc.name
                ));
                continue;
            }
            let origin = PathBuf::from(&doc.source);
            let cid = cid_of(doc_bytes(&doc));
            self.mounts.push(Mount {
                doc,
                cid,
                origin,
                error: None,
            });
        }
        self.mounts.sort_by(|a, b| a.doc.name.cmp(&b.doc.name));
    }

    fn empty(dirs: Vec<String>) -> Self {
        Self {
            mounts: Vec::new(),
            dirs,
            errors: Vec::new(),
            notes: Vec::new(),
            web_tiles: Vec::new(),
            libraries: Mutex::new(BTreeMap::new()),
        }
    }

    #[cfg(test)]
    pub fn from_docs(docs: Vec<MountDoc>) -> Self {
        let mut table = Self::empty(Vec::new());
        for doc in docs {
            let cid = cid_of(doc_bytes(&doc));
            let origin = PathBuf::from(format!("/tmp/{}.json", doc.name));
            table.mounts.push(Mount {
                doc,
                cid,
                origin,
                error: None,
            });
        }
        table
    }

    fn load_dir(&mut self, dir: &Path) {
        if !dir.is_dir() {
            self.errors.push(format!("mounts dir not found: {}", dir.display()));
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                self.errors
                    .push(format!("cannot read {}: {error}", dir.display()));
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            match load_mount(&path) {
                Ok(mount) => {
                    if self.mounts.iter().any(|m| m.doc.name == mount.doc.name) {
                        self.errors.push(format!(
                            "duplicate mount '{}' in {} (first one wins)",
                            mount.doc.name,
                            path.display()
                        ));
                        continue;
                    }
                    self.mounts.push(mount);
                }
                Err(error) => self
                    .errors
                    .push(format!("{}: {error}", path.display())),
            }
        }
        self.mounts.sort_by(|a, b| a.doc.name.cmp(&b.doc.name));
    }

    pub fn find(&self, name: &str) -> Option<&Mount> {
        self.mounts.iter().find(|mount| mount.doc.name == name)
    }

    /// Render a request through the mount's provider.
    pub async fn call(&self, mount: &Mount, request: TileRequest) -> Result<TileResponse, String> {
        match &mount.doc.provider {
            Provider::Builtin { route } => Err(format!("builtin:{route}")),
            Provider::Cdylib { path, op } => {
                self.call_cdylib(mount, path, op.clone(), request).await
            }
            Provider::Exec {
                command,
                timeout_ms,
            } => call_exec(command, &mount.origin, *timeout_ms, &request).await,
            Provider::Http { base, timeout_ms } => {
                call_http(base, *timeout_ms, &request).await
            }
            Provider::Static { dir, index } => call_static(dir, index, &request).await,
        }
    }

    async fn call_cdylib(
        &self,
        mount: &Mount,
        path: &str,
        op: Option<String>,
        request: TileRequest,
    ) -> Result<TileResponse, String> {
        let library = {
            let mut libraries = self.libraries.lock().unwrap();
            let stamp = FileStamp::of(Path::new(path));
            match libraries.get(&mount.cid) {
                Some(entry) if entry.stamp == stamp => Arc::clone(&entry.lib),
                _ => {
                    let loaded = LoadedLibrary::load(path, stamp)?;
                    let library = Arc::clone(&loaded.lib);
                    let replaced = libraries.insert(mount.cid.clone(), loaded);
                    if let Some(previous) = replaced {
                        log::info!(
                            "tile {}: reloaded {:?} -> {path}",
                            mount.doc.name,
                            previous.copy,
                        );
                    }
                    prune_copies(&libraries);
                    library
                }
            }
        };
        let payload = serde_json::to_string(&request).map_err(|error| format!("request: {error}"))?;
        // The tile ABI is synchronous and may do real work, so it runs on a
        // blocking thread rather than the actix worker.
        web::block(move || render_cdylib(&library, op.as_deref(), &payload))
            .await
            .map_err(|error| format!("tile task: {error}"))?
    }

    pub fn error_of(&self, mount: &Mount) -> Option<String> {
        mount.error.clone()
    }

    /// Keep the cdylibs the previous table loaded, for the descriptors that did
    /// not change, and drop the rest. Libraries are keyed by descriptor CID, so
    /// a document whose provider changed never answers from the old library.
    pub(crate) fn adopt_libraries(&mut self, older: &MountTable) {
        let live: Vec<&str> = self.mounts.iter().map(|mount| mount.cid.as_str()).collect();
        let old = older.libraries.lock().unwrap();
        let mut new = self.libraries.lock().unwrap();
        for (cid, library) in old.iter() {
            if live.contains(&cid.as_str()) {
                new.entry(cid.clone()).or_insert_with(|| LoadedLibrary {
                    stamp: library.stamp,
                    lib: Arc::clone(&library.lib),
                    copy: library.copy.clone(),
                    has_search: library.has_search,
                    has_find: library.has_find,
                    has_index: library.has_index,
                });
            }
        }
        new.retain(|cid, _| live.contains(&cid.as_str()));
        drop(old);
        drop(new);
        prune_copies(&self.libraries.lock().unwrap());
    }
}

/// Remove library copies nothing answers from any more. A copy still mapped by
/// a request in flight is skipped, because its entry is still in the map; one
/// that was just replaced can go, since unlinking a mapped file leaves the
/// mapping — and the code running out of it — intact.
fn prune_copies(libraries: &BTreeMap<String, LoadedLibrary>) {
    let live: std::collections::BTreeSet<&Path> = libraries
        .values()
        .filter_map(|entry| entry.copy.as_deref())
        .collect();
    let Ok(entries) = std::fs::read_dir(cache_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_library = path.extension().map_or(false, |ext| ext == "so");
        if is_library && !live.contains(path.as_path()) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Mount directories, in load order: `KANT_TILE_MOUNTS`, then the publish
/// directory. An explicit `KANT_TILE_MOUNTS` replaces the default rather than
/// adding to it, so a deployment can pin its set.
pub fn mount_dirs() -> Vec<String> {
    let mut dirs = mount_dirs_raw();
    // A published document (`PUT /api/tiles/{name}`) lives here, and is in the
    // load list whether it was written before this process started or by a
    // provider that was just started: "published" and "mounted" cannot
    // disagree. A directory that does not exist yet is not listed, so an unused
    // publish directory is not reported as a missing mount directory.
    let published = publish_dir();
    if published.is_dir() {
        let published = published.display().to_string();
        if !dirs.contains(&published) {
            dirs.push(published);
        }
    }
    dirs
}

/// Where `PUT /api/tiles/{name}` writes: `KANT_TILE_PUBLISH_DIR`, else
/// `<first mount directory>/published`.
pub fn publish_dir() -> PathBuf {
    if let Ok(value) = std::env::var("KANT_TILE_PUBLISH_DIR") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    match mount_dirs_raw().first() {
        Some(first) => Path::new(first).join("published"),
        None => PathBuf::from("tiles/mounts/published"),
    }
}

fn mount_dirs_raw() -> Vec<String> {
    if let Ok(value) = std::env::var("KANT_TILE_MOUNTS") {
        return value
            .split(':')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
    }
    let default = Path::new("tiles/mounts");
    if default.is_dir() {
        vec![default.display().to_string()]
    } else {
        Vec::new()
    }
}

fn load_mount(path: &Path) -> Result<Mount, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("read: {error}"))?;
    let dir = path
        .parent()
        .map(|parent| parent.display().to_string())
        .unwrap_or_default();
    let text = text.replace("${MOUNT_DIR}", &dir);
    let doc: MountDoc = serde_json::from_str(&text).map_err(|error| format!("parse: {error}"))?;
    if doc.protocol != PROTOCOL {
        return Err(format!(
            "protocol '{}' is not {PROTOCOL}",
            doc.protocol
        ));
    }
    if !valid_name(&doc.name) {
        return Err(format!("invalid mount name '{}'", doc.name));
    }
    let hydration_errors = crate::hydration::validate(&doc.hydration);
    if !hydration_errors.is_empty() {
        return Err(format!("hydration: {}", hydration_errors.join("; ")));
    }
    let provider_error = match &doc.provider {
        Provider::Builtin { route } => {
            if !route.starts_with('/') {
                Some(format!("builtin route '{route}' must start with /"))
            } else {
                None
            }
        }
        Provider::Cdylib { path, op } => {
            // Load now so a broken library is reported in the table, not on the
            // first request that happens to arrive.
            let required: &[&str] = if op.is_some() {
                // The plugin ABI. `zos_plugin_destroy` is not required: a mount
                // leaks one handle per render without it, which is a reason to
                // warn, not to refuse an otherwise working plugin.
                &["zos_plugin_init", "zos_plugin_invoke", "zos_plugin_free_string"]
            } else {
                &["tile_ping", "tile_render", "tile_free_result"]
            };
            let optional_predicates: &[&str] = if op.is_some() {
                &["zos_plugin_has_search", "zos_plugin_has_find", "zos_plugin_has_index"]
            } else {
                &[]
            };
            match unsafe { libloading::Library::new(path) } {
                Ok(library) => {
                    let missing: Vec<&str> = required
                        .iter()
                        .copied()
                        .filter(|symbol| unsafe {
                            library.get::<unsafe extern "C" fn()>(symbol.as_bytes()).is_err()
                        })
                        .collect();
                    if missing.is_empty() {
                        let available_predicates: Vec<&str> = optional_predicates
                            .iter()
                            .copied()
                            .filter(|symbol| unsafe {
                                library
                                    .get::<unsafe extern "C" fn() -> i32>(symbol.as_bytes())
                                    .is_ok()
                            })
                            .collect();
                        if !available_predicates.is_empty() {
                            log::info!(
                                "ZOS plugin {} supports optional predicates: {}",
                                path,
                                available_predicates.join(", ")
                            );
                        }
                        None
                    } else {
                        Some(format!(
                            "missing exports for the {} ABI: {}",
                            if op.is_some() { "plugin" } else { "tile" },
                            missing.join(", ")
                        ))
                    }
                }
                Err(error) => Some(format!("load {path}: {error}")),
            }
        }
        Provider::Exec { command, .. } => {
            if command.is_empty() {
                Some("exec provider has an empty command".to_string())
            } else {
                None
            }
        }
        Provider::Http { base, .. } => {
            if base.starts_with("http://") || base.starts_with("https://") {
                None
            } else {
                Some(format!("http base '{base}' must be an http(s) URL"))
            }
        }
        Provider::Static { dir, .. } => {
            if !dir.starts_with('/') {
                Some(format!("static dir '{dir}' must be absolute"))
            } else if dir.contains("${") {
                Some(format!("static dir '{dir}' has an unexpanded variable"))
            } else {
                None
            }
        }
    };
    let cid = cid_of(doc_bytes(&doc));
    Ok(Mount {
        doc,
        cid,
        origin: path.to_path_buf(),
        error: provider_error,
    })
}

fn doc_bytes(doc: &MountDoc) -> Vec<u8> {
    serde_json::to_vec(doc).unwrap_or_default()
}

/// Mount names are one URL segment: lowercase, starting with a letter or digit.
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or(' ');
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.')
}

/// A path below a mount. Rejects anything that could escape the mount's own
/// namespace; the caller has already removed the mount segment.
pub fn valid_tail(tail: &str) -> bool {
    if tail.contains('\0') || tail.starts_with('/') {
        return false;
    }
    tail.split('/')
        .all(|segment| segment != ".." && !segment.contains('\\'))
}

/// Join an upstream base with a (decoded) path, percent-encoding each segment
/// again so a query in a path cannot smuggle a different request.
pub fn join_url(base: &str, path: &str) -> Result<String, String> {
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(format!("upstream '{base}' is not http(s)"));
    }
    if !valid_tail(path) {
        return Err("path escapes the mount".to_string());
    }
    // A provider base may carry its own query (`?paste_id=...&base_path=...`
    // on the tile-service page mounts). The tail joins the PATH part and the
    // query stays at the end, where it belongs: appending after it used to
    // produce `...?paste_id=X/api/list`, and an api tail vanished into the
    // last query value instead of reaching the provider as a path.
    let (head, query) = match base.split_once('?') {
        Some((head, query)) => (head, query),
        None => (base, ""),
    };
    let mut url = head.trim_end_matches('/').to_string();
    if !path.is_empty() {
        url.push('/');
        url.push_str(
            &path
                .split('/')
                .map(|segment| urlencoding::encode(segment).into_owned())
                .collect::<Vec<_>>()
                .join("/"),
        );
    }
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }
    Ok(url)
}

/// CIDv1, raw codec, sha2-256 of the descriptor. The mount is addressed by what
/// it declares, so two deployments that declare the same tile mount it under
/// the same name.
pub fn cid_of(bytes: Vec<u8>) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&bytes);
    let mut cid = vec![0x01u8, 0x55, 0x12, 0x20];
    cid.extend_from_slice(&digest);
    // The free function adds the multibase prefix ('b'); `Base::encode` alone
    // returns the alphabet-encoded payload, which is not a multibase string.
    multibase::encode(multibase::Base::Base32Lower, &cid)
}

fn render_cdylib(
    library: &libloading::Library,
    op: Option<&str>,
    payload: &str,
) -> Result<TileResponse, String> {
    match op {
        Some(op) => render_plugin(library, op, payload),
        None => render_tile(library, payload),
    }
}

/// CPU time in clock ticks from /proc/self/stat (fields 14/15; the clock is
/// typically 100 Hz). Returns (user_ticks, system_ticks).
fn proc_cpu_time() -> (u64, u64) {
    let stat = match std::fs::read_to_string("/proc/self/stat") {
        Ok(stat) => stat,
        Err(_) => return (0, 0),
    };
    // The comm field can contain spaces/parens; the state starts after the
    // last ')'.
    let rest = match stat.rfind(')') {
        Some(index) => &stat[index + 1..],
        None => return (0, 0),
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the comm, the fields are state (field 3) onward: utime is
    // field 14 -> index 11, stime is field 15 -> index 12.
    if fields.len() < 13 {
        return (0, 0);
    }
    let utime: u64 = fields[11].parse().unwrap_or(0);
    let stime: u64 = fields[12].parse().unwrap_or(0);
    (utime, stime)
}

/// Resident set size in kB from /proc/self/status (`VmRSS:`).
fn proc_rss_kb() -> u64 {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(status) => {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    let trimmed = rest.trim();
                    return trimmed
                        .strip_suffix(" kB")
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
            0
        }
        Err(_) => 0,
    }
}

/// Wall-clock time, CPU time (user+system, in clock ticks) and RSS delta
/// across an FFI call. Logs what a ZOS plugin invocation cost in the host.
fn measure_plugin_invoke(
    op: &str,
    start: std::time::Instant,
    utime_before: u64,
    stime_before: u64,
    rss_before: u64,
) {
    let elapsed = start.elapsed();
    let (cpu_ut, cpu_st) = proc_cpu_time();
    let cpu_ticks = cpu_ut.saturating_sub(utime_before) + cpu_st.saturating_sub(stime_before);
    let rss_after = proc_rss_kb();
    log::debug!(
        "ZOS plugin invoke measured: op={op} wall_ms={} cpu_ticks={} cpu_us={} rss_kb={} delta_kb={}",
        elapsed.as_millis(),
        cpu_ticks,
        cpu_ticks * 10,
        rss_after,
        rss_after.saturating_sub(rss_before),
    );
}

/// The plugin ABI: `zos_plugin_init(config)`, `zos_plugin_invoke(handle, op,
/// json)`, `zos_plugin_free_string`, `zos_plugin_destroy`.
///
/// The handle is created and destroyed around one render. A mount is stateless
/// between requests, and a handle kept across them would be a shared mutable
/// object that no mount document declares.
///
/// A mount document carries no config, so the plugin gets `{}` and falls back to
/// its own defaults. The config a plugin declares lives in its manifest, which
/// is the registry driver's business, not the mount's.
fn render_plugin(
    library: &libloading::Library,
    op: &str,
    payload: &str,
) -> Result<TileResponse, String> {
    type InitFn = unsafe extern "C" fn(*const std::os::raw::c_char) -> *mut std::os::raw::c_void;
    type InvokeFn = unsafe extern "C" fn(
        *mut std::os::raw::c_void,
        *const std::os::raw::c_char,
        *const std::os::raw::c_char,
    ) -> *mut std::os::raw::c_char;
    type FreeFn = unsafe extern "C" fn(*mut std::os::raw::c_char);
    type DestroyFn = unsafe extern "C" fn(*mut std::os::raw::c_void);

    let operation =
        std::ffi::CString::new(op).map_err(|error| format!("operation: {error}"))?;
    let request = std::ffi::CString::new(payload).map_err(|error| format!("request: {error}"))?;
    let config = std::ffi::CString::new("{}").map_err(|error| format!("config: {error}"))?;
    unsafe {
        let init: libloading::Symbol<InitFn> = library
            .get(b"zos_plugin_init")
            .map_err(|error| format!("zos_plugin_init: {error}"))?;
        let invoke: libloading::Symbol<InvokeFn> = library
            .get(b"zos_plugin_invoke")
            .map_err(|error| format!("zos_plugin_invoke: {error}"))?;
        // Resolved before the call: an answer nobody can free is a leak per
        // render, and finding that out afterwards is finding it out late.
        let free: libloading::Symbol<FreeFn> = library
            .get(b"zos_plugin_free_string")
            .map_err(|error| format!("zos_plugin_free_string: {error}"))?;

        // Probe for optional ZOS plugin predicates: search, find, index
        let has_search: bool = library
            .get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_search")
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);
        let has_find: bool = library
            .get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_find")
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);
        let has_index: bool = library
            .get::<unsafe extern "C" fn() -> i32>(b"zos_plugin_has_index")
            .map(|sym| unsafe { sym() != 0 })
            .unwrap_or(false);

        log::debug!(
            "ZOS plugin predicates: search={} find={} index={}",
            has_search, has_find, has_index
        );

        let handle = init(config.as_ptr());
        if handle.is_null() {
            return Err("zos_plugin_init returned null".to_string());
        }
        let (utime_before, stime_before) = proc_cpu_time();
        let rss_before = proc_rss_kb();
        let invoke_start = std::time::Instant::now();
        let answer = invoke(handle, operation.as_ptr(), request.as_ptr());
        measure_plugin_invoke(
            &*operation.to_string_lossy(),
            invoke_start,
            utime_before,
            stime_before,
            rss_before,
        );
        let text = if answer.is_null() {
            None
        } else {
            let text = std::ffi::CStr::from_ptr(answer)
                .to_str()
                .map_err(|error| format!("plugin output: {error}"))?
                .to_string();
            free(answer);
            Some(text)
        };
        if let Ok(destroy) = library.get::<DestroyFn>(b"zos_plugin_destroy") {
            destroy(handle);
        }
        match text {
            Some(text) => Ok(interpret_output(&text)),
            None => Err(format!("zos_plugin_invoke({op}) returned null")),
        }
    }
}

/// The tile ABI: one string in, one JSON answer out.
fn render_tile(library: &libloading::Library, payload: &str) -> Result<TileResponse, String> {
    let cstring = std::ffi::CString::new(payload).map_err(|error| format!("request: {error}"))?;
    unsafe {
        let ping: libloading::Symbol<unsafe extern "C" fn() -> i32> = library
            .get(b"tile_ping")
            .map_err(|error| format!("tile_ping: {error}"))?;
        if ping() != 1 {
            return Err("tile_ping did not return 1".to_string());
        }
        let render: libloading::Symbol<
            unsafe extern "C" fn(*const std::os::raw::c_char) -> *mut std::os::raw::c_char,
        > = library
            .get(b"tile_render")
            .map_err(|error| format!("tile_render: {error}"))?;
        let free: libloading::Symbol<unsafe extern "C" fn(*mut std::os::raw::c_char)> = library
            .get(b"tile_free_result")
            .map_err(|error| format!("tile_free_result: {error}"))?;
        let result = render(cstring.as_ptr());
        if result.is_null() {
            return Err("tile returned null".to_string());
        }
        let text = std::ffi::CStr::from_ptr(result)
            .to_str()
            .map_err(|error| format!("tile output: {error}"))?
            .to_string();
        free(result);
        Ok(interpret_output(&text))
    }
}

/// A renderer may answer with a full response object, with a bare body, or with
/// the JSON object the existing `.so` tiles return. All three are served, and
/// none of them is guessed at silently: JSON that is not a response is served
/// as JSON.
pub fn interpret_output(text: &str) -> TileResponse {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(object) = value.as_object() {
            let has_body = object.contains_key("body") || object.contains_key("html");
            if has_body {
                if let Ok(response) = serde_json::from_value::<TileResponse>(value.clone()) {
                    return response;
                }
                if let Some(body) = object
                    .get("body")
                    .or_else(|| object.get("html"))
                    .and_then(|value| value.as_str())
                {
                    return TileResponse::html(body.to_string());
                }
            }
            if object.contains_key("status") {
                if let Ok(response) = serde_json::from_value::<TileResponse>(value.clone()) {
                    return response;
                }
            }
            return TileResponse::json(value);
        }
        if let Some(text) = value.as_str() {
            return if text.trim_start().starts_with('<') {
                TileResponse::html(text.to_string())
            } else {
                TileResponse {
                    status: 200,
                    content_type: "text/plain; charset=utf-8".to_string(),
                    headers: BTreeMap::new(),
                    body: text.to_string(),
                    body_base64: None,
                }
            };
        }
    }
    if trimmed.starts_with('<') {
        TileResponse::html(trimmed.to_string())
    } else {
        TileResponse {
            status: 200,
            content_type: "text/plain; charset=utf-8".to_string(),
            headers: BTreeMap::new(),
            body: format!("{trimmed}\n"),
            body_base64: None,
        }
    }
}

async fn call_exec(
    command: &[String],
    origin: &Path,
    timeout_ms: u64,
    request: &TileRequest,
) -> Result<TileResponse, String> {
    use tokio::io::AsyncWriteExt;

    let program = command.first().ok_or("exec provider has no command")?;
    let mut child = tokio::process::Command::new(program)
        .args(&command[1..])
        .current_dir(origin.parent().unwrap_or(Path::new(".")))
        .env_clear()
        .env("PATH", "/run/current-system/sw/bin:/usr/bin:/bin")
        .env("TILE_PROTOCOL", PROTOCOL)
        .env("TILE_MOUNT", &request.mount)
        .env("TILE_PATH", &request.path)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn {program}: {error}"))?;

    let payload = serde_json::to_vec(request).map_err(|error| format!("request: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload).await;
        let _ = stdin.write_all(b"\n").await;
        drop(stdin);
    }

    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms.max(50)),
        child.wait_with_output(),
    )
    .await;
    let output = match waited {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("{program}: {error}")),
        Err(_) => return Err(format!("{program}: timed out after {timeout_ms} ms")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.chars().rev().take(400).collect::<String>().chars().rev().collect();
        return Err(format!(
            "{program} exited with {}: {}",
            output.status.code().unwrap_or(-1),
            tail.trim()
        ));
    }
    let mut response = interpret_output(&stdout);
    if response.body.len() > BODY_LIMIT {
        response.body.truncate(BODY_LIMIT);
        response
            .headers
            .insert("x-tile-truncated".to_string(), BODY_LIMIT.to_string());
    }
    Ok(response)
}

async fn call_http(
    base: &str,
    timeout_ms: u64,
    request: &TileRequest,
) -> Result<TileResponse, String> {
    let mut url = join_url(base, &request.path)?;
    if !request.query.is_empty() {
        let query: Vec<String> = request
            .query
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    urlencoding::encode(key),
                    urlencoding::encode(value)
                )
            })
            .collect();
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&query.join("&"));
    }

    let client = http_client(timeout_ms).await;
    let method = match request.method.as_str() {
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "DELETE" => reqwest::Method::DELETE,
        _ => reqwest::Method::GET,
    };
    let mut builder = client.request(method, url);
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    if let Some(body) = &request.body {
        builder = builder
            .header("content-type", "text/plain; charset=utf-8")
            .body(body.clone());
    }
    let upstream = builder
        .timeout(std::time::Duration::from_millis(timeout_ms.max(50)))
        .send()
        .await
        .map_err(|error| format!("upstream {base}: {error}"))?;
    let status = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let mut headers = BTreeMap::new();
    for (name, value) in upstream.headers() {
        let name = name.as_str().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "content-encoding"
        ) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            headers.insert(name, value.to_string());
        }
    }
    let bytes = upstream
        .bytes()
        .await
        .map_err(|error| format!("upstream body: {error}"))?;
    let truncated = bytes.len() > BODY_LIMIT;
    let body = String::from_utf8_lossy(&bytes[..bytes.len().min(BODY_LIMIT)]).to_string();
    if truncated {
        headers.insert("x-tile-truncated".to_string(), BODY_LIMIT.to_string());
    }
    Ok(TileResponse {
        status,
        content_type,
        headers,
        body,
        body_base64: None,
    })
}

/// The content types a text-bodied protocol can carry. `None` means the asset
/// is binary: the response body is a `String`, so serving it would silently
/// corrupt it, and saying so is better than a broken image.
fn text_content_type(path: &Path) -> Option<&'static str> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Some(match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "txt" | "log" | "csv" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "toml" | "yaml" | "yml" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// A `static` mount: the pastebin is the server. The path below the mount is
/// resolved inside `dir`, canonicalised, and required to stay there, so a
/// symlink or a `..` cannot walk out of the directory the mount names.
async fn call_static(
    dir: &str,
    index: &str,
    request: &TileRequest,
) -> Result<TileResponse, String> {
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return Ok(TileResponse::error(405, "a static mount answers GET and HEAD"));
    }
    if !valid_tail(&request.path) {
        return Err("path escapes the mount".to_string());
    }
    let root = PathBuf::from(dir);
    let root = tokio::fs::canonicalize(&root)
        .await
        .map_err(|error| format!("static dir {dir}: {error}"))?;

    let mut wanted = root.clone();
    for segment in request.path.split('/').filter(|segment| !segment.is_empty()) {
        wanted.push(segment);
    }
    let resolved = match tokio::fs::canonicalize(&wanted).await {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TileResponse::error(
                404,
                &format!("not found: /{}", request.path),
            ))
        }
        Err(error) => return Err(format!("{}: {error}", wanted.display())),
    };
    if !resolved.starts_with(&root) {
        return Ok(TileResponse::error(404, "path escapes the mount"));
    }

    let is_dir = tokio::fs::metadata(&resolved)
        .await
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false);
    if is_dir {
        let candidate = resolved.join(index);
        if tokio::fs::metadata(&candidate).await.is_ok() {
            return serve_file(&candidate).await;
        }
        return Ok(TileResponse::html(directory_listing(
            &resolved,
            &request.path,
        )));
    }
    serve_file(&resolved).await
}

async fn serve_file(path: &Path) -> Result<TileResponse, String> {
    let Some(content_type) = text_content_type(path) else {
        return Ok(TileResponse::error(
            415,
            &format!(
                "{} is not a text asset; the tile protocol carries text bodies",
                path.display()
            ),
        ));
    };
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if metadata.len() as usize > BODY_LIMIT {
        return Err(format!(
            "{} is {} bytes; the mount caps a response at {BODY_LIMIT}",
            path.display(),
            metadata.len()
        ));
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(TileResponse {
        status: 200,
        content_type: content_type.to_string(),
        headers: BTreeMap::new(),
        body: String::from_utf8_lossy(&bytes).to_string(),
        body_base64: None,
    })
}

fn directory_listing(dir: &Path, route: &str) -> String {
    let mut entries: Vec<(String, bool)> = Vec::new();
    if let Ok(mut read) = std::fs::read_dir(dir) {
        while let Some(Ok(entry)) = read.next() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            entries.push((name, is_dir));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let parent = route.trim_end_matches('/').rsplit_once('/').map(|_| "../").unwrap_or("");
    let mut items = String::new();
    if !parent.is_empty() {
        items.push_str("<li><a href=\"../\">../</a></li>");
    }
    for (name, is_dir) in entries {
        let label = if is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        let href = if is_dir {
            format!("{name}/")
        } else {
            name
        };
        items.push_str(&format!(
            "<li><a href=\"{}\">{}</a></li>",
            urlencoding::encode(&href),
            crate::priority::html_escape(&label)
        ));
    }
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><title>{}</title></head>\
         <body style=\"font-family:monospace;background:#0a0a0a;color:#0f0\">\
         <h1>{}</h1><ul>{items}</ul></body></html>",
        crate::priority::html_escape(route),
        crate::priority::html_escape(route)
    )
}

// ── The zos plugin card ────────────────────────────────────────────────────

/// The card a paste gets for `[[zos-plugins]]`: every `cdylib` mount.
///
/// That is the one provider kind that is a plugin rather than a proxy, and the
/// only kind that can be mounted with an `op` — the `zos_plugin_invoke` ABI
/// instead of the tile C ABI. The card is the catalogue, not a health check:
/// each row links the endpoint the host actually answers on and names the ABI
/// it was mounted for. Whether an endpoint answers is what `/tiles` reports,
/// and asking every mount on every page view is a cost a view should not pay.
pub fn render_zos_card(table: &MountTable) -> String {
    let bp = crate::priority::html_escape(base_path().trim_end_matches('/'));
    let mut rows = String::new();
    let mut n = 0usize;
    for mount in &table.mounts {
        let Provider::Cdylib { path, op } = &mount.doc.provider else {
            continue;
        };
        n += 1;
        let name = crate::priority::html_escape(&mount.doc.name);
        let title = if mount.doc.title.trim().is_empty() {
            mount.doc.name.clone()
        } else {
            mount.doc.title.clone()
        };
        let title = crate::priority::html_escape(&title);
        let abi = match op {
            Some(op) => format!(
                "zos_plugin_invoke(\"{}\")",
                crate::priority::html_escape(op)
            ),
            None => "tile C ABI".to_string(),
        };
        let lib = path.rsplit('/').next().unwrap_or(path);
        let lib = crate::priority::html_escape(lib);
        let broken = match &mount.error {
            Some(error) => format!(
                "<div style=\"color:#f55;font-size:11px\">not loadable: {}</div>",
                crate::priority::html_escape(error)
            ),
            None => String::new(),
        };
        rows.push_str(&format!(
            r#"<tr><td style="padding:3px 8px;vertical-align:top"><a style="color:#0ff;text-decoration:none" href="{bp}/tile/{name}/">{name}</a>{broken}</td><td style="padding:3px 8px;color:#aaa;vertical-align:top">{title}</td><td style="padding:3px 8px;color:#ffcc00;vertical-align:top">{abi}</td><td style="padding:3px 8px;color:#666;vertical-align:top">{lib}</td></tr>"#,
            bp = bp,
            name = name,
            title = title,
            abi = abi,
            lib = lib,
            broken = broken,
        ));
    }
    format!(
        r#"<div class="zos-plugins-tile" style="background:#1a1a2e;border:1px solid #ffcc00;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#ffcc00;margin:0 0 4px 0">🧩 ZOS plugins · {n} cdylib mounts</h3>
<div style="color:#888;font-size:11px;margin-bottom:8px">provider.kind = cdylib, from the live mount table ({total} mounts in all). The link is the endpoint that answers; the whole catalogue is at <a style="color:#0ff" href="{bp}/tiles">{bp}/tiles</a>.</div>
<table style="border-collapse:collapse;font-size:12px"><thead><tr style="color:#666;text-align:left"><th style="padding:0 8px">mount</th><th style="padding:0 8px">title</th><th style="padding:0 8px">ABI</th><th style="padding:0 8px">library</th></tr></thead><tbody>{rows}</tbody></table>
</div>"#,
        n = n,
        total = table.mounts.len(),
        bp = bp,
        rows = rows,
    )
}

// ── A tile pasted as a paste ────────────────────────────────────────────────

/// The mount document in a paste body, if the body holds one.
///
/// `priority::tile_docs` finds the same document for the queue and needs only
/// its name; this parser is the strict one, because the page wants the whole
/// document and the launcher refuses anything it cannot read as a `MountDoc`.
pub fn doc_from_paste(content: &str) -> Option<MountDoc> {
    if let Ok(doc) = serde_json::from_str::<MountDoc>(content.trim()) {
        return Some(doc);
    }
    let start = content.find('{')?;
    let stream = serde_json::Deserializer::from_str(&content[start..]).into_iter::<MountDoc>();
    stream
        .filter_map(|value| value.ok())
        .find(|doc| doc.protocol == PROTOCOL && valid_name(&doc.name))
}

/// The paste view's tile card: a paste that *is* a mount document.
///
/// The body is not shown as JSON above this card; the card names what the
/// document names — the tile, who renders it, where that points, and the
/// launch state from the priority queue, which is where the chroot run is
/// recorded. Approving the paste is the only trigger, exactly as it is for a
/// build.
///
/// `live` says the mount already answers on this host. Then the card reports
/// that and drops the launch row: approving a tile that is serving would start
/// a rehearsal, not a deployment, and the buttons would be pointing at a queue
/// entry that does not exist (`/api/priority/` → 404) whenever the paste has
/// not been scanned yet. A state is shown only when there is one to show.
pub fn render_paste_tile(
    body: &str,
    base_path: &str,
    state: Option<&crate::priority::Item>,
    live: bool,
) -> String {
    let Some(doc) = doc_from_paste(body) else {
        return String::new();
    };
    let bp = crate::priority::html_escape(base_path.trim_end_matches('/'));
    let paste = state.map(|s| s.id.clone()).unwrap_or_default();
    let id = crate::priority::html_escape(&paste);
    let name = crate::priority::html_escape(&doc.name);
    let title = if doc.title.is_empty() {
        doc.name.clone()
    } else {
        doc.title.clone()
    };
    let detail = crate::priority::html_escape(&doc.provider.detail());
    let kind = doc.provider.kind();
    let description = crate::priority::html_escape(&doc.description);
    let source = crate::priority::html_escape(&doc.source);
    let mount_link = if valid_name(&doc.name) {
        format!(
            r#"<a style="color:#0ff" href="{bp}/tile/{name}/">open {bp}/tile/{name}/</a>"#
        )
    } else {
        format!(
            r#"<span style="color:#f66">name is not one URL segment, so it is not mounted</span>"#
        )
    };
    let hydration = if doc.hydration.is_empty() {
        String::new()
    } else {
        let slots: String = doc
            .hydration
            .iter()
            .map(|slot| {
                let colour = match slot.status {
                    crate::hydration::Status::Deployed => "#0f0",
                    crate::hydration::Status::Declared => "#ffcc00",
                    crate::hydration::Status::NotApplicable => "#888",
                    crate::hydration::Status::Missing => "#f55",
                };
                format!(
                    r#"<span style="border:1px solid {colour};color:{colour};border-radius:3px;padding:1px 5px;margin-right:4px;font-size:10px">{id}: {status}</span>"#,
                    id = crate::priority::html_escape(&slot.id),
                    status = crate::priority::html_escape(slot.status.as_str()),
                )
            })
            .collect();
        format!(r#"<div style="margin-top:6px">{slots}</div>"#)
    };
    let (state_label, run_line) = match state {
        Some(item) => {
            let run = match &item.last_run {
                Some(run) => format!(
                    r#"<div style="color:#888;font-size:11px;margin-top:6px">{} · <code>{}</code> · exit {} · {}s{}</div>"#,
                    crate::priority::html_escape(&run.recipe),
                    crate::priority::html_escape(&run.command),
                    run.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "—".into()),
                    run.duration_ms / 1000,
                    run.message
                        .as_ref()
                        .map(|m| format!(" · {}", crate::priority::html_escape(m)))
                        .unwrap_or_default()
                ),
                None => String::new(),
            };
            (item.state.clone(), run)
        }
        None => ("not queued".to_string(), String::new()),
    };
    let (state_label, run_line) = if live {
        ("live · mounted".to_string(), String::new())
    } else {
        (state_label, run_line)
    };
    let log = if live {
        String::new()
    } else {
        match state
            .and_then(|i| i.last_run.as_ref())
            .and_then(|r| r.log.clone())
        {
            Some(log) => format!(
                r#"<pre id="tile-launch-log-{id}" style="background:#0d0d1a;color:#9f9;padding:8px;border-radius:4px;margin-top:6px;max-height:260px;overflow:auto;font-size:11px;white-space:pre-wrap;display:none">{}</pre>"#,
                crate::priority::html_escape(&log)
            ),
            None => format!(r#"<pre id="tile-launch-log-{id}" style="display:none"></pre>"#),
        }
    };

    // Only a queued, not-yet-live paste has a launch to offer, and only it gets
    // the buttons: they act on a queue entry, and an empty id has none.
    let launch_buttons = if state.is_some() && !live {
        format!(
            r##"<div style="display:flex;gap:10px;flex-wrap:wrap;margin-top:8px">
<button style="background:#0f0;color:#000;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="tileLaunch('{paste}','{bp}','approve')">▶ Launch in the chroot</button>
<button style="background:#c33;color:#fff;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="tileLaunch('{paste}','{bp}','reject')">❌ Reject</button>
<button style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="tileLaunch('{paste}','{bp}','')">↻ State</button>
<button style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="tileLog('{paste}')">📜 Log</button>
<button id="tile-copy-{paste}" style="background:#2b3138;color:#ddd;padding:5px 12px;border:none;border-radius:4px;cursor:pointer" onclick="tileLogCopy('{paste}')">📋 Copy</button>
</div>"##,
            paste = id,
            bp = bp,
        )
    } else {
        String::new()
    };
    let state_colour = if live { "#0f0" } else { "#ffcc00" };
    let note = if live {
        r#"<div style="color:#0f0;font-size:11px;margin-top:6px">live: the mount answers above, at its own URL — approving would run a rehearsal in the chroot, so the launch row is not offered.</div>"#.to_string()
    } else if state.is_none() {
        format!(
            r#"<div style="color:#888;font-size:11px;margin-top:6px">this paste is not in the priority queue yet; <a style="color:#0ff" href="{bp}/priority">the queue</a> adds tile pastes when it next scans.</div>"#
        )
    } else {
        r#"<div style="color:#666;font-size:11px;margin-top:6px">approval is the trigger: kant-priority-worker starts this binary inside the chroot with only this mount, requests the tile over loopback, and records the answer. approving again re-runs.</div>"#.to_string()
    };

    format!(
        r##"<div class="tile-paste" style="background:#101a12;border:1px solid #0f0;border-radius:8px;padding:14px;margin:15px 0;font-family:monospace">
<h3 style="color:#0f0;margin:0 0 8px 0">🧩 Tile paste · {name}</h3>
<div style="color:#ddd;font-size:13px">{title}</div>
<div style="color:#888;font-size:12px;margin-top:4px">provider <b style="color:#0ff">{kind}</b> · {detail}</div>
{mount_link}
{description_block}
{source_block}
{hydration}
<div style="margin-top:8px;color:#aaa;font-size:12px">
launch state <span id="tile-launch-state-{paste}" style="color:{state_colour}">{state_label}</span>
</div>
{run_line}
{launch_buttons}
{log}
{note}
<script>
if (!window.tileLaunch) {{
  window.tileLaunch = function (paste, bp, decision) {{
    var state = document.getElementById('tile-launch-state-' + paste);
    var pre = document.getElementById('tile-launch-log-' + paste);
    if (state) {{ state.textContent = decision ? ('recording ' + decision + '…') : 'reading…'; }}
    var url = bp + '/api/priority/' + encodeURIComponent(paste) + (decision ? '/decide' : '');
    var init = {{ method: decision ? 'POST' : 'GET' }};
    if (decision) {{
      init.headers = {{ 'Content-Type': 'application/json' }};
      init.body = JSON.stringify({{ decision: decision, reviewer: 'paste', note: '' }});
    }}
    fetch(url, init)
      .then(function (r) {{
        return r.text().then(function (t) {{
          if (!r.ok) {{ throw new Error('HTTP ' + r.status + ' — ' + t.trim().slice(0, 300)); }}
          return JSON.parse(t);
        }});
      }})
      .then(function (d) {{
        if (d.error) {{ throw new Error(d.error); }}
        if (state) {{
          state.textContent = d.state || 'pending';
          state.style.color = d.state === 'failed' || d.state === 'rejected' ? '#f55'
            : d.state === 'passed' ? '#0f0' : '#ffcc00';
        }}
        if (pre && d.last_run) {{
          pre.style.display = 'block';
          pre.textContent = d.last_run.recipe + ' · ' + d.last_run.command +
            ' · exit ' + d.last_run.exit_code + '\n\n' + (d.last_run.log || '(no output)');
        }}
      }})
      .catch(function (e) {{
        if (state) {{ state.textContent = '❌ ' + e.message; state.style.color = '#f55'; }}
      }});
  }};
  window.tileLog = function (paste) {{
    var pre = document.getElementById('tile-launch-log-' + paste);
    if (!pre) {{ return; }}
    pre.style.display = pre.style.display === 'block' ? 'none' : 'block';
  }};
  window.tileLogCopy = function (paste) {{
    var pre = document.getElementById('tile-launch-log-' + paste);
    var btn = document.getElementById('tile-copy-' + paste);
    if (!pre) {{ return; }}
    if (pre.style.display !== 'block') {{ pre.style.display = 'block'; }}
    var text = pre.textContent || '';
    var flash = function (label) {{
      if (!btn) {{ return; }}
      var old = btn.textContent;
      btn.textContent = label;
      setTimeout(function () {{ btn.textContent = old; }}, 1500);
    }};
    if (!text) {{ flash('no log yet'); return; }}
    var fallback = function () {{
      var ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      var ok = false;
      try {{ ok = document.execCommand('copy'); }} catch (e) {{}}
      document.body.removeChild(ta);
      flash(ok ? '✓ Copied' : '✗ copy failed');
    }};
    if (navigator.clipboard && navigator.clipboard.writeText) {{
      navigator.clipboard.writeText(text).then(function () {{ flash('✓ Copied'); }}, fallback);
    }} else {{
      fallback();
    }}
  }};
}}
</script>
</div>"##,
        name = name,
        title = crate::priority::html_escape(&title),
        kind = kind,
        detail = detail,
        mount_link = mount_link,
        description_block = if description.is_empty() {
            String::new()
        } else {
            format!(r#"<div style="color:#9a9a9a;font-size:11px;margin-top:4px">{description}</div>"#)
        },
        source_block = if source.is_empty() {
            String::new()
        } else {
            format!(r#"<div style="color:#666;font-size:11px">from {source}</div>"#)
        },
        hydration = hydration,
        paste = id,
        state_colour = state_colour,
        state_label = crate::priority::html_escape(&state_label),
        run_line = run_line,
        launch_buttons = launch_buttons,
        log = log,
        note = note,
    )
}

// ── HTTP surface ────────────────────────────────────────────────────────────

pub fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

/// How deep a tile may nest another. A page composes a few levels; a tree is a
/// different structure and belongs to whoever owns the tree.
pub const NEST_DEPTH: usize = 4;

/// One `<kant-tile …>` marker in a rendered body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nest {
    start: usize,
    end: usize,
    pub name: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
}

/// The markers in a body, in the order they appear.
///
/// A tile composes another by writing the element in its own output:
///
/// ```html
/// <kant-tile name="plocate" path="search" query="q=nginx"></kant-tile>
/// <kant-tile name="forgejo" />
/// ```
///
/// The host, not the browser, resolves it: it calls the mount the marker names
/// and inlines the answer, so a new provider joins an existing page without
/// either side knowing about the other and without a client that understands
/// the element. The closing tag is optional and consumed when present.
pub fn nests(body: &str) -> Vec<Nest> {
    const OPEN: &str = "<kant-tile";
    const CLOSE: &str = "</kant-tile>";
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = body[at..].find(OPEN) {
        let start = at + found;
        let rest = &body[start + OPEN.len()..];
        let Some(len) = tag_end(rest) else { break };
        let tag = &rest[..len];
        let mut end = start + OPEN.len() + len + 1;
        let after = body[end..].trim_start_matches([' ', '\t', '\r', '\n']);
        let skipped = body[end..].len() - after.len();
        if after.starts_with(CLOSE) {
            end += skipped + CLOSE.len();
        }
        let mut name = String::new();
        let mut path = String::new();
        let mut query = BTreeMap::new();
        for (key, value) in tag_attributes(tag) {
            match key.as_str() {
                "name" => name = value,
                "path" => path = value.trim_start_matches('/').to_string(),
                "query" => query = parse_query(&value),
                _ => {}
            }
        }
        out.push(Nest {
            start,
            end,
            name,
            path,
            query,
        });
        at = end;
    }
    out
}

/// The index of the `>` that closes the element, skipping quotes so a value
/// may contain one.
fn tag_end(tag: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in tag.char_indices() {
        match (quote, ch) {
            (None, '>') => return Some(index),
            (None, '"') | (None, '\'') => quote = Some(ch),
            (Some(open), ch) if ch == open => quote = None,
            _ => {}
        }
    }
    None
}

fn tag_attributes(tag: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = tag.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        while index < chars.len() && (chars[index].is_whitespace() || chars[index] == '/') {
            index += 1;
        }
        let start = index;
        while index < chars.len() && chars[index] != '=' && !chars[index].is_whitespace() {
            index += 1;
        }
        let key: String = chars[start..index].iter().collect::<String>().to_lowercase();
        if key.is_empty() {
            break;
        }
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() || chars[index] != '=' {
            out.push((key, String::new()));
            continue;
        }
        index += 1;
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        let value = if index < chars.len() && (chars[index] == '"' || chars[index] == '\'') {
            let quote = chars[index];
            index += 1;
            let start = index;
            while index < chars.len() && chars[index] != quote {
                index += 1;
            }
            let value: String = chars[start..index].iter().collect();
            index += 1;
            value
        } else {
            let start = index;
            while index < chars.len() && !chars[index].is_whitespace() {
                index += 1;
            }
            chars[start..index].iter().collect()
        };
        out.push((key, decode_entities(&value)));
    }
    out
}

/// The five entities an attribute value needs. A provider writes HTML, so a `&`
/// in a query arrives as `&amp;`.
fn decode_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn parse_query(raw: &str) -> BTreeMap<String, String> {
    let mut query = BTreeMap::new();
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let decode = |text: &str| {
            urlencoding::decode(text)
                .map(|value| value.into_owned())
                .unwrap_or_else(|_| text.to_string())
        };
        query.insert(decode(key), decode(value));
    }
    query
}

/// The identity of one nesting step: the same mount, path and query is the
/// same tile, so seeing it twice on the trail is a cycle rather than a second
/// copy.
fn nest_key(name: &str, path: &str, query: &BTreeMap<String, String>) -> String {
    let query = query
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    if query.is_empty() {
        format!("{name}/{path}")
    } else {
        format!("{name}/{path}?{query}")
    }
}

fn nested_error(mount: &str, message: &str) -> String {
    format!(
        r#"<div class="kant-tile-error" data-tile="{mount}" style="border:1px solid #f55;color:#f55;padding:6px 8px;margin:4px 0;font-family:monospace;font-size:11px;white-space:pre-wrap">nested tile '{mount}' failed: {message}</div>"#,
        mount = crate::priority::html_escape(mount),
        message = crate::priority::html_escape(message),
    )
}

/// Resolve every marker in a body, recursively, and return the composed body,
/// how many tiles were inlined, and what failed.
///
/// Only a `200 text/html` answer is composed: a tile that answers JSON is data,
/// not a fragment. A child that fails does not fail the page — it is replaced
/// by a visible box, because a missing tile in the middle of a page is exactly
/// the kind of thing that must not look like an empty one.
pub async fn expand(
    body: String,
    table: Arc<MountTable>,
    depth: usize,
    trail: Vec<String>,
    authorized: bool,
) -> (String, usize, Vec<String>) {
    let markers = nests(&body);
    if markers.is_empty() {
        return (body, 0, Vec::new());
    }
    let mut out = String::with_capacity(body.len());
    let mut errors: Vec<String> = Vec::new();
    let mut inlined = 0usize;
    let mut at = 0usize;
    for nest in markers {
        out.push_str(&body[at..nest.start]);
        at = nest.end;
        if depth == 0 {
            let message = format!("nesting is deeper than {NEST_DEPTH}");
            errors.push(format!("{}/{}: {message}", nest.name, nest.path));
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        if !valid_name(&nest.name) {
            let message = format!("'{}' is not one URL segment", nest.name);
            errors.push(message.clone());
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        if !valid_tail(&nest.path) {
            let message = "path escapes the mount".to_string();
            errors.push(format!("{}/{}: {message}", nest.name, nest.path));
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        let key = nest_key(&nest.name, &nest.path, &nest.query);
        if trail.iter().any(|seen| *seen == key) {
            let message = format!("cycle: {} -> {key}", trail.join(" -> "));
            errors.push(message.clone());
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        let Some(mount) = table.find(&nest.name) else {
            let message = "no such mount".to_string();
            errors.push(format!("{key}: {message}"));
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        };
        if mount.builtin_route().is_some() {
            let message = "a builtin mount is a route in this binary, not a fragment".to_string();
            errors.push(format!("{key}: {message}"));
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        if let Some(error) = table.error_of(mount) {
            errors.push(format!("{key}: did not load: {error}"));
            out.push_str(&nested_error(&nest.name, &format!("did not load: {error}")));
            continue;
        }
        // Composition is not a way around the session guard: a fragment whose
        // read is an act is refused unless the page request itself was allowed.
        if mount.doc.needs_session(&actix_web::http::Method::GET) && !authorized {
            let message = "execution needs a session".to_string();
            errors.push(format!("{key}: {message}"));
            out.push_str(&nested_error(&nest.name, &message));
            continue;
        }
        let request = TileRequest::new(&nest.name, "GET", &nest.path, nest.query.clone(), None);
        // Nested fetches name a tile, not a reader: the parent request already
        // carried whoever asked, and handing the same cookie to every child in
        // a composed page would widen it without a decision.
        let mut child_trail = trail.clone();
        child_trail.push(key.clone());
        match table.call(mount, request).await {
            Ok(response) if response.status == 200 && response.content_type.starts_with("text/html") => {
                if out.len() + response.body.len() > BODY_LIMIT {
                    let message = format!("body limit {BODY_LIMIT} bytes reached");
                    errors.push(format!("{key}: {message}"));
                    out.push_str(&nested_error(&nest.name, &message));
                    continue;
                }
                let (child, nested, failures) = Box::pin(expand(
                    response.body,
                    Arc::clone(&table),
                    depth - 1,
                    child_trail,
                    authorized,
                ))
                .await;
                inlined += nested + 1;
                errors.extend(failures);
                out.push_str(&child);
            }
            Ok(response) => {
                let message = format!(
                    "answered {} {} (a nested tile is composed only from 200 text/html)",
                    response.status, response.content_type
                );
                errors.push(format!("{key}: {message}"));
                out.push_str(&nested_error(&nest.name, &message));
            }
            Err(error) => {
                errors.push(format!("{key}: {error}"));
                out.push_str(&nested_error(&nest.name, &error));
            }
        }
    }
    out.push_str(&body[at..]);
    (out, inlined, errors)
}

/// One client for every `http` mount; the per-mount deadline is set on the
/// request, not the client, so a slow upstream cannot shrink another's window.
async fn http_client(timeout_ms: u64) -> reqwest::Client {
    static CLIENT: once_cell::sync::Lazy<reqwest::Client> =
        once_cell::sync::Lazy::new(|| {
            reqwest::Client::builder()
                // A mount names its upstream explicitly; an ambient proxy must
                // not silently receive (or answer) the tile's requests.
                .no_proxy()
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        });
    let _ = timeout_ms;
    CLIENT.clone()
}

/// The paste view's live tile: a paste that *is* a mount document shows the
/// mount answering, not a picture of the document.
///
/// A paste body is text and the page escapes it, so the only HTML it can carry
/// is HTML this host fetched itself from a mount — the same bytes `/tile/<name>`
/// would serve, composed the same way. A mount that is not live, or that answers
/// nothing textual, adds nothing: the card still names it.
///
/// `authorized` is the page request's session state: a paste that names a mount
/// which runs code is only rendered live for a viewer who logged in, or the
/// paste would be a way to execute without one.
pub async fn render_paste_live_tile(
    body: &str,
    table: Arc<MountTable>,
    authorized: bool,
    credentials: BTreeMap<String, String>,
) -> String {
    let Some(doc) = doc_from_paste(body) else {
        return String::new();
    };
    if !valid_name(&doc.name) {
        return String::new();
    }
    let Some(mount) = table.find(&doc.name) else {
        return String::new();
    };
    if mount.error.is_some() {
        return String::new();
    }
    if mount.doc.needs_session(&actix_web::http::Method::GET) && !authorized {
        return String::new();
    }

    let request = TileRequest {
        protocol: PROTOCOL.to_string(),
        mount: doc.name.clone(),
        method: "GET".to_string(),
        path: String::new(),
        query: BTreeMap::new(),
        body: None,
        headers: if mount.doc.forward_auth {
            credentials
        } else {
            BTreeMap::new()
        },
    };

    match table.call(mount, request).await {
        Ok(response) if response.status == 200 && response.content_type.starts_with("text/html") => {
            let mut body = response.body;
            if body.contains("<kant-tile") {
                let trail = vec![nest_key(&doc.name, "", &BTreeMap::new())];
                let (composed, _, failures) =
                    expand(body, Arc::clone(&table), NEST_DEPTH, trail, authorized).await;
                for failure in &failures {
                    log::warn!("paste tile {}: {}", doc.name, failure);
                }
                body = composed;
            }
            format!(
                r#"<div class="paste-live-tile" style="margin:10px 0;border:1px solid #1d2740">{body}</div>"#
            )
        }
        Ok(response)
            if response.status == 200
                && response.content_type.starts_with("image/")
                && response.body_base64.is_some() =>
        {
            format!(
                r#"<img alt="{}" style="max-width:100%;border:1px solid #1d2740" src="data:{};base64,{}">"#,
                crate::priority::html_escape(&doc.name),
                response.content_type,
                response.body_base64.unwrap_or_default()
            )
        }
        Ok(response) if response.status == 200 && response.content_type.starts_with("image/svg") => {
            format!(
                r#"<div class="paste-live-tile" style="margin:10px 0">{}</div>"#,
                response.body
            )
        }
        _ => String::new(),
    }
}

/// `GET /tile/{mount}` — the mount's root.
pub async fn render(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<BTreeMap<String, String>>,
    host: web::Data<TileHost>,
) -> HttpResponse {
    let table = host.get();
    render_mount(&req, path.into_inner(), String::new(), query, None, table).await
}

/// `GET|POST /tile/{mount}/{tail}` — anything below the mount.
pub async fn render_tail(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    query: web::Query<BTreeMap<String, String>>,
    body: web::Bytes,
    host: web::Data<TileHost>,
) -> HttpResponse {
    let table = host.get();
    let (mount, tail) = path.into_inner();
    let carries_body = !matches!(req.method(), &actix_web::http::Method::GET | &actix_web::http::Method::HEAD);
    let body = if carries_body && !body.is_empty() {
        Some(String::from_utf8_lossy(&body).to_string())
    } else {
        None
    };
    render_mount(&req, mount, tail, query, body, table).await
}

async fn render_mount(
    req: &HttpRequest,
    name: String,
    tail: String,
    query: web::Query<BTreeMap<String, String>>,
    body: Option<String>,
    table: Arc<MountTable>,
) -> HttpResponse {
    let Some(mount) = table.find(&name) else {
        return not_found(&format!("no mount named '{name}'"));
    };
    if !valid_tail(&tail) {
        return not_found("path escapes the mount");
    }
    if let Some(route) = mount.builtin_route() {
        if tail.is_empty() {
            let target = format!("{}{}", base_path(), route);
            return HttpResponse::Found()
                .append_header(("location", target))
                .body("builtin mount\n");
        }
        return not_found(&format!(
            "'{name}' is a builtin mount; its routes live under {}",
            format!("{}{}", base_path(), route)
        ));
    }
    if let Some(error) = table.error_of(mount) {
        return HttpResponse::BadGateway()
            .content_type("text/plain; charset=utf-8")
            .body(format!("mount '{name}' did not load: {error}\n"));
    }
    // Writing to a tile that runs code is asking it to act, so it answers only
    // a request carrying a session — see [`MountDoc::needs_session`]. The check
    // runs for every mount because a page that composes one needs the same
    // answer; only a gated one is refused, so the view tiles keep answering
    // anyone.
    let gated = mount.doc.needs_session(req.method());
    let authorized = match crate::tile_host::session_allowed(req) {
        Ok(_) => true,
        Err((status, message)) if gated => {
            return HttpResponse::build(
                actix_web::http::StatusCode::from_u16(status)
                    .unwrap_or(actix_web::http::StatusCode::UNAUTHORIZED),
            )
            .insert_header(("x-tile-auth", "required"))
            .content_type("text/plain; charset=utf-8")
            .body(format!("{message}\n"));
        }
        Err(_) => false,
    };
    let request = TileRequest::new(
        &name,
        req.method().as_str(),
        tail.trim_start_matches('/'),
        query.into_inner(),
        body,
    )
    .with_headers(if mount.doc.forward_auth {
        caller_credentials(req)
    } else {
        BTreeMap::new()
    });
    match table.call(mount, request).await {
        Ok(mut response) => {
            // A tile may place another tile in its own body; the host resolves
            // the markers before the answer leaves, so composition needs no
            // client support and no restart of either side.
            let mut nested = 0usize;
            let mut nested_errors: Vec<String> = Vec::new();
            if response.status == 200
                && response.content_type.starts_with("text/html")
                && response.body_base64.is_none()
                && response.body.contains("<kant-tile")
            {
                let trail = vec![nest_key(
                    &name,
                    tail.trim_start_matches('/'),
                    &BTreeMap::new(),
                )];
                let (composed, inlined, failures) =
                    expand(response.body, Arc::clone(&table), NEST_DEPTH, trail, authorized).await;
                response.body = composed;
                nested = inlined;
                nested_errors = failures;
            }
            let mut builder = HttpResponse::build(
                actix_web::http::StatusCode::from_u16(response.status)
                    .unwrap_or(actix_web::http::StatusCode::BAD_GATEWAY),
            );
            builder.content_type(response.content_type);
            for (header, value) in response.headers {
                if let Ok(name) = actix_web::http::header::HeaderName::from_bytes(header.as_bytes()) {
                    if let Ok(value) = actix_web::http::header::HeaderValue::from_str(&value) {
                        builder.append_header((name, value));
                    }
                }
            }
            if nested > 0 {
                builder.append_header(("x-tile-nested", nested.to_string()));
            }
            if !nested_errors.is_empty() {
                builder.append_header(("x-tile-nested-errors", nested_errors.len().to_string()));
                for error in &nested_errors {
                    log::warn!("tile {name}: {error}");
                }
            }
            // Bytes, when the tile answered with them: a PNG cannot travel in
            // `body`, which is a JSON string.
            match response.body_base64.as_deref() {
                Some(encoded) => match BASE64.decode(encoded) {
                    Ok(bytes) => builder.body(bytes),
                    Err(error) => HttpResponse::BadGateway()
                        .content_type("text/plain; charset=utf-8")
                        .body(format!("mount '{name}': body_base64 is not base64: {error}\n")),
                },
                None => builder.body(response.body),
            }
        }
        Err(error) => HttpResponse::BadGateway()
            .content_type("text/plain; charset=utf-8")
            .body(format!("mount '{name}': {error}\n")),
    }
}

fn not_found(message: &str) -> HttpResponse {
    HttpResponse::NotFound()
        .content_type("text/html; charset=utf-8")
        .body(format!(
            "<!DOCTYPE html><html><body style=\"font-family:monospace;background:#0a0a0a;color:#f66\">\
             <h1>404</h1><p>{}</p><p><a style=\"color:#0ff\" href=\"{}/tiles\">mounts</a></p></body></html>",
            crate::priority::html_escape(message),
            base_path()
        ))
}

/// `POST /api/tiles/login` — exchange `KANT_TILE_PUBLISH_TOKEN` for a cookie.
///
/// One login per browser, then every `exec` and `cdylib` mount answers the tile
/// on the same origin. The token is the secret, so nothing is stored here: the
/// cookie is `<expiry>.<mac>` and the mac is keyed by the token.
pub async fn api_login(body: web::Bytes) -> HttpResponse {
    use crate::tile_host;
    // This route exchanges the *deployment* secret. An agent does not need it:
    // an account logged in at `/login` is already an identity the tile guard
    // accepts, and a script sends its account token instead. So an unset token
    // makes this route useless rather than tile execution impossible, and the
    // refusal says where to go.
    if tile_host::exec_token().is_empty() {
        return HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "error": "the deployment sets no tile token: log in at /login with an agent account (create one at /account), or send that account's token as Authorization: Bearer"
        }));
    }
    let text = String::from_utf8_lossy(&body).to_string();
    let given = serde_json::from_str::<serde_json::Value>(text.trim())
        .ok()
        .and_then(|doc| {
            doc.get("token")
                .and_then(|t| t.as_str())
                .map(|t| t.trim().to_string())
        })
        .unwrap_or_default();
    if given.is_empty() {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": "body is {\"token\":\"<KANT_TILE_PUBLISH_TOKEN>\"}"
        }));
    }
    // Same comparison the publish endpoint uses, in the same place.
    if !crate::tile_host::token_matches(&given) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({ "error": "the token did not match" }));
    }
    let (cookie, expires_at) = tile_host::login_cookie();
    HttpResponse::Ok()
        .insert_header(("set-cookie", cookie))
        .json(serde_json::json!({
            "ok": true,
            "expires_at": expires_at,
            "cookie": tile_host::SESSION_COOKIE,
        }))
}

/// `POST /api/tiles/logout` — forget the session in this browser.
pub async fn api_logout() -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(("set-cookie", crate::tile_host::logout_cookie()))
        .json(serde_json::json!({ "ok": true }))
}

/// `GET /api/tiles/session` — does this request carry a live session?
///
/// The answer is the status: 204 for a cookie (or `x-tile-token`) that verifies
/// and has not expired, otherwise the same 401/503 a mount would give. Nothing
/// about the session is exposed but its expiry.
///
/// This exists for nginx's `auth_request`: `/pastebin/onboard/` proxies to a
/// service this host does not run, whose buttons start real onboarding runs, so
/// that surface is gated by the same one-time login as an `exec` mount rather
/// than by a second secret. The proxy asks this route about the request's own
/// cookie before it forwards anything.
pub async fn api_session(req: HttpRequest) -> HttpResponse {
    match crate::tile_host::session_allowed(&req) {
        Ok(expires_at) => HttpResponse::NoContent()
            .insert_header(("x-tile-session-expires", expires_at.to_string()))
            .finish(),
        Err((status, message)) => HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::UNAUTHORIZED),
        )
        .json(serde_json::json!({ "error": message })),
    }
}

/// `GET /api/tiles` — the mount table as JSON.
pub async fn api_list(host: web::Data<TileHost>) -> HttpResponse {
    let table = host.get();
    let mounts: Vec<serde_json::Value> = table
        .mounts
        .iter()
        .map(mount_json)
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "protocol": PROTOCOL,
        "dirs": table.dirs,
        "publish_dir": publish_dir().display().to_string(),
        "reloads": host.reloads(),
        "mounts": mounts,
        "errors": table.errors,
        "notes": table.notes,
        "web_tiles": table.web_tiles.len(),
    }))
}

/// `GET /api/tiles/{name}` — one descriptor.
pub async fn api_one(path: web::Path<String>, host: web::Data<TileHost>) -> HttpResponse {
    let name = path.into_inner();
    let table = host.get();
    match table.find(&name) {
        Some(mount) => HttpResponse::Ok().json(mount_json(mount)),
        None => HttpResponse::NotFound().json(serde_json::json!({
            "error": format!("no mount named '{name}'"),
            "mounts": table.mounts.iter().map(|m| m.doc.name.clone()).collect::<Vec<_>>(),
        })),
    }
}

/// `PUT /api/tiles/{name}` — a local server announces a tile and it is mounted
/// before this response is written.
///
/// The body is the mount document. The path names the mount; a document that
/// omits `name` takes the path's. It is written into the publish directory and
/// the table is rebuilt, so the tile answers at `/tile/{name}` immediately —
/// no restart of the host and no plugin registry to reload.
///
/// A document naming an `exec` provider runs with this process's privileges, so
/// the endpoint is loopback-only and needs `KANT_TILE_PUBLISH_TOKEN`
/// (`x-tile-token`); see [`crate::tile_host::publish_allowed`]. The other way to
/// publish is to write the same document into a mount directory, which the host
/// also picks up without a restart.
pub async fn api_publish(
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Bytes,
    host: web::Data<TileHost>,
) -> HttpResponse {
    if let Err((status, message)) = crate::tile_host::publish_allowed(&req) {
        return HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::FORBIDDEN),
        )
        .json(serde_json::json!({ "error": message }));
    }
    let name = path.into_inner();
    let text = String::from_utf8_lossy(&body).to_string();
    let mut doc: MountDoc = match serde_json::from_str(&text) {
        Ok(doc) => doc,
        Err(error) => {
            return HttpResponse::BadRequest()
                .json(serde_json::json!({ "error": format!("document: {error}") }))
        }
    };
    if doc.name.trim().is_empty() {
        doc.name = name.clone();
    }
    if doc.name != name {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": format!(
                "the path names '{name}' but the document names '{}': one mount, one name",
                doc.name
            )
        }));
    }
    match host.publish(&doc) {
        Ok(published) => HttpResponse::Created().json(serde_json::json!({
            "protocol": PROTOCOL,
            "name": doc.name,
            "cid": published.cid,
            "endpoint": published.endpoint,
            "document": published.path.display().to_string(),
            "live": published.error.is_none(),
            "error": published.error,
            "reloads": host.reloads(),
        })),
        Err((status, message)) => HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR),
        )
        .json(serde_json::json!({ "error": message })),
    }
}

/// `DELETE /api/tiles/{name}` — remove a document this host published. A mount
/// that came from anywhere else is not this endpoint's to remove.
pub async fn api_unpublish(
    req: HttpRequest,
    path: web::Path<String>,
    host: web::Data<TileHost>,
) -> HttpResponse {
    if let Err((status, message)) = crate::tile_host::publish_allowed(&req) {
        return HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::FORBIDDEN),
        )
        .json(serde_json::json!({ "error": message }));
    }
    let name = path.into_inner();
    match host.unpublish(&name) {
        Ok(removed) => HttpResponse::Ok().json(serde_json::json!({
            "protocol": PROTOCOL,
            "name": name,
            "removed": removed.display().to_string(),
            "reloads": host.reloads(),
        })),
        Err((status, message)) => HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::NOT_FOUND),
        )
        .json(serde_json::json!({ "error": message })),
    }
}

/// `POST /api/tiles/reload` — rebuild the table now. The host already reloads
/// when a document's length or mtime changes; this is for the change a
/// fingerprint cannot see (same bytes' length, same second) and for the nginx
/// tree the generated web mounts are read from.
pub async fn api_reload(host: web::Data<TileHost>) -> HttpResponse {
    let table = host.reload();
    HttpResponse::Ok().json(serde_json::json!({
        "protocol": PROTOCOL,
        "mounts": table.mounts.len(),
        "dirs": table.dirs,
        "errors": table.errors,
        "reloads": host.reloads(),
    }))
}

fn mount_json(mount: &Mount) -> serde_json::Value {
    serde_json::json!({
        "name": mount.doc.name,
        "title": mount.doc.title,
        "version": mount.doc.version,
        "description": mount.doc.description,
        "protocol": mount.doc.protocol,
        "cid": mount.cid,
        "provider": mount.doc.provider,
        "provider_kind": mount.doc.provider.kind(),
        "provider_detail": mount.doc.provider.detail(),
        "a11y": mount.doc.a11y,
        "tags": mount.doc.tags,
        "source": mount.doc.source,
        "endpoint": mount.endpoint(),
        "origin": mount.origin.display().to_string(),
        "hydration": mount.doc.hydration,
        // The two halves of the credential contract a caller needs in order to
        // know what a press will carry: `auth` is when the read is an act,
        // `forward_auth` is whether the reader's own credential reaches the
        // mount at all.
        "auth": mount.doc.auth,
        "forward_auth": mount.doc.forward_auth,
        "error": mount.error,
    })
}

/// `GET /tiles` — the mount table: what is mounted, who renders it, and how to
/// call it.
pub async fn page(req: HttpRequest, host: web::Data<TileHost>) -> HttpResponse {
    let table = host.get();
    let bp = base_path();
    let at = chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ");
    let base_url = crate::handlers::normalized_base_url(&req, &bp);

    let mut rows = String::new();
    for mount in &table.mounts {
        let doc = &mount.doc;
        let title = if doc.title.trim().is_empty() {
            doc.name.clone()
        } else {
            doc.title.clone()
        };
        let kind = doc.provider.kind();
        let color = match kind {
            "builtin" => "#8b949e",
            "cdylib" => "#ffcc00",
            "exec" => "#4cc9f0",
            _ => "#0f0",
        };
        let error = match &mount.error {
            Some(error) => format!(
                "<div class=\"err\">not loadable: {}</div>",
                crate::priority::html_escape(error)
            ),
            None => String::new(),
        };
        let a11y = if doc.a11y.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"dim\">a11y {}</div>",
                doc.a11y
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        let source = if doc.source.trim().is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"dim\">source {}</div>",
                crate::priority::html_escape(&doc.source)
            )
        };
        let description = if doc.description.trim().is_empty() {
            String::new()
        } else {
            format!("<div class=\"dim\">{}</div>", crate::priority::html_escape(&doc.description))
        };
        let tags = if doc.tags.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"dim\">{}</div>",
                doc.tags
                    .iter()
                    .map(|tag| format!("#{}", crate::priority::html_escape(tag)))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        let try_form = if matches!(
            doc.provider,
            Provider::Exec { .. } | Provider::Http { .. }
        ) {
            format!(
                "<form action=\"{bp}/tile/{name}\" method=\"get\" class=\"try\">\
                 <input name=\"q\" placeholder=\"q\" size=\"10\"> \
                 <button type=\"submit\">render</button></form>",
                bp = bp,
                name = crate::priority::html_escape(&doc.name)
            )
        } else {
            String::new()
        };
        let hydration = if doc.hydration.is_empty() {
            String::new()
        } else {
            let summary = doc
                .hydration
                .iter()
                .map(|slot| slot.status.glyph().to_string())
                .collect::<Vec<_>>()
                .join("");
            format!(
                "<div class=\"dim\" title=\"deployed / declared / missing / n/a\">hydration {summary} \
                 <a href=\"{bp}/hydration\">?</a></div>"
            )
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"{bp}/tile/{name}\">{name}</a>\
             <div class=\"dim\">{title}</div>{desc}</td>\
             <td><span class=\"badge\" style=\"border-color:{color};color:{color}\">{kind}</span>\
             <div class=\"path\">{detail}</div>{a11y}{tags}</td>\
             <td><code class=\"cid\" title=\"{full_cid}\">{short}</code>{source}{hydration}{error}</td>\
             <td>{try_form}</td></tr>",
            bp = bp,
            name = crate::priority::html_escape(&doc.name),
            title = crate::priority::html_escape(&title),
            desc = description,
            color = color,
            kind = kind,
            detail = crate::priority::html_escape(&doc.provider.detail()),
            a11y = a11y,
            tags = tags,
            full_cid = crate::priority::html_escape(&mount.cid),
            short = crate::priority::html_escape(&mount.cid.chars().take(18).collect::<String>()),
            source = source,
            hydration = hydration,
            error = error,
            try_form = try_form,
        ));
    }
    if rows.is_empty() {
        rows.push_str(
            "<tr><td colspan=\"4\" class=\"dim\">no mounts: set KANT_TILE_MOUNTS to a \
             directory of *.json mount documents</td></tr>",
        );
    }

    let errors = if table.errors.is_empty() {
        String::new()
    } else {
        let items: String = table
            .errors
            .iter()
            .map(|error| {
                format!(
                    "<li>{}</li>",
                    crate::priority::html_escape(error)
                )
            })
            .collect();
        format!("<h2>Load errors</h2><ul class=\"err\">{items}</ul>")
    };

    let notes = if table.notes.is_empty() {
        String::new()
    } else {
        let items: String = table
            .notes
            .iter()
            .map(|note| format!("<li>{}</li>", crate::priority::html_escape(note)))
            .collect();
        format!("<h2>Skipped</h2><ul class=\"dim\">{items}</ul>")
    };

    let body = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><title>Tile mounts</title>
<style>
body{{font-family:monospace;max-width:1200px;margin:20px auto;padding:20px;background:#0a0a0a;color:#0f0}}
a{{color:#0ff;text-decoration:none}} a:hover{{text-decoration:underline}}
h1{{color:#0f0}} h2{{color:#ffcc00;font-size:1em;margin-top:28px}}
table{{width:100%;border-collapse:collapse}}
th,td{{text-align:left;vertical-align:top;padding:8px 10px;border-bottom:1px solid #1c2b1c}}
th{{color:#8b949e;font-weight:normal;border-bottom:1px solid #2c4a2c}}
.badge{{border:1px solid;padding:0 5px;font-size:0.85em}}
.dim{{color:#888;font-size:0.85em}}
.path{{color:#0a0;font-size:0.8em;word-break:break-all;margin-top:2px}}
.cid{{color:#4cc9f0;font-size:0.8em}}
.err{{color:#f66}}
.sep{{height:6px}}
pre{{background:#111;border:1px solid #1c2b1c;padding:12px;overflow-x:auto}}
.try input{{background:#0a0a0a;color:#0f0;border:1px solid #2c4a2c;font-family:monospace;padding:2px 4px}}
.try button{{background:#0f0;color:#000;border:none;font-family:monospace;padding:2px 6px}}
</style></head><body>
<div class="nav"><a href="{bp}/">🏠 Home</a> <a href="{bp}/browse">📚 Browse</a> \
<a href="{bp}/tasks">🗂 Task chain</a> <a href="{bp}/priority">🚦 Priority</a> \
<a href="{bp}/api/tiles">📦 table as JSON</a></div>
<h1>🧩 Tile mounts</h1>
<p class="dim">{count} mount(s) of {protocol}, read from {dirs} at {at};
{web} of them generated from the live nginx tree (<a href="{bp}/web-tiles">🌐 web tiles</a>).
A mount document names a tile and its renderer; <code>/tile/&lt;name&gt;</code> is the
same call whichever renderer answers.</p>
<table>
<tr><th style="width:30%">mount</th><th style="width:34%">renderer</th><th style="width:22%">descriptor</th><th>try</th></tr>
{rows}
</table>
{errors}
{notes}
<h2>The protocol in one request</h2>
<pre>GET {base}/tile/plocate?q=nginx

{{"protocol":"{protocol}","mount":"plocate","method":"GET","path":"",
 "query":{{"q":"nginx"}},"body":null}}

→ {{"status":200,"content_type":"text/html; charset=utf-8","headers":{{}},"body":"..."}}</pre>
<p class="dim">A <code>cdylib</code> receives that JSON from <code>tile_render</code> and
returns it from <code>tile_free_result</code>/stdout; an <code>exec</code> provider gets it on
stdin; an <code>http</code> provider gets the same path and query as an HTTP request.
The contract is <code>docs/TILE_MOUNT_PROTOCOL.md</code>.</p>
</body></html>"#,
        bp = bp,
        count = table.mounts.len(),
        web = table.web_tiles.len(),
        protocol = PROTOCOL,
        dirs = crate::priority::html_escape(&table.dirs.join(", ")),
        at = at,
        rows = rows,
        errors = errors,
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

    fn doc(name: &str, provider: Provider) -> MountDoc {
        MountDoc {
            protocol: PROTOCOL.to_string(),
            name: name.to_string(),
            title: name.to_string(),
            version: "0.1.0".to_string(),
            description: String::new(),
            provider,
            a11y: Vec::new(),
            tags: Vec::new(),
            source: String::new(),
            hydration: Vec::new(),
            auth: None,
            forward_auth: false,
        }
    }

    /// Handing the reader's credential to an upstream is opt-in per document:
    /// a mount that never asked must keep answering anonymously, or one login
    /// would be spread across every tile a page happens to compose.
    #[test]
    fn only_a_mount_that_asks_gets_the_caller_credentials() {
        let plain = r#"{"protocol":"kant-tile/1","name":"view","provider":{"kind":"http","base":"http://127.0.0.1:9","timeout_ms":1000}}"#;
        let asking = r#"{"protocol":"kant-tile/1","name":"plan","provider":{"kind":"http","base":"http://127.0.0.1:9","timeout_ms":1000},"forward_auth":true}"#;
        let plain: MountDoc = serde_json::from_str(plain).expect("a document without the field");
        let asking: MountDoc = serde_json::from_str(asking).expect("a document that asks");
        assert!(!plain.forward_auth, "absent means no credential is forwarded");
        assert!(asking.forward_auth);
        // A document that does not name it keeps its CID: absent is not written.
        let rendered = serde_json::to_string(&plain).unwrap();
        assert!(!rendered.contains("forward_auth"), "{rendered}");
    }

    /// The boundary in one place: reading a view tile is open, writing to one
    /// that runs code is not, and `auth: session` closes the read too.
    #[test]
    fn a_run_of_code_is_gated_by_the_method_and_the_document() {
        use actix_web::http::Method;
        let exec = doc(
            "probe",
            Provider::Exec {
                command: vec!["/bin/echo".into()],
                timeout_ms: 1_000,
            },
        );
        assert!(!exec.needs_session(&Method::GET), "a view tile answers anyone");
        assert!(exec.needs_session(&Method::POST), "a write runs code: gated");
        assert!(exec.needs_session(&Method::POST));

        let mut strict = exec.clone();
        strict.auth = Some("session".to_string());
        assert!(strict.needs_session(&Method::GET), "auth: session closes the read");

        let http = doc(
            "proxy",
            Provider::Http {
                base: "http://127.0.0.1:1/".into(),
                timeout_ms: 1_000,
            },
        );
        assert!(!http.needs_session(&Method::POST), "a proxy is not this host's code");
    }

    #[test]
    fn a_mount_document_in_a_paste_body_is_the_tile() {
        let body = r#"the surface we are moving

{"protocol":"kant-tile/1","name":"forgejo","title":"Forgejo","provider":{"kind":"http","base":"http://127.0.0.1:3000"}}
"#;
        let parsed = doc_from_paste(body).expect("the document");
        assert_eq!(parsed.name, "forgejo");
        let card = render_paste_tile(body, "/pastebin", None, false);
        assert!(card.contains("/pastebin/tile/forgejo/"));
        assert!(card.contains("http"));
        assert!(card.contains("http://127.0.0.1:3000"));
        assert!(card.contains("not queued"));
        // No queue entry, so no buttons: they would call /api/priority/ and 404.
        assert!(!card.contains("Launch in the chroot"));
        assert!(!card.contains("tileLaunch('"));
    }

    #[test]
    fn a_live_mount_is_reported_live_not_queued() {
        let body = r#"{"protocol":"kant-tile/1","name":"harbormaster","provider":{"kind":"cdylib","path":"/tmp/x.so"}}"#;
        let card = render_paste_tile(body, "/pastebin", None, true);
        assert!(card.contains("live · mounted"));
        assert!(!card.contains("not queued"));
        assert!(!card.contains("Launch in the chroot"));
        assert!(!card.contains("HTTP 404"));
    }

    #[test]
    fn prose_about_the_protocol_is_not_a_tile_card() {
        assert!(doc_from_paste("the mount uses \"kant-tile/1\" for this").is_none());
        assert!(render_paste_tile("nothing here", "", None, false).is_empty());
    }

    #[test]
    fn parses_every_provider() {
        let json = r#"{"protocol":"kant-tile/1","name":"x","provider":{"kind":"exec","command":["/bin/cat"],"timeout_ms":900}}"#;
        let parsed: MountDoc = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.provider.kind(), "exec");
        match parsed.provider {
            Provider::Exec { command, timeout_ms } => {
                assert_eq!(command, vec!["/bin/cat"]);
                assert_eq!(timeout_ms, 900);
            }
            _ => panic!("wrong provider"),
        }

        let http: MountDoc = serde_json::from_str(
            r#"{"name":"o","provider":{"kind":"http","base":"http://127.0.0.1:8089"}}"#,
        )
        .unwrap();
        assert_eq!(http.protocol, PROTOCOL, "protocol defaults");
        assert_eq!(http.provider.kind(), "http");
    }

    #[test]
    fn a_plugin_mount_names_its_operation() {
        let json = r#"{"name":"portd","provider":{"kind":"cdylib","path":"/tmp/p.so","op":"portd_ports"}}"#;
        let parsed: MountDoc = serde_json::from_str(json).unwrap();
        match &parsed.provider {
            Provider::Cdylib { op, .. } => assert_eq!(op.as_deref(), Some("portd_ports")),
            _ => panic!("wrong provider"),
        }
        assert!(parsed.provider.detail().ends_with("op portd_ports"));

        // The tile mount is unchanged, and an absent `op` is not written, so
        // every mount that existed before the plugin ABI keeps its CID.
        let tile: MountDoc = serde_json::from_str(
            r#"{"name":"harbormaster","provider":{"kind":"cdylib","path":"/tmp/h.so"}}"#,
        )
        .unwrap();
        let written = serde_json::to_value(&tile.provider).unwrap();
        assert!(written.get("op").is_none());
        assert_ne!(cid_of(doc_bytes(&parsed)), cid_of(doc_bytes(&tile)));
    }

    #[test]
    fn a_plugin_mount_that_cannot_load_says_why_in_the_table() {
        let dir = std::env::temp_dir().join("kant-plugin-mount-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("portd.json");
        std::fs::write(
            &path,
            r#"{"protocol":"kant-tile/1","name":"portd","provider":{"kind":"cdylib","path":"/nonexistent/libzos_plugin_portd.so","op":"portd_ports"}}"#,
        )
        .unwrap();
        let mount = load_mount(&path).expect("the document parses");
        let error = mount.error.expect("the load failure is in the table");
        assert!(
            error.contains("load /nonexistent/libzos_plugin_portd.so"),
            "{error}"
        );
    }

    #[test]
    fn names_are_one_lowercase_url_segment() {
        assert!(valid_name("plocate"));
        assert!(valid_name("zos-circuit.2"));
        assert!(!valid_name("Plocate"));
        assert!(!valid_name("-leading"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(""));
    }

    #[test]
    fn tails_cannot_escape_the_mount() {
        assert!(valid_tail(""));
        assert!(valid_tail("api/search"));
        assert!(!valid_tail("../etc/passwd"));
        assert!(!valid_tail("a/../../b"));
        assert!(!valid_tail("/etc/passwd"));
        assert!(!valid_tail("a\\..\\b"));
    }

    #[test]
    fn upstream_urls_reencode_segments() {
        let url = join_url("http://127.0.0.1:8089/", "api/search").unwrap();
        assert_eq!(url, "http://127.0.0.1:8089/api/search");
        let encoded = join_url("http://127.0.0.1:8089", "a b/c").unwrap();
        assert_eq!(encoded, "http://127.0.0.1:8089/a%20b/c");
        // A base query belongs to the page mount (tile-service carries
        // ?paste_id=... on its page URL); the tail joins the path part and
        // the query follows it, so an api tail reaches the provider as a
        // path instead of being swallowed by the last query value.
        let with_query = join_url(
            "http://127.0.0.1:8870/tiles/pipelight?paste_id=p1&base_path=/pastebin",
            "api/list",
        )
        .unwrap();
        assert_eq!(
            with_query,
            "http://127.0.0.1:8870/tiles/pipelight/api/list?paste_id=p1&base_path=/pastebin"
        );
        assert!(join_url("file:///etc", "").is_err());
        assert!(join_url("http://127.0.0.1:8089", "../x").is_err());
    }

    #[test]
    fn descriptor_cid_is_stable_cidv1_raw() {
        let a = doc("plocate", Provider::Builtin { route: "/tile/plocate".into() });
        let mut b = a.clone();
        assert_eq!(cid_of(doc_bytes(&a)), cid_of(doc_bytes(&b)));
        b.version = "0.2.0".to_string();
        assert_ne!(cid_of(doc_bytes(&a)), cid_of(doc_bytes(&b)));
        // bafkrei is the base32 lower prefix for CIDv1 + raw + sha2-256.
        let cid = cid_of(doc_bytes(&a));
        assert!(cid.starts_with("bafkrei"), "{cid}");
        assert!(cid.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
    }

    #[test]
    fn interpreter_serves_body_json_and_plain_text() {
        let html = interpret_output(r#"{"status":200,"content_type":"text/html","body":"<b>hi</b>"}"#);
        assert_eq!(html.body, "<b>hi</b>");
        assert_eq!(html.status, 200);

        let bare = interpret_output(r#"{"cost":7,"steps":3}"#);
        assert_eq!(bare.content_type, "application/json");
        assert!(bare.body.contains("\"cost\": 7"));

        let text = interpret_output("nothing here\n");
        assert_eq!(text.content_type, "text/plain; charset=utf-8");
    }

    #[test]
    fn table_reports_duplicates_and_errors() {
        let dir = std::env::temp_dir().join(format!("tile-mounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.json"),
            r#"{"name":"a","provider":{"kind":"exec","command":["${MOUNT_DIR}/x.sh"]}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("b.json"), r#"{"name":"a","provider":{"kind":"exec","command":["/bin/cat"]}}"#).unwrap();
        std::fs::write(dir.join("c.json"), r#"{"name":"c","provider":{"kind":"http","base":"ftp://x"}}"#).unwrap();
        std::fs::write(dir.join("d.json"), r#"{"name":"Bad Name","provider":{"kind":"exec","command":["/bin/cat"]}}"#).unwrap();
        std::fs::write(dir.join("missing.so"), "not json").unwrap();

        let mut table = MountTable::empty(vec![dir.display().to_string()]);
        table.load_dir(&dir);
        let names: Vec<&str> = table.mounts.iter().map(|m| m.doc.name.as_str()).collect();
        assert_eq!(names, vec!["a", "c"], "bad name is skipped, duplicate collapsed");
        // Whichever of the two "a" documents read first survives; the expansion
        // of ${MOUNT_DIR} is checked directly, since read_dir order is free.
        let expanded = load_mount(&dir.join("a.json")).unwrap();
        match expanded.doc.provider {
            Provider::Exec { command, .. } => {
                assert_eq!(command[0], format!("{}/x.sh", dir.display()))
            }
            _ => panic!("wrong provider"),
        }
        let c = &table.mounts[1];
        assert!(c.error.as_deref().unwrap_or("").contains("http(s)"));
        assert_eq!(table.errors.len(), 2, "{:?}", table.errors);
        assert!(table.errors.iter().any(|e| e.contains("duplicate")));
        assert!(table.errors.iter().any(|e| e.contains("invalid mount name")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mount_hydration_block_is_checked_like_the_hosts() {
        let dir = std::env::temp_dir().join(format!("tile-hydration-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let honest = dir.join("ok.json");
        std::fs::write(
            &honest,
            r#"{"name":"ok","provider":{"kind":"exec","command":["/bin/cat"]},
                "hydration":[{"id":"interface","status":"deployed","evidence":["GET /tile/ok"]},
                             {"id":"wasm","status":"not_applicable","note":"no edge runtime"}]}"#,
        )
        .unwrap();
        let mount = load_mount(&honest).unwrap();
        assert_eq!(mount.doc.hydration.len(), 2);
        assert_eq!(mount.doc.hydration[0].status, crate::hydration::Status::Deployed);

        let silent = dir.join("silent.json");
        std::fs::write(
            &silent,
            r#"{"name":"silent","provider":{"kind":"exec","command":["/bin/cat"]},
                "hydration":[{"id":"wasm","status":"not_applicable"}]}"#,
        )
        .unwrap();
        let error = load_mount(&silent).unwrap_err();
        assert!(error.contains("not_applicable without a note"), "{error}");

        let unknown = dir.join("unknown.json");
        std::fs::write(
            &unknown,
            r#"{"name":"unknown","provider":{"kind":"exec","command":["/bin/cat"]},
                "hydration":[{"id":"kubernetes","status":"deployed"}]}"#,
        )
        .unwrap();
        assert!(load_mount(&unknown).unwrap_err().contains("unknown component"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_provider_round_trips_the_protocol() {
        let mount = doc(
            "echo",
            Provider::Exec {
                command: vec!["/bin/cat".into()],
                timeout_ms: 2_000,
            },
        );
        let table = MountTable::from_docs(vec![mount.clone()]);
        let found = table.find("echo").unwrap();
        let request = TileRequest::new(
            "echo",
            "GET",
            "",
            BTreeMap::from([("q".to_string(), "nginx".to_string())]),
            None,
        );
        // cat echoes the request JSON back, which is not a response object, so
        // it is served as JSON — the request survived the round trip intact.
        let response = table.call(found, request).await.unwrap();
        let echoed: serde_json::Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(echoed["mount"], "echo");
        assert_eq!(echoed["query"]["q"], "nginx");
        assert_eq!(echoed["protocol"], PROTOCOL);
    }

    #[tokio::test]
    async fn exec_provider_times_out() {
        let mount = doc(
            "slow",
            Provider::Exec {
                command: vec!["/bin/sleep".into(), "5".into()],
                timeout_ms: 120,
            },
        );
        let table = MountTable::from_docs(vec![mount.clone()]);
        let found = table.find("slow").unwrap();
        let started = std::time::Instant::now();
        let error = table
            .call(found, TileRequest::new("slow", "GET", "", BTreeMap::new(), None))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[tokio::test]
    async fn http_provider_passes_path_status_and_body_through() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                assert!(
                    request.starts_with("GET /api/search?q=nginx HTTP/1.1"),
                    "upstream saw: {request}"
                );
                let body = "proxied";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
            }
        });

        let mount = doc(
            "upstream",
            Provider::Http {
                base: format!("http://{address}"),
                timeout_ms: 2_000,
            },
        );
        let table = MountTable::from_docs(vec![mount]);
        let found = table.find("upstream").unwrap();
        let request = TileRequest::new(
            "upstream",
            "GET",
            "api/search",
            BTreeMap::from([("q".to_string(), "nginx".to_string())]),
            None,
        );
        let response = table.call(found, request).await.unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, "proxied");
        assert!(response.content_type.starts_with("text/plain"));
    }

    #[tokio::test]
    async fn static_provider_serves_a_directory_and_refuses_to_escape_it() {
        let dir = std::env::temp_dir().join(format!("tile-static-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("listing")).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(dir.join("sub/page.txt"), "page").unwrap();
        std::fs::write(dir.join("listing/a.txt"), "a").unwrap();
        std::fs::write(dir.join("image.png"), b"\x89PNG").unwrap();
        std::fs::write(dir.join("secret.txt"), "no").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.join("escape.txt")).unwrap();

        let table = MountTable::from_docs(vec![doc(
            "site",
            Provider::Static {
                dir: dir.display().to_string(),
                index: "index.html".to_string(),
            },
        )]);
        let mount = table.find("site").unwrap();
        let request = |path: &str| TileRequest::new("site", "GET", path, BTreeMap::new(), None);

        let root = table.call(mount, request("")).await.expect("root");
        assert_eq!(root.status, 200);
        assert!(root.body.contains("hi"), "{}", root.body);

        let file = table.call(mount, request("sub/page.txt")).await.expect("file");
        assert_eq!(file.status, 200);
        assert_eq!(file.content_type, "text/plain; charset=utf-8");
        assert_eq!(file.body, "page");

        let listing = table.call(mount, request("listing")).await.expect("listing");
        assert_eq!(listing.status, 200);
        assert!(listing.body.contains("a.txt"), "{}", listing.body);

        let missing = table.call(mount, request("nope.txt")).await.expect("404 body");
        assert_eq!(missing.status, 404);

        // The protocol carries a text body; a binary asset is refused rather
        // than silently corrupted.
        let binary = table.call(mount, request("image.png")).await.expect("415 body");
        assert_eq!(binary.status, 415);

        let escaped = table.call(mount, request("escape.txt")).await.expect("404 body");
        assert_eq!(escaped.status, 404);
        assert!(table.call(mount, request("../secret.txt")).await.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_static_provider_must_name_an_absolute_directory() {
        let parsed: MountDoc = serde_json::from_str(
            r#"{"name":"site","provider":{"kind":"static","dir":"/srv/site"}}"#,
        )
        .unwrap();
        assert_eq!(parsed.provider.kind(), "static");
        assert_eq!(parsed.provider.detail(), "/srv/site");
        match parsed.provider {
            Provider::Static { index, .. } => assert_eq!(index, "index.html"),
            _ => panic!("wrong provider"),
        }

        let dir = std::env::temp_dir().join(format!("tile-static-doc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let relative = dir.join("relative.json");
        std::fs::write(
            &relative,
            r#"{"name":"site","provider":{"kind":"static","dir":"srv/site"}}"#,
        )
        .unwrap();
        let mount = load_mount(&relative).unwrap();
        assert!(
            mount.error.as_deref().unwrap_or("").contains("absolute"),
            "{:?}",
            mount.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn builtin_mounts_are_catalog_only() {
        let mount = doc(
            "ipfs",
            Provider::Builtin {
                route: "/tile/ipfs".into(),
            },
        );
        let table = MountTable::from_docs(vec![mount]);
        let found = table.find("ipfs").unwrap();
        assert_eq!(found.builtin_route(), Some("/tile/ipfs"));
        let error = table
            .call(found, TileRequest::new("ipfs", "GET", "", BTreeMap::new(), None))
            .await
            .unwrap_err();
        assert!(error.starts_with("builtin:"));
    }

    #[test]
    fn a_body_names_the_tiles_it_composes() {
        let found = nests(
            r#"<p>before</p>
<kant-tile name="plocate" path="search" query="q=nginx&amp;limit=5"></kant-tile>
<kant-tile name='forgejo' />
<p>after</p>"#,
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "plocate");
        assert_eq!(found[0].path, "search");
        assert_eq!(found[0].query.get("q").map(String::as_str), Some("nginx"));
        assert_eq!(found[0].query.get("limit").map(String::as_str), Some("5"));
        assert_eq!(found[1].name, "forgejo");
        assert!(found[1].path.is_empty());
    }

    #[test]
    fn prose_and_other_elements_are_not_markers() {
        assert!(nests("<p>write &lt;kant-tile name=\"x\"&gt; to nest</p>").is_empty());
        assert!(nests("<div data-tile=\"x\">plain</div>").is_empty());
        assert!(nests("<kant-tile name=\"unterminated").is_empty());
    }

    #[test]
    fn a_marker_is_the_same_tile_as_its_own_top_level_request() {
        assert_eq!(nest_key("a", "", &BTreeMap::new()), "a/");
        let mut query = BTreeMap::new();
        query.insert("q".to_string(), "nginx".to_string());
        assert_eq!(nest_key("a", "search", &query), "a/search?q=nginx");
    }

    #[tokio::test]
    async fn a_tile_composes_another_tiles_answer() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("tile-nest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inner = dir.join("inner.sh");
        std::fs::write(&inner, "#!/bin/sh\nprintf '<b>inner</b>'\n").unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();

        let table = Arc::new(MountTable::from_docs(vec![doc(
            "inner",
            Provider::Exec {
                command: vec![inner.display().to_string()],
                timeout_ms: 4_000,
            },
        )]));
        let (body, inlined, errors) = expand(
            "<div><kant-tile name=\"inner\"></kant-tile></div>".to_string(),
            Arc::clone(&table),
            NEST_DEPTH,
            vec![nest_key("page", "", &BTreeMap::new())],
            true,
        )
        .await;
        assert_eq!(inlined, 1, "{body}");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(body, "<div><b>inner</b></div>");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_nested_tile_is_a_visible_box_not_an_empty_one() {
        let table = Arc::new(MountTable::from_docs(vec![doc(
            "here",
            Provider::Exec {
                command: vec!["/bin/echo".into()],
                timeout_ms: 1_000,
            },
        )]));
        let (body, inlined, errors) = expand(
            "<p>a</p><kant-tile name=\"gone\" />".to_string(),
            table,
            NEST_DEPTH,
            Vec::new(),
            true,
        )
        .await;
        assert_eq!(inlined, 0);
        assert_eq!(errors.len(), 1);
        assert!(body.contains("kant-tile-error"));
        assert!(body.contains("no such mount"));
        assert!(body.starts_with("<p>a</p>"));
    }

    #[tokio::test]
    async fn a_cycle_is_reported_rather_than_expanded_forever() {
        let table = Arc::new(MountTable::from_docs(vec![doc(
            "loop",
            Provider::Exec {
                command: vec!["/bin/echo".into()],
                timeout_ms: 1_000,
            },
        )]));
        let mut trail = Vec::new();
        trail.push(nest_key("loop", "", &BTreeMap::new()));
        let (body, inlined, errors) = expand(
            "<kant-tile name=\"loop\" />".to_string(),
            table,
            NEST_DEPTH,
            trail,
            true,
        )
        .await;
        assert_eq!(inlined, 0);
        assert!(errors[0].contains("cycle"), "{errors:?}");
        assert!(body.contains("cycle"));
    }

    #[tokio::test]
    async fn nesting_stops_at_its_depth() {
        let table = Arc::new(MountTable::from_docs(vec![doc(
            "deep",
            Provider::Exec {
                command: vec!["/bin/echo".into()],
                timeout_ms: 1_000,
            },
        )]));
        let (_, inlined, errors) = expand(
            "<kant-tile name=\"deep\" />".to_string(),
            table,
            0,
            Vec::new(),
            true,
        )
        .await;
        assert_eq!(inlined, 0);
        assert!(errors[0].contains("deeper than"), "{errors:?}");
    }

    #[tokio::test]
    async fn a_nested_mount_that_runs_code_is_refused_without_a_session() {
        let dir = std::env::temp_dir().join(format!("tile-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ran = dir.join("ran.txt");
        let script = dir.join("side-effect.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > {}\nprintf '<b>ran</b>'\n", ran.display()),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut actuator = doc(
            "actuator",
            Provider::Exec {
                command: vec![script.display().to_string()],
                timeout_ms: 4_000,
            },
        );
        actuator.auth = Some("session".to_string());
        let table = Arc::new(MountTable::from_docs(vec![actuator]));
        let (body, inlined, errors) = expand(
            "<kant-tile name=\"actuator\" />".to_string(),
            Arc::clone(&table),
            NEST_DEPTH,
            Vec::new(),
            false,
        )
        .await;
        assert_eq!(inlined, 0, "{body}");
        assert!(errors[0].contains("needs a session"), "{errors:?}");
        assert!(body.contains("kant-tile-error"));
        assert!(!ran.exists(), "the nested mount ran without a session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kant-tile-stamp-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_rebuild_in_place_is_loaded_from_a_different_file() {
        // `install` and `cp` rewrite the destination, keeping its inode; dlopen
        // keys a mapped library by inode, so the same path would hand back the
        // code that was mapped first. The copy is what makes the rebuild
        // visible, and it is the point of the whole reload path.
        let dir = scratch("in-place");
        let path = dir.join("libexample.so");
        std::fs::write(&path, b"first build").unwrap();
        let first = content_copy_in(&dir, &path).expect("a copy of the first build");
        let inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&path).unwrap().ino()
        };
        std::fs::write(&path, b"second build").unwrap();
        let inode_after = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&path).unwrap().ino()
        };
        assert_eq!(inode, inode_after, "the rewrite keeps the inode");
        let second = content_copy_in(&dir, &path).expect("a copy of the second build");
        assert_ne!(first, second, "a rebuild must not load through the old path");
        assert_eq!(std::fs::read(&first).unwrap(), b"first build");
        assert_eq!(std::fs::read(&second).unwrap(), b"second build");
        // The same bytes are one copy, not a new one per request.
        assert_eq!(content_copy_in(&dir, &path).unwrap(), second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stamp_notices_a_rewrite_in_place() {
        let dir = scratch("stamp");
        let path = dir.join("libexample.so");
        std::fs::write(&path, b"first build").unwrap();
        let first = FileStamp::of(&path).expect("a stamp");
        std::fs::write(&path, b"second build, longer").unwrap();
        let second = FileStamp::of(&path).expect("a stamp");
        assert_ne!(first, second, "the cache has to see the rewrite to reload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_library_that_is_not_a_library_reports_the_load_error() {
        let dir = scratch("not-a-lib");
        let path = dir.join("libbroken.so");
        std::fs::write(&path, b"not an ELF object at all").unwrap();
        let error = LoadedLibrary::load(path.to_str().unwrap(), FileStamp::of(&path))
            .err()
            .expect("a broken library must not load");
        assert!(error.contains("load "), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
