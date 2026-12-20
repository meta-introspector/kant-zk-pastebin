//! Building a tar archive out of IPFS data, so a directory CID can be used as
//! code instead of only browsed as a listing.
//!
//! A paste that links `bafy…` naming a *directory* had no way to hand that
//! tree to anything that builds: `/ipfs/{cid}` renders a listing, and
//! `kant-priority-worker` refuses a directory because there is no file to give
//! a recipe. The bytes are all here, though — a directory is a dag-pb node
//! whose links are its entries — so this module walks the tree with
//! `rust_unixfs::walk::Walker` and writes the files out as one tar.
//!
//! ## Where the blocks come from
//!
//! Every block is read through [`crate::ipfs_get::block`]: this service's own
//! store first, then the internal node, then the gateways, with each fetched
//! block verified against its CID before it is cached. Walking here does not
//! open a second, weaker path to the same data.
//!
//! ## What the archive holds
//!
//! Paths are relative to the root, which is what `tar -xf` in a scratch
//! directory expects. Modes and mtimes come from the UnixFS metadata when the
//! tree carries them; symlinks stay symlinks rather than becoming copies.
//! A file CID (not a directory) is a one-entry archive named after the CID,
//! because the DAG never stored a name for it.
//!
//! ## The caps
//!
//! The tar is assembled in memory, so the sizes are bounded before the first
//! byte is written: [`MAX_ARCHIVE_BYTES`], [`MAX_ARCHIVE_FILES`] and
//! [`MAX_ARCHIVE_BLOCKS`]. A tree over a cap is refused with the number that
//! tripped it — a partial archive that silently drops files is worse than no
//! archive, because the build would then fail for a reason that is not in the
//! paste.

use std::io;

use ipld_core::cid::Cid;
use rust_unixfs::dir::NodeDescription;
use rust_unixfs::walk::{ContinuedWalk, Walker};
use tar::{Builder, EntryType, Header};

use crate::ipfs_get;

/// Most bytes of file content one archive may hold.
pub const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
/// Most file entries one archive may hold.
pub const MAX_ARCHIVE_FILES: usize = 4096;
/// Most blocks one walk may fetch, so a hostile DAG cannot pin the worker.
pub const MAX_ARCHIVE_BLOCKS: usize = 8192;

/// The root of a tree, described before anyone downloads it.
#[derive(Debug, serde::Serialize)]
pub struct RootInfo {
    pub cid: String,
    /// `directory`, `file`, `symlink` or `block`.
    pub kind: &'static str,
    /// File content bytes (the sum of the entries for a directory).
    pub bytes: u64,
    pub entries: Vec<RootEntry>,
}

/// One immediate entry of the root, as the tile shows it.
#[derive(Debug, serde::Serialize)]
pub struct RootEntry {
    pub name: String,
    pub bytes: u64,
}

/// A built archive and the numbers the response reports back.
pub struct Archive {
    pub tar: Vec<u8>,
    pub files: usize,
    pub bytes: u64,
    pub blocks: usize,
}

/// Describe the root block: what kind of node it is and what it lists.
///
/// One block, no traversal: this is what the tile can afford to ask for while
/// the reader is looking at the page.
pub async fn root_info(cid: &str) -> Result<RootInfo, String> {
    let block = ipfs_get::block(cid).await?;
    let entries: Vec<RootEntry> = ipfs_get::entries(&block.bytes)
        .into_iter()
        .map(|entry| RootEntry {
            name: entry.name,
            bytes: entry.tsize,
        })
        .collect();
    let (kind, bytes) = match ipfs_get::describe_block(&block.bytes) {
        NodeDescription::File { size } => ("file", size),
        NodeDescription::Directory { .. } => ("directory", entries.iter().map(|e| e.bytes).sum()),
        NodeDescription::HamtShard { .. } => ("directory", entries.iter().map(|e| e.bytes).sum()),
        NodeDescription::Symlink => ("symlink", 0),
        NodeDescription::Other => ("block", block.bytes.len() as u64),
    };
    Ok(RootInfo {
        cid: block.cid,
        kind,
        bytes,
        entries,
    })
}

/// Walk the tree `cid` names and return it as a tar archive.
pub async fn build(cid: &str) -> Result<Archive, String> {
    let root: Cid = cid
        .parse()
        .map_err(|e| format!("{} is not a CID: {}", cid, e))?;
    // An empty root name keeps every path relative, so the tar extracts into
    // the current directory rather than into a directory named after the CID.
    let mut walker = Walker::new(root, String::new());
    let mut cache = None;
    let mut builder = Builder::new(Vec::new());
    let mut pending: Option<PendingFile> = None;
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut blocks = 0usize;

    while walker.should_continue() {
        let next = {
            let (cid, _prefetch) = walker.pending_links();
            cid.to_string()
        };
        blocks += 1;
        if blocks > MAX_ARCHIVE_BLOCKS {
            return Err(format!(
                "the tree needs more than {} blocks for one archive",
                MAX_ARCHIVE_BLOCKS
            ));
        }
        let block = ipfs_get::block(&next)
            .await
            .map_err(|e| format!("block {}: {}", next, e))?;
        let step = walker
            .next(&block.bytes, &mut cache)
            .map_err(|e| format!("block {}: {}", next, e))?;

        match step {
            ContinuedWalk::RootDirectory(_, path, meta)
            | ContinuedWalk::Directory(_, path, meta) => {
                let name = path.to_string_lossy().into_owned();
                // The root directory is the tar's own top level; emitting an
                // entry with an empty name would not be a directory at all.
                if !name.is_empty() {
                    add_dir(&mut builder, &name, meta)?;
                }
            }
            // A shard bucket is structure for the directory above it, never a
            // path of its own.
            ContinuedWalk::Bucket(..) => {}
            ContinuedWalk::Symlink(target, _, path, meta) => {
                let name = safe_name(&path.to_string_lossy())?;
                add_symlink(&mut builder, &name, target, meta)?;
            }
            ContinuedWalk::File(segment, _, path, meta, size) => {
                if segment.is_first() {
                    if files >= MAX_ARCHIVE_FILES {
                        return Err(format!(
                            "the tree holds more than {} files",
                            MAX_ARCHIVE_FILES
                        ));
                    }
                    files += 1;
                    bytes = bytes.saturating_add(size);
                    if bytes > MAX_ARCHIVE_BYTES {
                        return Err(format!(
                            "the tree holds more than {} bytes of file content",
                            MAX_ARCHIVE_BYTES
                        ));
                    }
                    let name = match path.to_string_lossy() {
                        // A file CID has no stored name; the CID is the only
                        // name this archive can honestly give it.
                        name if name.is_empty() => cid.to_string(),
                        name => safe_name(&name)?,
                    };
                    pending = Some(PendingFile {
                        name,
                        size,
                        mode: meta.mode().unwrap_or(0o644),
                        mtime: mtime(meta),
                        data: Vec::with_capacity(size as usize),
                    });
                }
                if let Some(file) = pending.as_mut() {
                    file.data.extend_from_slice(segment.as_bytes());
                }
                if segment.is_last() {
                    if let Some(file) = pending.take() {
                        if file.data.len() as u64 != file.size {
                            return Err(format!(
                                "{}: UnixFS says {} bytes but the blocks held {}",
                                file.name,
                                file.size,
                                file.data.len()
                            ));
                        }
                        add_file(&mut builder, file)?;
                    }
                }
            }
        }
    }

    let tar = builder
        .into_inner()
        .map_err(|e| format!("finishing the archive: {}", e))?;
    Ok(Archive {
        tar,
        files,
        bytes,
        blocks,
    })
}

/// One file being assembled across its blocks.
struct PendingFile {
    name: String,
    size: u64,
    mode: u32,
    mtime: u64,
    data: Vec<u8>,
}

/// A path that is safe to write into a tar.
///
/// Link names cannot contain `/` (the walker refuses them), so a path is only
/// unsafe if a segment is `..`, `.` or empty — which no real tree has, and
/// which an archive must never turn into a write outside the extraction
/// directory.
fn safe_name(path: &str) -> Result<String, String> {
    let name = path.trim_start_matches('/');
    let bad = name.is_empty()
        || name
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..");
    if bad {
        return Err(format!(
            "refusing to archive the path {:?}: it would escape the archive",
            path
        ));
    }
    Ok(name.to_string())
}

/// The time to stamp an entry with.
///
/// A tree built by `ipfs add` usually carries no mtime, and stamping the epoch
/// makes every extracted file read `1969`. When the DAG has no answer, the
/// archive is given the time it was built.
fn mtime(meta: &rust_unixfs::Metadata) -> u64 {
    meta.mtime()
        .map(|(seconds, _)| seconds.max(0) as u64)
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
}

fn add_dir(
    builder: &mut Builder<Vec<u8>>,
    path: &str,
    meta: &rust_unixfs::Metadata,
) -> Result<(), String> {
    let name = safe_name(path)?;
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    header.set_mode(meta.mode().unwrap_or(0o755));
    header.set_mtime(mtime(meta));
    let name = format!("{}/", name.trim_end_matches('/'));
    builder
        .append_data(&mut header, &name, io::empty())
        .map_err(|e| format!("adding directory {}: {}", name, e))
}

fn add_symlink(
    builder: &mut Builder<Vec<u8>>,
    path: &str,
    target: &[u8],
    meta: &rust_unixfs::Metadata,
) -> Result<(), String> {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_mtime(mtime(meta));
    let target = String::from_utf8_lossy(target).into_owned();
    header
        .set_link_name(&target)
        .map_err(|e| format!("symlink {} -> {}: {}", path, target, e))?;
    builder
        .append_data(&mut header, path, io::empty())
        .map_err(|e| format!("adding symlink {}: {}", path, e))
}

fn add_file(builder: &mut Builder<Vec<u8>>, file: PendingFile) -> Result<(), String> {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Regular);
    header.set_size(file.size);
    header.set_mode(file.mode);
    header.set_mtime(file.mtime);
    builder
        .append_data(&mut header, &file.name, io::Cursor::new(file.data))
        .map_err(|e| format!("adding {}: {}", file.name, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipfs::{self, test_env};
    use sha2::{Digest, Sha256};

    /// The dag-pb CIDv1 (sha2-256) of a block.
    fn dag_pb_cid(block: &[u8]) -> String {
        let digest = Sha256::digest(block);
        let mut bytes = vec![0x01, 0x70, 0x12, 0x20];
        bytes.extend_from_slice(&digest);
        format!(
            "b{}",
            data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
        )
    }

    /// A UnixFS directory holding `entries` (name, CID, tsize), the way
    /// `ipfs add` writes one.
    ///
    /// Encoded through `Ipld` rather than the dag-pb structs so the test does
    /// not need the `bytes` crate just for a `Bytes` payload.
    fn dir_node(entries: &[(&str, &str, u64)]) -> (String, Vec<u8>) {
        let mut links = Vec::new();
        for (name, cid, size) in entries {
            links.push(ipld_core::ipld::Ipld::Map(
                [
                    (
                        "Hash".to_string(),
                        ipld_core::ipld::Ipld::Link(cid.parse().expect("a CID")),
                    ),
                    (
                        "Name".to_string(),
                        ipld_core::ipld::Ipld::String((*name).to_string()),
                    ),
                    (
                        "Tsize".to_string(),
                        ipld_core::ipld::Ipld::Integer(*size as i128),
                    ),
                ]
                .into_iter()
                .collect(),
            ));
        }
        let node = ipld_core::ipld::Ipld::Map(
            [
                ("Links".to_string(), ipld_core::ipld::Ipld::List(links)),
                // UnixFS `Data{Type: Directory}` is field 1, varint 1.
                (
                    "Data".to_string(),
                    ipld_core::ipld::Ipld::Bytes(vec![0x08, 0x01]),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let block = ipld_dagpb::from_ipld(&node).expect("a well-formed dag-pb node");
        let root = dag_pb_cid(&block);
        ipfs::put_verified(&root, &block).expect("the directory block is writable");
        (root, block)
    }

    /// A flat directory over files already in the store.
    fn directory_block(entries: &[(&str, &str)]) -> (String, Vec<u8>) {
        let sized: Vec<(&str, &str, u64)> = entries
            .iter()
            .map(|(name, cid)| {
                let file = ipfs::ipfs_cat(cid).expect("the file block is in the store");
                (*name, *cid, file.len() as u64)
            })
            .collect();
        dir_node(&sized)
    }

    #[test]
    fn a_directory_cid_becomes_a_tar_of_its_files() {
        test_env::with_repo(|_repo| {
            let a = ipfs::ipfs_add("hello from a\n").expect("a is addable");
            let b = ipfs::ipfs_add("and b\n").expect("b is addable");
            let (root, _) = directory_block(&[("a.txt", &a), ("b.txt", &b)]);

            let archive = futures::executor::block_on(build(&root)).expect("the tree archives");
            assert_eq!(archive.files, 2, "two file entries");
            assert_eq!(archive.bytes, 19, "their content bytes");

            let mut tar = tar::Archive::new(io::Cursor::new(&archive.tar));
            let mut found = std::collections::BTreeMap::new();
            for entry in tar.entries().expect("a readable tar") {
                let mut entry = entry.expect("a valid entry");
                let path = entry.path().expect("a path").to_string_lossy().into_owned();
                let mut body = String::new();
                std::io::Read::read_to_string(&mut entry, &mut body).expect("readable");
                found.insert(path, body);
            }
            assert_eq!(found.get("a.txt").map(String::as_str), Some("hello from a\n"));
            assert_eq!(found.get("b.txt").map(String::as_str), Some("and b\n"));
        });
    }

    #[test]
    fn a_subdirectory_keeps_its_path_in_the_archive() {
        test_env::with_repo(|_repo| {
            let a = ipfs::ipfs_add("top\n").expect("addable");
            let b = ipfs::ipfs_add("nested\n").expect("addable");
            let (sub, sub_block) = directory_block(&[("b.txt", &b)]);
            let (root, _) = dir_node(&[
                ("a.txt", &a, 4),
                ("sub", &sub, sub_block.len() as u64),
            ]);

            let archive = futures::executor::block_on(build(&root)).expect("the tree archives");
            let mut tar = tar::Archive::new(io::Cursor::new(&archive.tar));
            let mut paths = Vec::new();
            for entry in tar.entries().expect("a readable tar") {
                paths.push(entry.expect("a valid entry").path().unwrap().to_string_lossy().into_owned());
            }
            assert!(paths.contains(&"sub/".to_string()), "{:?}", paths);
            assert!(paths.contains(&"sub/b.txt".to_string()), "{:?}", paths);
            assert!(paths.contains(&"a.txt".to_string()), "{:?}", paths);
        });
    }

    #[test]
    fn a_file_cid_is_a_one_entry_archive_named_after_the_cid() {
        test_env::with_repo(|_repo| {
            let cid = ipfs::ipfs_add("just one file\n").expect("addable");
            let archive = futures::executor::block_on(build(&cid)).expect("the file archives");
            assert_eq!(archive.files, 1);

            let mut tar = tar::Archive::new(io::Cursor::new(&archive.tar));
            let entries: Vec<_> = tar
                .entries()
                .expect("a readable tar")
                .map(|e| e.expect("a valid entry").path().unwrap().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec![cid]);
        });
    }

    #[test]
    fn root_info_names_the_kind_without_walking_the_tree() {
        test_env::with_repo(|_repo| {
            let a = ipfs::ipfs_add("a\n").expect("addable");
            let (root, _) = directory_block(&[("a.txt", &a)]);
            let info = futures::executor::block_on(root_info(&root)).expect("a describable root");
            assert_eq!(info.kind, "directory");
            assert_eq!(info.entries.len(), 1);
            assert_eq!(info.entries[0].name, "a.txt");
        });
    }

    #[test]
    fn a_path_that_would_escape_the_archive_is_refused() {
        assert!(safe_name("../etc/passwd").is_err());
        assert!(safe_name("a/../../b").is_err());
        assert!(safe_name("/").is_err());
        assert_eq!(safe_name("src/main.rs").unwrap(), "src/main.rs");
        // A leading slash is stripped, not rejected: the walk itself is
        // relative, so this can only come from a hand-built path.
        assert_eq!(safe_name("/src/main.rs").unwrap(), "src/main.rs");
    }

    #[test]
    fn a_cid_that_is_a_typo_fails_without_a_walk() {
        let err = futures::executor::block_on(build("not-a-cid")).err().expect("refused");
        assert!(err.contains("not a CID"), "{}", err);
    }
}
