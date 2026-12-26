//! Publishing pipeline for pastes: read a private paste, mask secret-shaped
//! text, seal the masked body with age, then address the ciphertext on IPFS
//! and copy it to Cloudflare R2.
//!
//! The plaintext never leaves this process and is never stored on IPFS. The
//! manifest carries the hash of the redacted plaintext (so a collector can
//! check it after decrypting), but its only layer names ciphertext CIDs —
//! the same split `series.rs` records.

use crate::redact;
use crate::series::{layer_bytes, sha256_hex, Item, Layer, Manifest};

/// One paste after redaction, ready to be sealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub id: String,
    /// Redacted plaintext. Kept in memory only.
    pub plain: Vec<u8>,
    /// True when `redact::scrub` changed the body.
    pub redacted: bool,
    /// Human-readable notes; never contain a secret value.
    pub notes: Vec<String>,
}

/// Mask secret-shaped text in `body`. Non-UTF-8 input is handled lossily, the
/// same way the paste views read it.
pub fn prepare(id: &str, body: &[u8]) -> Prepared {
    let text = String::from_utf8_lossy(body);
    let scrubbed = redact::scrub(&text);
    let redacted = scrubbed != text;
    let mut notes = Vec::new();
    if redacted {
        notes.push(format!(
            "paste {id}: secret-shaped text was masked before sealing"
        ));
    }
    Prepared {
        id: id.to_string(),
        plain: scrubbed.into_bytes(),
        redacted,
        notes,
    }
}

/// File name a collector writes after `age -d`. Unsafe characters become `_`.
pub fn safe_file(id: &str) -> String {
    let mut stem: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if stem.is_empty() || stem.starts_with('.') {
        stem = format!("paste_{stem}");
    }
    format!("{stem}.txt")
}

/// One series member: the paste id, its redacted plaintext address and the
/// ciphertext address. `plain_cid` is computed locally and its block is not
/// stored, so the readable bytes are not fetchable from IPFS.
pub fn item(n: u32, p: &Prepared, sealed: &[u8], cipher_cid: &str) -> Item {
    Item {
        n,
        tile: p.id.clone(),
        endpoint: String::new(),
        plain_cid: crate::ipfs::local_cid(&p.plain),
        cipher_cid: Some(cipher_cid.to_string()),
        plain_bytes: p.plain.len() as u64,
        cipher_bytes: sealed.len() as u64,
        sha256_plain: sha256_hex(&p.plain),
        sha256_cipher: sha256_hex(sealed),
        media: Some("text/plain".to_string()),
        file: Some(safe_file(&p.id)),
    }
}

pub const PUBLIC_LAYER: &str = "public";

/// The only layer a paste series publishes: ciphertext CIDs.
pub fn manifest(
    series: &str,
    created: &str,
    recipient: &str,
    items: Vec<Item>,
    notes: Vec<String>,
) -> Manifest {
    let members: Vec<u32> = items.iter().map(|i| i.n).collect();
    let layer = Layer {
        name: PUBLIC_LAYER.to_string(),
        description: "sealed pastes as storage holds them, addressed by ciphertext CID".to_string(),
        items: members,
        root: None,
    };
    Manifest {
        series: series.to_string(),
        created: created.to_string(),
        recipient: recipient.to_string(),
        cipher: "age-x25519-chacha20poly1305".to_string(),
        items,
        layers: vec![layer],
        notes,
    }
}

/// DAG-CBOR bytes of the public layer root, naming only ciphertext CIDs.
pub fn public_layer_bytes(series: &str, items: &[Item]) -> Vec<u8> {
    let members: Vec<(u32, String)> = items
        .iter()
        .map(|i| (i.n, i.cipher_cid.clone().unwrap_or_default()))
        .collect();
    layer_bytes(series, PUBLIC_LAYER, &members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::series::check_manifest;

    #[test]
    fn a_secret_is_masked_before_sealing() {
        let body = b"token sk-abcdefghijklmnopqrstuvwxyz012345 end";
        let p = prepare("p1", body);
        assert!(p.redacted, "a secret-shaped string must be reported");
        let text = String::from_utf8(p.plain.clone()).unwrap();
        assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz012345"), "{text}");
        assert!(text.contains("[redacted:"), "{text}");
        assert!(p.notes.iter().all(|n| !n.contains("sk-abcdef")));
    }

    #[test]
    fn clean_text_is_unchanged_and_not_flagged() {
        let body = b"cid bafkreie4dp63sbbil5yxyz and prose";
        let p = prepare("p2", body);
        assert!(!p.redacted);
        assert_eq!(p.plain, body.to_vec());
        assert!(p.notes.is_empty());
    }

    #[test]
    fn manifest_publishes_only_ciphertext_cids() {
        let p = prepare("p3", b"plain secret sk-abcdefghijklmnopqrstuvwxyz012345");
        let sealed = b"ciphertext-bytes";
        let it = item(1, &p, sealed, "bafkreicipher");
        let mut m = manifest("s", "2026-12-16T00:00:00Z", "age1test", vec![it], p.notes.clone());
        m.layers[0].root = Some("bafyreilayer".to_string());
        assert_eq!(check_manifest(&m), Vec::<String>::new());
        assert_eq!(m.layers.len(), 1);
        assert_eq!(m.layers[0].name, PUBLIC_LAYER);
        assert_ne!(m.items[0].plain_cid, "bafkreicipher");
        assert_eq!(m.items[0].cipher_cid.as_deref(), Some("bafkreicipher"));
        // The layer bytes name the ciphertext CID, never the plaintext CID.
        let bytes = public_layer_bytes("s", &m.items);
        let layer_cid = crate::ipfs::local_cid(&bytes);
        assert_ne!(layer_cid, m.items[0].plain_cid);
    }

    #[test]
    fn unsafe_ids_get_safe_file_names() {
        assert_eq!(safe_file("20261216_abc"), "20261216_abc.txt");
        assert_eq!(safe_file("../x/y"), "___x_y.txt");
        assert_eq!(safe_file(".hidden"), "_hidden.txt");
    }
}
