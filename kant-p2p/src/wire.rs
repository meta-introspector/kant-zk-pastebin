//! The Kant wire format, in Rust.
//!
//! The browser client (`web/kantzk.mjs`, `web/kant-net.mjs`) and the Lean
//! development (`RequestProject/Kant/Clipboard.lean`, `Relay.lean`) already
//! define a line as **hex fields joined by `:`**, with a self-certifying
//! 32-byte digest in the last field. The block protocol does not need a second
//! encoding, so this module is the one implementation of that format on the
//! server side: a room line posted by a page parses here byte for byte, and a
//! line this node prints is accepted by the page.
//!
//! Two properties are load-bearing and are the ones the Lean development
//! proves (`Kant/Wire.lean`):
//!
//! * `decode (encode e) = some e` for every well-formed envelope, and
//! * a `kzchat` line is accepted only when its witness matches its content, so
//!   a relay that edits a line is caught by the reader, not trusted.
//!
//! The digest is the same four salted FNV-1a rounds the Lean `Kant.Bytes`
//! module uses. It is *not* a cryptographic hash and does not claim to be: it
//! is a content witness checked by peers that already know each other's room.
//! Block bytes are still addressed by real multihash CIDs.

/// Tag of a chat line. A line with any other tag is not chat.
pub const TAG_CHAT: &[u8] = b"kzchat";

const FNV_OFFSET: u64 = 14_695_981_039_346_656_037;
const FNV_PRIME: u64 = 1_099_511_628_211;

/// One FNV-1a round over `bytes`, 64 bits.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Four salted rounds, big-endian, 32 bytes — `Kant.Bytes.digest`.
pub fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..4u8 {
        let mut salted = Vec::with_capacity(bytes.len() + 1);
        salted.push(i);
        salted.extend_from_slice(bytes);
        out[i as usize * 8..i as usize * 8 + 8].copy_from_slice(&fnv1a(&salted).to_be_bytes());
    }
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Strict: an odd length or a non-hex character is `None`, never a guess.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// The witness of a byte string: 64 lowercase hex characters.
pub fn witness(bytes: &[u8]) -> String {
    hex_encode(&digest(bytes))
}

/// An envelope: a tag and its fields, before it is written down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub tag: Vec<u8>,
    pub fields: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    NotAnEnvelope,
    Empty,
    WrongTag,
    WrongFieldCount(usize),
    BadWitness,
    NotAscii,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::NotAnEnvelope => write!(f, "not an envelope: fields must be even-length hex"),
            WireError::Empty => write!(f, "empty line"),
            WireError::WrongTag => write!(f, "a line for another tag was refused"),
            WireError::WrongFieldCount(n) => write!(f, "a chat line has five fields, this one has {n}"),
            WireError::BadWitness => write!(f, "the witness does not match the content"),
            WireError::NotAscii => write!(f, "a text field is not ASCII"),
        }
    }
}

impl std::error::Error for WireError {}

/// `hex(tag):hex(f1):hex(f2)…` — `Kant.Clipboard.Envelope.encode`.
pub fn encode(tag: &[u8], fields: &[&[u8]]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(fields.len() + 1);
    parts.push(hex_encode(tag));
    for f in fields {
        parts.push(hex_encode(f));
    }
    parts.join(":")
}

/// `Kant.Clipboard.Envelope.decode`, strict. An empty field is legal and means
/// the empty byte string: `natToBytesBE 0` is `[]`, so `seq = 0` is written as
/// nothing at all between two separators.
pub fn decode(s: &str) -> Result<Envelope, WireError> {
    if s.is_empty() {
        return Err(WireError::Empty);
    }
    let mut parts = s.split(':');
    let tag = parts.next().ok_or(WireError::NotAnEnvelope)?;
    let tag = hex_decode(tag).ok_or(WireError::NotAnEnvelope)?;
    if tag.is_empty() {
        return Err(WireError::NotAnEnvelope);
    }
    let mut fields = Vec::new();
    for p in parts {
        fields.push(hex_decode(p).ok_or(WireError::NotAnEnvelope)?);
    }
    Ok(Envelope { tag, fields })
}

/// A minimal big-endian natural: `0` is the empty string, as in the JS and
/// Lean `natToBytesBE`.
pub fn nat_be(n: u64) -> Vec<u8> {
    if n == 0 {
        return Vec::new();
    }
    let bytes = n.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count();
    bytes[skip..].to_vec()
}

pub fn nat_from_be(bytes: &[u8]) -> Option<u64> {
    let mut acc: u64 = 0;
    for b in bytes {
        acc = acc.checked_mul(256)?.checked_add(*b as u64)?;
    }
    Some(acc)
}

/// ASCII-byte projection, the same masked conversion the JS does, so a room
/// name or sender id round-trips identically in both implementations.
pub fn ascii_bytes(s: &str) -> Vec<u8> {
    s.chars().map(|c| (c as u32 & 0xff) as u8).collect()
}

pub fn ascii_chars(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

/// One chat line — `Kant.Relay.Msg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub room: String,
    pub sender: String,
    pub seq: u64,
    pub body: Vec<u8>,
}

impl Msg {
    pub fn new(room: impl Into<String>, sender: impl Into<String>, seq: u64, body: Vec<u8>) -> Self {
        Self { room: room.into(), sender: sender.into(), seq, body }
    }

    /// The bytes the message commits to — `Msg.core`. The tag is deliberately
    /// *not* in here, matching the Lean definition; `kzat`/`kzprof` include
    /// their own tag and are separate formats.
    pub fn core(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ascii_bytes(&self.room));
        out.push(0);
        out.extend_from_slice(&ascii_bytes(&self.sender));
        out.push(0);
        out.extend_from_slice(&nat_be(self.seq));
        out.push(0);
        out.extend_from_slice(&self.body);
        out
    }

    pub fn witness(&self) -> String {
        witness(&self.core())
    }

    /// The line as text, witness included.
    pub fn print(&self) -> String {
        let room = ascii_bytes(&self.room);
        let sender = ascii_bytes(&self.sender);
        let seq = nat_be(self.seq);
        let w = ascii_bytes(&self.witness());
        encode(TAG_CHAT, &[&room, &sender, &seq, &self.body, &w])
    }

    /// Read a line back, refusing anything whose witness does not match.
    pub fn parse(line: &str) -> Result<Msg, WireError> {
        let env = decode(line)?;
        if env.tag != TAG_CHAT {
            return Err(WireError::WrongTag);
        }
        if env.fields.len() != 5 {
            return Err(WireError::WrongFieldCount(env.fields.len()));
        }
        let msg = Msg {
            room: ascii_chars(&env.fields[0]),
            sender: ascii_chars(&env.fields[1]),
            seq: nat_from_be(&env.fields[2]).ok_or(WireError::NotAnEnvelope)?,
            body: env.fields[3].clone(),
        };
        let claimed = ascii_chars(&env.fields[4]);
        if msg.witness() != claimed {
            return Err(WireError::BadWitness);
        }
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors computed by the JavaScript reference implementation
    /// (`web/kant-net.mjs`), not by this code: the two must agree exactly or a
    /// page and a server would disagree about what a room contains.
    const SAMPLE_LINE: &str = "6b7a63686174:61626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162:63646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364:07:68656c6c6f:61613361333932306432306361356538316531363730643633376161343261313361343364643139613337373934373237633036613833356634343837323233";
    const SAMPLE_WITNESS: &str = "aa3a3920d20ca5e81e1670d637aa42a13a43dd19a37794727c06a835f4487223";
    /// `seq = 0` and an empty body: two empty fields, which a naive parser
    /// that skips empties would get wrong.
    const EMPTY_LINE: &str = "6b7a63686174:61626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162:63646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364636463646364:::37393531666161613535383033626235303032393765663439666464343361346236353639346363393133663064353735636533653963303061666163633436";

    fn sample() -> Msg {
        Msg::new("ab".repeat(32), "cd".repeat(32), 7, b"hello".to_vec())
    }

    #[test]
    fn digest_matches_the_lean_and_js_witness() {
        assert_eq!(sample().witness(), SAMPLE_WITNESS);
    }

    #[test]
    fn printed_line_is_byte_identical_to_the_js_one() {
        assert_eq!(sample().print(), SAMPLE_LINE);
        assert_eq!(Msg::parse(SAMPLE_LINE).unwrap(), sample());
    }

    #[test]
    fn zero_sequence_and_empty_body_roundtrip() {
        let m = Msg::new("ab".repeat(32), "cd".repeat(32), 0, Vec::new());
        assert_eq!(m.print(), EMPTY_LINE);
        assert_eq!(Msg::parse(EMPTY_LINE).unwrap(), m);
        assert_eq!(nat_be(0), Vec::<u8>::new());
        assert_eq!(nat_be(256), vec![1, 0]);
        assert_eq!(nat_from_be(&[]), Some(0));
    }

    #[test]
    fn a_tampered_line_is_refused() {
        let edited = SAMPLE_LINE.replace("68656c6c6f", "68656c6c70"); // hello -> hellp
        assert_eq!(Msg::parse(&edited).unwrap_err(), WireError::BadWitness);
    }

    #[test]
    fn other_tags_and_field_counts_are_refused() {
        let env = decode(SAMPLE_LINE).unwrap();
        let other = encode(b"kzprof", &env.fields.iter().map(|f| f.as_slice()).collect::<Vec<_>>());
        assert_eq!(Msg::parse(&other).unwrap_err(), WireError::WrongTag);

        let short = encode(TAG_CHAT, &[b"room", b"sender"]);
        assert!(matches!(Msg::parse(&short), Err(WireError::WrongFieldCount(2))));

        assert_eq!(Msg::parse("zz").unwrap_err(), WireError::NotAnEnvelope);
        assert_eq!(Msg::parse("abc").unwrap_err(), WireError::NotAnEnvelope);
        assert_eq!(Msg::parse("").unwrap_err(), WireError::Empty);
    }

    #[test]
    fn envelope_roundtrips_every_field_shape() {
        let tag = b"kzt".to_vec();
        let fields: Vec<Vec<u8>> = vec![b"".to_vec(), b"a".to_vec(), vec![0xff, 0x00]];
        let refs: Vec<&[u8]> = fields.iter().map(|f| f.as_slice()).collect();
        let line = encode(&tag, &refs);
        let back = decode(&line).unwrap();
        assert_eq!(back.tag, tag);
        assert_eq!(back.fields, fields);
    }
}
