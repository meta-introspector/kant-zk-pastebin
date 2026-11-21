//! ZOS plugins, hosted in this server.
//!
//! `zos_server` was a second binary whose whole job was to load the plugins
//! `plugins/discover-plugins.sh` had already found and answer their operations.
//! This server does that in the process that already serves the pastes, so
//! there is one registry, one plugin list, one service — a ZOS plugin is a
//! plugin of the pastebin, not of a daemon next to it.
//!
//! The ABI is the invoke one: a `cdylib` exports `zos_plugin_name`, `_version`,
//! `_description`, `_init`, `_destroy`, `_free_string` and
//! `zos_plugin_invoke(handle, operation, json)`. Invoke is the only convention
//! a host can drive without knowing the plugin, because the argument is the
//! plugin's own JSON. A plugin that exports one symbol per operation instead
//! (`zos_dedup_search(query, limit)`) has fixed argument types, and a host that
//! guessed at them would be calling through the wrong signature — so it is
//! refused here with the reason recorded, rather than half-loaded.
//!
//! Three ways in, all the same host:
//! - `GET /zos` — what loaded, what did not and why;
//! - `POST /zos/{plugin}/{operation}` — the plugin's JSON in, its JSON out;
//! - `kant-pastebin zos <operation> [json]` — the command `zos_server` was.
//!
//! Plugin operations are also listed by `GET /plugins`, next to the plugins
//! compiled into this server, because to a user of this service they are the
//! same kinds of thing.

use libloading::{Library, Symbol};
use serde_json::Value;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Where discovery writes the registry. Overridable so a second instance, or a
/// test, does not have to share the host's plugin set.
pub const REGISTRY_ENV: &str = "ZOS_PLUGIN_REGISTRY";

/// `~/zos-server/plugins/zos-plugin-registry.json` unless the environment says
/// otherwise: the path `plugins/discover-plugins.sh` writes to by default.
pub fn registry_path() -> PathBuf {
    if let Ok(explicit) = std::env::var(REGISTRY_ENV) {
        return PathBuf::from(explicit);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
    Path::new(&home).join("zos-server/plugins/zos-plugin-registry.json")
}

/// A registry entry that did not become a plugin, and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub entry: String,
    pub reason: String,
}

/// A plugin whose code lives in a shared object this process dlopened.
struct Hosted {
    name: String,
    version: String,
    description: String,
    operations: Vec<String>,
    path: PathBuf,
    handle: *mut c_void,
    invoke: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut c_char,
    free: Option<unsafe extern "C" fn(*mut c_char)>,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    /// One call at a time into this plugin: a `.so` is not promised to be
    /// re-entrant, and two operations overlapping inside one would be this
    /// host's doing. Per plugin, like the tile registry's gates, so a slow
    /// plugin does not queue the others.
    gate: Mutex<()>,
    /// Never read, and must not be: every function pointer above lives inside
    /// it, so the mapping has to outlive them.
    _lib: Library,
}

// The handle is created once by `zos_plugin_init` and never replaced, and the
// host serialises calls through `gate`. Neither a raw handle nor a dlopen'd
// mapping is thread-affine; what would be unsound is calling one plugin's
// invoke from two threads at once, which the gate prevents.
unsafe impl Send for Hosted {}
unsafe impl Sync for Hosted {}

impl Drop for Hosted {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            unsafe { destroy(self.handle) };
        }
    }
}

/// Every ZOS plugin this process hosts, plus the entries it refused.
pub struct Zos {
    registry: PathBuf,
    plugins: Vec<Hosted>,
    refusals: Vec<Refusal>,
    /// Why the host has nothing to list (no registry, unreadable registry),
    /// when that is the reason — distinct from a registry that loaded nothing.
    note: Option<String>,
}

impl Zos {
    /// The host this server starts with: whatever discovery left behind.
    pub fn from_env() -> Self {
        Self::load(&registry_path())
    }

    /// Load every `ffi` entry in `registry` whose shared object is on disk.
    ///
    /// One plugin failing is one refusal: a broken third-party `.so` costs its
    /// own operations, not the server's startup.
    pub fn load(registry: &Path) -> Self {
        let mut host = Self {
            registry: registry.to_path_buf(),
            plugins: Vec::new(),
            refusals: Vec::new(),
            note: None,
        };

        let text = match std::fs::read_to_string(registry) {
            Ok(text) => text,
            Err(error) => {
                host.note = Some(format!("no registry at {}: {error}", registry.display()));
                return host;
            }
        };
        let entries: Vec<Value> = match serde_json::from_str(&text) {
            Ok(entries) => entries,
            Err(error) => {
                host.note = Some(format!("{} is not a registry: {error}", registry.display()));
                return host;
            }
        };

        for entry in entries.iter().filter(|entry| entry["type"] == "ffi") {
            let named = entry["name"].as_str().unwrap_or("?").to_string();
            match Hosted::load_entry(entry) {
                Ok(plugin) => host.plugins.push(plugin),
                Err(reason) => host.refusals.push(Refusal {
                    entry: named,
                    reason,
                }),
            }
        }
        host
    }

    pub fn registry(&self) -> &Path {
        &self.registry
    }

    /// One row per hosted plugin: name, version, description, path, operations.
    pub fn list(&self) -> Vec<(&str, &str, &str, &Path, &[String])> {
        self.plugins
            .iter()
            .map(|plugin| {
                (
                    plugin.name.as_str(),
                    plugin.version.as_str(),
                    plugin.description.as_str(),
                    plugin.path.as_path(),
                    plugin.operations.as_slice(),
                )
            })
            .collect()
    }

    pub fn refusals(&self) -> &[Refusal] {
        &self.refusals
    }

    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Which plugin publishes `operation`, if any.
    pub fn publisher(&self, operation: &str) -> Option<&str> {
        self.plugins
            .iter()
            .find(|plugin| plugin.operations.iter().any(|op| op == operation))
            .map(|plugin| plugin.name.as_str())
    }

    /// Call `operation` on `plugin` with the argument JSON it expects.
    ///
    /// The answer is the plugin's own text, unparsed: portd answers
    /// `{"ok":true,"portd":…}` and reshaping that here would be a second
    /// spelling of an answer the plugin already made.
    pub fn invoke(&self, plugin: &str, operation: &str, args: &str) -> Result<String, String> {
        let hosted = self
            .plugins
            .iter()
            .find(|hosted| hosted.name == plugin)
            .ok_or_else(|| format!("no zos plugin named '{plugin}'"))?;
        if !hosted.operations.iter().any(|op| op == operation) {
            return Err(format!(
                "'{plugin}' publishes no '{operation}' (it has: {})",
                hosted.operations.join(", ")
            ));
        }
        let args = if args.trim().is_empty() { "{}" } else { args };
        hosted.call(operation, args)
    }

    /// Call an operation by its own flat name (`portd_health`), the way the
    /// `zos_server` command line named them.
    pub fn invoke_operation(&self, operation: &str, args: &str) -> Result<String, String> {
        let plugin = self
            .publisher(operation)
            .ok_or_else(|| {
                let mut known: Vec<&str> = self
                    .plugins
                    .iter()
                    .flat_map(|plugin| plugin.operations.iter().map(String::as_str))
                    .collect();
                known.sort_unstable();
                format!(
                    "no hosted plugin publishes '{operation}' (hosted: {})",
                    known.join(", ")
                )
            })?
            .to_string();
        self.invoke(&plugin, operation, args)
    }
}

impl Hosted {
    fn call(&self, operation: &str, args: &str) -> Result<String, String> {
        let operation = CString::new(operation).map_err(|_| "operation has a NUL".to_string())?;
        let args = CString::new(args).map_err(|_| "argument has a NUL".to_string())?;
        // A plugin that panicked mid-call poisons this gate; the next caller
        // still gets it, because a broken plugin should answer an error and not
        // take every later call on it with it.
        let _gate = self.gate.lock().unwrap_or_else(|poison| poison.into_inner());
        let raw = unsafe { take_string((self.invoke)(self.handle, operation.as_ptr(), args.as_ptr()), self.free) };
        if raw.trim().is_empty() {
            return Err(format!("'{}' answered nothing", operation.to_str().unwrap_or("?")));
        }
        Ok(raw)
    }

    fn load_entry(entry: &Value) -> Result<Self, String> {
        let manifest_path = PathBuf::from(
            entry["manifest"]
                .as_str()
                .ok_or("registry entry has no manifest")?,
        );
        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(&manifest_path)
                .map_err(|error| format!("read {}: {error}", manifest_path.display()))?,
        )
        .map_err(|error| format!("{}: {error}", manifest_path.display()))?;

        let binary = PathBuf::from(entry["binary"].as_str().unwrap_or_default());
        // A relative `binary` is the manifest's neighbour, not the server's
        // working directory: dedup-search writes `libzos_plugin_dedup_search.so`
        // and means the one next to its manifest.
        let binary = if binary.is_absolute() {
            binary
        } else {
            manifest_path
                .parent()
                .unwrap_or(Path::new("."))
                .join(binary)
        };
        if !binary.exists() {
            return Err(format!("{} is not built", binary.display()));
        }

        let lib = unsafe { Library::new(&binary) }
            .map_err(|error| format!("dlopen {}: {error}", binary.display()))?;
        let name = unsafe { static_string(&lib, b"zos_plugin_name")? };
        let version = unsafe { static_string(&lib, b"zos_plugin_version")? };
        let description = unsafe { static_string(&lib, b"zos_plugin_description") }
            .unwrap_or_else(|_| String::new());

        let invoke = unsafe {
            lib.get::<unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut c_char>(
                b"zos_plugin_invoke",
            )
            .map(|symbol| *symbol)
            .map_err(|_| {
                "exports no zos_plugin_invoke; the host can only drive that convention".to_string()
            })?
        };
        let free = unsafe {
            lib.get::<unsafe extern "C" fn(*mut c_char)>(b"zos_plugin_free_string")
                .ok()
                .map(|symbol| *symbol)
        };
        let destroy = unsafe {
            lib.get::<unsafe extern "C" fn(*mut c_void)>(b"zos_plugin_destroy")
                .ok()
                .map(|symbol| *symbol)
        };

        // `config` is the manifest's own object, passed through verbatim: the
        // plugin decides what it means (portd reads `url` and `token`).
        let config = CString::new(manifest["config"].to_string())
            .map_err(|_| "config has a NUL".to_string())?;
        let init =
            unsafe { lib.get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"zos_plugin_init") }
                .map_err(|error| format!("no zos_plugin_init: {error}"))?;
        let handle = unsafe { init(config.as_ptr()) };
        drop(init);
        if handle.is_null() {
            return Err("zos_plugin_init returned no handle".to_string());
        }

        let operations = operations(&manifest);
        if operations.is_empty() {
            return Err("manifest names no operation".to_string());
        }

        Ok(Self {
            name,
            version,
            description,
            operations,
            path: binary,
            handle,
            invoke,
            free,
            destroy,
            gate: Mutex::new(()),
            _lib: lib,
        })
    }
}

/// The operations a manifest publishes, as bare names.
///
/// `ffi_exports` is an object of arrays; `lifecycle` is the init/destroy set,
/// not operations. An entry may carry its signature —
/// `zos_dedup_search(query: *const c_char, limit: i32) -> *mut c_char` — so
/// the name is what precedes the first `(`.
fn operations(manifest: &Value) -> Vec<String> {
    let Some(exports) = manifest["ffi_exports"].as_object() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (key, value) in exports {
        if key == "lifecycle" {
            continue;
        }
        let Some(entries) = value.as_array() else {
            continue;
        };
        for entry in entries.iter().filter_map(|entry| entry.as_str()) {
            let name = entry.split('(').next().unwrap_or(entry).trim();
            // A deallocator shares the export list but is not an operation.
            if !name.is_empty() && !name.ends_with("free_string") {
                names.push(name.to_string());
            }
        }
    }
    // A manifest is a set of names, and the object around it does not promise
    // an order: sorting is what makes the command list and `/zos` stable.
    names.sort_unstable();
    names.dedup();
    names
}

/// A string the plugin owns statically (`zos_plugin_name` and friends).
unsafe fn static_string(lib: &Library, symbol: &[u8]) -> Result<String, String> {
    let function: Symbol<unsafe extern "C" fn() -> *const c_char> =
        unsafe { lib.get(symbol) }
            .map_err(|error| format!("{:?}: {error}", String::from_utf8_lossy(symbol)))?;
    let pointer = unsafe { function() };
    if pointer.is_null() {
        return Err(format!(
            "{:?} returned null",
            String::from_utf8_lossy(symbol)
        ));
    }
    Ok(unsafe { CStr::from_ptr(pointer) }.to_string_lossy().into_owned())
}

/// A string the plugin allocated for the caller: copy it, then hand the buffer
/// back through the plugin's own deallocator. A plugin that exports no free
/// symbol leaks the buffer, and that is said out loud rather than believed.
unsafe fn take_string(pointer: *mut c_char, free: Option<unsafe extern "C" fn(*mut c_char)>) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(pointer) }.to_string_lossy().into_owned();
    match free {
        Some(free) => unsafe { free(pointer) },
        None => log::warn!(
            "zos: a plugin returned a string but exports no zos_plugin_free_string; buffer leaked"
        ),
    }
    text
}

/// The host as a JSON object: what `GET /zos` answers.
impl Zos {
    pub fn to_json(&self) -> Value {
        let plugins: Vec<Value> = self
            .list()
            .into_iter()
            .map(|(name, version, description, path, operations)| {
                serde_json::json!({
                    "name": name,
                    "version": version,
                    "description": description,
                    "path": path.display().to_string(),
                    "operations": operations,
                })
            })
            .collect();
        let refused: Vec<Value> = self
            .refusals()
            .iter()
            .map(|refusal| {
                serde_json::json!({ "entry": refusal.entry, "reason": refusal.reason })
            })
            .collect();
        let mut view = serde_json::json!({
            "registry": self.registry().display().to_string(),
            "plugins": plugins,
            "refused": refused,
        });
        if let Some(note) = self.note() {
            view["note"] = Value::String(note.to_string());
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_manifest_with_signatures_yields_bare_operation_names() {
        let manifest = manifest(
            r#"{"ffi_exports": {
                "lifecycle": ["zos_plugin_name", "zos_plugin_init",
                              "zos_plugin_invoke(handle: *mut c_void, op: *const c_char, json: *const c_char) -> *mut c_char",
                              "zos_plugin_destroy"],
                "memory": ["zos_plugin_free_string(s: *mut c_char)"],
                "portd": ["portd_health() -> *mut c_char", "portd_ports() -> *mut c_char"]
            }}"#,
        );
        assert_eq!(operations(&manifest), ["portd_health", "portd_ports"]);
    }

    #[test]
    fn a_manifest_that_names_nothing_yields_no_operations() {
        assert!(operations(&manifest(r#"{"name": "x"}"#)).is_empty());
        assert!(operations(&manifest(r#"{"ffi_exports": {"lifecycle": ["zos_plugin_name"]}}"#)).is_empty());
    }

    /// A registry entry for a plugin that was never built is a refusal with the
    /// path in it, not a plugin that fails on its first call.
    #[test]
    fn an_unbuilt_plugin_is_refused_with_its_path() {
        let dir = std::env::temp_dir().join(format!("zos-registry-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest_path = dir.join("manifest.json");
        std::fs::write(
            &manifest_path,
            r#"{"ffi_exports": {"ops": ["thing_do() -> *mut c_char"]}}"#,
        )
        .unwrap();
        let registry_path = dir.join("registry.json");
        std::fs::write(
            &registry_path,
            serde_json::json!([{
                "name": "thing",
                "type": "ffi",
                "manifest": manifest_path.display().to_string(),
                "binary": "libthing_missing.so",
            }])
            .to_string(),
        )
        .unwrap();

        let host = Zos::load(&registry_path);
        assert!(host.is_empty());
        assert_eq!(host.refusals().len(), 1);
        let refusal = &host.refusals()[0];
        assert_eq!(refusal.entry, "thing");
        // Resolved against the manifest's directory, and said so.
        assert!(refusal.reason.contains("libthing_missing.so"), "{refusal:?}");
        assert!(refusal.reason.contains("is not built"), "{refusal:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_registry_is_a_note_and_no_plugins() {
        let host = Zos::load(Path::new("/nonexistent/zos-plugin-registry.json"));
        assert!(host.is_empty());
        assert!(host.refusals().is_empty());
        assert!(host.note().unwrap().contains("no registry"));
    }

    /// The one test that can only pass on a host that built a plugin: the
    /// registry is the machine's, and a pastebin that hosts portd has to be
    /// able to call it.
    #[test]
    fn a_registry_entry_loads_and_answers() {
        let host = Zos::from_env();
        if host.publisher("portd_health").is_none() {
            eprintln!("skipped: no portd plugin built on this host");
            return;
        }
        let answer = host.invoke_operation("portd_health", "").unwrap();
        let parsed: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(parsed["ok"], true);
        assert!(parsed["portd"]["source"].is_string(), "{answer}");
    }
}
