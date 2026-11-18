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
use crate::tiles::{LoadedTile as DiscoveredTile, TILE_FREE_SYMBOL, TILE_RENDER_SYMBOL};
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

/// Parse TILE_CHROOTS env var into TileConfig entries.
/// Format: `tile_name:chroot_path:lib_path, ...`
/// Example: `zos-circuit-tile:/nix/store/...-glibc-2.31:/lib/libzos.so`
pub fn resolve_tile_config(
    tile_name: &str,
    config: &Option<String>,
) -> Option<TileConfig> {
    let config_str = config.as_deref()?;

    for entry in config_str.split(',') {
        let parts: Vec<&str> = entry.split(':').collect();
        if parts.len() >= 3 {
            let name = parts[0];
            if name == tile_name {
                return Some(TileConfig {
                    lib_path: std::path::PathBuf::from(parts[2]),
                    chroot_path: std::path::PathBuf::from(parts[1]),
                    native: false,
                });
            }
        } else if parts.len() == 1 && parts[0] == tile_name {
            // Just the tile name means "use default config"
            return Some(TileConfig::default());
        }
    }

    // No config found — tile runs natively
    None
}

// ---------------------------------------------------------------------------
// TileExecutor
// ---------------------------------------------------------------------------

/// An executor for a single tile. Wraps a DiscoveredTile and manages
/// its execution lifecycle (process spawning, IPC, cleanup).
pub struct TileExecutor {
    tile: DiscoveredTile,
    config: Option<TileConfig>,
    native_lib: Option<libloading::Library>,
}

impl TileExecutor {
    pub fn new(tile: DiscoveredTile, config: Option<TileConfig>) -> Self {
        // No chroot entry means the tile runs natively, so its .so is loaded
        // here; an isolated tile is dlopen'd by the child process instead.
        let native_lib = if config.as_ref().map_or(true, |cfg| cfg.native) {
            unsafe { libloading::Library::new(tile.lib_path()).ok() }
        } else {
            None
        };
        Self { tile, config, native_lib }
    }

    fn execute_native(&self, input_json: &str) -> PluginResult {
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

            let c_input = std::ffi::CString::new(input_json)
                .map_err(|e| format!("CString: {}", e))?;

            let result_ptr = render(c_input.as_ptr());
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

    fn execute(&self, input: &PluginInput) -> PluginResult {
        // Serialize input as JSON for IPC
        let req = serde_json::json!({
            "id": input.id,
            "input": String::from_utf8_lossy(&input.content),
            "mime": input.mime,
            "url": input.url,
            "extra": input.extra,
        });
        let input_json =
            serde_json::to_string(&req).map_err(|e| format!("serialize input: {}", e))?;

        // Execute via isolated child process or native dlopen
        match &self.config {
            Some(cfg) if !cfg.native => execute_isolated(&self.tile, cfg, &input_json),
            _ => self.execute_native(&input_json),
        }
    }
}

// ---------------------------------------------------------------------------
// Execution: isolated mode
// ---------------------------------------------------------------------------

fn execute_isolated(
    tile: &DiscoveredTile,
    cfg: &TileConfig,
    input_json: &str,
) -> PluginResult {
    use crate::tile_isolation::{spawn_tile_execution, wait_finish, write_input, read_result};

    let mut handle = spawn_tile_execution(cfg)
        .map_err(|e| format!("spawn tile: {}", e))?;

    write_input(&mut handle, input_json)
        .map_err(|e| format!("write input: {}", e))?;

    let output = read_result(&mut handle)
        .map_err(|e| format!("read output: {}", e))?;

    wait_finish(&mut handle)
        .map_err(|e| format!("wait: {}", e))?;

    let parsed: serde_json::Value = serde_json::from_str(&output)
        .map_err(|e| format!("parse output: {}", e))?;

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
