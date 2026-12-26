//! Pastes as blocks in the shmem CAR pool.
//!
//! A paste's id has been a content address for a while: the file is
//! `<timestamp>_<slug>_<cid token>.txt`, and the token is the CIDv1 of
//! sha256(body). This module makes that address *hold the bytes* — every paste
//! is written once more, as a DAG-CBOR block in the `pastes` shmem pool, under
//! the path `pastebin/<cid>`, so a CID is enough to fetch the record:
//!
//! ```text
//! curl http://127.0.0.1:8153/block/pastebin/bafkrei…
//! ```
//!
//! Three things about that are deliberate:
//!
//! * **The spool file stays.** The block is a copy, not a move: `UUCP_SPOOL` is
//!   what every existing reader (browse, search, the CLI, `curl`) already
//!   understands, and a pool that is down must not take the pastebin with it.
//!   A failed write here is logged and the paste is still created.
//! * **DAG-CBOR, not JSON.** The block decodes to the same fields the paste
//!   header carries, in a canonical form whose bytes are stable — the record is
//!   an IPLD node lean-ctx and the tile store can walk, not a JSON string in a
//!   bag of bytes.
//! * **The path carries the paste's own CID; the pool's answer does not.** The
//!   pool derives its CID from path + content (`CarStore::put_block`), so the
//!   value it returns addresses the block *in that pool* and is not a second
//!   content address. The content address is the one in the path — which is why
//!   the path is built from it rather than from the id.
//!
//! The pool speaks plain HTTP/1.1 over loopback, and `reqwest`'s blocking
//! client is not an enabled feature here, so this writes the request by hand,
//! as `plugins/lean_ctx.rs` does. Short timeouts: a paste must never wait on a
//! wedged pool.

use serde::Serialize;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use log::{info, warn};

/// The pool the blocks go to. `PASTE_BLOCK_POOL=off` disables the copy
/// entirely (for a host that only runs the pastebin).
const DEFAULT_POOL: &str = "http://127.0.0.1:8153";

/// One paste, as the block body.
///
/// Every field is a string or a list of strings: DAG-CBOR has no null, so an
/// absent `ipfs` is `""` rather than `None`, and the shape stays flat enough to
/// read with any CBOR viewer.
#[derive(Serialize)]
pub struct PasteBlock {
    /// Format version of this record.
    pub v: u32,
    pub id: String,
    /// The paste's content CID — also the last segment of the block path.
    pub cid: String,
    /// sha256(body), hex. Same digest the CID encodes.
    pub witness: String,
    pub ipfs: String,
    pub dasl: String,
    pub title: String,
    pub description: String,
    pub keywords: Vec<String>,
    /// The paste's timestamp, as the spool filename carries it.
    pub created: String,
    /// The bytes the reader wrote. Empty only for a backfilled record (see
    /// `spool`), where the original body could not be reproduced exactly.
    pub body: String,
    /// The spool file as it was written, set by the backfill when the body
    /// above is not recoverable.
    ///
    /// A stored paste is a rendering: its body had CIDs turned into links, and
    /// newer records carry a sheaf header before the body and an RDFa section
    /// after it. None of that is reversible from the file, and the `witness` in
    /// the header is the hash of the *original* body — so the backfill checks
    /// every record against it, keeps the exact bytes when they match, and
    /// otherwise stores the file as it stands with `body` empty. A reader that
    /// wants the paste always has something to show; nothing under a content
    /// address is a guess.
    pub spool: String,
}

pub fn block_path(cid: &str) -> String {
    format!("pastebin/{cid}")
}

fn pool_base() -> Option<String> {
    match std::env::var("PASTE_BLOCK_POOL") {
        Ok(value) if value.eq_ignore_ascii_case("off") => None,
        Ok(value) if !value.trim().is_empty() => Some(value.trim_end_matches('/').to_string()),
        _ => Some(DEFAULT_POOL.to_string()),
    }
}

/// Write `record` to the pool. Returns the pool's CID for the block.
pub fn store(record: &PasteBlock) -> Result<String, String> {
    let Some(base) = pool_base() else {
        return Err("PASTE_BLOCK_POOL=off".to_string());
    };
    let body = serde_ipld_dagcbor::to_vec(record).map_err(|e| format!("dag-cbor encode: {e}"))?;
    let path = block_path(&record.cid);
    let response = http_put(&base, &path, &record.title, &body)?;
    let value: serde_json::Value =
        serde_json::from_str(&response).map_err(|e| format!("pool reply: {e}: {response}"))?;
    match value.get("cid").and_then(|cid| cid.as_str()) {
        Some(cid) => {
            info!(
                "[paste_block] {} is {} bytes at {} (pool cid {})",
                path,
                body.len(),
                path,
                cid
            );
            Ok(cid.to_string())
        }
        None => Err(format!("pool reply carried no cid: {response}")),
    }
}

/// GET one block out of a pool: `GET <base>/block/<path>`.
///
/// The read side of `put_block`, same hand-rolled HTTP, same short timeouts —
/// used by the corpus tools that audit what they wrote.
pub fn get_block(base: &str, path: &str) -> Result<Vec<u8>, String> {
    let authority = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("pool url must be http://…: {base}"))?;
    let authority = authority.split('/').next().unwrap_or(authority);
    let address = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let request_head = format!(
        "GET /block/{path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    let mut stream = TcpStream::connect(&address).map_err(|e| format!("connect {address}: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(10))))
        .map_err(|e| format!("timeouts: {e}"))?;
    stream
        .write_all(request_head.as_bytes())
        .map_err(|e| format!("send to {address}: {e}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("read from {address}: {e}"))?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| format!("no header terminator from {address}"))?;
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("pool answered {status} for {path}"));
    }
    Ok(response[split + 4..].to_vec())
}

/// PUT one block into a pool without pasting anything there.
///
/// The corpus tools (`repo-blocks`) write their own pool and have no paste to
/// describe, so they need the transport without the paste record on top of it.
pub fn put_block(base: &str, path: &str, description: &str, body: &[u8]) -> Result<String, String> {
    http_put(base, path, description, body)
}

/// `POST <base>/block/<path>?description=<title>` with the block as the body.
///
/// Hand-rolled HTTP/1.0: one request per connection, `Connection: close`, and
/// the reply read to EOF, because the pool closes the socket after answering.
fn http_put(base: &str, path: &str, description: &str, body: &[u8]) -> Result<String, String> {
    let authority = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("pool url must be http://…: {base}"))?;
    let authority = authority.split('/').next().unwrap_or(authority);
    let address = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let encoded_description = percent_encode(description);
    let request_head = format!(
        "POST /block/{path}?description={encoded_description} HTTP/1.0\r\nHost: {authority}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );

    let mut stream = TcpStream::connect(&address)
        .map_err(|e| format!("connect {address}: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(5))))
        .map_err(|e| format!("timeouts: {e}"))?;
    stream
        .write_all(request_head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|e| format!("send to {address}: {e}"))?;

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("read from {address}: {e}"))?;
    let text = String::from_utf8_lossy(&response);

    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("no header terminator from {address}"))?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        warn!("[paste_block] pool refused {path}: {status} {}", payload.trim());
        return Err(format!("pool answered {status}: {}", payload.trim()));
    }
    Ok(payload.trim().to_string())
}

/// Enough for a title in a query string: everything outside the unreserved set
/// plus `/` is escaped, which keeps `&`, `#`, `?` and `%` from splitting the
/// request line.
fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(cid: &str) -> PasteBlock {
        PasteBlock {
            v: 1,
            id: format!("20261123_173100_title_{cid}"),
            cid: cid.to_string(),
            witness: "ab".repeat(32),
            ipfs: String::new(),
            dasl: "da51/0".to_string(),
            title: "a title".to_string(),
            description: "a description".to_string(),
            keywords: vec!["one".into(), "two".into()],
            created: "20261123_173100".to_string(),
            body: "hello\n".to_string(),
            spool: String::new(),
        }
    }

    #[test]
    fn block_path_is_the_paste_cid() {
        assert_eq!(block_path("bafkreiabc"), "pastebin/bafkreiabc");
    }

    #[test]
    fn encodes_as_canonical_dag_cbor() {
        let bytes = serde_ipld_dagcbor::to_vec(&record("bafkreiabc")).unwrap();
        // A text-keyed map with 12 entries: 0xac.
        assert_eq!(bytes[0], 0xac);
        let decoded: serde_json::Value = serde_ipld_dagcbor::from_slice(&bytes).unwrap();
        assert_eq!(decoded["cid"], "bafkreiabc");
        assert_eq!(decoded["body"], "hello\n");
        assert_eq!(decoded["keywords"][1], "two");
        // Canonical: the same record always yields the same bytes.
        assert_eq!(bytes, serde_ipld_dagcbor::to_vec(&record("bafkreiabc")).unwrap());
    }

    #[test]
    fn description_is_query_safe() {
        assert_eq!(percent_encode("a b&c=d#e%f/g"), "a%20b%26c%3Dd%23e%25f%2Fg");
    }

    #[test]
    fn url_authority_keeps_its_port() {
        // Mirrors http_put's parsing, which is what a mistaken pool url trips on.
        let base = "http://127.0.0.1:8153";
        let authority = base.strip_prefix("http://").unwrap();
        assert_eq!(authority.split('/').next().unwrap(), "127.0.0.1:8153");
    }
}
