//! gallery-tile — the `/gallery` page as a zos tile.
//!
//! The same file the host renders its page from, `src/gallery_cards.rs`, is
//! compiled into this crate with `#[path]`: the cards, the filter parser and the
//! `@gallery` marker are one source, so a `.so` cannot show a gallery that the
//! page does not.
//!
//! One `tile_render` answers two shapes of input, because the host calls a
//! TILES_DIR tile from two places:
//!
//!   - a `kant-tile/1` request (`{"mount": "gallery", "path": "", "query": …}`)
//!     is the mount at `GET /tile/gallery?time=week&cat=svg`; the answer is the
//!     whole page, `{"status", "content_type", "body"}`.
//!   - anything else is a paste body, which is what `/plugin/gallery/<id>`
//!     passes: the answer is the tile card plus the counts, in the map the
//!     built-in plugin returns, so that endpoint keeps answering the same keys.
//!
//! Read-only: two directories are listed and nothing is written. `UUCP_SPOOL`
//! and `NFT_DIR` are read from this process's environment, exactly as the page
//! reads them — a TILES_DIR tile runs in-process unless `TILE_CHROOTS` isolates
//! it.

#[path = "../../../src/gallery_cards.rs"]
mod cards;

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic;

// ---------------------------------------------------------------------------
// The tile ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    let text = if input.is_null() {
        String::new()
    } else {
        match unsafe { CStr::from_ptr(input) }.to_str() {
            Ok(text) => text.to_string(),
            Err(_) => String::new(),
        }
    };

    let answer = panic::catch_unwind(|| render(&text))
        .unwrap_or_else(|_| error(500, "gallery dropped the spool"));

    let answer = serde_json::to_string(&answer).unwrap_or_else(|_| {
        "{\"status\":500,\"content_type\":\"text/plain; charset=utf-8\",\"body\":\"serialise failed\\n\"}"
            .to_string()
    });

    // A NUL byte cannot travel through the C string; the JSON never contains a
    // raw one, but a path in it could.
    CString::new(answer.replace('\0', ""))
        .map(|owned| owned.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn tile_free_result(pointer: *mut c_char) {
    if !pointer.is_null() {
        drop(CString::from_raw(pointer));
    }
}

// ---------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------

fn error(status: u16, message: &str) -> serde_json::Value {
    serde_json::json!({
        "status": status.to_string(),
        "content_type": "text/plain; charset=utf-8",
        "body": format!("{message}\n"),
    })
}

fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

fn query_str<'a>(request: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    request
        .get("query")
        .and_then(|q| q.get(key))
        .and_then(|v| v.as_str())
}

fn render(text: &str) -> serde_json::Value {
    // A mount request is an object with a `mount` and a `path`; a paste body is
    // text and (being a marker) not JSON at all. Parsing first means a paste
    // whose body happens to be a JSON object still renders as a paste.
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) {
        if parsed.get("mount").is_some() {
            return mount_render(&parsed);
        }
    }
    plugin_render(text)
}

/// `GET /tile/gallery?time=…&cat=…` — the page, for a mount or a nested
/// `<kant-tile name="gallery">`.
fn mount_render(request: &serde_json::Value) -> serde_json::Value {
    let base_path = base_path();
    let time = query_str(request, "time").unwrap_or("all");
    let cat = query_str(request, "cat").unwrap_or("all");
    serde_json::json!({
        "status": "200",
        "content_type": "text/html; charset=utf-8",
        "body": cards::render_page(&base_path, time, cat),
    })
}

/// `POST /plugin/gallery/<id>` — the map the built-in plugin returns, so a
/// caller that worked against the built-in keeps working against the `.so`.
fn plugin_render(text: &str) -> serde_json::Value {
    let base_path = base_path();
    let (time, cat) = cards::filters(text);
    let (html, entities, files) = cards::render_tile("", &base_path, text);
    // The ABI hands the tile the paste's *body*, not its id, so the card cannot
    // name the paste it came from; drop the empty attribute rather than emit
    // `data-paste=""`.
    let html = html.replace(" data-paste=\"\"", "");
    serde_json::json!({
        "status": "200",
        "content_type": "text/html; charset=utf-8",
        "body": html,
        "html": html,
        "is_gallery": cards::is_gallery(text).to_string(),
        "time": time,
        "cat": cat,
        "entities": entities.to_string(),
        "files": files.to_string(),
    })
}
