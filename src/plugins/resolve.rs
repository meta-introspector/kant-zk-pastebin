// Resolve plugin — the resolver, as a plugin.
//
// A resolver is not a subsystem. Turning a rendered artifact into its content
// address is the same kind of work every other plugin does: take bytes, return
// a small map of results. So it is registered in the same registry, appears in
// `/plugins`, and can be replaced by another plugin under the same name — a
// cache in front of a store, a remote pin service — without the circuit code
// learning anything new.
//
// An element of a circuit is decomposed into functions this way: the tile's
// `render` produces the artifact bytes, and `resolve` addresses them. Each
// function is separately callable and separately replaceable.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Multicodec for a raw block: the bytes as they are, with no envelope.
const RAW: u64 = 0x55;
/// Multicodec for sha2-256, whose digest is always 32 bytes.
const SHA2_256: u8 = 0x12;

pub struct ResolvePlugin;

impl ResolvePlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ResolvePlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// The name the circuit calls this resolver by.
pub const NAME: &str = "resolve";

/// CIDv1, raw codec, sha2-256, written the way `ipfs add --raw-leaves
/// --cid-version=1` writes it: `bafkrei…`.
///
/// The bytes are the artifact, not a document about it — a resolver that
/// returns a CID for an envelope instead would be addressing something nobody
/// can fetch. Callers who want an envelope address the envelope.
pub fn raw_cid(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut raw = Vec::with_capacity(4 + digest.len());
    raw.push(0x01); // CIDv1
    raw.extend(crate::circuit::varint(RAW));
    raw.push(SHA2_256);
    raw.push(digest.len() as u8);
    raw.extend_from_slice(&digest);
    format!("b{}", data_encoding::BASE32_NOPAD.encode(&raw).to_lowercase())
}

impl Plugin for ResolvePlugin {
    fn name(&self) -> &str {
        NAME
    }

    fn version(&self) -> &str {
        "1"
    }

    fn description(&self) -> &str {
        "Content-address a rendered artifact (CIDv1, raw, sha2-256)"
    }

    /// Input: the artifact bytes in `content`. `extra["mediaType"]` names the
    /// type the artifact is of, defaulting to the input's `mime`; an
    /// `extra["tile"]` is echoed back so a caller resolving many nodes can map
    /// a result to the function that produced it.
    fn execute(&self, input: &PluginInput) -> PluginResult {
        let media_type = input
            .extra
            .get("mediaType")
            .or_else(|| input.extra.get("mime"))
            .cloned()
            .unwrap_or_else(|| input.mime.clone());

        let mut out: HashMap<String, String> = HashMap::new();
        out.insert("cid".into(), raw_cid(&input.content));
        out.insert("mediaType".into(), media_type);
        out.insert("bytes".into(), input.content.len().to_string());
        if let Some(tile) = input.extra.get("tile") {
            out.insert("tile".into(), tile.clone());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PasteMeta;

    fn input(bytes: &[u8]) -> PluginInput {
        PluginInput {
            id: "i".into(),
            content: bytes.to_vec(),
            mime: "text/html".into(),
            url: "http://h/paste/i".into(),
            extra: HashMap::new(),
            meta: PasteMeta::default(),
        }
    }

    #[test]
    fn the_address_is_the_one_ipfs_computes() {
        // Both vectors come from `ipfs add -q --raw-leaves --only-hash
        // --cid-version=1`, not from this code: they are what the network
        // would call these bytes, and the point is that we agree with it.
        assert_eq!(
            raw_cid(b""),
            "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku"
        );
        assert_eq!(
            raw_cid(b"hello\n"),
            "bafkreicysg23kiwv34eg2d7qweipxwosdo2py4ldv42nbauguluen5v6am"
        );
    }

    #[test]
    fn the_artifact_is_addressed_as_raw_not_as_a_document() {
        // A raw CIDv1 with sha2-256 always reads `bafkrei…`; a dag-cbor one
        // (`bafyrei…`) would mean we had hashed an envelope around the bytes.
        let cid = raw_cid(b"<p>hi</p>");
        assert!(cid.starts_with("bafkrei"), "{cid}");
        assert_eq!(cid.len(), 59);
    }

    #[test]
    fn resolving_returns_the_address_and_what_was_addressed() {
        let mut i = input(b"<p>hi</p>");
        i.extra.insert("tile".into(), "org_tile".into());
        let out = ResolvePlugin::new().execute(&i).unwrap();
        assert_eq!(out["cid"], raw_cid(b"<p>hi</p>"));
        assert_eq!(out["mediaType"], "text/html");
        assert_eq!(out["bytes"], "9");
        assert_eq!(out["tile"], "org_tile");
    }

    #[test]
    fn the_media_type_can_be_stated_by_the_caller() {
        let mut i = input(b"{}");
        i.extra.insert("mediaType".into(), "application/json".into());
        let out = ResolvePlugin::new().execute(&i).unwrap();
        assert_eq!(out["mediaType"], "application/json");
    }
}
