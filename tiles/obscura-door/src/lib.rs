//! Obscura door — the tile plugin behind the door rendering system.
//!
//! The pastebin loads a `.so` that exports `tile_ping`, `tile_render` (and
//! optionally `tile_render_meta`) plus `tile_free_result`; this is that `.so`.
//! It has one job: turn the paste's door spec into a frame.
//!
//! The rendering itself is `door-core`, the same crate the server's `/door`
//! route uses. This file is only the ABI: read the paste, read the paste's URL,
//! build a spec, render, answer with JSON. Keeping it this thin is the point —
//! a door drawn by a plugin and a door drawn by the server are the same door.
//!
//! A paste names its page with `URL:` and its window with `Door:` (default
//! 80×20, the terminal a BBS caller was given). `Renderer: source` asks for the
//! plain-HTTP renderer instead of the browser; a paste with no `URL:` shows the
//! chroot activity tile, which is what this door was first written for.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

/// The page a door shows when the paste names none. Deliberately not the
/// containing paste: a paste that rendered itself through its own door would
/// fetch itself forever.
const DEFAULT_TARGET: &str = "/tile/plugin/chroot_activity";

/// Origin used when the paste's own URL cannot supply one (no
/// `tile_render_meta` caller, or a URL with no authority).
const FALLBACK_ORIGIN: &str = "http://127.0.0.1:18090";

// ---------------------------------------------------------------------------
// The tile ABI
// ---------------------------------------------------------------------------

/// A loaded tile is alive if ping returns 1. The pastebin refuses to register
/// a `.so` that does not answer.
#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

/// One-string entry point: the paste's own content, exactly as the older tiles
/// take it.
#[no_mangle]
pub unsafe extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    render_to_c(input, std::ptr::null())
}

/// Entry point with the paste's metadata: the door needs the paste's own URL to
/// know which server it is drawing and which paste it must not fetch.
#[no_mangle]
pub unsafe extern "C" fn tile_render_meta(
    input: *const c_char,
    meta: *const c_char,
) -> *mut c_char {
    render_to_c(input, meta)
}

#[no_mangle]
pub unsafe extern "C" fn tile_free_result(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

unsafe fn render_to_c(input: *const c_char, meta: *const c_char) -> *mut c_char {
    let content = if input.is_null() {
        String::new()
    } else {
        CStr::from_ptr(input).to_string_lossy().to_string()
    };
    let meta_json = if meta.is_null() {
        String::new()
    } else {
        CStr::from_ptr(meta).to_string_lossy().to_string()
    };
    let result = render(&content, &meta_json);
    CString::new(result)
        .unwrap_or_else(|_| CString::new(r#"{"error":"result contained a NUL"}"#).unwrap())
        .into_raw()
}

// ---------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------

/// The tile's answer, as the JSON object the pastebin reads: `html` is the
/// card, and the rest is meta the page prints under it.
fn render(content: &str, meta_json: &str) -> String {
    let meta: serde_json::Value =
        serde_json::from_str(meta_json).unwrap_or(serde_json::Value::Null);
    let paste = meta
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let origin = meta
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(door_core::origin_of)
        .unwrap_or_else(|| FALLBACK_ORIGIN.to_string());

    let spec = door_core::Spec::from_fields(content, &origin, paste, DEFAULT_TARGET);
    let door = door_core::render(&spec);

    serde_json::json!({
        "html": door.html(),
        "door": format!("{}x{}", door.cols, door.rows),
        "url": door.url,
        "renderer": door.renderer(),
        "took_ms": door.took_ms.to_string(),
        "lines": door.lines.to_string(),
        "error": door.error.clone().unwrap_or_default(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plugin_answers_a_ping() {
        assert_eq!(tile_ping(), 1);
    }

    #[test]
    fn a_paste_gets_a_door_card_and_its_meta() {
        let meta = r#"{"id":"p2","url":"http://127.0.0.1:18090/paste/p2"}"#;
        // Point at something that is not there; the door must still answer, and
        // its card must still be a frame.
        std::env::set_var("OBSCURA_BIN", "/nonexistent/obscura-for-tests");
        let out = render("URL: /tile/plugin/org_tile\nDoor: 90x24\n", meta);
        std::env::remove_var("OBSCURA_BIN");

        let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(answer["door"], "90x24");
        assert_eq!(answer["renderer"], "obscura");
        assert_eq!(answer["url"], "http://127.0.0.1:18090/tile/plugin/org_tile");
        assert!(answer["error"].as_str().unwrap().contains("no obscura at"));
        let html = answer["html"].as_str().unwrap();
        assert!(html.contains("ascii-door"), "{html}");
        assert!(html.contains("door could not open"), "{html}");
    }

    #[test]
    fn a_paste_with_no_url_shows_the_activity_tile() {
        let out = render("just prose\n", "");
        let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(answer["url"], format!("{FALLBACK_ORIGIN}{DEFAULT_TARGET}"));
    }

    #[test]
    fn a_door_refuses_the_paste_that_contains_it() {
        let meta = r#"{"id":"p1","url":"http://127.0.0.1:18090/paste/p1"}"#;
        let out = render("URL: /paste/p1\n", meta);
        assert!(out.contains("cannot render the paste that contains it"), "{out}");
    }
}
