//! The one protocol this network speaks: "give me the block with this CID".
//!
//! It is deliberately not bitswap. Bitswap's want-list machinery exists to
//! trade with strangers in a swarm; this node has a block store, a handful of
//! known peers, and a relay, and what it needs to answer is exactly one
//! question — do you have this block? — with a hash the receiver checks
//! anyway. A request is a CID; a response is raw bytes or an error string.
//!
//! CBOR rather than JSON because the response carries block bytes: JSON would
//! inflate them by a third to describe data both sides already understand.
//! The size caps are not decoration — without them a peer can make the codec
//! allocate 10 MiB per stream by claiming a large frame.

use std::time::Duration;

use libp2p::request_response::{self, ProtocolSupport};
use libp2p::swarm::StreamProtocol;
use serde::{Deserialize, Serialize};

/// Versioned so a future format change cannot be mistaken for this one.
pub const PROTOCOL: &str = "/kant/block/1";

/// Same ceiling the HTTP block route enforces (16 MiB). A block bigger than
/// this is not a paste block; libp2p's default would happily buffer 10 MiB of
/// attacker-chosen length, and this makes the limit explicit.
pub const MAX_BLOCK_BYTES: u64 = 16 * 1024 * 1024;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockRequest {
    pub cid: String,
    /// Present only when the sender is *giving* a block rather than asking for
    /// one. Defaulted so a fetch from an older peer still decodes.
    #[serde(default)]
    pub data: Option<Vec<u8>>,
}

impl BlockRequest {
    pub fn get(cid: impl ToString) -> Self {
        Self { cid: cid.to_string(), data: None }
    }

    pub fn put(cid: impl ToString, data: Vec<u8>) -> Self {
        Self { cid: cid.to_string(), data: Some(data) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockResponse {
    pub cid: String,
    /// Present when the peer has the block. `None` means "no", which is a
    /// perfectly good answer and is kept distinct from an error.
    pub data: Option<Vec<u8>>,
    pub error: Option<String>,
    /// The answer to a `put`: the block was verified and written. Kept apart
    /// from `data` so a pushed block is not echoed back over the wire.
    #[serde(default)]
    pub stored: bool,
}

impl BlockResponse {
    pub fn have(cid: &str, data: Vec<u8>) -> Self {
        Self { cid: cid.to_string(), data: Some(data), error: None, stored: false }
    }

    pub fn missing(cid: &str) -> Self {
        Self { cid: cid.to_string(), data: None, error: None, stored: false }
    }

    pub fn failed(cid: &str, error: impl Into<String>) -> Self {
        Self { cid: cid.to_string(), data: None, error: Some(error.into()), stored: false }
    }

    /// A push that the receiving store accepted after verifying the hash.
    pub fn stored(cid: &str) -> Self {
        Self { cid: cid.to_string(), data: None, error: None, stored: true }
    }
}

pub type Codec = request_response::cbor::codec::Codec<BlockRequest, BlockResponse>;
pub type Behaviour = request_response::Behaviour<Codec>;

pub fn codec() -> Codec {
    Codec::default()
        .set_request_size_maximum(4 * 1024)
        .set_response_size_maximum(MAX_BLOCK_BYTES + 1024)
}

pub fn behaviour() -> Behaviour {
    request_response::Behaviour::with_codec(
        codec(),
        [(StreamProtocol::new(PROTOCOL), ProtocolSupport::Full)],
        request_response::Config::default().with_request_timeout(REQUEST_TIMEOUT),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_roundtrips_through_cbor() {
        let original = BlockResponse::have("bafkrei…", b"bytes".to_vec());
        let mut encoded = Vec::new();
        ciborium::into_writer(&original, &mut encoded).unwrap();
        let decoded: BlockResponse = ciborium::from_reader(encoded.as_slice()).unwrap();
        assert_eq!(decoded.cid, original.cid);
        assert_eq!(decoded.data.unwrap(), b"bytes");
        assert!(decoded.error.is_none());
    }

    #[test]
    fn a_missing_block_is_not_an_error() {
        let r = BlockResponse::missing("bafkrei…");
        assert!(r.data.is_none());
        assert!(r.error.is_none());
    }
}
