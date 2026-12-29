// tiles-control — control-panel tile for the ZOS pastebin
// Exports the three required C-ABI symbols: tile_ping, tile_render, tile_free_result
// When rendered, the tile returns a JSON result whose "html" field is the control
// panel page (the same HTML as scripts/tiles-control.html).

use std::ffi::CString;
use std::os::raw::c_char;

// The static HTML page we want to serve.
const HTML: &str = include_str!("../html/control.html");

/// ---------------------------------------------------------------------
//  tile_ping – the loader calls this to verify the library is alive.
#[no_mangle]
pub unsafe extern "C" fn tile_ping() -> i32 {
    1
}

/// ---------------------------------------------------------------------
//  tile_render – returns a pointer to a C‑string holding a JSON object
/// with keys: html, title, status.
#[no_mangle]
pub unsafe extern "C" fn tile_render(_input: *const c_char) -> *mut c_char {
    // Build the JSON result using serde_json (dependency available in Cargo.toml)
    let result = serde_json::json!({
        "html": HTML,
        "title": "ZOS Tile Control Panel",
        "status": "ready"
    })
    .to_string();
    // Convert the JSON string into a CString; the caller will free it later.
    match CString::new(result) {
        Ok(cs) => cs.into_raw(),
        Err(e) => {
            // Should not happen because JSON strings don't contain NUL bytes.
            // If it does, return a static empty string.
            static EMPTY: &[u8] = b"{}";
            let cs: CString = CString::new(serde_json::json!({"error": e.to_string()}).to_string()).unwrap();
            cs.into_raw()
        }
    }
}

/// ---------------------------------------------------------------------
//  tile_free_result – free the pointer returned by tile_render.
#[no_mangle]
pub unsafe extern "C" fn tile_free_result(ptr: *mut c_char) {
    drop(CString::from_raw(ptr));
}
