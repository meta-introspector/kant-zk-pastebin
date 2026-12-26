//! Block storage shared by the native node and the wasm client.
//!
//! The native side is the pastebin's own flatfs store — the same layout kubo
//! used, so the 36k blocks already on disk are readable and every new block is
//! byte-identical to what `/ipfs/{cid}` serves. Nothing here talks to a daemon.
//!
//! A block received from a peer is only written after [`verify`] agrees it
//! hashes to the CID that asked for it, and the write itself is a temp file
//! plus `rename`, so a reader never sees a partial block and two writers of the
//! same CID (same bytes, by definition) cannot corrupt each other.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cid::Cid;
use sha2::{Digest, Sha256};

/// Where blocks live when `IPFS_PATH` is unset. data3 is the live store; the
/// kubo repo under /mnt/data1 is a frozen archive and is never written.
pub const DEFAULT_REPO: &str = "/mnt/data3/kant/ipfs";

pub fn repo_root() -> PathBuf {
    std::env::var_os("IPFS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_REPO))
}

pub fn parse_cid(text: &str) -> Result<Cid, String> {
    Cid::try_from(text.trim()).map_err(|e| format!("not a CID: {text} ({e})"))
}

/// The flatfs key for a CID is the base32 (no padding, upper case) of the
/// multihash — deliberately version- and codec-independent, which is why a
/// CIDv0 `Qm…` and its CIDv1 twin name the same file.
pub fn flatfs_key(cid: &Cid) -> String {
    data_encoding::BASE32_NOPAD
        .encode(&cid.hash().to_bytes())
        .to_ascii_uppercase()
}

/// `<repo>/blocks/<key[-3..-1]>/<KEY>.data`, the layout kubo's flatfs uses and
/// this service already reads.
pub fn block_path_in(root: &Path, cid: &Cid) -> PathBuf {
    let key = flatfs_key(cid);
    let shard = if key.len() >= 3 { &key[key.len() - 3..key.len() - 1] } else { "AA" };
    root.join("blocks").join(shard).join(format!("{key}.data"))
}

/// Check `data` against the CID's multihash. sha2-256 is what the pastebin
/// produces; identity is accepted because it is a real (if unusual) multihash.
pub fn verify(cid: &Cid, data: &[u8]) -> Result<(), String> {
    let mh = cid.hash();
    match mh.code() {
        0x12 => {
            let got = Sha256::digest(data);
            if got.as_slice() == mh.digest() {
                Ok(())
            } else {
                Err(format!(
                    "block does not hash to {cid} (got sha2-256 {})",
                    data_encoding::HEXLOWER.encode(&got)
                ))
            }
        }
        0x00 => {
            if data == mh.digest() {
                Ok(())
            } else {
                Err(format!("identity multihash does not match {cid}"))
            }
        }
        other => Err(format!("unsupported multihash 0x{other:x} for {cid}")),
    }
}

/// The two operations the swarm needs. Implemented by the on-disk store for
/// servers and by an in-memory map for the browser/Worker, where the page owns
/// persistence and can hand blocks back or keep them in IndexedDB itself.
pub trait BlockStore: Send + Sync {
    fn get(&self, cid: &Cid) -> Option<Vec<u8>>;
    fn put(&self, cid: &Cid, data: &[u8]) -> Result<(), String>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug)]
pub struct Flatfs {
    root: PathBuf,
}

impl Flatfs {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blocks"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path_of(&self, cid: &Cid) -> PathBuf {
        block_path_in(&self.root, cid)
    }
}

impl BlockStore for Flatfs {
    fn get(&self, cid: &Cid) -> Option<Vec<u8>> {
        fs::read(self.path_of(cid)).ok()
    }

    fn put(&self, cid: &Cid, data: &[u8]) -> Result<(), String> {
        verify(cid, data)?;
        let path = self.path_of(cid);
        if path.exists() {
            return Ok(());
        }
        let dir = path.parent().expect("block path has a shard directory");
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let tmp = dir.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            cid.hash().digest().iter().take(4).map(|b| format!("{b:02x}")).collect::<String>()
        ));
        {
            let mut file = fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
            file.write_all(data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
            file.sync_all().map_err(|e| format!("sync {}: {e}", tmp.display()))?;
        }
        // rename is atomic within the directory: either the block is there
        // whole or it is not there at all, which is what lets the HTTP node,
        // this node and a `fetch` one-shot share one store.
        match fs::rename(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(format!("rename into {}: {e}", path.display()))
            }
        }
    }

    fn len(&self) -> usize {
        // Cheap enough for a status line, and only computed when asked.
        walk_blocks(&self.root.join("blocks"))
    }
}

fn walk_blocks(dir: &Path) -> usize {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += walk_blocks(&path);
            } else if path.extension().map(|e| e == "data").unwrap_or(false) {
                total += 1;
            }
        }
    }
    total
}

/// Browser / Worker store. Kept in memory on purpose: the page decides what
/// survives, and `provide_block` is how it hands the wasm node bytes it got
/// from IndexedDB, HTTP or a file drop.
#[derive(Default)]
pub struct MemoryStore {
    blocks: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlockStore for MemoryStore {
    fn get(&self, cid: &Cid) -> Option<Vec<u8>> {
        self.blocks
            .lock()
            .ok()
            .and_then(|map| map.get(&cid.to_bytes()).cloned())
    }

    fn put(&self, cid: &Cid, data: &[u8]) -> Result<(), String> {
        verify(cid, data)?;
        if let Ok(mut map) = self.blocks.lock() {
            map.insert(cid.to_bytes(), data.to_vec());
        }
        Ok(())
    }

    fn len(&self) -> usize {
        self.blocks.lock().map(|map| map.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cid_of(data: &[u8]) -> Cid {
        let mh = cid::multihash::Multihash::wrap(0x12, &Sha256::digest(data)).unwrap();
        Cid::new_v1(0x55, mh)
    }

    #[test]
    fn flatfs_key_is_the_multihash_not_the_cid() {
        let data = b"kant";
        let cid = cid_of(data);
        let key = flatfs_key(&cid);
        // 34 bytes (0x12 0x20 + 32 digest) is 55 base32 characters, unpadded.
        assert_eq!(key.len(), 55);
        assert!(!key.contains('='));
        assert_eq!(key, key.to_ascii_uppercase());
        // The key ignores the codec on purpose: the same digest named dag-pb
        // and raw is the same bytes, so it is the same file.
        let dag_pb = Cid::new_v1(0x70, cid.hash().clone());
        assert_eq!(flatfs_key(&dag_pb), key);
    }

    #[test]
    fn block_path_shards_on_the_last_three_chars() {
        let cid = cid_of(b"shard");
        let path = block_path_in(Path::new("/repo"), &cid);
        let key = flatfs_key(&cid);
        let shard = &key[key.len() - 3..key.len() - 1];
        assert_eq!(path, PathBuf::from(format!("/repo/blocks/{shard}/{key}.data")));
    }

    #[test]
    fn verify_rejects_bytes_that_do_not_match() {
        let cid = cid_of(b"the real block");
        assert!(verify(&cid, b"the real block").is_ok());
        let err = verify(&cid, b"a different block").unwrap_err();
        assert!(err.contains("does not hash to"), "{err}");
    }

    #[test]
    fn flatfs_roundtrip_and_refuses_tampered_writes() {
        let dir = std::env::temp_dir().join(format!("kant-p2p-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Flatfs::open(&dir).unwrap();
        let cid = cid_of(b"stored once");
        store.put(&cid, b"stored once").unwrap();
        assert_eq!(store.get(&cid).unwrap(), b"stored once");
        assert_eq!(store.len(), 1);
        assert!(store.put(&cid, b"stored once").is_ok(), "rewriting the same block is idempotent");
        assert!(store.put(&cid, b"tampered").is_err());
        assert_eq!(store.get(&cid).unwrap(), b"stored once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_store_same_contract() {
        let store = MemoryStore::new();
        let cid = cid_of(b"memory");
        store.put(&cid, b"memory").unwrap();
        assert_eq!(store.get(&cid).unwrap(), b"memory");
        assert!(store.put(&cid, b"other").is_err());
        assert_eq!(store.len(), 1);
    }
}
