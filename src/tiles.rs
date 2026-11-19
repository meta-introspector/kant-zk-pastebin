// Tile loader — loads standalone .so tile plugins from a directory.
// Each tile is a compiled cdylib crate implementing a C-ABI interface.
// This module discovers .so files, loads them via libloading, and wraps
// them as Plugin trait instances for the pastebin plugin system.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use libloading::{Library, Symbol};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Expected C-ABI symbols in each tile .so
pub(crate) const TILE_PING_SYMBOL: &str = "tile_ping";
pub(crate) const TILE_RENDER_SYMBOL: &str = "tile_render";
/// Optional second entry point: `tile_render_meta(content, meta_json)`. A tile
/// that exports it is handed the paste's header as JSON alongside the content;
/// one that does not is called through `tile_render` exactly as before.
pub(crate) const TILE_RENDER_META_SYMBOL: &str = "tile_render_meta";
pub(crate) const TILE_FREE_SYMBOL: &str = "tile_free_result";

/// Where a paste's chosen target travels: it is a property of the reference in
/// the composition (`?target=wasm`), not of the tile, so one paste may render
/// the same tile twice through two artifacts.
pub(crate) const TARGET_KEY: &str = "tile.target";

/// Where each tile's wasm artifact lives, keyed by tile name. Built once from
/// TILES_DIR because two loaders ask the same question — the in-process one and
/// the chrooted executor — and they must answer it the same way.
static WASM_ARTIFACTS: OnceLock<HashMap<String, PathBuf>> = OnceLock::new();

/// Every `<name>.wasm` in a colon-separated tile directory list.
fn scan_wasm_artifacts(tiles_dir: &str) -> HashMap<String, PathBuf> {
    let mut found = HashMap::new();
    for dir in tiles_dir.split(':').filter(|d| !d.trim().is_empty()) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for path in entries.flatten().map(|e| e.path()) {
            if let Some((name, TileTarget::Wasm)) = artifact_name(&path) {
                found.entry(name).or_insert(path);
            }
        }
    }
    found
}

/// The wasm artifact of a tile, if this deployment built one.
pub(crate) fn wasm_artifact(name: &str) -> Option<PathBuf> {
    WASM_ARTIFACTS
        .get_or_init(|| scan_wasm_artifacts(&std::env::var("TILES_DIR").unwrap_or_default()))
        .get(name)
        .cloned()
}

/// Every artifact a tile exists as, in the order a reference that names none
/// would get them.
pub(crate) fn targets_of(name: &str) -> Vec<TileTarget> {
    let mut targets = vec![TileTarget::Native];
    if wasm_artifact(name).is_some() {
        targets.push(TileTarget::Wasm);
    }
    targets
}

/// What a reference asked for, decided in one place so that a tile reached
/// through the in-process loader and the same tile reached through the chrooted
/// executor cannot disagree about it.
pub(crate) enum TargetChoice {
    Render(TileTarget),
    /// The paste asked for an artifact that exists but cannot run here, or for a
    /// target nobody compiled. Named, never silently replaced by native.
    Refuse(String),
}

pub(crate) fn choose_target(name: &str, input: &PluginInput) -> TargetChoice {
    let raw = match input.extra.get(TARGET_KEY) {
        None => return TargetChoice::Render(TileTarget::Native),
        Some(raw) => raw,
    };
    match TileTarget::parse(raw) {
        None => TargetChoice::Refuse(format!(
            "tile '{}': unknown target {:?} — this build knows native, wasm",
            name, raw
        )),
        Some(TileTarget::Native) => TargetChoice::Render(TileTarget::Native),
        Some(TileTarget::Wasm) => match wasm_artifact(name) {
            None => TargetChoice::Refuse(format!(
                "tile '{}' asked for the wasm target but only native exists",
                name
            )),
            Some(path) => TargetChoice::Refuse(format!(
                "tile '{}' asked for the wasm target: {} exists, but this build links no wasm \
                 runtime. Ask for target=native or leave the target out.",
                name,
                path.display()
            )),
        },
    }
}

/// What a tile was compiled to. One crate produces all of these from the same
/// source, because the tile ABI is a pair of C strings and nothing else: the
/// native `cdylib` and the `wasm32` module export the same `tile_*` symbols.
/// Which one runs is the paste's decision, not the directory's.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum TileTarget {
    /// `lib<name>.so` — a `cdylib` loaded in this process (or in its chroot).
    Native,
    /// `<name>.wasm` — a `wasm32` module, and the same ABI over linear memory.
    Wasm,
}

impl TileTarget {
    /// The spellings a paste may write after `target=`. Anything else is a
    /// mistake worth reporting rather than a silent fallback to native.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "native" | "so" | "dylib" | "cdylib" => Some(Self::Native),
            "wasm" | "wasm32" | "wasip1" | "wasm32-wasip1" => Some(Self::Wasm),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Wasm => "wasm",
        }
    }
}

/// Holds a loaded .so library and its known extern symbols.
pub(crate) struct LoadedTile {
    _lib: Arc<Library>,
    name: String,
    lib_path: PathBuf,
}

impl LoadedTile {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Where the tile's shared object came from — the executor needs it to
    /// dlopen the same file inside a chroot.
    pub(crate) fn lib_path(&self) -> &Path {
        &self.lib_path
    }

    /// Every artifact this tile exists as, in the order a paste that names none
    /// would get them.
    pub(crate) fn targets(&self) -> Vec<TileTarget> {
        targets_of(&self.name)
    }

    /// Try to load a .so file as a tile.
    /// Returns None if the file doesn't have the expected ping symbol.
    fn load(path: &Path) -> Option<Self> {
        let lib = unsafe { Library::new(path) }.ok()?;

        // Verify the tile is alive by calling its ping function
        let ping: Symbol<unsafe extern "C" fn() -> i32> =
            unsafe { lib.get(TILE_PING_SYMBOL.as_bytes()) }.ok()?;
        let alive = unsafe { ping() };
        if alive != 1 {
            log::warn!("Tile at {:?} ping returned {}", path, alive);
            return None;
        }

        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .trim_start_matches("lib")
            .to_string();

        log::info!("TILE loaded: {} from {:?} (ping={})", name, path, alive);
        Some(Self {
            _lib: Arc::new(lib),
            name,
            lib_path: path.to_path_buf(),
        })
    }
}

/// A Plugin wrapper around a loaded .so tile.
pub(crate) struct TilePlugin {
    tile: LoadedTile,
    lib: Arc<Library>,
    version_str: String,
}

impl TilePlugin {
    pub fn new(tile: LoadedTile) -> Self {
        let lib = Arc::clone(&tile._lib);
        Self {
            tile,
            lib,
            version_str: "0.1.0".to_string(),
        }
    }
}

impl Plugin for TilePlugin {
    fn name(&self) -> &str {
        self.tile.name()
    }

    fn version(&self) -> &str {
        &self.version_str
    }

    fn description(&self) -> &str {
        "Dynamically loaded tile plugin from .so"
    }

    fn is_tile(&self) -> bool {
        true
    }

    fn targets(&self) -> Vec<TileTarget> {
        self.tile.targets()
    }

    /// Which artifact a reference asked for is `choose_target`'s decision; a
    /// target that exists but cannot run here is an error naming the artifact,
    /// because falling back would render a different program than the one the
    /// composition asked for.
    fn execute(&self, input: &PluginInput) -> PluginResult {
        match choose_target(self.tile.name(), input) {
            TargetChoice::Refuse(msg) => Err(msg),
            TargetChoice::Render(TileTarget::Native) => self.render_native(input),
            // `choose_target` refuses wasm while no runtime is linked in.
            TargetChoice::Render(TileTarget::Wasm) => self.render_native(input),
        }
    }
}

impl TilePlugin {
    fn render_native(&self, input: &PluginInput) -> PluginResult {
        // The tile ABI is one string: the paste's own content (see
        // `PluginInput::tile_input`), so a tile that reads input as a CID,
        // query or document body sees what the user actually pasted.
        let cstr = std::ffi::CString::new(input.tile_input())
            .map_err(|e| format!("CString: {}", e))?;
        let cmeta = std::ffi::CString::new(input.tile_meta_json())
            .map_err(|e| format!("CString meta: {}", e))?;

        // Call the tile's render function
        unsafe {
            let render: Symbol<
                unsafe extern "C" fn(*const std::os::raw::c_char) -> *mut std::os::raw::c_char,
            > = self
                .lib
                .get(TILE_RENDER_SYMBOL.as_bytes())
                .map_err(|e| format!("symbol {}: {}", TILE_RENDER_SYMBOL, e))?;

            // A tile opts into the metadata by exporting `tile_render_meta`.
            // The probe is per render only because the symbol is looked up by
            // name; a tile without it takes the one-string path unchanged.
            let render_meta: Option<
                Symbol<
                    unsafe extern "C" fn(
                        *const std::os::raw::c_char,
                        *const std::os::raw::c_char,
                    ) -> *mut std::os::raw::c_char,
                >,
            > = self.lib.get(TILE_RENDER_META_SYMBOL.as_bytes()).ok();

            let result_ptr = match &render_meta {
                Some(render_meta) => render_meta(cstr.as_ptr(), cmeta.as_ptr()),
                None => render(cstr.as_ptr()),
            };
            if result_ptr.is_null() {
                return Err("tile returned null".to_string());
            }

            let result_str = std::ffi::CStr::from_ptr(result_ptr)
                .to_str()
                .map_err(|e| format!("CStr: {}", e))?
                .to_string();

            // Free the tile's allocated string
            let free: Symbol<unsafe extern "C" fn(*mut std::os::raw::c_char)> = self
                .lib
                .get(TILE_FREE_SYMBOL.as_bytes())
                .unwrap_or(std::mem::zeroed());

            free(result_ptr);

            // Parse result as JSON and convert to PluginResult
            let parsed: serde_json::Value = serde_json::from_str(&result_str)
                .map_err(|e| format!("parse tile response: {}", e))?;

            let mut map = HashMap::new();
            if let Some(obj) = parsed.as_object() {
                for (k, v) in obj {
                    map.insert(
                        k.clone(),
                        match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        },
                    );
                }
            }
            Ok(map)
        }
    }
}

/// Discover and load all tile .so files from a directory.
/// Each file matching `lib*.so` is tried as a tile.
/// Discover and load all tile .so files from a colon-separated list of directories.
/// Each directory is scanned for `lib*.so` files.
pub(crate) fn discover_tiles(tiles_dir: &str) -> Vec<LoadedTile> {
    // The same scan answers `wasm_artifact` later, so seeding it here keeps the
    // two loaders looking at one directory list.
    WASM_ARTIFACTS.get_or_init(|| scan_wasm_artifacts(tiles_dir));
    let mut tiles = Vec::new();
    for dir in tiles_dir.split(':') {
        let path = Path::new(dir);
        if dir.trim().is_empty() {
            continue;
        }
        log::info!("Scanning tile dir: {}", path.display());
        tiles.extend(discover_tiles_in(path));
    }
    tiles
}

/// What one directory holds for a tile, before anything is loaded.
#[derive(Default)]
struct TileArtifacts {
    lib: Option<PathBuf>,
    wasm: Option<PathBuf>,
}

/// A tile's name, as the file names spell it: `liborg_tile.so` and
/// `org_tile.wasm` are both `org_tile`.
fn artifact_name(file: &Path) -> Option<(String, TileTarget)> {
    let name = file.file_name()?.to_str()?;
    match file.extension()?.to_str()? {
        "so" => name
            .strip_prefix("lib")
            .map(|stem| (stem.to_string(), TileTarget::Native)),
        "wasm" => Some((
            name.strip_suffix(".wasm").unwrap_or(name).to_string(),
            TileTarget::Wasm,
        )),
        _ => None,
    }
}

/// Discover every artifact of every tile in a single directory.
///
/// `lib<name>.so` is the native artifact and `<name>.wasm` the wasm one; the
/// directory may hold either or both. Only the native artifact is loaded here —
/// a wasm module is recorded so that a paste naming it gets an answer about it.
fn discover_tiles_in(tiles_dir: &Path) -> Vec<LoadedTile> {
    let mut tiles = Vec::new();

    if !tiles_dir.is_dir() {
        log::warn!("TILES_DIR not found: {}", tiles_dir.display());
        return tiles;
    }

    let entries = match std::fs::read_dir(tiles_dir) {
        Ok(e) => e,
        Err(e) => {
            log::error!("Cannot read TILES_DIR {}: {}", tiles_dir.display(), e);
            return tiles;
        }
    };

    let mut artifacts: std::collections::BTreeMap<String, TileArtifacts> =
        std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some((name, target)) = artifact_name(&path) {
            let slot = artifacts.entry(name).or_default();
            match target {
                TileTarget::Native => slot.lib = Some(path),
                TileTarget::Wasm => slot.wasm = Some(path),
            }
        }
    }

    for (name, found) in artifacts {
        match found.lib {
            Some(lib) => {
                if found.wasm.is_some() {
                    log::info!(
                        "TILE {}: native + wasm ({})",
                        name,
                        found.wasm.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
                    );
                }
                if let Some(tile) = LoadedTile::load(&lib) {
                    tiles.push(tile);
                }
            }
            None => {
                // A wasm-only tile is a tile this build can name but not run.
                log::info!(
                    "TILE {}: wasm artifact only ({}) — no native build, no wasm runtime",
                    name,
                    found
                        .wasm
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                );
            }
        }
    }

    log::info!(
        "Discovered {} tile(s) in {}",
        tiles.len(),
        tiles_dir.display()
    );
    tiles
}
