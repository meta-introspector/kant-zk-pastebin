// Upload file handler — split from 5895-line handlers.rs to avoid edit tool issues.
// Parses multipart/form-data manually (actix-multipart rejects MHT files with
// "Nested multipart is not supported").

use crate::handlers::capture_error_case;
use crate::handlers::{archive_name_title, clean_field, file_description, write_index_entry};
use crate::ipfs;
use crate::tagging;
use actix_web::{web, HttpRequest, HttpResponse, Result};
use chrono::Utc;
use log::{error, info};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, env, fs};

/// Split a `multipart/form-data` body into its (headers, data) parts, byte
/// for byte.
///
/// The body is never routed through `String::from_utf8_lossy` on its way to
/// storage: a gzip member, a PNG or an ELF file holds sequences that are not
/// UTF-8, and a lossy decode replaces each such byte with the three bytes of
/// `U+FFFD`. The stored file then no longer has the size or hash of the one
/// that was uploaded, nothing downstream can verify it, and a compressed
/// payload is gone for good — `1f ef bf bd 08 00` where `1f 8b 08 00` was.
fn multipart_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<(&'a [u8], &'a [u8])> {
    // Where each part's framed content begins and ends, as indices into
    // `body` — the body is never copied, so a 90 MB upload stays 90 MB.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let first = format!("--{}", boundary).into_bytes();
    let delim = format!("\r\n--{}", boundary).into_bytes();

    let mut pending = if body.starts_with(&first) {
        Some(first.len())
    } else {
        None
    };
    let mut at = 0;
    while let Some(found) = find_bytes(&body[at..], &delim) {
        let delimiter = at + found;
        if let Some(start) = pending {
            // The CRLF before the delimiter is framing, not data.
            spans.push((start, delimiter));
        }
        at = delimiter + delim.len();
        pending = Some(at);
    }
    if let Some(start) = pending {
        spans.push((start, body.len()));
    }

    let mut parts = Vec::new();
    for (start, end) in spans {
        let part = &body[start..end];
        // `--` right after a delimiter closes the body.
        if part.starts_with(b"--") {
            break;
        }
        // Skip the CRLF that follows the delimiter.
        let part = part.strip_prefix(b"\r\n").unwrap_or(part);
        if let Some(sep) = find_bytes(part, b"\r\n\r\n") {
            parts.push((&part[..sep], &part[sep + 4..]));
        }
    }
    parts
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// POST /upload - Upload file (multipart or raw body)
pub async fn upload_file(req: HttpRequest, body: web::Bytes) -> Result<HttpResponse> {
    let uucp_dir = env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    let ts = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let mut file_data: Vec<u8> = Vec::new();
    let mut orig_name = String::new();
    let mut user_title = String::new();
    let mut user_description = String::new();
    let mut content_text = String::new();

    // Parse multipart manually — actix-multipart streaming parser rejects
    // MHT files (internal multipart/* headers) with "Nested multipart".
    let ct = req
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if ct.starts_with("multipart/form-data") {
        let boundary = ct
            .split(';')
            .filter_map(|p| p.trim().strip_prefix("boundary=").map(|s| s.trim().to_string()))
            .next();

        if let Some(ref b) = boundary {
            for (hdr_bytes, dat) in multipart_parts(&body, b) {
                let hdr = String::from_utf8_lossy(hdr_bytes);
                let disp = hdr
                    .lines()
                    .find(|l| l.to_lowercase().contains("content-disposition"))
                    .unwrap_or("");
                let fname = disp
                    .split(';')
                    .filter_map(|s| {
                        s.trim()
                            .strip_prefix("name=\"")
                            .and_then(|s| s.strip_suffix('"'))
                    })
                    .next()
                    .unwrap_or("");
                let bts = dat.to_vec();
                match fname {
                    "file" => {
                        orig_name = disp
                            .split(';')
                            .filter_map(|s| {
                                s.trim()
                                    .strip_prefix("filename=\"")
                                    .and_then(|s| s.strip_suffix('"'))
                            })
                            .next()
                            .unwrap_or("upload")
                            .to_string();
                        file_data = bts;
                    }
                    "content" => content_text = String::from_utf8_lossy(&bts).to_string(),
                    "title" => user_title = clean_field(&String::from_utf8_lossy(&bts)),
                    "description" => {
                        user_description = clean_field(&String::from_utf8_lossy(&bts))
                    }
                    _ => {}
                }
            }
        } else {
            // Content-Type is multipart/form-data but has no boundary
            error!("[upload] missing boundary in multipart Content-Type: {}", ct);
            return Ok(HttpResponse::BadRequest().json(
                serde_json::json!({"error": "missing boundary in multipart Content-Type"}),
            ));
        }
    } else {
        // Not multipart — a JSON paste, or the file itself as the raw body.
        // A raw body is already the bytes the client sent; it is only read as
        // text when it parses as JSON with `content`.
        let bod = String::from_utf8_lossy(&body).to_string();
        let parsed = serde_json::from_str::<serde_json::Value>(&bod)
            .ok()
            .filter(|j| j.get("content").is_some());
        // Only a body that is not JSON at all is treated as the file: a JSON
        // document without `content` is still a request with nothing to store.
        let is_json = serde_json::from_str::<serde_json::Value>(&bod).is_ok();
        if parsed.is_none() && !is_json && !body.is_empty() {
            file_data = body.to_vec();
            orig_name = "upload.bin".to_string();
        }
        if let Some(j) = parsed {
            content_text = j
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            user_title = j
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            user_description = j
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }
    }

    if file_data.is_empty() && content_text.is_empty() {
        let resp = serde_json::json!({"error": "no file or content"});
        return Ok(HttpResponse::BadRequest().json(resp));
    }

    if file_data.is_empty() && !content_text.is_empty() {
        file_data = content_text.clone().into_bytes();
        orig_name = if user_title.is_empty() {
            "content.txt".to_string()
        } else {
            user_title.clone()
        };
    }

    let ext = orig_name.rsplit('.').next().unwrap_or("bin");
    let mime = if orig_name.to_lowercase().ends_with(".mth")
        || orig_name.to_lowercase().ends_with(".mht")
        || orig_name.to_lowercase().ends_with(".html")
    {
        "text/html"
            .parse::<mime_guess::Mime>()
            .unwrap_or_else(|_| mime_guess::from_ext(ext).first_or_octet_stream())
    } else {
        mime_guess::from_ext(ext).first_or_octet_stream()
    };
    let mime_str = mime.to_string();

    let save_title = if user_title.is_empty() {
        archive_name_title(&orig_name)
    } else {
        user_title.clone()
    };

    let save_slug = tagging::bounded_slug(&tagging::slugify(&save_title));
    let mut hasher = Sha256::new();
    hasher.update(&file_data);
    let hash = hasher.finalize();
    let local_cid = ipfs::cid_from_digest(&hash);
    let witness = hex::encode(&hash);
    // The content CID is part of the stored name, so nothing has to be written
    // beside the upload to say which content it holds.
    let filename = ipfs::stamp_cid_token(&format!("{}_{}.{}", ts, save_slug, ext), &local_cid);
    let id = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&filename)
        .to_string();
    let uucp = format!("{}/{}", uucp_dir, filename);

    if let Err(e) = fs::write(&uucp, &file_data) {
        error!("[upload] failed to write {}: {}", uucp, e);
        return Ok(HttpResponse::InternalServerError()
            .json(serde_json::json!({"error": format!("write failed: {}", e)})));
    }
    info!("[upload] saved file: {} ({} bytes)", uucp, file_data.len());

    let ipfs_cid = ipfs::ipfs_add_bytes(&file_data);

    let final_title = save_title.clone();
    let final_description = if user_description.is_empty() {
        file_description(&orig_name, &mime_str, file_data.len(), &file_data)
    } else {
        user_description.clone()
    };

    write_index_entry(
        &uucp_dir,
        &id,
        &final_title,
        Some(&final_description),
        vec!["upload".to_string(), ext.to_string()],
        &local_cid,
        &witness,
        &filename,
        file_data.len(),
        ipfs_cid.clone(),
        None,
        None,
    );

    info!(
        "[upload] completed: id={} title='{}'",
        id, final_title
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "id": id,
        "filename": filename,
        "title": final_title,
        "description": final_description,
        "cid": local_cid,
        "ipfs_cid": ipfs_cid,
        "witness": witness,
        "mime": mime_str,
        "size": file_data.len(),
        "url": format!("/paste/{}", id),
    })))
}

#[cfg(test)]
mod tests {
    use super::multipart_parts;

    #[test]
    fn a_multipart_part_keeps_bytes_that_are_not_utf8() {
        let mut body = Vec::new();
        body.extend_from_slice(
            b"--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.tar.gz\"\r\n\r\n",
        );
        // A gzip header: the 0x8b is not valid UTF-8, and a lossy decode would
        // turn it into three bytes of U+FFFD.
        let payload = [0x1f, 0x8b, 0x08, 0x00, 0xff, 0xfe, 0x00, 0x2d, 0x2d, 0x0a];
        body.extend_from_slice(&payload);
        body.extend_from_slice(b"\r\n--B--\r\n");

        let parts = multipart_parts(&body, "B");
        assert_eq!(parts.len(), 1);
        let (headers, data) = parts[0];
        assert!(String::from_utf8_lossy(headers).contains("filename=\"x.tar.gz\""));
        assert_eq!(data, &payload[..]);
    }

    #[test]
    fn every_part_of_a_two_field_body_is_read() {
        let body = b"--B\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nbinary probe\r\n--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n\r\n\x00\x01\x02\r\n--B--\r\n";
        let parts = multipart_parts(body, "B");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].1, b"binary probe");
        assert_eq!(parts[1].1, &[0x00, 0x01, 0x02]);
    }
}
