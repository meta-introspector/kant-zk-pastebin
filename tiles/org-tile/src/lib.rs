// org-tile — Render org-mode content to HTML
// Uses orgize 0.10 native Rust parser (no subprocess)
// Exports C-ABI functions for dynamic loading: tile_render(), tile_render_meta(),
// tile_free_result(), tile_ping()

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

/// One field of the paste's header, by name, ignoring case — the header is
/// written by hand, so `Author:` and `author:` are the same field.
fn paste_field<'a>(meta: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    meta.get("fields")?
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.as_str())
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

/// A non-empty string field of the paste metadata.
fn paste_str<'a>(meta: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    meta.get(key)
        .and_then(|v| v.as_str())
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

/// Render org-mode content to HTML + metadata JSON.
///
/// `content` is the org text. `meta` is the paste's own header, when the host
/// passed one (`tile_render_meta`); it is what the document does not say
/// itself — a paste is titled in its header, not in a `#+TITLE:` line.
///
/// Output: JSON string {
///   "html": "<div class=\"org-content\">...",
///   "title": "Document Title",
///   "headlines": [{"level":1,"title":"Section 1"}],
///   "meta": {"title":"...", "author":"...", "date":"...", "tags":[...]},
///   "paste": {"id":"...", "url":"..."}   // only when a header was passed
/// }
fn render_org(content: &str, meta: Option<&serde_json::Value>) -> Result<String, String> {
    // Parse org-mode text
    let org = orgize::Org::parse(content);

    // Convert to HTML using built-in html export
    let html_body = org.to_html();

    // Extract metadata from raw text
    let mut title = String::new();
    let mut author = String::new();
    let mut date = String::new();
    let mut tags: Vec<String> = Vec::new();

    for line in content.lines() {
        if let Some(val) = line.strip_prefix("#+TITLE:") {
            title = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("#+AUTHOR:") {
            author = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("#+DATE:") {
            date = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("#+FILETAGS:") {
            tags = val.split_whitespace().map(|s| s.trim().to_string()).collect();
        }
    }

    // Extract headline structure for navigation
    let doc = org.document();
    let mut headlines: Vec<serde_json::Value> = Vec::new();
    for hdl in doc.headlines() {
        let level = hdl.level();
        let raw_title = hdl.title_raw().trim().to_string();
        headlines.push(serde_json::json!({
            "level": level,
            "title": raw_title,
        }));
    }

    // The document's own keywords win where it states them; otherwise the
    // paste's header is what the document is called and how it is filed.
    if let Some(meta) = meta {
        if title.is_empty() {
            if let Some(t) = paste_str(meta, "title") {
                title = t.to_string();
            }
        }
        if author.is_empty() {
            if let Some(a) = paste_field(meta, "Author") {
                author = a.to_string();
            }
        }
        if date.is_empty() {
            if let Some(d) = paste_field(meta, "Date") {
                date = d.to_string();
            }
        }
        if tags.is_empty() {
            tags = meta
                .get("keywords")
                .and_then(|k| k.as_array())
                .map(|keys| {
                    keys.iter()
                        .filter_map(|k| k.as_str())
                        .map(|k| k.to_string())
                        .collect()
                })
                .unwrap_or_default();
        }
    }

    // Build result JSON
    let mut result = serde_json::json!({
        "html": format!("<div class=\"org-content\">{}</div>", html_body),
        "title": title,
        "headlines": headlines,
        "meta": {
            "title": title,
            "author": author,
            "date": date,
            "tags": tags,
        },
    });

    // Which paste this document came from: a card that outlives its page should
    // still say what it is a view of.
    if let Some(meta) = meta {
        let mut paste = serde_json::Map::new();
        for key in ["id", "url"] {
            if let Some(v) = paste_str(meta, key) {
                paste.insert(key.to_string(), serde_json::Value::String(v.to_string()));
            }
        }
        if !paste.is_empty() {
            result["paste"] = serde_json::Value::Object(paste);
        }
    }

    Ok(result.to_string())
}

// ── C-ABI exports for dynamic loading ─────────────────────────────

/// Render org-mode content. Returns JSON string (caller must free via free_org_result).
/// Input: null-terminated JSON string with "content" field, or raw org text.
#[no_mangle]
pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    if input.is_null() {
        let err = CString::new(r#"{"error":"null input"}"#).unwrap();
        return err.into_raw();
    }

    let c_str = unsafe { CStr::from_ptr(input) };
    let input_str = match c_str.to_str() {
        Ok(s) => s,
        Err(_) => {
            let err = CString::new(r#"{"error":"invalid UTF-8"}"#).unwrap();
            return err.into_raw();
        }
    };

    // A one-string caller may still hand us {"content": "..."}.
    let content_owned = match serde_json::from_str::<serde_json::Value>(input_str) {
        Ok(val) => val
            .get("content")
            .and_then(|c| c.as_str())
            .map(|c| c.to_string())
            .unwrap_or_else(|| input_str.to_string()),
        // If not JSON, treat the whole input as org content
        Err(_) => input_str.to_string(),
    };

    match render_org(&content_owned, None) {
        Ok(output) => CString::new(output).unwrap().into_raw(),
        Err(e) => CString::new(format!(r#"{{"error":"{}"}}"#, e))
            .unwrap()
            .into_raw(),
    }
}

/// Render org-mode content with the paste's header as data.
///
/// `content` is the document; `meta_json` is the host's `PasteMeta` JSON
/// (`{"id","url","title","keywords":[..],"fields":{..}}`). A title, author,
/// date or keyword the document states itself wins; the header fills in what
/// it leaves out, so the card is titled even when the org text never is.
/// An absent, empty or unparsable header renders exactly as `tile_render`.
#[no_mangle]
pub extern "C" fn tile_render_meta(
    content: *const c_char,
    meta_json: *const c_char,
) -> *mut c_char {
    if content.is_null() {
        let err = CString::new(r#"{"error":"null input"}"#).unwrap();
        return err.into_raw();
    }

    let c_str = unsafe { CStr::from_ptr(content) };
    let input_str = match c_str.to_str() {
        Ok(s) => s,
        Err(_) => {
            let err = CString::new(r#"{"error":"invalid UTF-8"}"#).unwrap();
            return err.into_raw();
        }
    };

    let meta = if meta_json.is_null() {
        None
    } else {
        unsafe { CStr::from_ptr(meta_json) }
            .to_str()
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
    };

    match render_org(input_str, meta.as_ref()) {
        Ok(output) => CString::new(output).unwrap().into_raw(),
        Err(e) => CString::new(format!(r#"{{"error":"{}"}}"#, e))
            .unwrap()
            .into_raw(),
    }
}

/// Hand the host a buffer inside this module's memory to write the input into.
///
/// A dlopen'd caller passes a pointer to its own stack, which is meaningless to
/// a wasm module: pointers are offsets into *this* module's linear memory. So a
/// tile that can be loaded as wasm exports an allocator, the host writes the
/// NUL-terminated input at the returned offset and calls `tile_render` with it.
/// `len` is the byte count including the terminator, so it is never zero and
/// the pointer is never the dangling empty-`Vec` one.
#[no_mangle]
pub extern "C" fn tile_alloc(len: usize) -> *mut u8 {
    let mut buf: Vec<u8> = Vec::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Give back a buffer from `tile_alloc`, once the host is done reading.
#[no_mangle]
pub extern "C" fn tile_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        unsafe {
            drop(Vec::from_raw_parts(ptr, 0, len));
        }
    }
}

/// Free memory allocated by render_org.
#[no_mangle]
pub extern "C" fn tile_free_result(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

/// Health check — returns 1 if tile is operational.
#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::render_org;
    use serde_json::json;

    fn meta() -> serde_json::Value {
        json!({
            "id": "rdf_mid",
            "url": "http://127.0.0.1:18090/paste/rdf_mid",
            "title": "graph in the middle",
            "keywords": ["rdfa", "nested"],
            "fields": {"Title": "graph in the middle", "Keywords": "rdfa, nested", "Author": "a paste"},
        })
    }

    #[test]
    fn the_documents_own_title_still_wins() {
        let out = render_org("#+TITLE: Own Title\n\n* one\n", Some(&meta())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["title"], json!("Own Title"));
    }

    #[test]
    fn an_untitled_document_takes_the_pastes_title() {
        let out = render_org("* one\n", Some(&meta())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["title"], json!("graph in the middle"));
        assert_eq!(v["meta"]["title"], json!("graph in the middle"));
        assert_eq!(v["meta"]["author"], json!("a paste"));
        assert_eq!(v["meta"]["tags"], json!(["rdfa", "nested"]));
        assert_eq!(v["paste"]["id"], json!("rdf_mid"));
    }

    #[test]
    fn the_documents_own_keywords_beat_the_header() {
        let out = render_org("#+FILETAGS: own tags\n", Some(&meta())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["meta"]["tags"], json!(["own", "tags"]));
    }

    #[test]
    fn without_a_header_rendering_is_unchanged() {
        let plain = render_org("* one\n", None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(v["title"], json!(""));
        assert!(v.get("paste").is_none());
        assert!(v["html"].as_str().unwrap().contains("<h1>one</h1>"));
    }

    #[test]
    fn the_header_cannot_inject_markup() {
        let mut m = meta();
        m["title"] = json!("<script>alert(1)</script>");
        let out = render_org("* one\n", Some(&m)).unwrap();
        // The title is data in the JSON, never spliced into the HTML the tile emits.
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(!v["html"].as_str().unwrap().contains("script"));
    }
}
