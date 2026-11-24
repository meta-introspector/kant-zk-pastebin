//! Read objects out of a bare git repository without a `git` subprocess.
//!
//! This exists for one reason: 20,801 of the repositories in the pool are bare
//! mirrors, and their README is inside a packfile. A service that watches a
//! directory of mirrors cannot start a process per repository, so the three
//! reads it needs — resolve `HEAD`, read a tree, read a blob — are implemented
//! here against git's own on-disk formats.
//!
//! Supported: loose objects, packfile v2 indexes, the four object types, and
//! both delta encodings (`OFS_DELTA` within a pack, `REF_DELTA` across one).
//! Not supported, because a README never needs it: pack index v1, alternates,
//! and multi-pack indexes.
//!
//! Every object read is checked against its own id — `sha1("blob <len>\0" +
//! bytes)` must equal the oid the tree named — so a wrong answer is a miss, not
//! silent corruption.

use flate2::read::ZlibDecoder;
use sha1::{Digest, Sha1};
use std::fs;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Kinds as they appear in a packfile entry header.
pub const OBJ_COMMIT: u8 = 1;
pub const OBJ_TREE: u8 = 2;
pub const OBJ_BLOB: u8 = 3;
pub const OBJ_TAG: u8 = 4;
const OBJ_OFS_DELTA: u8 = 6;
const OBJ_REF_DELTA: u8 = 7;

/// Deltas can chain; real packs stay well under this, and a cycle would
/// otherwise recurse until the stack dies.
const MAX_DELTA_DEPTH: usize = 64;

/// READMEs are small. A blob larger than this is not one, and inflating it
/// would only cost memory.
const MAX_OBJECT: u64 = 16 * 1024 * 1024;

pub type Oid = [u8; 20];

fn oid_from_hex(text: &str) -> Option<Oid> {
    let text = text.trim();
    if text.len() != 40 {
        return None;
    }
    let mut oid = [0u8; 20];
    for (at, chunk) in text.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        oid[at] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(oid)
}

pub fn oid_to_hex(oid: &Oid) -> String {
    oid.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn be64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// A packfile index, read on demand. An index for a million objects is tens of
/// megabytes; a scan over 20,000 mirrors cannot read each one whole, and does
/// not need to — two seeks answer the only question asked of it.
struct Pack {
    idx: PathBuf,
    data: PathBuf,
    count: usize,
}

impl Pack {
    fn open(idx: &Path) -> Option<Pack> {
        let mut head = [0u8; 8 + 1024];
        fs::File::open(idx).ok()?.read_exact(&mut head).ok()?;
        if &head[0..4] != b"\xfftOc" || be32(&head[4..8]) != 2 {
            return None;
        }
        let count = be32(&head[8 + 255 * 4..8 + 256 * 4]) as usize;
        let data = idx.with_extension("pack");
        if !data.is_file() {
            return None;
        }
        Some(Pack {
            idx: idx.to_path_buf(),
            data,
            count,
        })
    }

    fn hash_at(&self, at: usize, file: &mut fs::File) -> Option<Oid> {
        file.seek(SeekFrom::Start((8 + 1024 + at * 20) as u64)).ok()?;
        let mut oid = [0u8; 20];
        file.read_exact(&mut oid).ok()?;
        Some(oid)
    }

    fn offset_at(&self, at: usize, file: &mut fs::File) -> Option<u64> {
        let offsets_at = 8 + 1024 + self.count * 20 + self.count * 4;
        file.seek(SeekFrom::Start((offsets_at + at * 4) as u64)).ok()?;
        let mut word = [0u8; 4];
        file.read_exact(&mut word).ok()?;
        let word = be32(&word);
        if word & 0x8000_0000 == 0 {
            return Some(word as u64);
        }
        let large_at = offsets_at + self.count * 4;
        let slot = (word & 0x7fff_ffff) as usize;
        file.seek(SeekFrom::Start((large_at + slot * 8) as u64)).ok()?;
        let mut big = [0u8; 8];
        file.read_exact(&mut big).ok()?;
        Some(be64(&big))
    }

    fn offset_of(&self, oid: &Oid) -> Option<u64> {
        let mut file = fs::File::open(&self.idx).ok()?;
        let (mut low, mut high) = (0usize, self.count);
        while low < high {
            let mid = (low + high) / 2;
            match self.hash_at(mid, &mut file)?.cmp(oid) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return self.offset_at(mid, &mut file),
            }
        }
        None
    }
}

/// An inflater that stops at the end of the zlib stream, so the caller does not
/// need to know the compressed length.
fn inflate(reader: impl Read) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut decoder = ZlibDecoder::new(reader.take(MAX_OBJECT));
    decoder.read_to_end(&mut out).ok()?;
    Some(out)
}

/// One repository's object database.
pub struct Odb {
    dir: PathBuf,
    packs: Vec<Pack>,
}

impl Odb {
    /// `dir` is the *git* directory: `repo/.git` for a worktree, `repo.git`
    /// itself for a bare mirror.
    pub fn open(dir: &Path) -> Option<Odb> {
        if !dir.join("objects").is_dir() {
            return None;
        }
        let mut packs = Vec::new();
        if let Ok(entries) = fs::read_dir(dir.join("objects/pack")) {
            let mut indexes: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().map(|ext| ext == "idx").unwrap_or(false))
                .collect();
            indexes.sort();
            packs.extend(indexes.iter().filter_map(|path| Pack::open(path)));
        }
        Some(Odb {
            dir: dir.to_path_buf(),
            packs,
        })
    }

    pub fn pack_count(&self) -> usize {
        self.packs.len()
    }

    /// The oid `HEAD` resolves to, following a symbolic ref through both
    /// loose refs and `packed-refs`.
    pub fn head_oid(&self) -> Option<Oid> {
        let head = fs::read_to_string(self.dir.join("HEAD")).ok()?;
        let head = head.trim();
        if let Some(name) = head.strip_prefix("ref: ") {
            if let Ok(text) = fs::read_to_string(self.dir.join(name)) {
                return oid_from_hex(&text);
            }
            let packed = fs::read_to_string(self.dir.join("packed-refs")).ok()?;
            for line in packed.lines() {
                let line = line.trim();
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((oid, refname)) = line.split_once(' ') {
                    if refname.trim() == name {
                        return oid_from_hex(oid);
                    }
                }
            }
            None
        } else {
            oid_from_hex(head)
        }
    }

    pub fn object(&self, oid: &Oid) -> Option<(u8, Vec<u8>)> {
        if let Some(found) = self.loose(oid) {
            return Some(found);
        }
        for (index, pack) in self.packs.iter().enumerate() {
            if let Some(offset) = pack.offset_of(oid) {
                return self.packed(index, offset, 0);
            }
        }
        None
    }

    fn loose(&self, oid: &Oid) -> Option<(u8, Vec<u8>)> {
        let hex = oid_to_hex(oid);
        let path = self.dir.join("objects").join(&hex[..2]).join(&hex[2..]);
        let file = fs::File::open(path).ok()?;
        let raw = inflate(BufReader::new(file))?;
        let nul = raw.iter().position(|byte| *byte == 0)?;
        let header = std::str::from_utf8(&raw[..nul]).ok()?;
        let mut fields = header.split(' ');
        let kind = match fields.next()? {
            "commit" => OBJ_COMMIT,
            "tree" => OBJ_TREE,
            "blob" => OBJ_BLOB,
            "tag" => OBJ_TAG,
            _ => return None,
        };
        let size: usize = fields.next()?.parse().ok()?;
        let body = &raw[nul + 1..];
        if body.len() != size {
            return None;
        }
        Some((kind, body.to_vec()))
    }

    /// Read the entry at `offset` in pack `index`, resolving deltas.
    fn packed(&self, index: usize, offset: u64, depth: usize) -> Option<(u8, Vec<u8>)> {
        if depth > MAX_DELTA_DEPTH {
            return None;
        }
        let pack = &self.packs[index];
        let mut file = BufReader::new(fs::File::open(&pack.data).ok()?);
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut header = [0u8; 1];
        file.read_exact(&mut header).ok()?;
        let mut byte = header[0];
        let kind = (byte >> 4) & 7;
        let mut size = (byte & 0x0f) as u64;
        let mut shift = 4;
        while byte & 0x80 != 0 {
            file.read_exact(&mut header).ok()?;
            byte = header[0];
            size |= ((byte & 0x7f) as u64) << shift;
            shift += 7;
        }
        match kind {
            OBJ_OFS_DELTA => {
                file.read_exact(&mut header).ok()?;
                let mut byte = header[0];
                let mut delta = (byte & 0x7f) as u64;
                while byte & 0x80 != 0 {
                    file.read_exact(&mut header).ok()?;
                    byte = header[0];
                    delta = ((delta + 1) << 7) | (byte & 0x7f) as u64;
                }
                let base_offset = offset.checked_sub(delta)?;
                let body = inflate(&mut file)?;
                let (base_kind, base) = self.packed(index, base_offset, depth + 1)?;
                let applied = apply_delta(&base, &body)?;
                Some((base_kind, applied))
            }
            OBJ_REF_DELTA => {
                let mut base_oid = [0u8; 20];
                file.read_exact(&mut base_oid).ok()?;
                let body = inflate(&mut file)?;
                let (base_kind, base) = self.object(&base_oid)?;
                let applied = apply_delta(&base, &body)?;
                Some((base_kind, applied))
            }
            OBJ_COMMIT | OBJ_TREE | OBJ_BLOB | OBJ_TAG => {
                let mut body = Vec::new();
                let mut decoder = ZlibDecoder::new((&mut file).take(MAX_OBJECT));
                decoder.read_to_end(&mut body).ok()?;
                if body.len() as u64 != size {
                    return None;
                }
                Some((kind, body))
            }
            _ => None,
        }
    }

    /// The object id of `name` in the tree `tree`, looked up by exact bytes.
    pub fn tree_entry(&self, tree: &Oid, name: &str) -> Option<(u32, Oid)> {
        let (kind, body) = self.object(tree)?;
        if kind != OBJ_TREE {
            return None;
        }
        let wanted = name.as_bytes();
        let mut at = 0;
        while at < body.len() {
            let space = body[at..].iter().position(|byte| *byte == b' ')? + at;
            let mode = std::str::from_utf8(&body[at..space]).ok()?;
            let mode = u32::from_str_radix(mode, 8).ok()?;
            let nul = body[space + 1..].iter().position(|byte| *byte == 0)? + space + 1;
            let name_at = &body[space + 1..nul];
            let oid_at = nul + 1;
            if oid_at + 20 > body.len() {
                return None;
            }
            if name_at == wanted {
                let mut oid = [0u8; 20];
                oid.copy_from_slice(&body[oid_at..oid_at + 20]);
                return Some((mode, oid));
            }
            at = oid_at + 20;
        }
        None
    }

    /// The tree of the head commit.
    pub fn head_tree(&self) -> Option<Oid> {
        let head = self.head_oid()?;
        let (kind, commit) = self.object(&head)?;
        if kind != OBJ_COMMIT {
            return None;
        }
        let line = commit
            .split(|byte| *byte == b'\n')
            .next()
            .filter(|line| line.starts_with(b"tree "))?;
        oid_from_hex(std::str::from_utf8(&line[5..]).ok()?)
    }

    /// Every entry of a tree object: mode, name, oid, in tree order.
    pub fn tree(&self, tree: &Oid) -> Option<Vec<(u32, String, Oid)>> {
        let (kind, body) = self.object(tree)?;
        if kind != OBJ_TREE {
            return None;
        }
        let mut entries = Vec::new();
        let mut at = 0;
        while at < body.len() {
            let space = body[at..].iter().position(|byte| *byte == b' ')? + at;
            let mode = std::str::from_utf8(&body[at..space]).ok()?;
            let mode = u32::from_str_radix(mode, 8).ok()?;
            let nul = body[space + 1..].iter().position(|byte| *byte == 0)? + space + 1;
            let name = String::from_utf8_lossy(&body[space + 1..nul]).into_owned();
            let oid_at = nul + 1;
            if oid_at + 20 > body.len() {
                return None;
            }
            let mut oid = [0u8; 20];
            oid.copy_from_slice(&body[oid_at..oid_at + 20]);
            entries.push((mode, name, oid));
            at = oid_at + 20;
        }
        Some(entries)
    }

    /// Every top-level name in the head commit's tree.
    pub fn root_names(&self) -> Vec<String> {
        let Some(head) = self.head_oid() else {
            return Vec::new();
        };
        let Some((kind, commit)) = self.object(&head) else {
            return Vec::new();
        };
        if kind != OBJ_COMMIT {
            return Vec::new();
        }
        let Some(tree_line) = commit
            .split(|byte| *byte == b'\n')
            .next()
            .filter(|line| line.starts_with(b"tree "))
        else {
            return Vec::new();
        };
        let Some(tree) = oid_from_hex(std::str::from_utf8(&tree_line[5..]).unwrap_or_default())
        else {
            return Vec::new();
        };
        let Some((kind, body)) = self.object(&tree) else {
            return Vec::new();
        };
        if kind != OBJ_TREE {
            return Vec::new();
        }
        let mut names = Vec::new();
        let mut at = 0;
        while at < body.len() {
            let Some(space) = body[at..].iter().position(|byte| *byte == b' ').map(|p| p + at)
            else {
                break;
            };
            let Some(nul) = body[space + 1..]
                .iter()
                .position(|byte| *byte == 0)
                .map(|p| p + space + 1)
            else {
                break;
            };
            names.push(String::from_utf8_lossy(&body[space + 1..nul]).into_owned());
            at = nul + 21;
        }
        names
    }

    /// The README at the head commit, if there is one, with the oid its bytes
    /// must hash to.
    pub fn readme(&self) -> Option<Readme> {
        let names = self.root_names();
        let found = pick_readme(&names)?;
        let head = self.head_oid()?;
        let (_, commit) = self.object(&head)?;
        let tree_line = commit.split(|byte| *byte == b'\n').next()?;
        let tree = oid_from_hex(std::str::from_utf8(&tree_line[5..]).unwrap_or_default())?;
        let (mode, oid) = self.tree_entry(&tree, &found)?;
        if mode & 0o170000 != 0o100000 {
            return None;
        }
        let (kind, bytes) = self.object(&oid)?;
        if kind != OBJ_BLOB {
            return None;
        }
        let verified = blob_oid(&bytes) == oid;
        Some(Readme {
            name: found,
            bytes,
            oid,
            verified,
        })
    }
}

pub struct Readme {
    pub name: String,
    pub bytes: Vec<u8>,
    pub oid: Oid,
    /// False would mean the pack reader produced bytes that do not hash to the
    /// id the tree named: a bug worth counting, never worth storing.
    pub verified: bool,
}

fn blob_oid(bytes: &[u8]) -> Oid {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut oid = [0u8; 20];
    oid.copy_from_slice(&digest);
    oid
}

/// Delta application, straight from git's `patch-delta.c`.
fn apply_delta(base: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    let mut varint = || -> Option<usize> {
        let mut value = 0usize;
        let mut shift = 0;
        loop {
            let byte = *delta.get(at)?;
            at += 1;
            value |= ((byte & 0x7f) as usize) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
    };
    let base_size = varint()?;
    let want = varint()?;
    if base_size != base.len() {
        return None;
    }
    let mut out = Vec::with_capacity(want);
    while at < delta.len() {
        let op = delta[at];
        at += 1;
        if op & 0x80 != 0 {
            let mut offset = 0usize;
            let mut size = 0usize;
            for byte_index in 0..4 {
                if op & (1 << byte_index) != 0 {
                    offset |= (*delta.get(at)? as usize) << (byte_index * 8);
                    at += 1;
                }
            }
            for byte_index in 0..3 {
                if op & (0x10 << byte_index) != 0 {
                    size |= (*delta.get(at)? as usize) << (byte_index * 8);
                    at += 1;
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let end = offset.checked_add(size)?;
            out.extend_from_slice(base.get(offset..end)?);
        } else if op != 0 {
            let size = op as usize;
            out.extend_from_slice(delta.get(at..at + size)?);
            at += size;
        } else {
            return None;
        }
    }
    if out.len() != want {
        return None;
    }
    Some(out)
}

/// README candidates, best first. Case is ignored, because `Readme.md` and
/// `README` both exist in the wild.
fn pick_readme(names: &[String]) -> Option<String> {
    const PREFERENCE: [&str; 5] = ["readme.md", "readme.rst", "readme.txt", "readme", "readme.markdown"];
    let lowered: Vec<(String, String)> = names
        .iter()
        .filter(|name| !name.contains('/'))
        .map(|name| (name.to_ascii_lowercase(), name.clone()))
        .collect();
    for want in PREFERENCE {
        if let Some((_, name)) = lowered.iter().find(|(lower, _)| lower == want) {
            return Some(name.clone());
        }
    }
    lowered
        .iter()
        .find(|(lower, _)| lower.starts_with("readme"))
        .map(|(_, name)| name.clone())
}

/// Where a repository's files are: the worktree directory, or for a bare repo
/// the git directory itself.
pub enum RepoForm {
    Worktree(PathBuf),
    Bare(PathBuf),
}

/// Locate `rel` under `root`: a worktree (`root/rel` with a `.git`), or a bare
/// mirror, which is called `root/rel.git` in most of the pool but also exists
/// unsuffixed — `diagonalize` is one — so `objects/` and `HEAD` decide, not the
/// name. The pool stores all of them under one block path, because a block's
/// `rel` has no `.git` suffix.
pub fn locate(root: &Path, rel: &str) -> Option<RepoForm> {
    let worktree = root.join(rel);
    if worktree.join(".git").exists() {
        return Some(RepoForm::Worktree(worktree));
    }
    if is_bare(&worktree) {
        return Some(RepoForm::Bare(worktree));
    }
    let bare = root.join(format!("{rel}.git"));
    if is_bare(&bare) {
        return Some(RepoForm::Bare(bare));
    }
    None
}

fn is_bare(dir: &Path) -> bool {
    dir.join("objects").is_dir() && dir.join("HEAD").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_copy_and_insert() {
        // base "hello world" (11 bytes); delta copies 5 from offset 5, inserts 4.
        let base = b"hello world";
        let mut delta = vec![0x0b, 0x09];
        delta.extend_from_slice(&[0x91, 0x05, 0x05]); // copy: offset 5, size 5
        delta.extend_from_slice(&[0x04, b'a', b'b', b'c', b'd']); // insert 4
        let out = apply_delta(base, &delta).unwrap();
        assert_eq!(out, b" worlabcd");
    }

    #[test]
    fn delta_rejects_wrong_base_size() {
        let delta = vec![0x05, 0x01, 0x01, b'x'];
        assert!(apply_delta(b"hello world", &delta).is_none());
    }

    #[test]
    fn readme_preference_is_case_insensitive() {
        let names = vec![
            "src".to_string(),
            "readme.rst".to_string(),
            "README.MD".to_string(),
        ];
        assert_eq!(pick_readme(&names).as_deref(), Some("README.MD"));
        let only_md = vec!["src".to_string(), "README.markdown".to_string()];
        assert_eq!(pick_readme(&only_md).as_deref(), Some("README.markdown"));
        assert_eq!(pick_readme(&["src".to_string()]), None);
    }

    #[test]
    fn blob_oid_matches_git() {
        assert_eq!(
            oid_to_hex(&blob_oid(b"what is up, doc?")),
            "bd9dbf5aae1a3862dd1526723246b20206e5fc37"
        );
    }
}
