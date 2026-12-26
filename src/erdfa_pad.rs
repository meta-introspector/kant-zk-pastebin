//! The eRDFa Pad page, embedded in the pastebin binary.
//!
//! The page is the Sneakernet encoder/decoder from
//! `erdfa-clean/wasm/index.html`, with the Stego Meme section used by gallery
//! cards and a Mint action wired to `/gallery/mint`.

use actix_web::{web, HttpResponse};

const PAD_HTML: &str = include_str!("../web/erdfa_pad.html");
const WASM_JS: &str = include_str!("../web/erdfa_wasm.js");
const WASM_BG: &[u8] = include_bytes!("../web/erdfa_wasm_bg.wasm");

pub async fn pad_page() -> HttpResponse {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .insert_header(("Cache-Control", "no-cache"))
        .body(PAD_HTML)
}

pub async fn pad_asset(path: web::Path<String>) -> HttpResponse {
    match path.into_inner().as_str() {
        "erdfa_wasm.js" => HttpResponse::Ok()
            .content_type("application/javascript; charset=utf-8")
            .insert_header(("Cache-Control", "public, max-age=3600"))
            .body(WASM_JS),
        "erdfa_wasm_bg.wasm" => HttpResponse::Ok()
            .content_type("application/wasm")
            .insert_header(("Cache-Control", "public, max-age=3600"))
            .body(WASM_BG),
        _ => HttpResponse::NotFound().body("asset not found"),
    }
}
