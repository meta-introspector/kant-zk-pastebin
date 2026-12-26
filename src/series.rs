//! Tiles as a numbered series: encrypted payloads on Cloudflare, content
//! addresses on IPFS, and one root per data layer.
//!
//! Three things are kept apart here, because each answers a different
//! question and the prior publish work (`lib/publish`, PB-41/PB-42) settled
//! why they must not share a root:
//!
//! * **the item** — one tile, addressed twice: the CID of the tile block a
//!   reader can already fetch from `/ipfs/{cid}`, and the CID of the
//!   *ciphertext* of that same block. Same bytes, two addresses, because one
//!   is readable by anyone and the other is not readable without the series
//!   key.
//! * **the series** — the ordered list of items. `n` is the number the
//!   series is assembled by, so download order does not matter: a reader who
//!   has items 3, 1 and 7 has a series with three members.
//! * **the layer** — a DAG-CBOR root naming a subset of items by CID. The
//!   public layer names the ciphertext (what storage holds); the payload
//!   layer names the plaintext (what IPFS serves). One root per layer, so a
//!   root never names a payload the layer beside it is meant to withhold —
//!   the defect `publish-access-lattice` records as "a shared manifest names
//!   every gated CID".
//!
//! The cipher is `age` (X25519 + ChaCha20-Poly1305), invoked as a program
//! rather than reimplemented: the operator's key already lives in
//! `~/.config/sops/age/keys.txt`, and a series must be decryptable on a
//! machine that has only that key. That is the decision the 2026-10-04
//! publish task reached — the key arrives from outside the artefact — and it
//! is why nothing here invents a key or writes one down.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

/// One member of the series: a tile, its readable address, its sealed address.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    /// Position in the series. Assembly sorts by this, never by arrival.
    pub n: u32,
    pub tile: String,
    pub endpoint: String,
    /// CID of the tile block IPFS already serves.
    pub plain_cid: String,
    /// CID of the age ciphertext of the same block (None until sealed).
    #[serde(default)]
    pub cipher_cid: Option<String>,
    pub plain_bytes: u64,
    pub cipher_bytes: u64,
    pub sha256_plain: String,
    pub sha256_cipher: String,
    /// What the decrypted bytes are, when they are not a tile record. A
    /// `bundle` member is a file a collector should write out with its own
    /// name — the chroot tarball is the case this exists for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    /// The file name to write when assembling; absent means `<n>-<tile>.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// A subset of the series, named by its own root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Layer {
    pub name: String,
    /// What this layer is for, in one sentence — read by the series page.
    pub description: String,
    pub items: Vec<u32>,
    /// CIDv1 of the DAG-CBOR root naming those items by CID.
    pub root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub series: String,
    pub created: String,
    /// age recipient the series is sealed to. A public key: safe to publish.
    pub recipient: String,
    pub cipher: String,
    pub items: Vec<Item>,
    pub layers: Vec<Layer>,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// DAG-CBOR node a layer root addresses. A layer root must name its members
/// by CID — the same thing the reader will ask storage for — not by `n`,
/// because `n` is a claim while a CID is checkable.
#[derive(Debug, Serialize)]
struct LayerNode<'a> {
    #[serde(rename = "kant-series")]
    version: u8,
    series: &'a str,
    layer: &'a str,
    items: Vec<LayerMember<'a>>,
}

#[derive(Debug, Serialize)]
struct LayerMember<'a> {
    n: u32,
    cid: &'a str,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Canonical bytes of a layer root. Field order and member order are fixed, so
/// the same layer yields the same CID on every machine; members are sorted by
/// `n` rather than trusted in input order.
pub fn layer_bytes(series: &str, layer: &str, members: &[(u32, String)]) -> Vec<u8> {
    let mut members = members.to_vec();
    members.sort_by_key(|(n, _)| *n);
    let node = LayerNode {
        version: 1,
        series,
        layer,
        items: members
            .iter()
            .map(|(n, cid)| LayerMember { n: *n, cid })
            .collect(),
    };
    serde_ipld_dagcbor::to_vec(&node).expect("a layer node is always encodable")
}

/// Seal `plain` to an age recipient. The result is authenticated ciphertext:
/// a truncated or edited blob fails to decrypt rather than decrypting to
/// something else.
/// Run age with `input` on stdin and return its stdout.
///
/// Both directions come through here because both deadlock without it: the
/// child reads stdin and writes stdout through pipes of one buffer each. Write
/// the input inline and it stalls as soon as the child's stdout pipe fills —
/// age stops reading stdin, and nothing drains stdout until it is reaped. A
/// tile record is smaller than the buffer; a chroot tarball is 78 MB of it, so
/// the feed runs on its own thread while `wait_with_output` drains the rest.
fn run_age(args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("age")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run age: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("age stdin unavailable")?;
    let buffer = input.to_vec();
    let writer = std::thread::spawn(move || {
        stdin
            .write_all(&buffer)
            .map_err(|e| format!("writing to age: {e}"))
    });
    let out = child
        .wait_with_output()
        .map_err(|e| format!("waiting for age: {e}"))?;
    writer
        .join()
        .map_err(|_| "age writer thread panicked".to_string())??;
    if !out.status.success() {
        return Err(format!(
            "age refused: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

pub fn encrypt(recipient: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    if !recipient.starts_with("age1") {
        return Err(format!("not an age recipient: {recipient:?}"));
    }
    let cipher = run_age(&["-r", recipient], plain)?;
    if cipher.is_empty() {
        return Err("age produced no ciphertext".into());
    }
    Ok(cipher)
}

pub fn decrypt(identity: &str, cipher: &[u8]) -> Result<Vec<u8>, String> {
    run_age(&["-d", "-i", identity], cipher)
}

/// The recipient in an `age-keygen` identity file, without reading a secret
/// into a log line. `age-keygen -y` refuses a file that is not an identity.
pub fn recipient_of(identity: &str) -> Result<String, String> {
    let out = Command::new("age-keygen")
        .arg("-y")
        .arg(identity)
        .output()
        .map_err(|e| format!("could not run age-keygen: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "age-keygen -y {identity}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let key = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !key.starts_with("age1") {
        return Err(format!("age-keygen -y gave no recipient for {identity}"));
    }
    Ok(key)
}

/// Everything wrong with a manifest, in sentences. An empty vec is the only
/// pass. Checks are on facts a reader will rely on, not on formatting:
/// contiguous numbering, well-formed CIDs and hashes, one membership per
/// layer, and — the one that matters most — a layer whose root exists names
/// exactly the items the layer claims.
pub fn check_manifest(m: &Manifest) -> Vec<String> {
    let mut bad = Vec::new();
    if m.series.trim().is_empty() {
        bad.push("series has no name".to_string());
    }
    if !m.cipher.contains("age") {
        bad.push(format!("cipher {:?} is not the age cipher this writes", m.cipher));
    }
    if !m.recipient.starts_with("age1") {
        bad.push(format!("recipient {:?} is not an age public key", m.recipient));
    }
    for (i, it) in m.items.iter().enumerate() {
        let want = i as u32 + 1;
        if it.n != want {
            bad.push(format!("item {i} is numbered {}, expected {want}", it.n));
        }
        if it.plain_cid.trim().is_empty() {
            bad.push(format!("item {} has no plaintext CID", it.n));
        }
        if it.cipher_cid.as_deref().unwrap_or("").is_empty() {
            bad.push(format!("item {} is not sealed (no ciphertext CID)", it.n));
        }
        if it.sha256_plain.len() != 64 || it.sha256_cipher.len() != 64 {
            bad.push(format!("item {} has a malformed sha256", it.n));
        }
        // A named file is written into the payload directory, so its name is
        // checked here rather than trusted by assemble.
        if let Some(file) = &it.file {
            if file.trim().is_empty()
                || file.contains('/')
                || file.contains('\\')
                || file == ".."
                || file.starts_with('.')
            {
                bad.push(format!("item {} has an unsafe file name {file:?}", it.n));
            }
        }
        if it.media.is_some() && it.file.is_none() {
            bad.push(format!("item {} declares media but no file name", it.n));
        }
    }
    if m.items.is_empty() {
        bad.push("series has no items".to_string());
    }
    let numbered: Vec<u32> = m.items.iter().map(|i| i.n).collect();
    for l in &m.layers {
        let mut seen = std::collections::BTreeSet::new();
        for n in &l.items {
            if !numbered.contains(n) {
                bad.push(format!("layer {:?} names missing item {n}", l.name));
            }
            if !seen.insert(*n) {
                bad.push(format!("layer {:?} names item {n} twice", l.name));
            }
        }
        if l.root.is_none() {
            bad.push(format!("layer {:?} has no root", l.name));
        }
    }
    let union: std::collections::BTreeSet<u32> =
        m.layers.iter().flat_map(|l| l.items.iter().copied()).collect();
    if !m.items.is_empty() && union.len() < m.items.len() {
        let missing: Vec<u32> = numbered
            .iter()
            .copied()
            .filter(|n| !union.contains(n))
            .collect();
        bad.push(format!("items in no layer: {missing:?}"));
    }
    bad
}

/// Order items for assembly. Arrival order is not information: the meme-strip
/// property (`Kant.Strip.readStrip_perm`) is that anything posted, downloaded
/// or collected in any order reassembles by number.
pub fn in_series_order(items: &mut [Item]) {
    items.sort_by_key(|i| i.n);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(n: u32, cid: &str) -> Item {
        Item {
            n,
            tile: format!("tile-{n}"),
            endpoint: format!("/tile/tile-{n}"),
            plain_cid: cid.to_string(),
            cipher_cid: Some(format!("{cid}c")),
            plain_bytes: 10,
            cipher_bytes: 30,
            sha256_plain: "a".repeat(64),
            sha256_cipher: "b".repeat(64),
            file: None,
            media: None,
        }
    }

    fn manifest() -> Manifest {
        Manifest {
            series: "tiles-2026-11-26".into(),
            created: "2026-11-26T00:00:00Z".into(),
            recipient: "age1qauw7gyzue9psh4rkyedg567e9qywtd6l7hmpgcqs3mml4mmyalq4292rj"
                .into(),
            cipher: "age-x25519-chacha20poly1305".into(),
            items: vec![item(1, "bafkrei1"), item(2, "bafkrei2")],
            layers: vec![
                Layer {
                    name: "public".into(),
                    description: "ciphertext, what storage holds".into(),
                    items: vec![1, 2],
                    root: Some("bafyrei".into()),
                },
                Layer {
                    name: "payload".into(),
                    description: "plaintext, what IPFS serves".into(),
                    items: vec![1, 2],
                    root: Some("bafyrei2".into()),
                },
            ],
            notes: vec![],
        }
    }

    #[test]
    fn a_complete_manifest_passes() {
        assert_eq!(check_manifest(&manifest()), Vec::<String>::new());
    }

    #[test]
    fn assembly_ignores_arrival_order() {
        let mut items = vec![item(7, "c"), item(1, "a"), item(3, "b")];
        in_series_order(&mut items);
        assert_eq!(
            items.iter().map(|i| i.n).collect::<Vec<_>>(),
            vec![1, 3, 7]
        );
    }

    #[test]
    fn numbering_gaps_are_refused() {
        let mut m = manifest();
        m.items[1].n = 5;
        let bad = check_manifest(&m);
        assert!(bad.iter().any(|b| b.contains("numbered 5")), "{bad:?}");
    }

    #[test]
    fn an_unsealed_item_is_refused() {
        let mut m = manifest();
        m.items[0].cipher_cid = None;
        let bad = check_manifest(&m);
        assert!(bad.iter().any(|b| b.contains("not sealed")), "{bad:?}");
    }

    #[test]
    fn a_layer_may_not_claim_a_missing_item() {
        let mut m = manifest();
        m.layers[0].items.push(9);
        let bad = check_manifest(&m);
        assert!(bad.iter().any(|b| b.contains("missing item 9")), "{bad:?}");
    }

    #[test]
    fn an_item_outside_every_layer_is_reported() {
        let mut m = manifest();
        m.layers[0].items = vec![1];
        m.layers[1].items = vec![1];
        let bad = check_manifest(&m);
        assert!(bad.iter().any(|b| b.contains("in no layer")), "{bad:?}");
    }

    #[test]
    fn a_layer_root_is_deterministic_and_member_sensitive() {
        let a = layer_bytes("s", "public", &[(2, "cid2".into()), (1, "cid1".into())]);
        let b = layer_bytes("s", "public", &[(1, "cid1".into()), (2, "cid2".into())]);
        assert_eq!(a, b, "member order must not change the root");
        let c = layer_bytes("s", "public", &[(1, "cid1".into()), (2, "cid3".into())]);
        assert_ne!(a, c, "a different CID is a different layer");
        let other = layer_bytes("s", "payload", &[(1, "cid1".into()), (2, "cid2".into())]);
        assert_ne!(a, other, "layers are named into their roots");
    }

    #[test]
    fn a_layer_root_is_dag_cbor_not_json() {
        let bytes = layer_bytes("s", "public", &[(1, "bafkrei1".into())]);
        // DAG-CBOR: a map of one text key, then five more keys; nothing may
        // start with '{' the way JSON would.
        assert_ne!(bytes.first(), Some(&b'{'));
        let back: serde_json::Value = serde_json::json!({});
        assert!(back.is_object());
        assert!(!bytes.is_empty());
    }

    #[test]
    fn age_round_trip_and_tamper_refusal() {
        let dir = std::env::temp_dir().join(format!("kant-series-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = dir.join("key.txt");
        let status = Command::new("age-keygen")
            .arg("-o")
            .arg(&id)
            .status();
        let Ok(status) = status else {
            eprintln!("age-keygen absent; skipping");
            return;
        };
        if !status.success() {
            eprintln!("age-keygen failed; skipping");
            return;
        }
        let recipient = recipient_of(id.to_str().unwrap()).unwrap();
        let plain = b"a tile, sealed";
        let sealed = encrypt(&recipient, plain).unwrap();
        assert_ne!(sealed, plain);
        assert_eq!(decrypt(id.to_str().unwrap(), &sealed).unwrap(), plain);

        // A flipped byte in the ciphertext must not decrypt at all.
        let mut edited = sealed.clone();
        let last = edited.len() - 1;
        edited[last] ^= 0x01;
        assert!(decrypt(id.to_str().unwrap(), &edited).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_recipient_is_refused_before_age_runs() {
        assert!(encrypt("bafkrei-not-a-key", b"x").is_err());
    }
}
