//! The gallery's actix handlers. The cards themselves — and the filter links,
//! the `@gallery` marker and the tile — live in `crate::gallery_cards`, which
//! `tiles/gallery-tile` compiles too, so `/gallery`, the inline tile and the
//! `gallery` cdylib render from one file.

use actix_web::{web, HttpResponse, Result};
use std::{collections::HashMap, env, fs, path::PathBuf};

fn find_in_dir(dir: &str, id: &str, requested_ext: &str) -> Option<PathBuf> {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();

    if requested_ext.is_empty() {
        if let Some(gif) = entries.iter().find(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
            name.ends_with(".gif") && stem.ends_with(&format!("_{}", id))
                && !name.ends_with(".cid") && !name.ends_with(".meta")
        }).cloned() {
            return Some(gif);
        }
    }

    let mut matches: Vec<_> = entries
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
            stem == id && !name.ends_with(".cid") && !name.ends_with(".meta")
                && name.ends_with(requested_ext)
        })
        .cloned()
        .collect();
    if !matches.is_empty() {
        return matches.into_iter().next();
    }

    entries.into_iter().find(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
        stem.ends_with(&format!("_{}", id)) && !name.ends_with(".cid") && !name.ends_with(".meta")
            && name.ends_with(requested_ext)
    })
}

/// GET /render/{filename} - Serve a render file from svg2anim-results
pub async fn render_file(path: web::Path<String>) -> Result<HttpResponse> {
    let filename = path.into_inner();
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let results_dir = format!("{}/svg2anim-results", uucp_dir);
    let file_path = format!("{}/{}", results_dir, filename);

    let data = fs::read(&file_path)
        .map_err(|_| actix_web::error::ErrorNotFound("render not found"))?;

    let ext = std::path::Path::new(&filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");

    let mime = match ext {
        "png" => "image/png",
        "gif" => "image/gif",
        _ => return Ok(HttpResponse::Ok().content_type(mime_guess::from_ext(ext).first_or_octet_stream().to_string()).body(data)),
    };

    Ok(HttpResponse::Ok().content_type(mime.to_string()).body(data))
}

/// GET /gallery — NFT enrichments and uploaded media, filtered by `time` and
/// `cat`. Unknown values are `all` (see `gallery_cards::filters`).
pub async fn gallery(query: web::Query<HashMap<String, String>>) -> Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let time = query.get("time").map(|s| s.as_str()).unwrap_or("all");
    let cat = query.get("cat").map(|s| s.as_str()).unwrap_or("all");

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(crate::gallery_cards::render_page(&base_path, time, cat)))
}
