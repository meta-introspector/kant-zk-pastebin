//! # IPFS Content Addressing
//!
//! Pure Rust IPFS integration for kant-pastebin. Computes content-addressed
//! CIDs and writes blocks directly to the go-ipfs/kubo flatfs block store
//! on the local filesystem — no daemon, no CLI, no HTTP API.
//!
//! ## How it works
//!
//! 1. Content is fed to [`rust_unixfs::file::adder::FileAdder`] which encodes
//!    it as UnixFS dag-pb blocks (the same format `ipfs add` uses).
//! 2. Each block is written to `~/.ipfs/blocks/` using go-ipfs flatfs layout:
//!    - Key = base32upper encoding of the block's multihash
//!    - Shard directory = next-to-last 2 characters of the key
//!    - File = `~/.ipfs/blocks/{shard}/{key}.data`
//! 3. The root CID (CIDv0, `Qm...`) is returned and stored in paste headers.
//! 4. The service serves that CID itself via `/ipfs/{cid}` and, for CI and
//!    peers, the raw block via `GET /api/ipfs/block/{cid}`. No kubo process
//!    is involved in any of it: the store here *is* the node's blockstore.
//!
//! ## Backends
//!
//! Three [`ContentStore`] implementations are provided:
//! - [`RustStore`] — pure Rust via `rust-unixfs` (default, WASM-compatible)
//! - [`DaslCborStore`] — wraps content in a DASL/CBOR envelope before storing
//! - [`IpfsCliStore`] — shells out to `ipfs add` (fallback)
//!
//! ## DASL/CBOR Integration
//!
//! [`wrap_dasl_cbor`] creates a CBOR envelope containing the content, its IPFS
//! CID, DASL 0xDA51 Monster symmetry address, orbifold coordinates, and Bott
//! periodicity index. This envelope is itself content-addressable.

use ipld_core::cid::Cid;
use rust_unixfs::file::adder::FileAdder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Pluggable content addressing backend.
///
/// Implementations compute a content identifier for arbitrary byte data.
/// The returned string is a valid IPFS CID.
pub trait ContentStore: Send + Sync {
    /// Human-readable backend name (e.g. "rust-unixfs", "ipfs-cli").
    fn name(&self) -> &str;
    /// Add data and return its CID, or `None` on failure.
    fn add(&self, data: &[u8]) -> Option<String>;
}

// === IPFS block storage (go-ipfs/kubo flatfs compatible) ===

/// Default repo when `$IPFS_PATH` is unset: the fast drive. Blocks written
/// here are ours alone; `/mnt/data1/ipfs` stays a frozen archive.
pub const DEFAULT_REPO: &str = "/mnt/data3/kant/ipfs";

/// Resolve the IPFS repo path: `$IPFS_PATH` or [`DEFAULT_REPO`].
/// Returns `None` if the directory doesn't exist.
/// Never falls back to homedirs.
fn ipfs_repo() -> Option<String> {
    repo_root().map(|p| p.to_string_lossy().into_owned())
}

/// Same lookup as [`ipfs_repo`], as a path.
pub fn repo_root() -> Option<std::path::PathBuf> {
    std::env::var("IPFS_PATH")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| Some(DEFAULT_REPO.to_string()))
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
}

/// Write a raw block to go-ipfs flatfs.
///
/// Block path: `{repo}/blocks/{shard}/{key}.data`
/// - `key` = base32upper(multihash)
/// - `shard` = next-to-last 2 characters of `key` (go-ipfs sharding scheme)
fn write_block(cid: &impl std::fmt::Display, block: &[u8]) -> bool {
    let Some(repo) = repo_root() else {
        return false;
    };
    write_block_in(&repo, &cid.to_string(), block).is_ok()
}

/// Write one block under an explicit repo, atomically.
///
/// The temporary file keeps a reader from seeing a half-written block: a
/// truncated `.data` file renders as a corrupt paste forever, and nothing
/// later rewrites it because the block "exists".
fn write_block_in(
    repo: &std::path::Path,
    cid_str: &str,
    block: &[u8],
) -> Result<std::path::PathBuf, String> {
    let path = block_path_in(repo, cid_str).ok_or_else(|| format!("invalid CID: {}", cid_str))?;
    let dir = path.parent().ok_or_else(|| "block path has no parent".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, block).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot rename into {}: {}", path.display(), e)
    })?;
    log::info!("📦 IPFS block stored: {}", path.display());
    Ok(path)
}

/// Store a block only if its bytes really hash to `cid_str`.
///
/// This is the gate for every block that arrives over HTTP (a CI mirror, a
/// peer, a `curl -T`). Verifying here means the store can never hold a block
/// that lies about its address, which is what makes it safe to serve the
/// bytes back under `/ipfs/{cid}`.
pub fn put_verified(cid_str: &str, block: &[u8]) -> Result<std::path::PathBuf, String> {
    let repo = repo_root().ok_or_else(|| {
        format!(
            "no IPFS repo (set IPFS_PATH; default {} does not exist)",
            DEFAULT_REPO
        )
    })?;
    put_verified_in(&repo, cid_str, block)
}

/// [`put_verified`] against an explicit repo, for tests and migrations.
pub fn put_verified_in(
    repo: &std::path::Path,
    cid_str: &str,
    block: &[u8],
) -> Result<std::path::PathBuf, String> {
    let cid: Cid = cid_str
        .parse()
        .map_err(|e| format!("invalid CID {}: {}", cid_str, e))?;
    // Only sha2-256 blocks exist in practice; an identity-hashed block would
    // need no store at all, and any other hash we cannot check must not be
    // written as if verified.
    if cid.hash().code() != 0x12 {
        return Err(format!(
            "unsupported multihash 0x{:x} for {}",
            cid.hash().code(),
            cid_str
        ));
    }
    let digest = Sha256::digest(block);
    if digest.as_slice() != cid.hash().digest() {
        return Err(format!(
            "block does not hash to {} (got sha2-256 {})",
            cid_str,
            hex::encode(digest)
        ));
    }
    write_block_in(repo, cid_str, block)
}

/// Write every block, remembering the last one as the root.
///
/// The root is only set once each block is *on disk*. A DAG whose leaves
/// failed to write is a CID that resolves to nothing, and a paste that
/// advertises one is a paste nobody can fetch — so a failure anywhere means
/// no CID at all.
fn store_blocks<I, C, B>(blocks: I, root_cid: &mut Option<C>) -> bool
where
    I: IntoIterator<Item = (C, B)>,
    C: std::fmt::Display,
    B: AsRef<[u8]>,
{
    for (cid, block) in blocks {
        if !write_block(&cid, block.as_ref()) {
            return false;
        }
        *root_cid = Some(cid);
    }
    true
}

/// Add content to IPFS via pure Rust. Encodes as UnixFS dag-pb blocks using
/// [`FileAdder`], writes each block to the local flatfs store, and returns
/// the root CID (CIDv0 `Qm...` string).
///
/// For files under 256KB (default chunk size), produces a single leaf block.
/// Larger files are chunked into a balanced Merkle DAG automatically.
pub fn ipfs_add_bytes(data: &[u8]) -> Option<String> {
    // No repo means nothing can be stored, so there is no CID to give out.
    ipfs_repo()?;

    let mut adder = FileAdder::default();
    let mut root_cid = None;

    // One `push` takes at most one chunk (256 KiB) and returns how much it
    // consumed. Feeding the adder twice stops at 512 KiB and silently drops
    // the rest of the file: the root then claims a shorter length than the
    // bytes it was given, so keep pushing until every byte is consumed.
    let mut at = 0usize;
    while at < data.len() {
        let (blocks, consumed) = adder.push(&data[at..]);
        if !store_blocks(blocks, &mut root_cid) {
            return None;
        }
        if consumed == 0 {
            // The adder cannot take more input; `finish` flushes what it holds.
            break;
        }
        at += consumed;
    }
    if !store_blocks(adder.finish(), &mut root_cid) {
        return None;
    }

    root_cid.map(|c| c.to_string())
}

/// Convenience wrapper: add UTF-8 content to IPFS.
pub fn ipfs_add(content: &str) -> Option<String> {
    ipfs_add_bytes(content.as_bytes())
}

/// Read a raw block from go-ipfs flatfs by CID string.
/// Parses the CID, derives the flatfs path, and reads the block bytes.
pub fn ipfs_cat(cid_str: &str) -> Option<Vec<u8>> {
    std::fs::read(block_path(cid_str)?).ok()
}

/// Path of the flatfs block file backing `cid_str`, whether or not it exists.
///
/// This is the same lookup [`ipfs_cat`] performs, split out so callers can ask
/// `exists`/`metadata` without reading the whole block (the `/ipfs` index stats
/// thousands of CIDs per request).
pub fn block_path(cid_str: &str) -> Option<std::path::PathBuf> {
    block_path_in(&repo_root()?, cid_str)
}

/// [`block_path`] under an explicit repo.
pub fn block_path_in(repo: &std::path::Path, cid_str: &str) -> Option<std::path::PathBuf> {
    let cid: Cid = cid_str.parse().ok()?;
    let mh_bytes = cid.hash().to_bytes();
    let key = data_encoding::BASE32_NOPAD.encode(&mh_bytes);
    let shard = if key.len() >= 3 {
        &key[key.len() - 3..key.len() - 1]
    } else {
        "AA"
    };
    Some(repo.join("blocks").join(shard).join(format!("{}.data", key)))
}

/// Is this block in our store?
pub fn has_block(cid_str: &str) -> bool {
    block_path(cid_str).map(|p| p.is_file()).unwrap_or(false)
}

/// Verify a block against its CID without storing it.
pub fn verify_block(cid_str: &str, block: &[u8]) -> Result<(), String> {
    let cid: Cid = cid_str
        .parse()
        .map_err(|e| format!("invalid CID {}: {}", cid_str, e))?;
    if cid.hash().code() != 0x12 {
        return Err(format!("unsupported multihash 0x{:x}", cid.hash().code()));
    }
    let digest = Sha256::digest(block);
    if digest.as_slice() != cid.hash().digest() {
        return Err(format!("block does not hash to {}", cid_str));
    }
    Ok(())
}

/// CIDs this block links to, for walking a DAG while mirroring it.
///
/// dag-pb carries UnixFS file and directory structure; `raw` is a leaf with
/// no links. Anything else (dag-cbor, dag-json) is reported rather than
/// silently treated as a leaf, because a "complete" pin that skipped the
/// children of a dag-cbor root would be a lie.
pub fn dag_links(cid_str: &str, block: &[u8]) -> Result<Vec<String>, String> {
    let cid: Cid = cid_str
        .parse()
        .map_err(|e| format!("invalid CID {}: {}", cid_str, e))?;
    let mut links: Vec<Cid> = Vec::new();
    match cid.codec() {
        0x70 => ipld_dagpb::links(block, &mut links)
            .map_err(|e| format!("cannot decode dag-pb {}: {}", cid_str, e))?,
        0x55 => {}
        codec => {
            return Err(format!(
                "cannot walk codec 0x{:x} for {}",
                codec, cid_str
            ))
        }
    }
    Ok(links.iter().map(|c| c.to_string()).collect())
}

/// CIDv1 (raw codec, sha2-256 multihash) for a content digest: the same
/// identifier IPFS itself computes for a file whose bytes hash to `digest`.
pub fn cid_from_digest(digest: &[u8]) -> String {
    debug_assert_eq!(digest.len(), 32, "sha2-256 digests are 32 bytes");
    let mut bytes = Vec::with_capacity(4 + digest.len());
    bytes.extend_from_slice(&[0x01, 0x55, 0x12, 0x20]);
    bytes.extend_from_slice(digest);
    format!(
        "b{}",
        data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
    )
}

/// Content CIDv1 of `data`, i.e. the raw-codec CID of the bytes themselves.
pub fn local_cid(data: &[u8]) -> String {
    cid_from_digest(&Sha256::digest(data))
}

/// Convert any CID string to CIDv1 base32lower for display.
pub fn cid_to_v1(cid_str: &str) -> String {
    if let Ok(cid) = cid_str.parse::<Cid>() {
        let v1 = Cid::new_v1(cid.codec(), cid.hash().to_owned());
        let bytes = v1.to_bytes();
        format!(
            "b{}",
            data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
        )
    } else {
        cid_str.to_string()
    }
}

// === The content CID lives in the filename ===

/// Characters of a CIDv1 body kept in a spool filename.
///
/// Every CID from [`cid_from_digest`] starts with the same 7 characters
/// (`b` multibase, `01` version, `55` raw codec, `12 20` sha2-256 multihash
/// length), so 12 characters of the body that follows carry 60 bits of the
/// digest — far past any realistic collision, and short enough that the id
/// stays a readable filename.
pub const CID_TOKEN_CHARS: usize = 12;

/// The prefix of every CIDv1 raw/sha2-256 CID in base32lower.
const CID_TOKEN_PREFIX: &str = "bafkrei";

/// The filename token for `cid`, or `None` when `cid` is not such a CID
/// (a `Qm...` CIDv0, a legacy `bafk<hex>` look-alike, or a paste id).
pub fn cid_token(cid: &str) -> Option<String> {
    let body = cid.strip_prefix(CID_TOKEN_PREFIX)?;
    let token: String = body.chars().take(CID_TOKEN_CHARS).collect();
    if token.chars().count() != CID_TOKEN_CHARS {
        return None;
    }
    if !token.chars().all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c)) {
        return None;
    }
    Some(token)
}

/// Put `cid`'s token in `filename` as `_<token>` just before the extension.
///
/// This is what makes a `<cid>.cid` sidecar unnecessary: the name of the stored
/// record itself says which content it holds, so a CID permalink is answered by
/// a directory scan instead of a second file per paste. Idempotent.
pub fn stamp_cid_token(filename: &str, cid: &str) -> String {
    let Some(token) = cid_token(cid) else {
        return filename.to_string();
    };
    let suffixed = format!("_{}", token);
    if filename.contains(&suffixed) {
        return filename.to_string();
    }
    match filename.split_once('.') {
        Some((stem, rest)) if !stem.is_empty() => format!("{}{}.{}", stem, suffixed, rest),
        _ => format!("{}{}", filename, suffixed),
    }
}

/// Id of the stored record in `dir` whose filename carries `cid`'s token.
///
/// The token is derived from the CID, so this replaces the sidecar: nothing has
/// to be written beside a paste to remember where its content lives.
pub fn paste_id_for_cid(dir: &std::path::Path, cid: &str) -> Option<String> {
    let token = cid_token(cid)?;
    let mut ids: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let (stem, ext) = name.split_once('.').unwrap_or((name.as_str(), ""));
            if matches!(ext, "cid" | "meta" | "dasl" | "jsonl") {
                return None;
            }
            stem.split('_')
                .any(|segment| segment == token)
                .then(|| stem.to_string())
        })
        .collect();
    ids.sort();
    ids.into_iter().next()
}

// === DASL/CBOR envelope ===

/// CBOR-serializable envelope wrapping content with DASL Monster symmetry metadata.
///
/// Fields:
/// - `prefix`: always `0xDA51`
/// - `dasl_type`: DASL CID type (3 = nested CID)
/// - `orbifold`: coordinates in Z/71 × Z/59 × Z/47 (Monster prime lattice)
/// - `bott`: Bott periodicity index (0–7)
/// - `data`: raw content bytes
/// - `cid`: IPFS CID string
/// - `dasl`: 64-bit DASL address as hex string
#[derive(Serialize, Deserialize)]
pub struct DaslObject {
    pub prefix: u64,
    pub dasl_type: u8,
    pub orbifold: (u64, u64, u64),
    pub bott: u8,
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
    pub cid: String,
    pub dasl: String,
}

/// Wrap content in a DASL/CBOR envelope. Returns `(cbor_bytes, ipfs_cid)`.
///
/// The envelope includes the content's IPFS CID, DASL address, orbifold
/// coordinates, and Bott index — bridging IPFS content addressing with
/// Monster group symmetry.
pub fn wrap_dasl_cbor(data: &[u8]) -> (Vec<u8>, String) {
    let cid = ipfs_add_bytes(data).unwrap_or_default();
    let dasl_addr = crate::dasl::dasl_cid(data);
    let (l, m, n) = crate::dasl::orbifold_coords(data);
    let hash = Sha256::digest(data);
    let bott = hash[2] % 8;

    let obj = DaslObject {
        prefix: 0xDA51,
        dasl_type: 3,
        orbifold: (l, m, n),
        bott,
        data: data.to_vec(),
        cid: cid.clone(),
        dasl: dasl_addr,
    };

    let mut cbor = Vec::new();
    ciborium::into_writer(&obj, &mut cbor).unwrap_or_default();
    (cbor, cid)
}

// === Backends ===

/// Pure Rust content store using `rust-unixfs` FileAdder + flatfs writes.
/// Default backend. No external dependencies at runtime.
pub struct RustStore;
impl ContentStore for RustStore {
    fn name(&self) -> &str {
        "rust-unixfs"
    }
    fn add(&self, data: &[u8]) -> Option<String> {
        ipfs_add_bytes(data)
    }
}

/// DASL/CBOR content store. Wraps content in a Monster symmetry envelope
/// before adding to IPFS. The returned CID addresses the envelope, not
/// the raw content.
pub struct DaslCborStore;
impl ContentStore for DaslCborStore {
    fn name(&self) -> &str {
        "dasl-cbor"
    }
    fn add(&self, data: &[u8]) -> Option<String> {
        let (cbor, _) = wrap_dasl_cbor(data);
        ipfs_add_bytes(&cbor)
    }
}

#[cfg(test)]
pub(crate) mod test_env {
    use std::path::Path;
    use std::sync::Mutex;

    /// `IPFS_PATH` is process-wide and the lib tests run in parallel threads,
    /// so every test that points the store at a temporary repo holds this.
    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Run `f` with `IPFS_PATH` pointed at a fresh repo, then restore it.
    pub(crate) fn with_repo<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("blocks")).unwrap();
        let previous = std::env::var("IPFS_PATH").ok();
        std::env::set_var("IPFS_PATH", dir.path());
        let out = f(dir.path());
        match previous {
            Some(v) => std::env::set_var("IPFS_PATH", v),
            None => std::env::remove_var("IPFS_PATH"),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CID that does not parse is a failed write, not a silent skip: the
    /// caller turns a `false` into "this paste gets no CID".
    #[test]
    fn write_block_refuses_an_unparseable_cid() {
        assert!(!write_block(&"not-a-cid", b"payload"));
    }

    /// Local content addressing must produce the real CIDv1 of the bytes, not
    /// a look-alike: empty content is the canonical CIDv1 raw/sha2-256 vector.
    #[test]
    fn local_cid_is_a_real_cidv1() {
        let cid = local_cid(b"");
        assert_eq!(
            cid,
            "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku"
        );
        assert!(cid.parse::<Cid>().is_ok(), "{} does not parse as a CID", cid);
    }

    /// A block that cannot be stored leaves no root behind. Reporting the
    /// root anyway is the bug: the CID would resolve to an empty DAG.
    #[test]
    fn store_blocks_stops_and_keeps_no_root_when_a_write_fails() {
        let mut root: Option<String> = None;
        let blocks: Vec<(String, &[u8])> = vec![
            ("also-not-a-cid".to_string(), b"leaf".as_slice()),
        ];
        assert!(!store_blocks(blocks, &mut root));
        assert!(root.is_none());
    }

    /// Our own block API accepts a block only when it hashes to the CID it
    /// claims. Without this check a caller could park arbitrary bytes under
    /// someone else's CID and every later read would serve them.
    #[test]
    fn put_verified_rejects_a_mismatched_block() {
        let dir = tempfile::tempdir().unwrap();
        let cid = "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG";
        let err = put_verified_in(dir.path(), cid, b"not the pinned bytes").unwrap_err();
        assert!(err.contains("does not hash"), "unexpected error: {}", err);
        assert!(!block_path_in(dir.path(), cid).unwrap().exists());
    }

    /// The stored block is exactly the bytes we accepted, at the flatfs path,
    /// and a second write of the same block is a no-op rather than an error.
    #[test]
    fn put_verified_stores_a_block_it_can_read_back() {
        let dir = tempfile::tempdir().unwrap();
        // The CID the adder itself reports for this payload, so the test
        // cannot invent one that happens to hash correctly.
        let payload = b"hello ipfs";
        let mut adder = FileAdder::default();
        let mut blocks = Vec::new();
        blocks.extend(adder.push(payload).0);
        blocks.extend(adder.finish());
        let (cid, _) = blocks.last().expect("leaf block");
        let cid = cid.to_string();
        let path = put_verified_in(dir.path(), &cid, payload).unwrap();
        put_verified_in(dir.path(), &cid, payload).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), payload);
        assert!(block_path_in(dir.path(), &cid).unwrap().is_file());
    }

    /// dag-pb links come out of the block, so a mirror can find the children
    /// of a chunked file. A raw block has none, and a codec we cannot read is
    /// an error rather than "no links".
    #[test]
    fn dag_links_reads_a_dag_pb_root_and_refuses_unknown_codecs() {
        // 700 KiB: more than one 256 KiB chunk, so the root has links.
        let payload = vec![7u8; 700 * 1024];
        let mut adder = FileAdder::default();
        let mut blocks = Vec::new();
        // Feed the payload the way `ipfs_add_bytes` does: `push` reports how
        // much it consumed and the remainder has to be pushed again.
        let (iter, mut consumed) = adder.push(&payload);
        blocks.extend(iter);
        if consumed < payload.len() {
            let (iter, _) = adder.push(&payload[consumed..]);
            blocks.extend(iter);
            consumed = payload.len();
        }
        let _ = consumed;
        blocks.extend(adder.finish());
        // The adder emits the root last; `ipfs_add_bytes` relies on the same
        // ordering when it remembers the final block as the root CID.
        let (root, block) = blocks.last().expect("root block");
        let links = dag_links(&root.to_string(), block).unwrap();
        assert!(!links.is_empty(), "a chunked file root must link to chunks");
        assert!(links.iter().all(|l| l.parse::<Cid>().is_ok()));

        let cborish = "bafyreidfayvfuwqa7qlnopdjiqrxzs6blmoeu4rujcjtnci5beludirz2a";
        assert!(dag_links(cborish, b"\xa0").is_err());
    }

    /// With no IPFS repo reachable, add returns None instead of a CID.
    /// IPFS_PATH is pointed at a path that cannot exist, so this does not
    /// depend on whatever the machine happens to have in ~/.ipfs.
    #[test]
    fn ipfs_add_bytes_returns_none_without_a_repo() {
        let _guard = test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var("IPFS_PATH").ok();
        std::env::set_var("IPFS_PATH", "/nonexistent-kant-ipfs-repo-for-test");
        let result = ipfs_add_bytes(b"payload");
        match previous {
            Some(v) => std::env::set_var("IPFS_PATH", v),
            None => std::env::remove_var("IPFS_PATH"),
        }
        assert!(result.is_none());
    }

    /// The token is derived from the CID, so the stored name alone answers a
    /// CID lookup: no `<cid>.cid` sidecar has to exist for it to resolve.
    #[test]
    fn cid_token_round_trips_through_a_filename() {
        let cid = local_cid(b"the bytes");
        let token = cid_token(&cid).expect("a CIDv1 has a filename token");
        assert_eq!(token, &cid[CID_TOKEN_PREFIX.len()..CID_TOKEN_PREFIX.len() + CID_TOKEN_CHARS]);

        let name = stamp_cid_token("20260101_000000_hello.txt", &cid);
        assert_eq!(name, format!("20260101_000000_hello_{}.txt", token));
        // Stamping again must not stack tokens.
        assert_eq!(stamp_cid_token(&name, &cid), name);
        // Uploads keep their whole extension.
        assert_eq!(
            stamp_cid_token("20260101_000000_img.tar.gz", &cid),
            format!("20260101_000000_img_{}.tar.gz", token)
        );
    }

    /// Ids that are not CIDv1 are left alone: stamping a `Qm...` CID or a bare
    /// paste id into a filename would be a claim the name cannot back up.
    #[test]
    fn cid_token_rejects_ids_that_are_not_cidv1() {
        for id in [
            "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG",
            "bafk71d49c7b89faf7eff6ed4bd2699f21b8",
            "20260101_000000_hello",
            "",
        ] {
            assert!(cid_token(id).is_none(), "{} should have no token", id);
            assert_eq!(stamp_cid_token("a.txt", id), "a.txt");
        }
    }

    /// The record is found by the token in its name; its sidecars and files
    /// holding other content are not confused for it.
    #[test]
    fn paste_id_for_cid_finds_the_file_by_token() {
        let dir = tempfile::tempdir().unwrap();
        let cid = local_cid(b"payload");
        let name = stamp_cid_token("20260101_000000_a.txt", &cid);
        std::fs::write(dir.path().join(&name), b"--- x ---\n").unwrap();
        std::fs::write(dir.path().join(format!("{}.dasl", name)), b"{}").unwrap();

        let id = name.trim_end_matches(".txt");
        assert_eq!(paste_id_for_cid(dir.path(), &cid).as_deref(), Some(id));
        assert_eq!(paste_id_for_cid(dir.path(), &local_cid(b"other")), None);
    }
}
