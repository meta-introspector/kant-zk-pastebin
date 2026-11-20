//! The door as a wasm module: the frame, without the IO.
//!
//! `door-core` knows how to fetch a page over a socket and how to ask a browser
//! for its dump; a wasm sandbox has neither, and giving the module a copy of the
//! HTTP client would be two fetchers to keep in step. So this crate exports only
//! the part worth sharing — laying a page's text out into a `cols`x`rows` frame —
//! and the host does the IO: `scripts/door-wasm.mjs` fetches (or reads a file)
//! and hands the bytes in.
//!
//! Three functions over linear memory:
//!
//! * `door_alloc(len) -> ptr` — a buffer for the host to write into.
//! * `door_free(ptr, len)` — give a buffer back.
//! * `door_render(spec, spec_len, page, page_len) -> ptr` — the frame, as an
//!   8-byte little-endian length followed by that many bytes of UTF-8; free it
//!   with `door_free(ptr, 8 + len)`. (A pointer, not a packed pointer/length:
//!   the same module built natively has 64-bit pointers, and packing would
//!   truncate them.)
//!
//! The spec is the route's own query, one `key=value` per line (`url=/tiles`,
//! `from=20`, `cols=100`, plus `origin=` and `content-type=` for the host's
//! sake). Parsed by `door_core::Spec::from_query`, so a door drawn by
//! `?url=/tiles&from=20` and a door drawn here from those two lines cannot come
//! out different.

use std::alloc::{alloc, handle_alloc_error, dealloc, Layout};
use std::slice;

use door_core::{compose, compose_error, page_text, Renderer, Spec};

/// Where a relative `url=` points when the host names no origin.
const FALLBACK_ORIGIN: &str = "http://127.0.0.1:8090";

/// A buffer of `len` bytes for the host to fill in.
#[no_mangle]
pub extern "C" fn door_alloc(len: usize) -> *mut u8 {
    let len = len.max(1);
    // SAFETY: align 1 has no invalid size.
    let layout = unsafe { Layout::from_size_align_unchecked(len, 1) };
    // SAFETY: `layout` came from `from_size_align_unchecked` with a non-zero
    // size, which is the contract `alloc` asks for.
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        handle_alloc_error(layout);
    }
    ptr
}

/// Give a buffer back. `len` must be the length it was allocated with.
#[no_mangle]
pub extern "C" fn door_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    // SAFETY: the caller passes back a pointer and length from `door_alloc` or
    // `door_render`; both allocated `len` bytes with align 1, which is the
    // layout rebuilt here.
    unsafe {
        dealloc(ptr, Layout::from_size_align_unchecked(len, 1));
    }
}

/// Render the door. Returns a pointer to `8 + len` bytes: a little-endian
/// `u64` length, then the frame's UTF-8. Free it with `door_free(ptr, 8 + len)`.
#[no_mangle]
pub extern "C" fn door_render(
    spec_ptr: *const u8,
    spec_len: usize,
    page_ptr: *const u8,
    page_len: usize,
) -> *mut u8 {
    // SAFETY: the host hands pointers into this module's own memory, with the
    // lengths it allocated them with.
    let spec_bytes = if spec_len == 0 {
        &[][..]
    } else {
        unsafe { slice::from_raw_parts(spec_ptr, spec_len) }
    };
    let page: &[u8] = if page_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(page_ptr, page_len) }
    };

    let lines = spec_lines(spec_bytes);
    let field = |name: &str| {
        lines
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let origin = field("origin").unwrap_or_else(|| FALLBACK_ORIGIN.to_string());
    let mut spec = Spec::from_query(&lines, &origin, None);
    if field("renderer").is_none() {
        spec.renderer = Renderer::Source;
    }
    let content_type = field("content-type").unwrap_or_else(|| guess_type(page));
    let url = spec.url();

    let door = if page.is_empty() {
        compose_error(
            &spec,
            url,
            "the wasm door draws a page it is given, and no page text arrived (the host fetches or reads it)",
            0,
        )
    } else if spec.renderer == Renderer::Browser {
        compose_error(
            &spec,
            url,
            "the wasm door has no browser to ask; pass renderer=source and let the host hand over the page",
            0,
        )
    } else {
        let text = page_text(&content_type, page);
        compose(&spec, url, &text, 0)
    };
    put(door.text().into_bytes())
}

/// The spec as `(key, value)` pairs: one per line, `#` comments and blank lines
/// skipped, split on the first `=`, both sides trimmed.
fn spec_lines(bytes: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        .collect()
}

/// A content type for a body nobody labelled: the same question the socket
/// renderer answers with the server's header, guessed from the first bytes.
fn guess_type(page: &[u8]) -> String {
    let head = String::from_utf8_lossy(&page[..page.len().min(512)]).to_string();
    let head = head.trim_start().to_ascii_lowercase();
    if head.starts_with("<!doctype html") || head.starts_with("<html") || head.contains("<body") {
        "text/html".to_string()
    } else {
        "text/plain".to_string()
    }
}

/// Move the frame into the module's heap, length first: `[u64 len][bytes]`.
/// A boxed slice so the length the host is told is the allocation's own length
/// — a `Vec`'s capacity slack would make the `door_free` layout a lie.
fn put(bytes: Vec<u8>) -> *mut u8 {
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&bytes);
    let boxed: Box<[u8]> = out.into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render and read the frame back the way a host does: length prefix, then
    /// that many bytes, then free the whole allocation.
    fn render(spec: &[u8], page: &[u8]) -> String {
        let page_ptr = if page.is_empty() {
            std::ptr::null()
        } else {
            page.as_ptr()
        };
        let ptr = door_render(spec.as_ptr(), spec.len(), page_ptr, page.len());
        assert!(!ptr.is_null());
        // The buffer is only byte-aligned, so read the prefix unaligned.
        let len = unsafe { std::ptr::read_unaligned(ptr as *const u64) } as usize;
        let frame = unsafe {
            String::from_utf8_lossy(slice::from_raw_parts(ptr.add(8), len)).to_string()
        };
        door_free(ptr, 8 + len);
        frame
    }

    #[test]
    fn a_spec_is_one_key_value_per_line() {
        let pairs = spec_lines(b"# a door\nurl=/tiles\nfrom=20\n\norigin=http://host:1\n");
        assert_eq!(
            pairs,
            vec![
                ("url".to_string(), "/tiles".to_string()),
                ("from".to_string(), "20".to_string()),
                ("origin".to_string(), "http://host:1".to_string()),
            ]
        );
    }

    #[test]
    fn the_module_draws_the_frame_from_bytes_it_is_given() {
        let frame = render(
            b"url=/tiles\ncols=40\nrows=8\norigin=http://here:8090\n",
            b"# tiles\n\nipld_query_tile\nnora\nobscura_door\n",
        );
        let rows: Vec<&str> = frame.lines().collect();
        assert_eq!(rows.len(), 8);
        assert!(rows.iter().all(|row| row.chars().count() == 40), "{frame}");
        assert!(frame.contains("tiles"), "{frame}");
        assert!(frame.contains("obscura_door"), "{frame}");
    }

    #[test]
    fn no_page_is_a_door_with_one_sentence_not_a_blank_module() {
        let frame = render(b"url=/tiles\ncols=100\nrows=6\n", b"");
        assert!(frame.contains("no page text arrived"), "{frame}");
    }

    #[test]
    fn a_browser_door_says_the_module_has_no_browser() {
        let frame = render(b"url=/tiles\nrenderer=browser\n", b"# tiles\n");
        assert!(frame.contains("has no browser"), "{frame}");
    }

    #[test]
    fn html_is_reduced_but_plain_text_is_not_guessed_away() {
        assert_eq!(guess_type(b"<!doctype html><h1>x</h1>"), "text/html");
        assert_eq!(guess_type(b"# x\n"), "text/plain");
    }
}
