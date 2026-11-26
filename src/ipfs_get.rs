//! Fetching a block this node does not hold.
//!
//! `/ipfs/{cid}` used to answer 404 the moment the CID was absent from
//! `/mnt/data3/kant/ipfs/blocks`. That is the wrong answer for a CID the host
//! already holds somewhere else: kubo (`fast-ipfs.service`, RPC on
//! `127.0.0.1:5001`) carries 7 GB of objects in `/mnt/data1/ipfs`, and it is
//! the *same host*, so a link into its repo should not need the public
//! internet to resolve. Measured before this module existed: the CID
//! `bafybeieoftaskknt66o3ewyasbvluphjhq7c6unktx7hx32dyc6r33qdme` answered
//! `404 IPFS CID not found` from the pastebin while `block/stat` on the local
//! node answered 807 bytes.
//!
//! ## Order of attempts
//!
//! 1. **store** — `/mnt/data3/kant/ipfs/blocks`, the node this service owns.
//! 2. **node** — the internal kubo RPC on loopback (`block/get`). No shell, no
//!    CLI, no public gateway: an HTTP call to a process on this machine.
//! 3. **gateways** — `IPFS_GATEWAYS` (the same list `mirror` uses), only for a
//!    CID this host has never seen.
//!
//! Every byte that comes back from 2 or 3 is written through
//! [`ipfs::put_verified`], so the flatfs store can never hold a block that
//! does not hash to its CID: a gateway that lies is refused, not cached.
//!
//! ## Whole files
//!
//! A CID may name a UnixFS *file* whose bytes are inside the dag-pb node
//! (one block, the common case for pastes) or spread over a merkle tree
//! (chunks of 256 KiB). The first is assembled here from the block with
//! [`rust_unixfs`]; the second is streamed from the internal node's `cat`,
//! because following the tree ourselves would mean fetching and stitching
//! every leaf for a file nobody asked to cache. The source of every answer is
//! reported, so "served from the store" and "streamed from kubo" are never
//! confused.
//!
//! ## Directories
//!
//! `describe` classifies a block as file, directory, or other, and
//! `resolve` walks one path segment — both from `rust_unixfs`, the same crate
//! that produced the blocks on the way in. The caller renders the listing;
//! this module only answers what the bytes are.

use once_cell::sync::Lazy;
use std::time::Duration;

use rust_unixfs::dir::{describe, resolve, MaybeResolved, NodeDescription, ResolveError};

use crate::ipfs;

/// Largest block this module will accept from the node or a gateway.
///
/// kubo's default block cap is 1 MiB and our adder chunks at 256 KiB; 4 MiB
/// leaves room for the block cap to be raised without this becoming the
/// outage. A larger answer is a refusal, not a truncated store entry.
pub const MAX_BLOCK_BYTES: usize = 4 * 1024 * 1024;

/// Largest whole file `/ipfs/{cid}` will assemble in memory.
///
/// The bytes of an inline dag-pb file live in the block itself, so this only
/// bounds the emit side of a hand-built tree. Chunked files are streamed, not
/// buffered.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("kant-pastebin-ipfs/0.3")
        .build()
        .unwrap_or_default()
});

/// Where a block came from, for the caller that has to say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// This service's own flatfs store.
    Store,
    /// The internal kubo node on loopback, now cached in the store.
    Node,
    /// A public gateway, now cached in the store.
    Gateway,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Store => "store",
            Source::Node => "node",
            Source::Gateway => "gateway",
        }
    }
}

/// A block and where it was found.
pub struct Block {
    pub cid: String,
    pub bytes: Vec<u8>,
    pub source: Source,
}

/// Base URL of the internal node's RPC: `$IPFS_NODE_API` or loopback kubo.
pub fn node_api() -> String {
    std::env::var("IPFS_NODE_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:5001".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Is this a CID at all?
///
/// A string that does not parse is answered without asking the node or a
/// gateway: three 15-second timeouts for a typo is a hang, not an answer.
pub fn valid_cid(cid: &str) -> bool {
    cid.parse::<ipld_core::cid::Cid>().is_ok()
}

/// Read one block: store, then the internal node, then the gateways.
pub async fn block(cid: &str) -> Result<Block, String> {
    if !valid_cid(cid) {
        return Err("not a CID".to_string());
    }
    if let Some(bytes) = ipfs::ipfs_cat(cid) {
        return Ok(Block {
            cid: cid.to_string(),
            bytes,
            source: Source::Store,
        });
    }

    let mut errors: Vec<String> = Vec::new();

    match from_node(cid).await {
        Ok(bytes) => {
            let block = cache(cid, bytes, Source::Node)?;
            return Ok(block);
        }
        Err(e) => errors.push(format!("node {}: {}", node_api(), e)),
    }

    for gateway in crate::ipfs_node::gateways() {
        match from_gateway(&gateway, cid).await {
            Ok(bytes) => return cache(cid, bytes, Source::Gateway),
            Err(e) => errors.push(format!("{}: {}", gateway, e)),
        }
    }

    Err(format!(
        "no source had {} ({})",
        cid,
        if errors.is_empty() {
            "no node or gateway configured".to_string()
        } else {
            errors.join("; ")
        }
    ))
}

/// Verify a fetched block and write it to the store.
fn cache(cid: &str, bytes: Vec<u8>, source: Source) -> Result<Block, String> {
    if bytes.len() > MAX_BLOCK_BYTES {
        return Err(format!(
            "{}-byte block exceeds the {} byte cap",
            bytes.len(),
            MAX_BLOCK_BYTES
        ));
    }
    // The hash check is the gate; the write is the cache. A reader that may
    // not write the store (this binary run as an ordinary user, a CI runner
    // with a read-only mount) still gets correctly-addressed bytes, and a
    // full disk no longer turns a verified block into a 404. A block that
    // does not hash to its CID is refused either way.
    ipfs::verify_block(cid, &bytes)?;
    if let Err(e) = ipfs::put_verified(cid, &bytes) {
        log::warn!("ipfs: verified {} but could not cache it: {}", cid, e);
    }
    crate::ipfs_node::invalidate_stats();
    Ok(Block {
        cid: cid.to_string(),
        bytes,
        source,
    })
}

/// `block/get` against the internal node.
///
/// `offline=true` is load-bearing: without it kubo treats a block it does not
/// hold as something to go and fetch over bitswap, and the request sits for
/// the full client timeout instead of answering "not here". Measured 2026-11-26:
/// a tile block held only in this service's store made `block/get` hang until
/// curl's 8 s limit, and a series of five items did not finish in 180 s.
async fn from_node(cid: &str) -> Result<Vec<u8>, String> {
    let url = format!(
        "{}/api/v0/block/get?arg={}&offline=true",
        node_api(),
        cid
    );
    let response = CLIENT
        .post(&url)
        .send()
        .await
        .map_err(|e| format!("unreachable: {}", e))?;
    read_block_response(response).await
}

/// `?format=raw` against a gateway, so the bytes are the block itself and not
/// a rendered file or a directory listing.
async fn from_gateway(gateway: &str, cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/ipfs/{}?format=raw", gateway, cid);
    let response = CLIENT
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("unreachable: {}", e))?;
    read_block_response(response).await
}

async fn read_block_response(response: reqwest::Response) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        let status = response.status();
        let detail = response.text().await.unwrap_or_default();
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("HTTP {}", status)
        } else {
            format!("HTTP {}: {}", status, detail)
        });
    }
    if let Some(len) = response.content_length() {
        if len as usize > MAX_BLOCK_BYTES {
            return Err(format!("{} bytes exceeds the block cap", len));
        }
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("body: {}", e))?
        .to_vec();
    if bytes.len() > MAX_BLOCK_BYTES {
        return Err(format!("{} bytes exceeds the block cap", bytes.len()));
    }
    Ok(bytes)
}

/// Stream a whole file from the internal node's `cat`.
///
/// Used only when a CID's bytes are spread over a merkle tree: `cat` walks the
/// tree in kubo, which is cheaper than this service doing it block by block,
/// and the answer is never written to the store (it is not a block).
pub async fn cat_from_node(cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/v0/cat?arg={}", node_api(), cid);
    let response = CLIENT
        .post(&url)
        .send()
        .await
        .map_err(|e| format!("node unreachable: {}", e))?;
    if !response.status().is_success() {
        let status = response.status();
        let detail = response.text().await.unwrap_or_default();
        return Err(format!("cat HTTP {}: {}", status, detail.trim()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("cat body: {}", e))?
        .to_vec();
    Ok(bytes)
}

/// The bytes of the file `cid` names, and where they came from.
///
/// A raw leaf (codec 0x55) is its own content, and a block found in this
/// node's store is served exactly as stored — the same bytes `/ipfs/{cid}`
/// has always answered with for a paste.
///
/// A dag-pb *file* that this service did not write is different: its dag-pb
/// wrapper is framing, and the bytes a reader wants are the UnixFS content,
/// possibly spread over a merkle tree. kubo's `cat` walks that tree and
/// assembles it, so the internal node answers with the file; if the node does
/// not hold it (the block arrived from a gateway), the block is served as-is
/// rather than guessed at.
pub async fn file_bytes(cid: &str) -> Result<(Vec<u8>, Source), String> {
    let block = block(cid).await?;
    match describe(&block.bytes) {
        NodeDescription::Directory { .. } | NodeDescription::HamtShard { .. } => {
            Err(format!("{} is a directory", cid))
        }
        NodeDescription::File { size } => {
            if size > MAX_FILE_BYTES {
                return Err(format!(
                    "{} bytes exceeds the {} byte file cap",
                    size, MAX_FILE_BYTES
                ));
            }
            if block.source == Source::Store {
                return Ok((block.bytes, block.source));
            }
            match cat_from_node(cid).await {
                Ok(bytes) if bytes.len() as u64 <= MAX_FILE_BYTES => Ok((bytes, Source::Node)),
                Ok(_) => Err(format!(
                    "{} bytes exceeds the {} byte file cap",
                    size, MAX_FILE_BYTES
                )),
                // The node answered the block but not the file (a chunked
                // file whose leaves it does not hold): serve what was stored
                // and let the caller see the source.
                Err(_) => Ok((block.bytes, block.source)),
            }
        }
        // Raw leaf, symlink, or a block that is not UnixFS at all: its bytes
        // are the content the CID names.
        _ => Ok((block.bytes, block.source)),
    }
}

/// Classify a block: file, directory (with its links), symlink, or other.
pub fn describe_block(bytes: &[u8]) -> NodeDescription {
    describe(bytes)
}

/// Walk `segments` from `cid`, returning the CID it lands on and its block.
///
/// One segment at a time through `resolve`, which handles the flat directory
/// case that a paste's DAG actually is. A HAMT-sharded directory needs shard
/// loads to continue the walk; that is refused with a sentence rather than
/// answered wrongly.
pub async fn resolve_path(cid: &str, segments: &[String]) -> Result<(String, Vec<u8>), String> {
    let mut current = block(cid).await?;
    for segment in segments {
        match resolve(&current.bytes, segment, &mut None) {
            Ok(MaybeResolved::Found(next)) => current = block(&next.to_string()).await?,
            Ok(MaybeResolved::NotFound) => {
                return Err(format!("{} has no entry {:?}", current.cid, segment))
            }
            Ok(MaybeResolved::NeedToLoadMore(_)) => {
                return Err(format!(
                    "{} is a HAMT-sharded directory; shard traversal is not implemented",
                    current.cid
                ))
            }
            Err(ResolveError::UnexpectedType(kind)) => {
                return Err(format!("{} is not a directory ({:?})", current.cid, kind))
            }
            Err(e) => return Err(format!("{}: cannot resolve {:?}: {}", current.cid, segment, e)),
        }
    }
    Ok((current.cid.clone(), current.bytes))
}

/// A directory entry, as the listing needs it.
pub struct Entry {
    pub name: String,
    pub target: String,
    pub tsize: u64,
}

/// The immediate entries of a directory block, empty for anything else.
pub fn entries(bytes: &[u8]) -> Vec<Entry> {
    match describe(bytes) {
        NodeDescription::Directory { links } | NodeDescription::HamtShard { links } => links
            .into_iter()
            .map(|link| Entry {
                name: link.name,
                target: link.target.to_string(),
                tsize: link.tsize,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Content type for a file body, from the path it was asked for and then from
/// the bytes.
///
/// A raw block has no name, so the extension of the last path segment is the
/// only hint a reader gave; a text body served as octet-stream makes a browser
/// download a README instead of showing it. Everything unknown stays
/// octet-stream, and the caller keeps `nosniff` on.
pub fn content_type(path: &[String], body: &[u8]) -> &'static str {
    if let Some(name) = path.last() {
        let lower = name.to_ascii_lowercase();
        let ext = lower.rsplit('.').next().unwrap_or_default();
        match ext {
            "md" | "markdown" => return "text/markdown; charset=utf-8",
            "txt" | "log" | "csv" | "rs" | "toml" | "sh" | "py" | "js" | "ts" | "css" => {
                return "text/plain; charset=utf-8"
            }
            "json" => return "application/json",
            "html" | "htm" => return "text/html; charset=utf-8",
            "pdf" => return "application/pdf",
            _ => {}
        }
    }
    match &body[..4.min(body.len())] {
        [0x89, 0x50, 0x4E, 0x47] => "image/png",
        [0xFF, 0xD8, ..] => "image/jpeg",
        [0x3C, ..] => "text/html; charset=utf-8",
        [0x7B, ..] => "application/json",
        [0x25, 0x50, 0x44, 0x46] => "application/pdf",
        _ if body.starts_with(b"<!") || body.starts_with(b"<html") => "text/html; charset=utf-8",
        _ if is_text(body) => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Does this look like UTF-8 text rather than a binary blob?
fn is_text(body: &[u8]) -> bool {
    let sample = &body[..body.len().min(8192)];
    match std::str::from_utf8(sample) {
        // A truncated sample may split a UTF-8 sequence; only the tail is a
        // reason to say no, never the middle of the sample.
        Ok(_) => !sample.iter().any(|b| *b < 0x09 || (*b > 0x0D && *b < 0x20)),
        Err(_) => false,
    }
}

fn human_size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{} B", bytes),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

/// Render a directory as HTML: one row per entry, each linked by path under
/// this CID so a reader can open a file without knowing its own CID.
pub fn render_listing(cid: &str, path: &[String], entries: &[Entry], source: Source) -> String {
    let base = std::env::var("BASE_PATH").unwrap_or_default();
    let here = if path.is_empty() {
        format!("{}/ipfs/{}", base, cid)
    } else {
        format!("{}/ipfs/{}/{}", base, cid, path.join("/"))
    };
    let parent = if path.is_empty() {
        format!("{}/ipfs", base)
    } else {
        let up = path[..path.len() - 1].join("/");
        if up.is_empty() {
            format!("{}/ipfs/{}", base, cid)
        } else {
            format!("{}/ipfs/{}/{}", base, cid, up)
        }
    };
    let title = if path.is_empty() {
        cid.to_string()
    } else {
        path.join("/")
    };

    let mut rows = String::new();
    if !path.is_empty() {
        rows.push_str(&format!(
            "<tr><td><a href=\"{}\">..</a></td><td class=\"sz\">—</td><td class=\"tg\">parent</td></tr>",
            crate::view::html_escape(&parent)
        ));
    }
    for entry in entries {
        let href = format!("{}/{}", here, entry.name);
        rows.push_str(&format!(
            "<tr><td><a href=\"{href}\">{name}</a></td><td class=\"sz\">{size}</td><td class=\"tg\"><a class=\"cid\" href=\"{here}/{name}\">{target}</a></td></tr>",
            href = crate::view::html_escape(&href),
            name = crate::view::html_escape(&entry.name),
            size = human_size(entry.tsize),
            here = crate::view::html_escape(&here),
            target = crate::view::html_escape(&entry.target),
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"3\" class=\"empty\">empty directory</td></tr>");
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} — IPFS directory</title>
<style>
:root{{color-scheme:dark}}
body{{margin:0;padding:2rem 1.25rem;background:#0e1116;color:#d7dde5;
  font:15px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace}}
main{{max-width:60rem;margin:0 auto}}
h1{{font-size:1rem;font-weight:600;color:#9fb3c8;word-break:break-all;margin:0 0 .25rem}}
p.src{{color:#6f8296;font-size:.8rem;margin:.2rem 0 1.2rem}}
table{{width:100%;border-collapse:collapse}}
td{{padding:.35rem .5rem;border-bottom:1px solid #1c2330;vertical-align:top}}
td.sz{{color:#8a9bb0;text-align:right;white-space:nowrap;width:6rem}}
td.tg{{color:#55677c;font-size:.75rem;word-break:break-all}}
a{{color:#7cc4ff;text-decoration:none}}a:hover{{text-decoration:underline}}
a.cid{{color:#55677c}}
.empty{{color:#6f8296;text-align:center;padding:2rem}}
</style></head><body><main>
<h1>{title}</h1>
<p class="src">{count} entries · served from the {source} · <a href="{parent}">up</a></p>
<table>{rows}</table>
</main></body></html>"#,
        title = crate::view::html_escape(&title),
        count = entries.len(),
        source = source.as_str(),
        parent = crate::view::html_escape(&parent),
        rows = rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raw_leaf_is_its_own_content() {
        let cid = ipfs::ipfs_add_bytes(b"raw leaf bytes").unwrap();
        // The adder wrote the block; the reader must not treat dag-pb framing
        // as content.
        let block = ipfs::ipfs_cat(&cid).unwrap();
        let (bytes, _source) =
            futures::executor::block_on(file_bytes(&cid)).expect("store hit");
        assert_eq!(bytes, block);
    }

    #[test]
    fn entries_are_empty_for_a_file_block() {
        let cid = ipfs::ipfs_add_bytes(b"not a directory").unwrap();
        let block = ipfs::ipfs_cat(&cid).unwrap();
        assert!(entries(&block).is_empty());
    }

    #[test]
    fn a_markdown_entry_is_text_not_a_download() {
        let path = vec!["README.md".to_string()];
        assert_eq!(
            content_type(&path, b"# title\n"),
            "text/markdown; charset=utf-8"
        );
        // A block with no name and no extension is still readable text.
        assert_eq!(content_type(&[], b"plain words\n"), "text/plain; charset=utf-8");
        // Bytes with a NUL are not text.
        assert_eq!(
            content_type(&[], &[0u8, 1, 2, 3]),
            "application/octet-stream"
        );
    }

    #[test]
    fn a_string_that_is_not_a_cid_is_refused_before_any_fetch() {
        assert!(!valid_cid("not-a-cid"));
        assert!(valid_cid(
            "bafybeieoftaskknt66o3ewyasbvluphjhq7c6unktx7hx32dyc6r33qdme"
        ));
    }

    #[test]
    fn listing_links_the_child_by_path_not_by_guessed_cid() {
        let html = render_listing(
            "bafytestroot",
            &[],
            &[Entry {
                name: "README.md".into(),
                target: "bafkreiabc".into(),
                tsize: 1234,
            }],
            Source::Node,
        );
        assert!(html.contains("/ipfs/bafytestroot/README.md"));
        assert!(html.contains("served from the node"));
    }
}
