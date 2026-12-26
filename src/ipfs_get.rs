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
//! 2. **node store** — the internal kubo RPC on loopback, asked `offline=true`:
//!    a fast "do we already hold this block?".
//! 2b. **nft node store** — the chrooted fast-nft node (`$ZOS_NFT_IPFS_API`,
//!     default loopback `:5101`), also asked offline: sealed carrier
//!     collections are published there and nowhere else.
//! 3. **node network** — the same kubo node, asked to *resolve* the CID: DHT
//!    for providers, bitswap for the block. This is the service resolving a
//!    CID itself rather than handing the job to someone else's HTTP gateway.
//! 4. **gateways** — `IPFS_GATEWAYS` (the same list `mirror` uses), only as a
//!    cross-check for a CID our own node could not retrieve.
//!
//! Every byte that comes back from the node or a gateway is written through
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

use ipld_core::cid::Cid;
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

/// Base URL of the chrooted NFT node's RPC (`$ZOS_NFT_IPFS_API` or the
/// fast-nft default): the sealed carrier collections live there, not in
/// the host node's repo, and this host resolves them over loopback
/// instead of asking the public internet for a block already on disk
/// inside a chroot on the same machine.
pub fn chroot_api() -> String {
    std::env::var("ZOS_NFT_IPFS_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:5101".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Base URL of the local Rust IPFS node (`$KANT_IPFS_API` or loopback 8094).
///
/// `kant-ipfs` is the node this host runs when no kubo is up: it speaks the
/// DHT and bitswap and answers `GET /api/v0/block/get?arg=` and
/// `POST /api/v0/cat?arg=`. The service's `IPFS_NODE_API` is empty on this
/// host, so without this source a CID held only by a remote Bitswap peer
/// answered 404.
pub fn kant_api() -> String {
    std::env::var("KANT_IPFS_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8094".to_string())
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
        Err(e) => errors.push(format!("node store {}: {}", node_api(), e)),
    }

    // The sealed NFT collections live on the chrooted node, not in the
    // host repo: same offline ask, second loopback store.
    match from_node_at(&chroot_api(), cid).await {
        Ok(bytes) => {
            let block = cache(cid, bytes, Source::Node)?;
            return Ok(block);
        }
        Err(e) => errors.push(format!("nft node store {}: {}", chroot_api(), e)),
    }

    // Not held locally: let our own node go and get it.
    match from_node_fetch(cid).await {
        Ok(bytes) => return cache(cid, bytes, Source::Node),
        Err(e) => errors.push(format!("node network {}: {}", node_api(), e)),
    }

    // The Rust IPFS node (kant-ipfs): DHT provider lookup, then bitswap. This
    // is the working network path when no kubo node runs on this host.
    match from_kant(cid).await {
        Ok(bytes) => return cache(cid, bytes, Source::Node),
        Err(e) => errors.push(format!("kant node {}: {}", kant_api(), e)),
    }

    for gateway in crate::ipfs_node::gateways() {
        match from_gateway(&gateway, cid).await {
            Ok(bytes) => return cache(cid, bytes, Source::Gateway),
            Err(e) => errors.push(format!("{}: {}", gateway, e)),
        }
    }

    Err(if errors.is_empty() {
        format!("no node or gateway had {cid}")
    } else {
        // One attempt per line: the caller renders these as a list, and a
        // gateway's HTML error page has already been flattened by
        // `read_block_response`.
        format!("{cid}\n{}", errors.join("\n"))
    })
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

/// How long kubo may spend resolving a block through the network.
///
/// `$IPFS_NODE_FETCH_TIMEOUT_SECS`, default 30. This is kubo's own deadline:
/// it stops the DHT lookup and bitswap collection, so a CID nobody provides
/// answers instead of holding the request open.
fn node_fetch_timeout() -> Duration {
    std::env::var("IPFS_NODE_FETCH_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(30))
}

/// `block/get` against the internal node's store only.
///
/// `offline=true` is load-bearing here: without it kubo treats a block it does
/// not hold as something to go and fetch over bitswap, and the request sits for
/// the full client timeout instead of answering "not here". Measured 2026-11-26:
/// a tile block held only in this service's store made `block/get` hang until
/// curl's 8 s limit, and a series of five items did not finish in 180 s.
async fn from_node(cid: &str) -> Result<Vec<u8>, String> {
    from_node_at(&node_api(), cid).await
}

async fn from_node_at(api: &str, cid: &str) -> Result<Vec<u8>, String> {
    let url = format!(
        "{}/api/v0/block/get?arg={}&offline=true",
        api,
        cid
    );
    let response = CLIENT
        .post(&url)
        .send()
        .await
        .map_err(|e| format!("unreachable: {}", e))?;
    read_block_response(response).await
}

/// `block/get` against the internal node with retrieval enabled.
///
/// This is how the service resolves a CID on its own: kubo is a full IPFS node
/// on this host, so it looks the CID up in the DHT and pulls the block from
/// whichever peer has it. No public gateway is involved, and the answer is
/// verified and cached by [`cache`] like any other fetched block.
async fn from_node_fetch(cid: &str) -> Result<Vec<u8>, String> {
    let limit = node_fetch_timeout();
    let url = format!(
        "{}/api/v0/block/get?arg={}&timeout={}s",
        node_api(),
        cid,
        limit.as_secs()
    );
    let response = CLIENT
        .post(&url)
        // kubo answers at its own deadline; this is the backstop if it does
        // not honour it.
        .timeout(limit + Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("unreachable: {}", e))?;
    read_block_response(response).await
}

/// `block/get` against the local Rust IPFS node, with retrieval enabled.
///
/// The node looks the CID up in the DHT, dials the providers, and pulls the
/// block over bitswap. The request budget is longer than kubo's because the
/// node's own provider discovery and dial can take tens of seconds on a cold
/// cache; a verified answer is cached by [`cache`] and later reads are local.
async fn from_kant(cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/v0/block/get?arg={}", kant_api(), cid);
    let response = CLIENT
        .get(&url)
        .timeout(Duration::from_secs(150))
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
        // A gateway that has to fetch the block over bitswap can take longer
        // than the 15 s client default; give it the same budget as a node
        // fetch so a working gateway is not cut off mid-fetch.
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|e| format!("unreachable: {}", e))?;
    read_block_response(response).await
}

/// A failed gateway answers with an HTML error page (Cloudflare's, usually).
/// Its title is the one useful word in it; the markup is noise in a report a
/// person is meant to paste into a chat. Returns `None` for a plain body.
fn html_summary(detail: &str) -> Option<String> {
    let lower = detail.to_ascii_lowercase();
    if !lower.trim_start().starts_with('<') {
        return None;
    }
    let title = lower.find("<title").and_then(|start| {
        let open = detail[start..].find('>')? + start + 1;
        let close = lower[open..].find("</title>")? + open;
        let title = brief(detail[open..close].trim());
        (!title.is_empty()).then_some(title)
    });
    Some(match title {
        Some(title) => format!("HTML error page: {}", title),
        None => "HTML error page".to_string(),
    })
}

/// One line, bounded: whitespace collapsed and the tail elided.
fn brief(detail: &str) -> String {
    let flat = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= 200 {
        return flat;
    }
    let mut out: String = flat.chars().take(200).collect();
    out.push('…');
    out
}

/// `404 Not Found` names the code; a code this build's http crate has no name
/// for becomes plain `521`, not its `<unknown status code>`, which reads like
/// our bug rather than the gateway's.
fn status_text(status: reqwest::StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {}", status.as_u16(), reason),
        None => status.as_u16().to_string(),
    }
}

async fn read_block_response(response: reqwest::Response) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        let status = status_text(response.status());
        let detail = response.text().await.unwrap_or_default();
        // A failed gateway answers with an HTML error page (up to megabytes of
        // it). This service's 404 is read by a person, so keep one bounded
        // line of it rather than copying the page into our body.
        let detail = html_summary(&detail).unwrap_or_else(|| brief(&detail));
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

/// Stream a whole file from a local node's `cat` — the chrooted NFT node
/// first (its misses are fast offline errors), then the host node, whose
/// miss goes to the network and takes the full timeout.
///
/// Used only when a CID's bytes are spread over a merkle tree: `cat` walks the
/// tree in kubo, which is cheaper than this service doing it block by block,
/// and the answer is never written to the store (it is not a block).
pub async fn cat_from_node(cid: &str) -> Result<Vec<u8>, String> {
    let mut errors = Vec::new();
    for api in [chroot_api(), node_api(), kant_api()] {
        match cat_at(&api, cid).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => errors.push(format!("{}: {}", api, e)),
        }
    }
    Err(errors.join("; "))
}

async fn cat_at(api: &str, cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/v0/cat?arg={}", api, cid);
    let response = CLIENT
        .post(&url)
        // `cat` walks a merkle tree and may pull leaves from peers, so it gets
        // the same bounded network budget as a block fetch.
        .timeout(node_fetch_timeout() + Duration::from_secs(5))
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

/// Join a chunked UnixFS file from this node's own store.
///
/// A file larger than one 256 KiB chunk is a dag-pb root whose links name the
/// leaves. kubo's `cat` used to walk that tree, so without kubo the store
/// answered with the root block (108 bytes of framing) instead of the file.
/// This walks the links in order and joins the leaves, reading only blocks
/// that are already in flatfs — nothing is fetched here.
fn assemble_from_store(cid: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    join_tree(cid, &mut out, 0)?;
    Ok(out)
}

fn join_tree(cid: &str, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
    if depth > 64 {
        return Err(format!("{}: the tree is deeper than 64 levels", cid));
    }
    let block = ipfs::ipfs_cat(cid).ok_or_else(|| format!("{} is not in the store", cid))?;
    let links = ipfs::dag_links(cid, &block)?;
    if links.is_empty() {
        // A raw leaf is its own content; a dag-pb leaf keeps the content in
        // the UnixFS Data field, which is framing this has to strip.
        let codec = cid.parse::<Cid>().map(|c| c.codec()).unwrap_or(0);
        if codec == 0x70 {
            out.extend_from_slice(&unixfs_content(&block)?);
        } else {
            out.extend_from_slice(&block);
        }
        if out.len() as u64 > MAX_FILE_BYTES {
            return Err(format!(
                "assembled bytes exceed the {} byte file cap",
                MAX_FILE_BYTES
            ));
        }
        return Ok(());
    }
    for link in links {
        join_tree(&link, out, depth + 1)?;
    }
    Ok(())
}

/// The UnixFS content bytes of a dag-pb leaf: node field 1 (`Data`) holds the
/// UnixFS message, and its field 1 (`Data`) holds the content.
fn unixfs_content(block: &[u8]) -> Result<Vec<u8>, String> {
    let node_data = pb_bytes(block, 1).ok_or_else(|| "dag-pb node carries no Data field".to_string())?;
    Ok(pb_bytes(node_data, 1).map(<[u8]>::to_vec).unwrap_or_default())
}

/// The bytes of one protobuf field, or `None` when it is absent.
fn pb_bytes(buf: &[u8], wanted: u64) -> Option<&[u8]> {
    let mut at = 0usize;
    while at < buf.len() {
        let (key, next) = pb_varint(buf, at)?;
        at = next;
        match key & 7 {
            0 => at = pb_varint(buf, at)?.1,
            1 => at = at.checked_add(8)?,
            5 => at = at.checked_add(4)?,
            2 => {
                let (len, next) = pb_varint(buf, at)?;
                let start = next;
                let end = start.checked_add(len as usize)?;
                if end > buf.len() {
                    return None;
                }
                if key >> 3 == wanted {
                    return Some(&buf[start..end]);
                }
                at = end;
            }
            _ => return None,
        }
    }
    None
}

fn pb_varint(buf: &[u8], mut at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(at)?;
        at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, at));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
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
                // A chunked dag-pb file cached block-by-block is only its
                // root wrapper in the store; the content lives in the leaves
                // its links name. Join those from this store first — the node
                // owns the bytes and must not need kubo's `cat` to read back
                // what it wrote.
                    if (block.bytes.len() as u64) != size {
                    if let Ok(bytes) = assemble_from_store(cid) {
                        if bytes.len() as u64 == size {
                            return Ok((bytes, Source::Store));
                        }
                    }
                    if let Ok(bytes) = cat_from_node(cid).await {
                        if bytes.len() as u64 <= MAX_FILE_BYTES {
                            return Ok((bytes, Source::Node));
                        }
                    }
                }
                return Ok((block.bytes, block.source));
            }
            // A block fetched from the network is in the store now (cache).
            // An inline dag-pb file is framing plus content: join it from the
            // store the same way a cached block is joined.
            if (block.bytes.len() as u64) != size {
                if let Ok(bytes) = assemble_from_store(cid) {
                    if bytes.len() as u64 == size {
                        return Ok((bytes, block.source));
                    }
                }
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
                Err(_) if (block.bytes.len() as u64) < size => Err(format!(
                    "{} is a {}-byte file spread over blocks no local node holds",
                    cid, size
                )),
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
    // A directory of large files cannot be fetched through `/ipfs/{cid}`
    // one file at a time (the 8 MiB file cap), so point at the background
    // download page for this directory.
    let download = format!("{}/ipfs/download?cid={}", base, cid);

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
<p class="src">{count} entries · served from the {source} · <a href="{parent}">up</a> · <a href="{download}">background download</a></p>
<table>{rows}</table>
</main></body></html>"#,
        title = crate::view::html_escape(&title),
        count = entries.len(),
        source = source.as_str(),
        parent = crate::view::html_escape(&parent),
        download = crate::view::html_escape(&download),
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
    fn a_gateway_error_page_becomes_one_short_line() {
        let long = format!("<!DOCTYPE html>\n<html>\n<body>{}</body>", "x".repeat(5000));
        let out = brief(&long);
        assert!(!out.contains('\n'));
        assert!(out.chars().count() <= 201, "{} chars", out.chars().count());
        assert!(out.starts_with("<!DOCTYPE html> <html> <body>"));
        assert!(out.ends_with('…'));

        // The page Cloudflare actually returns names the failure in its title.
        let page = "<!DOCTYPE html>\n<html class=\"no-js ie6\">\n<head>\n\
                    <title>ipfs.io | 526: Invalid SSL certificate</title>\n\
                    </head>\n<body><h1>Error 526</h1></body></html>";
        assert_eq!(
            html_summary(page).as_deref(),
            Some("HTML error page: ipfs.io | 526: Invalid SSL certificate")
        );
        // A JSON body from kubo is not HTML and must survive untouched.
        assert!(html_summary("{\"Message\":\"context deadline exceeded\"}").is_none());
        assert_eq!(html_summary("<html>no title</html>").as_deref(), Some("HTML error page"));

        // Cloudflare's non-standard codes must not read as an unknown status.
        assert_eq!(status_text(reqwest::StatusCode::from_u16(521).unwrap()), "521");
        assert_eq!(status_text(reqwest::StatusCode::NOT_FOUND), "404 Not Found");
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
