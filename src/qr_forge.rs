//! Multi-symbol QR transfer: framing, checksums and matrices.
//!
//! A payload too long for one QR code is cut into chunks, and each chunk is a
//! self-describing frame so a scanner can collect parts in any order:
//!
//! ```text
//! QR1|<id>|<i>/<n>|<crc32>|<label>|<base64 of the chunk>
//! ```
//!
//! `id` and `crc32` are identical in every frame of one payload (they tie the
//! set together and prove the reassembly), `i/n` places the frame, `label` is
//! the text a reader sees beside the code, and the tail is the data. Only the
//! data is cut; the header is what makes a part useful on its own.
//!
//! The tail is base64 rather than raw text for one reason: a frame has to
//! survive being pasted back as lines. Raw text chunks could begin or end with
//! a space or a newline, and stripping the pasted line endings would then eat
//! payload — silently, until the checksum refused the set. Base64 has no
//! whitespace, no `|`, and is valid UTF-8 by construction, so a frame can be
//! trimmed without losing anything.
//!
//! Everything here is deterministic and pure: the tile, the CLI and the tests
//! all get the same frames and the same matrices from the same input.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The longest payload a single transfer may carry. A sheet of 32 codes at
/// 1 KiB is already a wall of paper; past this, a paste or a download is the
/// better carrier and the tile says so.
pub const MAX_TEXT: usize = 16384;
/// Below this a header is most of the frame and there are more codes than data.
pub const MIN_CHUNK: usize = 48;
/// Above this a QR code is dense enough that phone cameras start to struggle
/// with print and glare at a comfortable distance.
pub const MAX_CHUNK: usize = 1200;
pub const DEFAULT_CHUNK: usize = 300;

pub const ECC_LEVELS: [&str; 4] = ["L", "M", "Q", "H"];

const PREFIX: &str = "QR1";

/// What the tile is configured with and what the CLI steers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub chunk_size: usize,
    /// Error correction level, `L`..`H`. Higher survives more glare and less data per code.
    pub ec: String,
    /// Caption printed beside the codes; travels inside each frame too.
    pub label: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK,
            ec: "M".to_string(),
            label: String::new(),
        }
    }
}

impl Config {
    /// Clamp anything a client sends into a range that produces readable codes.
    ///
    /// The label is capped because it rides in every header: a 500-character
    /// label would cost more per code than the data does. `|` is removed
    /// because it is the frame separator, and control characters because the
    /// label is meant to be read.
    pub fn sanitized(mut self) -> Self {
        self.chunk_size = self.chunk_size.clamp(MIN_CHUNK, MAX_CHUNK);
        let ec = self.ec.trim().to_ascii_uppercase();
        self.ec = if ECC_LEVELS.contains(&ec.as_str()) {
            ec
        } else {
            "M".to_string()
        };
        let label: String = self
            .label
            .chars()
            .filter(|c| *c != '|' && !c.is_control())
            .take(48)
            .collect();
        self.label = label.trim().to_string();
        self
    }

    pub fn ecc(&self) -> qrcode::EcLevel {
        match self.ec.as_str() {
            "L" => qrcode::EcLevel::L,
            "Q" => qrcode::EcLevel::Q,
            "H" => qrcode::EcLevel::H,
            _ => qrcode::EcLevel::M,
        }
    }
}

/// Where the config and the event log live.
///
/// A dot-directory *inside* the spool, which is where the index walks and where
/// the service user can already write — the same arrangement `.priority` uses.
/// A dot-directory beside the spool would not be writable by the service user
/// on this host, and the index skips dot-entries anyway, so it is not listed as
/// a paste.
pub fn state_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("QR_STATE_DIR") {
        return std::path::PathBuf::from(dir);
    }
    let spool = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    std::path::PathBuf::from(spool).join(".qr-forge")
}

pub fn load_config_from(dir: &std::path::Path) -> Config {
    std::fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Config>(&s).ok())
        .map(Config::sanitized)
        .unwrap_or_default()
}

pub fn load_config() -> Config {
    load_config_from(&state_dir())
}

/// Write the config so the next reader — the tile in another browser, the CLI,
/// the next deploy — starts from what the last one chose.
pub fn save_config_to(dir: &std::path::Path, cfg: &Config) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("config.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg).unwrap_or_default())?;
    std::fs::rename(&tmp, dir.join("config.json"))
}

pub fn save_config(cfg: &Config) -> std::io::Result<()> {
    save_config_to(&state_dir(), cfg)
}

/// CRC-32 (IEEE 802.3), bitwise so there is no table to keep in sync.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// A short, stable tie for one payload: the checksum is the integrity, this is
/// the identity a scanner uses to tell two transfers' frames apart.
pub fn payload_id(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(&digest[..3])
}

/// One frame, and the matrix that can carry it.
#[derive(Clone, Debug, Serialize)]
pub struct Chunk {
    /// 1-based position, as printed in the header.
    pub index: usize,
    /// The whole frame: what a scanner would read out of the code.
    pub frame: String,
    /// Base64 characters of payload in this frame.
    pub chars: usize,
    /// QR module count per side.
    pub width: usize,
    /// Packed modules, row-major, most significant bit first. `width * width`
    /// bits; the caller pads the last byte.
    pub bits_b64: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Split {
    pub id: String,
    pub crc32: String,
    pub total: usize,
    pub chunk_size: usize,
    pub ec: String,
    pub label: String,
    pub bytes: usize,
    pub chunks: Vec<Chunk>,
}

fn header_len(index: usize, total: usize, id: &str, crc: &str, label: &str) -> usize {
    PREFIX.len()
        + 1
        + id.len()
        + 1
        + format!("{index}/{total}").len()
        + 1
        + crc.len()
        + 1
        + label.len()
        + 1
}

/// Cut `text` into frames of at most `chunk_size` characters each.
///
/// The count depends on the frame headers and the headers depend on the count,
/// so this settles the two by iterating — which converges in two rounds for
/// every size that matters, and is capped so a pathological label cannot spin.
pub fn split(text: &str, cfg: &Config) -> Result<Split, String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Err("nothing to split: the payload is empty".to_string());
    }
    if chars.len() > MAX_TEXT {
        return Err(format!(
            "payload is {} characters; this carries up to {} — use a paste or a link instead",
            chars.len(),
            MAX_TEXT
        ));
    }
    let cfg = cfg.clone().sanitized();
    let id = payload_id(text);
    let crc = format!("{:08x}", crc32(text.as_bytes()));

    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let chars: Vec<char> = encoded.chars().collect();

    let mut total = 1usize;
    let mut capacity = cfg.chunk_size;
    for _ in 0..8 {
        let available = cfg
            .chunk_size
            .saturating_sub(header_len(total, total, &id, &crc, &cfg.label));
        if available == 0 {
            return Err(format!(
                "a chunk of {} characters cannot hold the frame header ({} characters); raise the chunk size",
                cfg.chunk_size,
                header_len(total, total, &id, &crc, &cfg.label)
            ));
        }
        capacity = available;
        let next = chars.len().div_ceil(capacity).max(1);
        if next == total {
            break;
        }
        total = next;
    }

    let mut chunks = Vec::with_capacity(total);
    for (i, part) in chars.chunks(capacity).enumerate() {
        let index = i + 1;
        let body: String = part.iter().collect();
        let frame = format!("{PREFIX}|{id}|{index}/{total}|{crc}|{}|{body}", cfg.label);
        let (width, bits_b64) = matrix(&frame, cfg.ecc())?;
        chunks.push(Chunk {
            index,
            frame,
            chars: body.len(),
            width,
            bits_b64,
        });
    }

    Ok(Split {
        id,
        crc32: crc,
        total,
        chunk_size: cfg.chunk_size,
        ec: cfg.ec,
        label: cfg.label,
        bytes: text.len(),
        chunks,
    })
}

/// Encode one frame as a QR matrix and pack it for the wire.
///
/// Packed rather than drawn: the tile draws on a canvas itself, so a matrix of
/// a few thousand bits is cheaper to send than any image, and it is the same
/// bytes for a CLI that wants to build its own renderer.
pub fn matrix(frame: &str, ec: qrcode::EcLevel) -> Result<(usize, String), String> {
    let code = qrcode::QrCode::with_error_correction_level(frame.as_bytes(), ec)
        .map_err(|e| format!("this frame does not fit a QR code: {e}"))?;
    let width = code.width();
    let colors = code.to_colors();
    let mut packed = vec![0u8; width * width / 8 + 1];
    for (i, color) in colors.iter().enumerate() {
        if *color == qrcode::Color::Dark {
            packed[i >> 3] |= 0x80 >> (i & 7);
        }
    }
    use base64::Engine as _;
    let bits_b64 = base64::engine::general_purpose::STANDARD.encode(packed);
    Ok((width, bits_b64))
}

/// A payload reassembled from frames somebody scanned or pasted back.
#[derive(Clone, Debug, Serialize)]
pub struct Joined {
    pub ok: bool,
    pub id: String,
    pub total: usize,
    /// Distinct frame positions that arrived.
    pub received: usize,
    pub missing: Vec<usize>,
    pub bytes: usize,
    pub crc32: String,
    /// The payload, or what is wrong with the set.
    pub text: String,
    pub error: Option<String>,
}

/// Reassemble frames in any order, ignoring duplicates, then prove the result.
///
/// This is the counterpart of `split` and the reason the header carries a
/// checksum: a set that scanned cleanly enough to produce text but lost a byte
/// to a misread code must fail here rather than silently alter the payload.
pub fn join(frames: &[String]) -> Joined {
    let mut id: Option<String> = None;
    let mut crc: Option<String> = None;
    let mut total: Option<usize> = None;
    let mut parts: std::collections::BTreeMap<usize, String> = std::collections::BTreeMap::new();

    for raw in frames {
        let frame = raw.trim();
        if frame.is_empty() {
            continue;
        }
        let fields: Vec<&str> = frame.splitn(6, '|').collect();
        if fields.len() != 6 || fields[0] != PREFIX {
            return Joined::failed(format!("not a {PREFIX} frame: {}", first_line(frame)));
        }
        let (this_id, position, this_crc, _label, payload) =
            (fields[1], fields[2], fields[3], fields[4], fields[5]);
        let (index, this_total) = match position.split_once('/') {
            Some((i, n)) => (i.parse::<usize>().unwrap_or(0), n.parse::<usize>().unwrap_or(0)),
            None => (0, 0),
        };
        if index == 0 || this_total == 0 || index > this_total {
            return Joined::failed(format!("frame position {position} is not i/n"));
        }
        match (&id, &crc, total) {
            (None, None, None) => {
                id = Some(this_id.to_string());
                crc = Some(this_crc.to_string());
                total = Some(this_total);
            }
            (Some(seen_id), Some(seen_crc), Some(seen_total)) => {
                if seen_id != this_id || seen_crc != this_crc || seen_total != this_total {
                    return Joined::failed(format!(
                        "frame {index} belongs to a different set ({this_id}/{this_total})"
                    ));
                }
            }
            _ => {}
        }
        parts.entry(index).or_insert_with(|| payload.to_string());
    }

    let (id, crc, total) = match (id, crc, total) {
        (Some(i), Some(c), Some(t)) => (i, c, t),
        _ => return Joined::failed("no frames in the input".to_string()),
    };
    let missing: Vec<usize> = (1..=total).filter(|i| !parts.contains_key(i)).collect();
    let received = parts.len();
    let encoded: String = parts.values().cloned().collect::<Vec<_>>().join("");

    // Missing frames first: what is left cannot be decoded as a whole, and
    // "frame 2 is missing" is the useful answer, not "the rest is bad base64".
    if !missing.is_empty() {
        return Joined {
            ok: false,
            id,
            total,
            received,
            missing: missing.clone(),
            bytes: 0,
            crc32: String::new(),
            text: String::new(),
            error: Some(format!(
                "{received} of {total} frames; missing {}",
                list(&missing)
            )),
        };
    }

    // A body that is not base64 at all cannot be hashed, and the right answer
    // then is to name that rather than to hash the wreckage. Bytes that decode
    // but are not UTF-8 can still be hashed, so the checksum gets to speak: a
    // misread code is usually exactly this case, and the checksum is the check
    // that catches it.
    use base64::Engine as _;
    let decoded = match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Joined {
                ok: false,
                id,
                total,
                received,
                missing,
                bytes: 0,
                crc32: String::new(),
                text: String::new(),
                error: Some(format!(
                    "a frame body is not intact base64 ({e}), so one code was damaged on the way; re-scan it"
                )),
            }
        }
    };
    let actual = format!("{:08x}", crc32(&decoded));
    let decoded_utf8 = String::from_utf8(decoded).ok();
    let text = decoded_utf8.clone().unwrap_or_default();
    let bytes = decoded_utf8.as_ref().map(|t| t.len()).unwrap_or(0);

    if decoded_utf8.is_none() || actual != crc {
        let mut message = format!(
            "checksum mismatch: the frames say {crc}, the reassembled payload hashes to {actual}"
        );
        if decoded_utf8.is_none() {
            message.push_str(" — and the reassembled bytes are not valid UTF-8, so a code was misread");
        }
        return Joined {
            ok: false,
            id,
            total,
            received,
            missing,
            bytes,
            crc32: actual,
            text,
            error: Some(message),
        };
    }
    Joined {
        ok: true,
        id,
        total,
        received,
        missing,
        bytes,
        crc32: actual,
        text,
        error: None,
    }
}

impl Joined {
    fn failed(error: String) -> Self {
        Self {
            ok: false,
            id: String::new(),
            total: 0,
            received: 0,
            missing: Vec::new(),
            bytes: 0,
            crc32: String::new(),
            text: String::new(),
            error: Some(error),
        }
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(60).collect()
}

fn list(items: &[usize]) -> String {
    let shown: Vec<String> = items.iter().take(12).map(|i| i.to_string()).collect();
    if items.len() > 12 {
        format!("{} and {} more", shown.join(", "), items.len() - 12)
    } else {
        shown.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(chunk: usize) -> Config {
        Config {
            chunk_size: chunk,
            ec: "M".to_string(),
            label: "lunch menu".to_string(),
        }
    }

    #[test]
    fn crc32_matches_the_reference_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn a_payload_round_trips_through_frames_out_of_order() {
        let text = "https://example.com/path?q=üñïçødé&emoji=🚀 — with | pipes and newlines\nsecond line";
        let split = split(text, &cfg(64)).expect("split");
        assert!(split.total > 1, "a 64-character chunk must make several frames");

        // Shuffled and with a duplicate: a scanner that saw part 2 twice.
        let mut frames: Vec<String> = split.chunks.iter().map(|c| c.frame.clone()).collect();
        frames.reverse();
        frames.push(frames[0].clone());
        let joined = join(&frames);
        assert!(joined.ok, "{:?}", joined.error);
        assert_eq!(joined.text, text);
        assert_eq!(joined.total, split.total);
        assert_eq!(joined.crc32, split.crc32);
    }

    #[test]
    fn every_frame_states_the_whole_set_and_fits_the_chunk_size() {
        let text = "x".repeat(1000);
        let split = split(&text, &cfg(120)).expect("split");
        for chunk in &split.chunks {
            assert!(chunk.frame.chars().count() <= split.chunk_size, "{} > {}", chunk.frame.len(), split.chunk_size);
            assert!(chunk.frame.starts_with(&format!("QR1|{}|{}/{}|{}|lunch menu|", split.id, chunk.index, split.total, split.crc32)));
            assert!(chunk.chars <= split.chunk_size);
        }
        // Nothing is lost between the chunks.
        use base64::Engine as _;
        let bodies: String = split
            .chunks
            .iter()
            .map(|c| c.frame.rsplit('|').next().unwrap_or(""))
            .collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(bodies.as_bytes())
            .expect("base64");
        assert_eq!(String::from_utf8(decoded).expect("utf-8"), text);
    }

    #[test]
    fn a_missing_frame_is_named_and_not_joined() {
        let split = split(&"abcdefghij".repeat(20), &cfg(60)).expect("split");
        let mut frames: Vec<String> = split.chunks.iter().map(|c| c.frame.clone()).collect();
        frames.remove(1);
        let joined = join(&frames);
        assert!(!joined.ok);
        assert_eq!(joined.missing, vec![2]);
        assert!(joined.error.unwrap_or_default().contains("missing 2"));
    }

    #[test]
    fn a_tampered_payload_fails_the_checksum() {
        let split = split(&"a".repeat(300), &cfg(60)).expect("split");
        let mut frames: Vec<String> = split.chunks.iter().map(|c| c.frame.clone()).collect();
        // Flip a character well inside the first frame's *body*: the frame is
        // mostly header, and a b64 character at the very end of the payload can
        // carry only padding bits, so mutating the end might decode identically.
        let first = frames.first_mut().unwrap();
        let body_start = first.rfind('|').expect("a body separator") + 6;
        let flipped = if first.as_bytes()[body_start] == b'a' { 'b' } else { 'a' };
        first.replace_range(body_start..body_start + 1, &flipped.to_string());
        let joined = join(&frames);
        assert!(!joined.ok);
        assert!(joined.error.unwrap_or_default().contains("checksum mismatch"));
    }

    #[test]
    fn frames_from_two_transfers_are_refused_together() {
        let one = split(&"one".repeat(100), &cfg(60)).expect("split");
        let two = split(&"two".repeat(100), &cfg(60)).expect("split");
        let mut frames: Vec<String> = one.chunks.iter().map(|c| c.frame.clone()).collect();
        frames.push(two.chunks[0].frame.clone());
        let joined = join(&frames);
        assert!(!joined.ok);
        assert!(joined.error.unwrap_or_default().contains("different set"));
    }

    #[test]
    fn an_empty_payload_and_an_oversized_one_are_refused_with_the_reason() {
        assert!(split("", &cfg(60)).unwrap_err().contains("empty"));
        let huge = "x".repeat(MAX_TEXT + 1);
        assert!(split(&huge, &cfg(60)).unwrap_err().contains("up to"));
    }

    #[test]
    fn the_frame_count_settles_and_never_exceeds_the_requested_size() {
        // 1000 characters at three sizes: the count and the capacity must agree
        // with each other, which is the loop this exercises.
        for size in [MIN_CHUNK + 20, 200, 777] {
            let split = split(&"z".repeat(1000), &cfg(size)).expect("split");
            for chunk in &split.chunks {
                assert!(chunk.frame.chars().count() <= size);
            }
            // Every frame but the last is filled to the brim; the last carries
            // what is left. That is what "the count and the capacity agree"
            // means, without re-deriving the header length here.
            let capacity = split.chunks[0].chars;
            assert!(capacity > 0);
            for chunk in &split.chunks[..split.chunks.len() - 1] {
                assert_eq!(chunk.chars, capacity, "a non-final frame must be full");
            }
            assert!(split.chunks.last().unwrap().chars <= capacity);
            assert!(capacity * split.total >= 1000);
        }
    }

    #[test]
    fn a_config_is_clamped_into_a_readable_range() {
        let wild = Config {
            chunk_size: 5,
            ec: "z".to_string(),
            label: format!("a|b{}", "\u{7}".repeat(4)),
        }
        .sanitized();
        assert_eq!(wild.chunk_size, MIN_CHUNK);
        assert_eq!(wild.ec, "M");
        // The separator and control characters are gone; nothing else is.
        assert_eq!(wild.label, "ab");
    }

    #[test]
    fn the_config_survives_a_round_trip_to_disk() {
        let dir = std::env::temp_dir().join(format!("qr-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let wanted = Config { chunk_size: 240, ec: "Q".into(), label: "sheet 1".into() };
        save_config_to(&dir, &wanted).expect("save");
        assert_eq!(load_config_from(&dir), wanted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_matrix_is_square_packed_and_deterministic() {
        let split = split(&"hello multi-symbol world".repeat(4), &cfg(60)).expect("split");
        let first = &split.chunks[0];
        assert!(first.width >= 21 && first.width <= 177);
        use base64::Engine as _;
        let packed = base64::engine::general_purpose::STANDARD.decode(&first.bits_b64).unwrap();
        assert!(packed.len() >= first.width * first.width / 8);
        assert!(packed.iter().any(|b| *b != 0), "a QR code has dark modules");
        let (width, again) = matrix(&first.frame, qrcode::EcLevel::M).unwrap();
        assert_eq!((width, again), (first.width, first.bits_b64.clone()));
    }
}
