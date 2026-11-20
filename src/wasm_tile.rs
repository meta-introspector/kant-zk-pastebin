//! Running a tile's wasm artifact.
//!
//! The tile ABI is two strings in, one string out, and it crosses the module
//! boundary only because the tile exports an allocator. A pointer from the host
//! means nothing inside the module's linear memory, so the host asks the tile
//! for a buffer (`tile_alloc`), writes the NUL-terminated input at that offset,
//! and calls `tile_render` with it — the same call the dlopen'd loader makes,
//! with a pointer the callee can actually dereference.
//!
//! Nothing else is wired up on purpose: a tile is a function of its input, so a
//! module that asks for a host (WASI, files, clocks) is refused by name instead
//! of being half-provided.

use std::path::Path;
use wasmtime::{Config, Engine, Func, Linker, Memory, Module, Store, Val};

const ALLOC: &str = "tile_alloc";
const DEALLOC: &str = "tile_dealloc";
const RENDER: &str = "tile_render";
const RENDER_META: &str = "tile_render_meta";
const FREE: &str = "tile_free_result";

/// Enough fuel for a large document, little enough that a tile that loops is
/// stopped rather than holding the request open.
const FUEL: u64 = 2_000_000_000;

fn engine() -> Result<Engine, String> {
    let mut config = Config::new();
    config.consume_fuel(true);
    Engine::new(&config).map_err(|e| format!("wasm engine: {}", e))
}

/// Call a wasm function taking `args` i32s and returning one i32.
fn call_i32(store: &mut Store<()>, func: &Func, args: &[u32], what: &str) -> Result<u32, String> {
    let params: Vec<Val> = args.iter().map(|a| Val::I32(*a as i32)).collect();
    let mut results = [Val::I32(0)];
    func.call(store, &params, &mut results)
        .map_err(|e| format!("{}: {}", what, e))?;
    match results[0] {
        Val::I32(v) => Ok(v as u32),
        _ => Err(format!("{}: returned a non-i32", what)),
    }
}

/// The NUL-terminated string at `ptr` in the module's memory.
fn read_cstr(memory: &Memory, store: &Store<()>, ptr: u32, what: &str) -> Result<String, String> {
    let data = memory.data(store);
    let start = ptr as usize;
    if start >= data.len() {
        return Err(format!("{}: offset {} is outside memory", what, start));
    }
    let rest = &data[start..];
    let end = rest
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| format!("{}: unterminated string at {}", what, start))?;
    String::from_utf8(rest[..end].to_vec()).map_err(|e| format!("{}: not UTF-8: {}", what, e))
}

/// Render one paste through a tile's wasm artifact, returning the tile's JSON.
pub(crate) fn render(path: &Path, input: &str, meta: &str) -> Result<String, String> {
    let engine = engine()?;
    let module = Module::from_file(&engine, path)
        .map_err(|e| format!("wasm module {}: {}", path.display(), e))?;

    // A tile is handed its input; it is not given a host. Saying which import
    // was wanted is more useful than a link failure.
    let imports: Vec<String> = module
        .imports()
        .map(|i| format!("{}::{}", i.module(), i.name()))
        .collect();
    if !imports.is_empty() {
        return Err(format!(
            "wasm tile {} imports {}, which this host does not provide",
            path.display(),
            imports.join(", ")
        ));
    }

    let mut store = Store::new(&engine, ());
    store
        .set_fuel(FUEL)
        .map_err(|e| format!("wasm fuel: {}", e))?;
    let linker = Linker::new(&engine);
    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| format!("wasm instantiate {}: {}", path.display(), e))?;

    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| format!("wasm tile {} exports no memory", path.display()))?;
    let alloc = instance.get_func(&mut store, ALLOC).ok_or_else(|| {
        format!(
            "wasm tile {} exports no {}, so the host cannot place the input in its memory",
            path.display(),
            ALLOC
        )
    })?;
    let render = instance
        .get_func(&mut store, RENDER)
        .ok_or_else(|| format!("wasm tile {} exports no {}", path.display(), RENDER))?;

    // The input, terminator included, in the tile's own memory.
    let len = input.len() as u32 + 1;
    let input_ptr = call_i32(&mut store, &alloc, &[len], ALLOC)?;
    let mut bytes = input.as_bytes().to_vec();
    bytes.push(0);
    memory
        .write(&mut store, input_ptr as usize, &bytes)
        .map_err(|e| format!("wasm write input: {}", e))?;

    // The header is offered, not imposed: a tile that exports
    // `tile_render_meta` gets it as a second argument, exactly as native tiles
    // do, and one that does not keeps the one-string entry point it was built
    // for.
    let result_ptr = match instance.get_func(&mut store, RENDER_META) {
        Some(render_meta) => {
            let meta_len = meta.len() as u32 + 1;
            let meta_ptr = call_i32(&mut store, &alloc, &[meta_len], ALLOC)?;
            let mut meta_bytes = meta.as_bytes().to_vec();
            meta_bytes.push(0);
            memory
                .write(&mut store, meta_ptr as usize, &meta_bytes)
                .map_err(|e| format!("wasm write meta: {}", e))?;
            let out = call_i32(&mut store, &render_meta, &[input_ptr, meta_ptr], RENDER_META)?;
            if let Some(dealloc) = instance.get_func(&mut store, DEALLOC) {
                let _ = call_void(&mut store, &dealloc, &[meta_ptr, meta_len], DEALLOC);
            }
            out
        }
        None => call_i32(&mut store, &render, &[input_ptr], RENDER)?,
    };
    if result_ptr == 0 {
        return Err(format!("{} returned null", RENDER));
    }

    let result = read_cstr(&memory, &store, result_ptr, RENDER)?;

    // Both sides of the ABI are the tile's to free; the pointers are offsets
    // into its memory, not allocations of ours.
    if let Some(free) = instance.get_func(&mut store, FREE) {
        let _ = call_void(&mut store, &free, &[result_ptr], FREE);
    }
    if let Some(dealloc) = instance.get_func(&mut store, DEALLOC) {
        let _ = call_void(&mut store, &dealloc, &[input_ptr, len], DEALLOC);
    }

    Ok(result)
}

/// Call a wasm function taking i32s and returning nothing.
fn call_void(store: &mut Store<()>, func: &Func, args: &[u32], what: &str) -> Result<(), String> {
    let params: Vec<Val> = args.iter().map(|a| Val::I32(*a as i32)).collect();
    func.call(store, &params, &mut []).map_err(|e| format!("{}: {}", what, e))
}

#[cfg(test)]
mod tests {
    use super::render;
    use std::path::PathBuf;

    /// A file the host can point at, so the error paths are exercised without a
    /// real tile artifact.
    fn artifact(bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kant-wasm-test-{}-{}.wasm",
            std::process::id(),
            bytes.len()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_module_with_no_memory_is_refused_by_name() {
        // The smallest valid module: the header and nothing else.
        let path = artifact(b"\0asm\x01\0\0\0");
        let err = render(&path, "* one\n", "{}").unwrap_err();
        assert!(err.contains("exports no memory"), "{}", err);
    }

    #[test]
    fn a_file_that_is_not_a_module_says_which_file() {
        let path = artifact(b"this is not wasm");
        let err = render(&path, "", "{}").unwrap_err();
        assert!(err.contains("wasm module"), "{}", err);
        assert!(err.contains(&path.display().to_string()), "{}", err);
    }
}
