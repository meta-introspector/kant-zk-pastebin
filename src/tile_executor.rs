//! TileExecutor — manages tile execution with optional namespace isolation.
//!
//! Each tile can be executed either:
//! - **Native**: .so loaded directly in the parent process via libloading
//! - **Isolated**: child process in CLONE_NEWUSER|CLONE_NEWPID|CLONE_NEWNS,
//!   chrooted into a Nix-built rootfs with a specific libc version, using
//!   dlmopen to load the .so into an isolated loader namespace.
//!
//! The executor handles:
//! 1. TileConfig resolution from TILE_CHROOTS config
//! 2. Process spawning and namespace management
//! 3. FFI communication (JSON over pipes)
//! 4. Resource cleanup

use crate::plugin::{Plugin, PluginInput, PluginResult};
use crate::tiles::{
    LoadedTile as DiscoveredTile, TILE_FREE_SYMBOL, TILE_RENDER_META_SYMBOL, TILE_RENDER_SYMBOL,
};
use crate::tile_isolation::TileConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Config types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TileChrootConfig {
    /// Mapping: tile_name -> TileChrootEntry
    #[serde(flatten)]
    pub entries: HashMap<String, TileChrootEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TileChrootEntry {
    /// Absolute path to the chroot rootfs inside the host filesystem.
    /// e.g. /nix/store/...-chroot
    pub chroot_path: String,
    /// Absolute path to the tile .so inside the chroot.
    /// e.g. /lib/libtile.so
    pub lib_path: String,
}

impl Default for TileChrootEntry {
    fn default() -> Self {
        Self {
            chroot_path: "/".to_string(),
            lib_path: "/lib/libtile.so".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Resolve TileConfig from TILE_CHROOTS config
// ---------------------------------------------------------------------------

/// Parse TILE_CHROOT_BASE: the read-only layers every tile's root inherits,
/// most specific first, colon-separated.
pub fn parse_shared_layers(base: &Option<String>) -> Vec<std::path::PathBuf> {
    base.as_deref()
        .map(|s| {
            s.split(':')
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Parse TILE_CHROOTS env var into TileConfig entries.
///
/// Format: `tile_name:layer:lib_path[, ...]`, where `layer` is the tile's own
/// directory and `lib_path` is the library's path in the merged root; or
/// `tile_name` alone for namespaces without a rootfs. The shared layers from
/// `TILE_CHROOT_BASE` are overlaid underneath the tile's own.
///
/// Example: `zos-circuit-tile:/srv/apps/zos:/lib/libzos.so`
pub fn resolve_tile_config(
    tile_name: &str,
    config: &Option<String>,
    shared_layers: &[std::path::PathBuf],
) -> Option<TileConfig> {
    let config_str = config.as_deref()?;

    for entry in config_str.split(',') {
        let parts: Vec<&str> = entry.split(':').collect();
        if parts.len() >= 3 {
            let name = parts[0];
            if name == tile_name {
                let own = std::path::PathBuf::from(parts[1]);
                let mut rootfs = Vec::new();
                // `:/:` asks for a chroot to the host's own root, which is not
                // a chroot: treat it as "namespaces, this filesystem".
                if own != std::path::Path::new("/") {
                    rootfs.push(own);
                    rootfs.extend(shared_layers.iter().cloned());
                }
                return Some(TileConfig {
                    lib_path: std::path::PathBuf::from(parts[2]),
                    rootfs,
                    native: false,
                    berth: None,
                });
            }
        } else if parts.len() == 1 && parts[0] == tile_name {
            // Just the tile name: its own namespaces, no rootfs, and the
            // library it was discovered at (filled in by `TileExecutor::new`).
            return Some(TileConfig::default());
        }
    }

    // No config found — tile runs natively
    None
}

// ---------------------------------------------------------------------------
// TileExecutor
// ---------------------------------------------------------------------------

/// A tile's JSON reply as a `PluginResult`. Every target produces the same JSON,
/// so this is the one place a tile's output is read.
pub(crate) fn tile_result_map(output: &str) -> PluginResult {
    let parsed: serde_json::Value =
        serde_json::from_str(output).map_err(|e| format!("parse tile response: {}", e))?;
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

/// An executor for a single tile. Wraps a DiscoveredTile and manages
/// its execution lifecycle (process spawning, IPC, cleanup).
pub struct TileExecutor {
    tile: DiscoveredTile,
    config: Option<TileConfig>,
    native_lib: Option<libloading::Library>,
}


impl TileExecutor {
    pub fn new(tile: DiscoveredTile, config: Option<TileConfig>) -> Self {
        // A `TILE_CHROOTS` entry that names no library means the tile the child
        // loads is the one discovered here — a bare tile name is "isolate this
        // tile as it is", not "look for /lib/libtile.so".
        let config = config.map(|mut cfg| {
            if cfg.lib_path.as_os_str().is_empty() {
                cfg.lib_path = tile.lib_path().to_path_buf();
            }
            // An isolated tile is a process of its own, so it gets its own
            // socket; a native tile runs in this process and must not claim
            // an address that the pastebin itself would then have to share.
            if !cfg.native {
                match crate::berths::for_process(tile.name()) {
                    Ok(berth) => {
                        log::info!(
                            "tile {} berth {} ({})",
                            tile.name(),
                            berth.socket(),
                            berth.url()
                        );
                        cfg.berth = Some(berth);
                    }
                    Err(why) => log::warn!("tile {} has no berth: {why}", tile.name()),
                }
            }
            cfg
        });

        // No chroot entry means the tile runs natively, so its .so is loaded
        // here; an isolated tile is dlopen'd by the child process instead.
        let native_lib = if config.as_ref().map_or(true, |cfg| cfg.native) {
            unsafe { libloading::Library::new(tile.lib_path()).ok() }
        } else {
            None
        };
        Self { tile, config, native_lib }
    }

    fn execute_native(&self, tile_input: &str, tile_meta: &str) -> PluginResult {
        let lib = self
            .native_lib
            .as_ref()
            .ok_or_else(|| format!("tile {} .so not loaded", self.tile.name()))?;

        unsafe {
            let render: libloading::Symbol<unsafe extern "C" fn(*const std::os::raw::c_char) -> *mut std::os::raw::c_char> =
                lib.get(TILE_RENDER_SYMBOL.as_bytes())
                    .map_err(|e| format!("symbol tile_render: {}", e))?;

            let free: Option<libloading::Symbol<unsafe extern "C" fn(*mut std::os::raw::c_char)>> = lib
                .get(TILE_FREE_SYMBOL.as_bytes())
                .ok();

            let c_input = std::ffi::CString::new(tile_input)
                .map_err(|e| format!("CString: {}", e))?;
            let c_meta = std::ffi::CString::new(tile_meta)
                .map_err(|e| format!("CString meta: {}", e))?;

            // The metadata is offered, not imposed: a tile that exports
            // `tile_render_meta` gets it as a second argument, and a tile that
            // does not keeps the one-string `tile_render` it was built for.
            let render_meta: Option<
                libloading::Symbol<
                    unsafe extern "C" fn(
                        *const std::os::raw::c_char,
                        *const std::os::raw::c_char,
                    ) -> *mut std::os::raw::c_char,
                >,
            > = lib.get(TILE_RENDER_META_SYMBOL.as_bytes()).ok();

            let result_ptr = match &render_meta {
                Some(render_meta) => render_meta(c_input.as_ptr(), c_meta.as_ptr()),
                None => render(c_input.as_ptr()),
            };
            if result_ptr.is_null() {
                return Err("tile_render returned null".to_string());
            }

            let result_str = std::ffi::CStr::from_ptr(result_ptr)
                .to_str()
                .map_err(|e| format!("CStr: {}", e))?
                .to_string();

            if let Some(free_fn) = free {
                free_fn(result_ptr);
            }

            tile_result_map(&result_str)
        }
    }
}

impl Plugin for TileExecutor {
    fn name(&self) -> &str {
        self.tile.name()
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    fn description(&self) -> &str {
        match &self.config {
            Some(cfg) if !cfg.native => {
                "Dynamically loaded tile (isolated namespace)"
            }
            _ => "Dynamically loaded tile (native)",
        }
    }

    fn is_tile(&self) -> bool {
        true
    }

    fn targets(&self) -> Vec<crate::tiles::TileTarget> {
        crate::tiles::targets_of(self.tile.name())
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        // A paste may ask for a particular artifact of this tile; the decision
        // is `tiles::choose_target`'s, so the chrooted path and the in-process
        // path answer a reference the same way.
        let tile_input = input.tile_input();
        let tile_meta = input.tile_meta_json();

        let choice = crate::tiles::choose_target(self.tile.name(), input);
        // A wasm artifact carries its own sandbox — no syscalls, no filesystem,
        // no ambient authority — so it runs here whether or not the native
        // artifact of the same tile is chrooted.
        if let crate::tiles::TargetChoice::Wasm(path) = choice {
            let rendered = crate::wasm_tile::render(&path, &tile_input, &tile_meta)?;
            return tile_result_map(&rendered);
        }
        if let crate::tiles::TargetChoice::Refuse(msg) = choice {
            return Err(msg);
        }

        // The tile ABI is one string: the paste's own content (see
        // `PluginInput::tile_input`). Isolated tiles receive the same string
        // over the pipe; only their JSON *output* is parsed.
        //
        // Execute via isolated child process or native dlopen
        match &self.config {
            Some(cfg) if !cfg.native => execute_isolated(&self.tile, cfg, &tile_input, &tile_meta),
            _ => self.execute_native(&tile_input, &tile_meta),
        }
    }
}

// ---------------------------------------------------------------------------
// Execution: isolated mode
// ---------------------------------------------------------------------------

fn execute_isolated(
    tile: &DiscoveredTile,
    cfg: &TileConfig,
    tile_input: &str,
    tile_meta: &str,
) -> PluginResult {
    use crate::tile_isolation::{spawn_tile_execution, wait_finish, write_input, read_result};

    let mut handle = spawn_tile_execution(cfg)
        .map_err(|e| format!("spawn tile: {}", e))?;

    write_input(&mut handle, tile_input, tile_meta)
        .map_err(|e| format!("write input: {}", e))?;

    let output = read_result(&mut handle)
        .map_err(|e| format!("read output: {}", e))?;

    wait_finish(&mut handle)
        .map_err(|e| format!("wait: {}", e))?;

    tile_result_map(&output)
}

#[cfg(test)]
mod config_tests {
    use super::{parse_shared_layers, resolve_tile_config};

    fn bases() -> Vec<std::path::PathBuf> {
        parse_shared_layers(&Some("/srv/shared/root:/srv/shared/lib".to_string()))
    }

    #[test]
    fn a_bare_name_isolates_the_tile_as_it_is() {
        let cfg = resolve_tile_config("org_tile", &Some("org_tile".to_string()), &bases()).unwrap();
        // No rootfs, and no library path: the executor fills in the one the tile
        // was discovered at, rather than inventing /lib/libtile.so.
        assert!(cfg.rootfs.is_empty());
        assert!(cfg.lib_path.as_os_str().is_empty());
        assert!(!cfg.native);
    }

    #[test]
    fn a_triple_puts_the_tile_layer_over_the_shared_ones() {
        let cfg = resolve_tile_config(
            "zos_tile",
            &Some("zos_tile:/srv/apps/zos:/lib/libzos.so".to_string()),
            &bases(),
        )
        .unwrap();
        // Most specific first: the tile's own layer shadows the shared ones.
        assert_eq!(
            cfg.rootfs,
            vec![
                std::path::PathBuf::from("/srv/apps/zos"),
                std::path::PathBuf::from("/srv/shared/root"),
                std::path::PathBuf::from("/srv/shared/lib"),
            ]
        );
        assert_eq!(cfg.lib_path, std::path::Path::new("/lib/libzos.so"));
    }

    #[test]
    fn a_layer_of_slash_is_not_a_chroot() {
        let cfg = resolve_tile_config("t", &Some("t:/:/opt/libt.so".to_string()), &bases()).unwrap();
        assert!(cfg.rootfs.is_empty());
        assert_eq!(cfg.lib_path, std::path::Path::new("/opt/libt.so"));
    }

    #[test]
    fn shared_layers_are_optional_and_may_be_empty_strings() {
        assert!(parse_shared_layers(&None).is_empty());
        assert_eq!(
            parse_shared_layers(&Some("/a::/b".to_string())),
            vec![std::path::PathBuf::from("/a"), std::path::PathBuf::from("/b")]
        );
    }

    #[test]
    fn tiles_without_an_entry_stay_native() {
        assert!(resolve_tile_config("org_tile", &Some("other_tile".to_string()), &bases()).is_none());
        assert!(resolve_tile_config("org_tile", &None, &bases()).is_none());
    }
}
