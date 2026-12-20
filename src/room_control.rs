//! Room control plane: room verbs, a channel key, and posts disposed into
//! encrypted IPFS pastes.
//!
//! The room verbs come from the same Rust code as the `room-zos` plugin
//! (`zos-plugin-room`): a room is `witness(secret)`, and the `kzinvite` code
//! carries the relay, the secret and the peer.
//!
//! The channel key is derived from the room secret:
//!
//! ```text
//! key = SHA-256("kant-room-ipfs-key-v1\0" || secret)
//! ```
//!
//! So the creator and every joiner of the room derive the same 32-byte key
//! without sending it anywhere. A post is disposed into a paste like this:
//!
//! 1. read posts from the relay after a cursor, or take one `text` post;
//! 2. mask secret-shaped text with `redact::scrub`;
//! 3. seal the masked body with ChaCha20-Poly1305 under the room key;
//! 4. add the ciphertext to IPFS (`POST /api/ipfs/add`);
//! 5. record the paste (id, title, ciphertext CID, hashes) in the state file.
//!
//! The plaintext is never written to disk and never added to IPFS. Reading a
//! paste fetches the ciphertext block back, checks its hash and decrypts it
//! with the room key.
//!
//! Ciphertext layout: `KZR1` (4 bytes) || nonce (12 bytes) || AEAD output.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use room_zos::{decode_invite, room_create, room_join, room_link, Config};

const KEY_LABEL: &[u8] = b"kant-room-ipfs-key-v1\0";
const BLOB_MAGIC: &[u8; 4] = b"KZR1";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
pub const DEFAULT_IPFS_API: &str = "http://127.0.0.1:8094";

// ------------------------------------------------------------------ crypto

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf).map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf)
}

/// The channel key for a room secret. Both sides of a room derive it from the
/// secret inside the `kzinvite` code.
pub fn derive_key(secret: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(KEY_LABEL);
    h.update(secret);
    h.finalize().into()
}

/// Seal `plain` under a room key: magic, random nonce, AEAD ciphertext.
pub fn seal(key: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = random_bytes::<NONCE_LEN>()?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plain)
        .map_err(|_| "encryption failed".to_string())?;
    let mut out = Vec::with_capacity(4 + NONCE_LEN + ct.len());
    out.extend_from_slice(BLOB_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Open a sealed room paste. A changed byte or the wrong room key fails.
pub fn open_blob(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>, String> {
    let header = 4 + NONCE_LEN;
    if blob.len() < header + TAG_LEN || &blob[..4] != BLOB_MAGIC {
        return Err("not a room paste ciphertext".to_string());
    }
    let nonce = &blob[4..header];
    let ct = &blob[header..];
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(Nonce::from_slice(nonce), ct)
        .map_err(|_| "decryption failed: wrong room key or changed ciphertext".to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// ------------------------------------------------------------------ state

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomRecord {
    pub room: String,
    pub relay: String,
    pub origin: String,
    pub peer: String,
    /// Display name for a room posted to the pastebin. Safe to show.
    #[serde(default)]
    pub name: String,
    /// Tags attached to the room post, safe to surface.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Secret-bearing `kzinvite` code. Kept in the 0600 state file only.
    pub code: String,
    #[serde(default)]
    pub cursor: u64,
    /// Paste id of the public channel post, when the room was shared as one.
    #[serde(default)]
    pub channel_post: String,
    pub created: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PasteRecord {
    pub id: String,
    pub room: String,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source_paste: String,
    pub cipher_cid: String,
    pub cipher_bytes: usize,
    pub sha256_cipher: String,
    pub posts: usize,
    pub cursor: u64,
    pub redacted: bool,
    /// `text` for a sealed post, `nora-package` for a sealed Nora crate.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub package: String,
    #[serde(default)]
    pub package_version: String,
    pub created: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct State {
    #[serde(default)]
    rooms: BTreeMap<String, RoomRecord>,
    #[serde(default)]
    pastes: BTreeMap<String, PasteRecord>,
    #[serde(default)]
    seq: u64,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn valid_room(room: &str) -> bool {
    !room.is_empty()
        && room.len() <= 128
        && room.chars().all(|c| c.is_ascii_alphanumeric())
}

fn parse_object(input: &str) -> Result<serde_json::Map<String, Value>, String> {
    let t = input.trim();
    if t.is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(t).map_err(|e| format!("input is not JSON: {e}"))? {
        Value::Object(m) => Ok(m),
        _ => Err("input must be a JSON object".to_string()),
    }
}

fn str_field(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("{key} must be a string, got {other}")),
    }
}

fn u64_field(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-negative integer")),
        Some(Value::String(s)) => s
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{key} must be a non-negative integer")),
        Some(other) => Err(format!("{key} must be a number, got {other}")),
    }
}

fn origin_of_link(link: &str, fallback: &str) -> String {
    match link.split_once('#') {
        Some((o, _)) if !o.is_empty() => o.to_string(),
        _ => fallback.to_string(),
    }
}

/// The public page that opens an invite. It must be the pastebin's own
/// front, where `/rooms#<kzinvite>` auto-joins, not a separate relay host.
fn invite_origin() -> String {
    if let Ok(v) = std::env::var("ROOM_INVITE_ORIGIN") {
        let v = v.trim();
        if !v.is_empty() {
            return v.to_string();
        }
    }
    let base = std::env::var("BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://solana.solfunmeme.com".to_string());
    let path = std::env::var("BASE_PATH").unwrap_or_else(|_| "/pastebin".to_string());
    let path = path.trim().trim_end_matches('/');
    if path.is_empty() {
        format!("{base}/rooms")
    } else {
        format!("{base}{path}/rooms")
    }
}

/// Pass the pastebin invite origin to room_zos unless the caller named one.
/// Bare invitations/text keep the room_zos input shape they expect.
fn with_invite_origin(input: &str) -> Result<String, String> {
    let origin = invite_origin();
    let t = input.trim();
    if t.starts_with('{') {
        let mut map = parse_object(input)?;
        let has_origin = matches!(map.get("origin"), Some(Value::String(s)) if !s.trim().is_empty());
        if !has_origin {
            map.insert("origin".to_string(), Value::String(origin));
        }
        return Ok(Value::Object(map).to_string());
    }
    if t.is_empty() {
        return Ok(json!({ "origin": origin }).to_string());
    }
    Ok(json!({ "invite": t, "origin": origin }).to_string())
}

fn with_invite_origin_for_create(input: &str) -> Result<String, String> {
    let origin = invite_origin();
    let t = input.trim();
    if t.starts_with('{') {
        return with_invite_origin(input);
    }
    if t.is_empty() {
        return Ok(json!({ "origin": origin }).to_string());
    }
    Ok(json!({ "peer": t, "origin": origin }).to_string())
}

/// Normalise one tag: trim, drop a leading `#`, lowercase, and keep only
/// characters that are safe in a paste keyword. Empty results are dropped.
pub(crate) fn clean_tag(raw: &str) -> Option<String> {
    let tag: String = raw
        .trim()
        .trim_start_matches('#')
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        .collect();
    let tag: String = tag.chars().take(48).collect();
    if tag.is_empty() { None } else { Some(tag) }
}

pub(crate) fn clean_tags<I: IntoIterator<Item = String>>(raw: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in raw {
        for part in value.split(',') {
            if let Some(tag) = clean_tag(part) {
                if !out.contains(&tag) {
                    out.push(tag);
                }
            }
        }
        if out.len() >= 16 {
            break;
        }
    }
    out.truncate(16);
    out
}

fn tags_field(map: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut raw = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => raw.push(s.clone()),
                    other => return Err(format!("{key} entries must be strings, got {other}")),
                }
            }
            Ok(clean_tags(raw))
        }
        Some(Value::String(s)) => Ok(clean_tags([s.clone()])),
        Some(other) => Err(format!("{key} must be an array of strings, got {other}")),
    }
}

fn room_record_from_value(
    value: &Value,
    fallback_origin: &str,
    name: String,
    tags: Vec<String>,
) -> Result<RoomRecord, String> {
    let code = value
        .get("code")
        .and_then(|c| c.as_str())
        .ok_or("room answer has no invite code")?;
    let inv = decode_invite(code)?;
    let link = value.get("link").and_then(|l| l.as_str()).unwrap_or("");
    Ok(RoomRecord {
        room: inv.room(),
        relay: inv.relay.clone(),
        origin: origin_of_link(link, fallback_origin),
        peer: inv.peer.clone(),
        name: crate::redact::scrub(&name),
        tags: clean_tags(tags),
        code: code.to_string(),
        cursor: 0,
        channel_post: String::new(),
        created: now_rfc3339(),
    })
}

// ------------------------------------------------------------------ control

/// The room control state plus the HTTP clients it uses.
pub struct Control {
    state_path: PathBuf,
    ipfs_api: String,
    ipfs_token: Option<String>,
    nora_url: String,
    client: reqwest::Client,
    state: Mutex<State>,
}

impl Control {
    /// Load the state file (or start empty), build the HTTP client.
    pub fn open(
        state_path: PathBuf,
        ipfs_api: Option<String>,
        ipfs_token: Option<String>,
    ) -> Result<Control, String> {
        let state = if state_path.exists() {
            let text = fs::read_to_string(&state_path)
                .map_err(|e| format!("read {}: {e}", state_path.display()))?;
            if text.trim().is_empty() {
                State::default()
            } else {
                serde_json::from_str(&text)
                    .map_err(|e| format!("{} is not valid state JSON: {e}", state_path.display()))?
            }
        } else {
            State::default()
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("build HTTP client: {e}"))?;
        Ok(Control {
            state_path,
            ipfs_api: ipfs_api
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_IPFS_API.to_string()),
            ipfs_token: ipfs_token.filter(|s| !s.trim().is_empty()),
            nora_url: std::env::var("NORA_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:4000".to_string()),
            client,
            state: Mutex::new(state),
        })
    }

    fn save_locked(&self, state: &State) -> Result<(), String> {
        if let Some(dir) = self.state_path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)
                    .map_err(|e| format!("create {}: {e}", dir.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
            }
        }
        let mut tmp = self.state_path.clone();
        let name = tmp
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        tmp.set_file_name(format!(".{name}.tmp"));
        let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
        {
            let mut opts = fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&tmp)
                .map_err(|e| format!("open {}: {e}", tmp.display()))?;
            f.write_all(text.as_bytes())
                .map_err(|e| format!("write {}: {e}", tmp.display()))?;
            let _ = f.sync_all();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.state_path)
            .map_err(|e| format!("rename {}: {e}", self.state_path.display()))?;
        Ok(())
    }

    /// `POST /rooms`: fresh secret (or an input secret), room, code and link.
    /// The secret stays in the invite code and in the 0600 state file.
    pub fn create_room(&self, input: &str) -> Result<Value, String> {
        let map = if input.trim_start().starts_with('{') {
            parse_object(input)?
        } else {
            serde_json::Map::new()
        };
        let name = str_field(&map, "name")?.unwrap_or_default();
        let tags = tags_field(&map, "tags")?;
        let scan = crate::privacy_scan::scan(&format!("{name}\n{}", tags.join(" ")));
        if !scan.clean() {
            return Err(format!(
                "privacy scan refused room post: found {} — remove it before posting",
                scan.findings().join(", ")
            ));
        }
        let value = room_create(&Config::default(), &with_invite_origin_for_create(input)?)?;
        let fallback_origin = invite_origin();
        let origin = value
            .get("link")
            .and_then(|l| l.as_str())
            .and_then(|l| l.split_once('#'))
            .map(|(o, _)| o)
            .unwrap_or(fallback_origin.as_str());
        let record = room_record_from_value(&value, origin, name, tags)?;
        let room = record.room.clone();
        let room_name = record.name.clone();
        let room_tags = record.tags.clone();
        let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
        state.rooms.insert(room.clone(), record);
        self.save_locked(&state)?;
        Ok(json!({
            "ok": true,
            "room": room,
            "name": room_name,
            "tags": room_tags,
            "relay": value["relay"],
            "peer": value["peer"],
            "code": value["code"],
            "link": value["link"],
            "key_created": true,
        }))
    }

    /// `POST /rooms/join`: read an invitation and store the room channel key.
    pub fn join_room(&self, input: &str) -> Result<Value, String> {
        let map = if input.trim_start().starts_with('{') {
            parse_object(input)?
        } else {
            serde_json::Map::new()
        };
        let name = str_field(&map, "name")?.unwrap_or_default();
        let tags = tags_field(&map, "tags")?;
        let scan = crate::privacy_scan::scan(&format!("{name}\n{}", tags.join(" ")));
        if !scan.clean() {
            return Err(format!(
                "privacy scan refused room post: found {} — remove it before posting",
                scan.findings().join(", ")
            ));
        }
        let value = room_join(&Config::default(), &with_invite_origin(input)?)?;
        let fallback_origin = invite_origin();
        let mut record = room_record_from_value(&value, &fallback_origin, name, tags)?;
        let room = record.room.clone();
        let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
        if let Some(existing) = state.rooms.get(&room).cloned() {
            // Re-joining an existing room refreshes its invite/relay, but must
            // not discard metadata the room already has.
            if existing.name.trim().is_empty() {
                // keep the name supplied by this invite, if any
            } else {
                record.name = existing.name;
            }
            let mut merged_tags = existing.tags;
            for t in &record.tags {
                if !merged_tags.iter().any(|x| x == t) && merged_tags.len() < 16 {
                    merged_tags.push(t.clone());
                }
            }
            record.tags = merged_tags;
            if !existing.channel_post.is_empty() {
                record.channel_post = existing.channel_post;
            }
            record.cursor = existing.cursor;
            record.created = existing.created;
            if !existing.origin.trim().is_empty() {
                record.origin = existing.origin;
            }
        }
        let room_name = record.name.clone();
        let room_tags = record.tags.clone();
        state.rooms.insert(room.clone(), record);
        self.save_locked(&state)?;
        Ok(json!({
            "ok": true,
            "room": room,
            "name": room_name,
            "tags": room_tags,
            "relay": value["relay"],
            "peer": value["peer"],
            "code": value["code"],
            "link": value["link"],
            "key_created": true,
        }))
    }

    /// `POST /rooms/link`: re-emit a share link, optionally with overrides.
    pub fn link_room(&self, input: &str) -> Result<Value, String> {
        room_link(&Config::default(), &with_invite_origin(input)?)
    }

    /// Re-emit the invite link for a stored room. The secret stays in the
    /// server-side 0600 state file until the share button asks for it.
    pub fn room_link_for(&self, room: &str) -> Result<Value, String> {
        self.room_link_for_relay(room, None)
    }

    /// Like [`room_link_for`], optionally rewriting the invite's relay without
    /// changing the room (the room derives from the secret alone).
    pub fn room_link_for_relay(&self, room: &str, relay_override: Option<&str>) -> Result<Value, String> {
        let rec = self.room_clone(room)?;
        let origin = if rec.origin.trim().is_empty() {
            invite_origin()
        } else {
            rec.origin.clone()
        };
        let mut input = json!({ "invite": rec.code, "origin": origin });
        if let Some(relay) = relay_override.map(str::trim).filter(|r| !r.is_empty()) {
            input["relay"] = json!(relay);
        }
        let mut v = room_link(&Config::default(), &input.to_string())?;
        v["room"] = json!(rec.room);
        v["name"] = json!(rec.name);
        v["tags"] = json!(rec.tags);
        v.as_object_mut().map(|m| m.remove("code"));
        Ok(v)
    }

    fn room_clone(&self, room: &str) -> Result<RoomRecord, String> {
        if !valid_room(room) {
            return Err("room must be 1..=128 ASCII alphanumeric characters".to_string());
        }
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        state
            .rooms
            .get(room)
            .cloned()
            .ok_or_else(|| format!("unknown room: {room}"))
    }

    /// Room facts that are safe to show: never the code, secret or key.
    pub fn room_info(&self, room: &str) -> Result<Value, String> {
        let rec = self.room_clone(room)?;
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let pastes = state.pastes.values().filter(|p| p.room == rec.room).count();
        Ok(json!({
            "ok": true,
            "room": rec.room,
            "name": rec.name,
            "tags": rec.tags,
            "relay": rec.relay,
            "origin": rec.origin,
            "peer": rec.peer,
            "cursor": rec.cursor,
            "channel_post": rec.channel_post,
            "pastes": pastes,
            "created": rec.created,
        }))
    }

    /// `POST /rooms/{room}/tags`: add tags to a stored room, so packages that
    /// carry the same tags connect to it. A PII scan runs first.
    pub fn set_room_tags(&self, room: &str, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let add = tags_field(&map, "tags")?;
        let scan = crate::privacy_scan::scan(&add.join(" "));
        if !scan.clean() {
            return Err(format!(
                "privacy scan refused room tags: found {} — remove it before posting",
                scan.findings().join(", ")
            ));
        }
        let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let rec = state
            .rooms
            .get_mut(room)
            .ok_or_else(|| format!("unknown room: {room}"))?;
        for tag in &add {
            if !rec.tags.contains(tag) && rec.tags.len() < 16 {
                rec.tags.push(tag.clone());
            }
        }
        let tags = rec.tags.clone();
        self.save_locked(&state)?;
        Ok(json!({ "ok": true, "room": room, "tags": tags }))
    }

    /// Record the paste id of the room's public channel post.
    pub fn set_channel_post(&self, room: &str, post_id: &str) -> Result<Value, String> {
        let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let rec = state
            .rooms
            .get_mut(room)
            .ok_or_else(|| format!("unknown room: {room}"))?;
        rec.channel_post = post_id.to_string();
        let out = json!({ "ok": true, "room": room, "channel_post": rec.channel_post });
        self.save_locked(&state)?;
        Ok(out)
    }

    /// `GET /rooms?tag=&q=`: rooms as tagged posts, without codes or secrets.
    pub fn list_rooms(&self, tag: Option<&str>, q: Option<&str>) -> Result<Value, String> {
        let tag = tag.map(|t| t.trim().trim_start_matches('#').to_lowercase()).filter(|t| !t.is_empty());
        let q = q.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let mut rooms: Vec<RoomRecord> = state.rooms.values().cloned().collect();
        rooms.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.room.cmp(&b.room)));
        let out: Vec<Value> = rooms
            .into_iter()
            .filter(|r| {
                if let Some(want) = &tag {
                    if !r.tags.iter().any(|t| t == want || t.contains(want)) {
                        return false;
                    }
                }
                if let Some(q) = &q {
                    let hay = format!("{} {} {}", r.name, r.room, r.tags.join(" ")).to_lowercase();
                    if !hay.contains(q) {
                        return false;
                    }
                }
                true
            })
            .map(|r| {
                let pastes = state.pastes.values().filter(|p| p.room == r.room).count();
                json!({
                    "room": r.room,
                    "name": r.name,
                    "tags": r.tags,
                    "relay": r.relay,
                    "origin": r.origin,
                    "peer": r.peer,
                    "cursor": r.cursor,
                    "pastes": pastes,
                    "created": r.created,
                })
            })
            .collect();
        Ok(json!({ "ok": true, "rooms": out, "total": out.len() }))
    }

    /// `GET /posts?tag=&q=`: published room pastes across rooms, metadata only.
    pub fn list_posts(&self, tag: Option<&str>, q: Option<&str>) -> Result<Value, String> {
        let tag = tag.map(|t| t.trim().trim_start_matches('#').to_lowercase()).filter(|t| !t.is_empty());
        let q = q.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let mut posts: Vec<PasteRecord> = state.pastes.values().cloned().collect();
        posts.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
        let out: Vec<Value> = posts
            .into_iter()
            .filter(|p| {
                if let Some(want) = &tag {
                    if !p.tags.iter().any(|t| t == want || t.contains(want)) {
                        return false;
                    }
                }
                if let Some(q) = &q {
                    let room_name = state.rooms.get(&p.room).map(|r| r.name.as_str()).unwrap_or("");
                    let hay = format!("{} {} {} {} {}", p.title, p.id, p.tags.join(" "), room_name, p.room).to_lowercase();
                    if !hay.contains(q) {
                        return false;
                    }
                }
                true
            })
            .map(|p| {
                let room_name = state.rooms.get(&p.room).map(|r| r.name.clone()).unwrap_or_default();
                json!({
                    "id": p.id,
                    "room": p.room,
                    "room_name": room_name,
                    "title": p.title,
                    "tags": p.tags,
                    "source_paste": p.source_paste,
                    "cipher_cid": p.cipher_cid,
                    "cipher_bytes": p.cipher_bytes,
                    "sha256_cipher": p.sha256_cipher,
                    "posts": p.posts,
                    "cursor": p.cursor,
                    "redacted": p.redacted,
                    "created": p.created,
                })
            })
            .collect();
        Ok(json!({ "ok": true, "posts": out, "total": out.len() }))
    }

    /// Scan text before it is allowed into a room post.
    pub fn scan(&self, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let text = str_field(&map, "text")?.unwrap_or_default();
        let title = str_field(&map, "title")?.unwrap_or_default();
        let tags = tags_field(&map, "tags")?.join(" ");
        let body = format!("{title}\n{text}\n{tags}");
        let report = crate::privacy_scan::scan(&body);
        Ok(report.to_json())
    }

    pub fn stats(&self) -> Value {
        match self.state.lock() {
            Ok(s) => json!({
                "ok": true,
                "service": "room-control",
                "rooms": s.rooms.len(),
                "pastes": s.pastes.len(),
                "ipfs_api": self.ipfs_api,
            }),
            Err(_) => json!({ "ok": false, "error": "state lock poisoned" }),
        }
    }

    async fn fetch_lines(
        &self,
        relay: &str,
        room: &str,
        cursor: u64,
    ) -> Result<(u64, Vec<String>, bool), String> {
        let url = format!(
            "{}/room/{}?cursor={}",
            relay.trim_end_matches('/'),
            room,
            cursor
        );
        let resp = self
            .client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("relay fetch {}: {e}", relay))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("relay fetch {}: {e}", relay))?;
        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
            format!(
                "relay answered status {} with non-JSON: {e}",
                status.as_u16()
            )
        })?;
        if !status.is_success() {
            let why = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("no error text");
            return Err(format!("relay answered status {}: {why}", status.as_u16()));
        }
        let next = parsed
            .get("cursor")
            .and_then(|v| v.as_u64())
            .unwrap_or(cursor);
        let truncated = parsed
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let lines = parsed
            .get("lines")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok((next, lines, truncated))
    }

    /// `GET /rooms/{room}/posts`: read relay lines and advance the cursor.
    pub async fn fetch_posts(&self, room: &str, cursor: Option<u64>) -> Result<Value, String> {
        let rec = self.room_clone(room)?;
        let from = cursor.unwrap_or(rec.cursor);
        let (next, lines, truncated) = self.fetch_lines(&rec.relay, &rec.room, from).await?;
        {
            let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
            if let Some(r) = state.rooms.get_mut(&rec.room) {
                if next > r.cursor {
                    r.cursor = next;
                }
            }
            let _ = self.save_locked(&state);
        }
        Ok(json!({
            "ok": true,
            "room": rec.room,
            "relay": rec.relay,
            "cursor": next,
            "lines": lines,
            "truncated": truncated,
        }))
    }

    async fn ipfs_add(&self, bytes: &[u8]) -> Result<String, String> {
        // In-process mode for the pastebin server: store ciphertext as a raw
        // block under its CIDv1, without a self-HTTP call or write token.
        if self.ipfs_api == "local" {
            let cid = crate::ipfs::local_cid(bytes);
            crate::ipfs::put_verified(&cid, bytes)
                .map_err(|e| format!("local IPFS add: {e}"))?;
            return Ok(cid);
        }
        let url = format!("{}/api/ipfs/add", self.ipfs_api.trim_end_matches('/'));
        let mut req = self.client.post(&url).body(bytes.to_vec());
        if let Some(token) = &self.ipfs_token {
            req = req.header("x-ipfs-token", token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("IPFS add {}: {e}", self.ipfs_api))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("IPFS add {}: {e}", self.ipfs_api))?;
        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
            format!(
                "IPFS add answered status {} with non-JSON: {e}",
                status.as_u16()
            )
        })?;
        if !status.is_success() {
            let why = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("no error text");
            return Err(format!("IPFS add status {}: {why}", status.as_u16()));
        }
        parsed
            .get("cid")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            .map(|c| c.to_string())
            .ok_or_else(|| "IPFS add answer has no cid".to_string())
    }

    async fn ipfs_block(&self, cid: &str) -> Result<Vec<u8>, String> {
        if self.ipfs_api == "local" {
            return crate::ipfs::ipfs_cat(cid)
                .or_else(|| {
                    crate::ipfs::block_path(cid)
                        .filter(|p| p.is_file())
                        .map(|_| Vec::new())
                })
                .ok_or_else(|| format!("local IPFS block {cid} is missing"));
        }
        let url = format!(
            "{}/api/ipfs/block/{}",
            self.ipfs_api.trim_end_matches('/'),
            cid
        );
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("IPFS block {}: {e}", self.ipfs_api))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!(
                "IPFS block {cid} answered status {}",
                status.as_u16()
            ));
        }
        Ok(resp
            .bytes()
            .await
            .map_err(|e| format!("IPFS block {cid}: {e}"))?
            .to_vec())
    }

    /// `POST /rooms/{room}/pastes`: dispose room posts into one encrypted
    /// paste. Input is optional JSON `{cursor?: N, text?: "...", title?: "..."}`.
    pub async fn dispose(&self, room: &str, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let rec = self.room_clone(room)?;
        let inv = decode_invite(&rec.code)?;
        let key = derive_key(&inv.secret);

        let text = str_field(&map, "text")?;
        let cursor = u64_field(&map, "cursor")?;
        let (posts, next_cursor, from_relay) = match text {
            Some(t) => (vec![t], cursor.unwrap_or(rec.cursor), false),
            None => {
                let from = cursor.unwrap_or(rec.cursor);
                let (next, lines, truncated) = self.fetch_lines(&rec.relay, &rec.room, from).await?;
                if lines.is_empty() {
                    return Err(format!("no posts after cursor {from}"));
                }
                if truncated {
                    // The relay dropped old lines; the paste still records
                    // only what it handed back, and the cursor moves on.
                    eprintln!("room-control: relay trimmed room {}", rec.room);
                }
                (lines, next, true)
            }
        };

        let mut scrubbed = Vec::with_capacity(posts.len());
        let mut redacted = false;
        for post in &posts {
            let clean = crate::redact::scrub(post);
            if clean != *post {
                redacted = true;
            }
            scrubbed.push(clean);
        }
        let plain = scrubbed.join("\n");

        let title = match str_field(&map, "title")? {
            Some(t) => crate::redact::scrub(&t),
            None => format!(
                "room {} posts {}",
                &rec.room[..rec.room.len().min(12)],
                posts.len()
            ),
        };
        let post_tags = tags_field(&map, "tags")?;
        let source_paste = str_field(&map, "source_paste")?
            .map(|s| crate::redact::scrub(&s))
            .unwrap_or_default();

        // Gate: publish only after the PII and secret scan is clean. Secrets
        // that `redact::scrub` already masked are clean by this point; PII and
        // unrecognised credential assignments still block publication.
        let scan = crate::privacy_scan::scan(&format!(
            "{title}\n{plain}\n{}",
            post_tags.join(" ")
        ));
        if !scan.clean() {
            return Err(format!(
                "privacy scan refused publication: found {} — remove it before publishing to the room",
                scan.findings().join(", ")
            ));
        }

        let sealed = seal(&key, plain.as_bytes())?;
        let cipher_cid = self.ipfs_add(&sealed).await?;
        let sha = sha256_hex(&sealed);

        let record = {
            let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
            state.seq += 1;
            let id = format!("kzr_{}_{:06}", &rec.room[..rec.room.len().min(12)], state.seq);
            let record = PasteRecord {
                id: id.clone(),
                room: rec.room.clone(),
                title,
                tags: post_tags,
                source_paste,
                cipher_cid: cipher_cid.clone(),
                cipher_bytes: sealed.len(),
                sha256_cipher: sha,
                posts: posts.len(),
                cursor: next_cursor,
                redacted,
                kind: "text".to_string(),
                package: String::new(),
                package_version: String::new(),
                created: now_rfc3339(),
            };
            state.pastes.insert(id, record.clone());
            if let Some(r) = state.rooms.get_mut(&rec.room) {
                if from_relay && next_cursor > r.cursor {
                    r.cursor = next_cursor;
                }
            }
            self.save_locked(&state)?;
            record
        };

        Ok(json!({
            "ok": true,
            "room": rec.room,
            "paste": record,
            "id": record.id,
            "cipher_cid": record.cipher_cid,
            "bytes": record.cipher_bytes,
            "sha256_cipher": record.sha256_cipher,
            "posts": record.posts,
            "cursor": record.cursor,
            "redacted": record.redacted,
            "title": record.title,
            "tags": record.tags,
            "source_paste": record.source_paste,
            "scan": scan.to_json(),
        }))
    }

    /// `GET /rooms/{room}/pastes`: paste records for one room, no plaintext.
    pub fn list_pastes(&self, room: &str) -> Result<Value, String> {
        let rec = self.room_clone(room)?;
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let pastes: Vec<PasteRecord> = state
            .pastes
            .values()
            .filter(|p| p.room == rec.room)
            .cloned()
            .collect();
        Ok(json!({ "ok": true, "room": rec.room, "pastes": pastes }))
    }

    fn paste_record(&self, room: &str, id: &str) -> Result<(RoomRecord, PasteRecord), String> {
        let rec = self.room_clone(room)?;
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let paste = state
            .pastes
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown paste: {id}"))?;
        if paste.room != rec.room {
            return Err(format!("unknown paste: {id}"));
        }
        Ok((rec, paste))
    }

    /// Fetch the ciphertext block for a paste and check its hash.
    pub async fn paste_cipher(&self, room: &str, id: &str) -> Result<(PasteRecord, Vec<u8>), String> {
        let (_rec, paste) = self.paste_record(room, id)?;
        let blob = self.ipfs_block(&paste.cipher_cid).await?;
        if sha256_hex(&blob) != paste.sha256_cipher {
            return Err(format!(
                "IPFS block {} does not hash to the recorded ciphertext",
                paste.cipher_cid
            ));
        }
        Ok((paste, blob))
    }

    /// Fetch, verify and decrypt one paste with the room key.
    pub async fn open_paste(&self, room: &str, id: &str) -> Result<Value, String> {
        let (rec, paste, blob) = {
            let (rec, _paste) = self.paste_record(room, id)?;
            let (paste, blob) = self.paste_cipher(&rec.room, id).await?;
            (rec, paste, blob)
        };
        let inv = decode_invite(&rec.code)?;
        let key = derive_key(&inv.secret);
        let plain = open_blob(&key, &blob)?;
        let bytes = plain.len();
        let mut out = json!({
            "ok": true,
            "room": rec.room,
            "id": paste.id,
            "title": paste.title,
            "tags": paste.tags,
            "source_paste": paste.source_paste,
            "cipher_cid": paste.cipher_cid,
            "sha256_cipher": paste.sha256_cipher,
            "posts": paste.posts,
            "cursor": paste.cursor,
            "redacted": paste.redacted,
            "kind": paste.kind,
            "package": paste.package,
            "package_version": paste.package_version,
            "bytes": bytes,
            "created": paste.created,
        });
        match String::from_utf8(plain.clone()) {
            Ok(text) => {
                out["encoding"] = json!("utf-8");
                out["text"] = json!(text);
            }
            Err(_) => {
                use base64::Engine as _;
                out["encoding"] = json!("base64");
                out["base64"] = json!(base64::engine::general_purpose::STANDARD.encode(&plain));
            }
        }
        Ok(out)
    }

    /// `POST /rooms/{room}/packages`: seal a Nora crate's archive under the
    /// room key and store the ciphertext as a room file. Members derive the
    /// same key from the room invite; the plaintext never touches disk or IPFS.
    pub async fn publish_package(&self, room: &str, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let rec = self.room_clone(room)?;
        let inv = decode_invite(&rec.code)?;
        let key = derive_key(&inv.secret);
        let name = str_field(&map, "package")?
            .or(str_field(&map, "name")?)
            .map(|s| s.trim().to_string())
            .ok_or("publishing a package needs a name: {\"package\": \"...\"}")?;
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "'{name}' is not a crate name: letters, digits, '-' and '_' only"
            ));
        }
        let wanted_version = str_field(&map, "version")?.map(|s| s.trim().to_string());
        let path = crate::plugins::git2nora::index_path_for(&name);
        let index_url = format!(
            "{}/cargo/index/{}",
            self.nora_url.trim_end_matches('/'),
            path
        );
        let resp = self
            .client
            .get(&index_url)
            .send()
            .await
            .map_err(|e| format!("Nora index {index_url}: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("Nora index {index_url}: {e}"))?;
        if status.as_u16() == 404 {
            return Err(format!(
                "package '{name}' is not published in Nora (GET /cargo/index/{path} → 404)"
            ));
        }
        if !status.is_success() {
            return Err(format!(
                "Nora index /cargo/index/{path} answered HTTP {}",
                status.as_u16()
            ));
        }
        let mut versions: Vec<String> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .filter_map(|v| v.get("vers").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .collect();
        let vkey = |vers: &str| -> Vec<u64> {
            vers.split(['.', '-', '+'])
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect()
        };
        versions.sort_by(|a, b| vkey(a).cmp(&vkey(b)));
        versions.dedup();
        let version = match wanted_version {
            Some(v) => {
                if !versions.contains(&v) {
                    return Err(format!(
                        "package '{name}' has no version '{v}' in Nora (available: {})",
                        if versions.is_empty() {
                            "none".to_string()
                        } else {
                            versions.join(", ")
                        }
                    ));
                }
                v
            }
            None => versions
                .last()
                .cloned()
                .ok_or_else(|| format!("package '{name}' lists no version in Nora"))?,
        };
        let dl_url = format!(
            "{}/cargo/api/v1/crates/{}/{}/download",
            self.nora_url.trim_end_matches('/'),
            name,
            version
        );
        let resp = self
            .client
            .get(&dl_url)
            .send()
            .await
            .map_err(|e| format!("Nora download {dl_url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!(
                "Nora download {dl_url} answered HTTP {}",
                status.as_u16()
            ));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Nora download {dl_url}: {e}"))?
            .to_vec();
        if bytes.is_empty() {
            return Err(format!("Nora download {dl_url} returned 0 bytes"));
        }
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(format!(
                "package archive is {} bytes; the room file limit is 64 MiB",
                bytes.len()
            ));
        }

        let title = crate::redact::scrub(&format!("nora {name} {version}"));
        let mut post_tags = tags_field(&map, "tags")?;
        let room_tag = format!("room:{}", &rec.room[..rec.room.len().min(12)]);
        if !post_tags.contains(&room_tag) && post_tags.len() < 16 {
            post_tags.push(room_tag);
        }
        let scan = crate::privacy_scan::scan(&format!(
            "{title}\n{name} {version}\n{}",
            post_tags.join(" ")
        ));
        if !scan.clean() {
            return Err(format!(
                "privacy scan refused publication: found {} — remove it before publishing to the room",
                scan.findings().join(", ")
            ));
        }
        let plain_sha = sha256_hex(&bytes);
        let sealed = seal(&key, &bytes)?;
        let cipher_cid = self.ipfs_add(&sealed).await?;
        let sha = sha256_hex(&sealed);
        let record = {
            let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
            state.seq += 1;
            let id = format!("kzr_{}_{:06}", &rec.room[..rec.room.len().min(12)], state.seq);
            let record = PasteRecord {
                id: id.clone(),
                room: rec.room.clone(),
                title,
                tags: post_tags,
                source_paste: format!("nora:{name}@{version}"),
                cipher_cid: cipher_cid.clone(),
                cipher_bytes: sealed.len(),
                sha256_cipher: sha,
                posts: 1,
                cursor: rec.cursor,
                redacted: false,
                kind: "nora-package".to_string(),
                package: name.clone(),
                package_version: version.clone(),
                created: now_rfc3339(),
            };
            state.pastes.insert(id, record.clone());
            self.save_locked(&state)?;
            record
        };
        Ok(json!({
            "ok": true,
            "room": rec.room,
            "id": record.id,
            "paste": record,
            "title": record.title,
            "tags": record.tags,
            "package": name,
            "package_version": version,
            "bytes": bytes.len(),
            "sha256_plain": plain_sha,
            "cipher_cid": record.cipher_cid,
            "cipher_bytes": record.cipher_bytes,
            "sha256_cipher": record.sha256_cipher,
        }))
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    fn temp_state(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "room-control-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("state.json")
    }

    fn spawn_server(
        handler: impl Fn(&str, &[u8]) -> (u16, Vec<u8>) + Send + Sync + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            for conn in listener.incoming().take(64) {
                let Ok(mut s) = conn else { break };
                let h = handler.clone();
                thread::spawn(move || {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = s.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) =
                                raw.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let head = String::from_utf8_lossy(&raw[..pos]).to_lowercase();
                                for line in head.lines() {
                                    if let Some(v) = line.strip_prefix("content-length:") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                        if let Some(pos) = header_end {
                            if raw.len() >= pos + content_len {
                                break;
                            }
                        }
                    }
                    let Some(pos) = header_end else { return };
                    let head = String::from_utf8_lossy(&raw[..pos - 4]).to_string();
                    let first = head.lines().next().unwrap_or("").to_string();
                    let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let body = &raw[pos..];
                    let (status, out) = h(&path, body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        out.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(&out);
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn key_derivation_is_stable_and_room_bound() {
        let a = derive_key(b"secret one");
        let b = derive_key(b"secret one");
        let c = derive_key(b"secret two");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(hex::encode(a).len(), 64);
    }

    #[test]
    fn seal_open_roundtrip_and_tamper_refused() {
        let key = derive_key(b"kant-zk demo secret");
        let plain = b"hello room";
        let blob = seal(&key, plain).unwrap();
        assert_eq!(&blob[..4], BLOB_MAGIC);
        assert_ne!(&blob[..], &plain[..]);
        assert_eq!(open_blob(&key, &blob).unwrap(), plain);
        let mut changed = blob.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        assert!(open_blob(&key, &changed).is_err());
        let wrong = derive_key(b"another secret");
        assert!(open_blob(&wrong, &blob).is_err());
        assert!(open_blob(&key, b"short").is_err());
    }

    #[test]
    fn create_and_join_share_the_same_room() {
        let ctrl = Control::open(temp_state("create"), None, None).unwrap();
        let created = ctrl
            .create_room(r#"{"relay":"http://127.0.0.1:9","peer":"alice"}"#)
            .unwrap();
        assert_eq!(created["ok"], true);
        assert_eq!(created["key_created"], true);
        assert!(created.get("secret").is_none());
        let link = created["link"].as_str().unwrap();
        let joined = ctrl.join_room(&json!({ "invite": link }).to_string()).unwrap();
        assert_eq!(joined["room"], created["room"]);
        let info = ctrl.room_info(created["room"].as_str().unwrap()).unwrap();
        assert_eq!(info["peer"], "alice");
        assert!(info.get("code").is_none());
    }

    #[tokio::test]
    async fn dispose_posts_as_encrypted_ipfs_paste_and_open_it() {
        let blocks: Arc<StdMutex<BTreeMap<String, Vec<u8>>>> =
            Arc::new(StdMutex::new(BTreeMap::new()));
        let store = blocks.clone();
        let (ipfs_url, _ipfs_handle) = spawn_server(move |path, body| {
            if path == "/api/ipfs/add" {
                let cid = crate::ipfs::local_cid(body);
                store.lock().unwrap().insert(cid.clone(), body.to_vec());
                let out = json!({ "cid": cid, "bytes": body.len() }).to_string();
                (200, out.into_bytes())
            } else if let Some(cid) = path.strip_prefix("/api/ipfs/block/") {
                match store.lock().unwrap().get(cid) {
                    Some(bytes) => (200, bytes.clone()),
                    None => (404, b"{\"error\":\"missing\"}".to_vec()),
                }
            } else {
                (404, b"{\"error\":\"no route\"}".to_vec())
            }
        });

        let secret_line = b"post one\napi_key = ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".to_vec();
        let line = String::from_utf8(secret_line.clone()).unwrap();
        let relay_lines = Arc::new(StdMutex::new(vec![line]));
        let lines = relay_lines.clone();
        let (relay_url, _relay_handle) = spawn_server(move |path, _body| {
            if path.starts_with("/room/") && path.contains("cursor=0") {
                let lines = lines.lock().unwrap().clone();
                let out = json!({
                    "cursor": lines.len(),
                    "lines": lines,
                    "truncated": false,
                })
                .to_string();
                (200, out.into_bytes())
            } else {
                let out = json!({ "cursor": 0, "lines": [], "truncated": false }).to_string();
                (200, out.into_bytes())
            }
        });

        let ctrl = Control::open(temp_state("dispose"), Some(ipfs_url.clone()), None).unwrap();
        let created = ctrl
            .create_room(&json!({ "relay": relay_url, "peer": "alice" }).to_string())
            .unwrap();
        let room = created["room"].as_str().unwrap().to_string();

        let posted = ctrl.fetch_posts(&room, None).await.unwrap();
        assert_eq!(posted["lines"].as_array().unwrap().len(), 1);

        // Reset cursor by fetching again from 0 so dispose reads the line.
        let disposed = ctrl
            .dispose(&room, r#"{"cursor":0,"title":"room paste"}"#)
            .await
            .unwrap();
        assert_eq!(disposed["ok"], true);
        assert_eq!(disposed["posts"], 1);
        assert_eq!(disposed["redacted"], true);
        let cid = disposed["cipher_cid"].as_str().unwrap().to_string();
        let paste_id = disposed["id"].as_str().unwrap().to_string();
        assert!(paste_id.starts_with("kzr_"));
        let blob = blocks.lock().unwrap().get(&cid).cloned().unwrap();
        let blob_text = String::from_utf8_lossy(&blob);
        assert!(!blob_text.contains("post one"));
        assert!(!blob_text.contains("ghp_"));

        let opened = ctrl.open_paste(&room, &paste_id).await.unwrap();
        let text = opened["text"].as_str().unwrap();
        assert!(text.contains("post one"));
        assert!(!text.contains("ghp_aaaa"));

        let listed = ctrl.list_pastes(&room).unwrap();
        assert_eq!(listed["pastes"].as_array().unwrap().len(), 1);

        let info = ctrl.room_info(&room).unwrap();
        assert_eq!(info["pastes"], 1);

        // State file is private to the owner.
        let path = ctrl.state_path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn dispose_text_post_without_relay_and_survives_reload() {
        let store: Arc<StdMutex<BTreeMap<String, Vec<u8>>>> =
            Arc::new(StdMutex::new(BTreeMap::new()));
        let s2 = store.clone();
        let (ipfs_url, _h) = spawn_server(move |path, body| {
            if path == "/api/ipfs/add" {
                let cid = crate::ipfs::local_cid(body);
                s2.lock().unwrap().insert(cid.clone(), body.to_vec());
                (200, json!({"cid": cid, "bytes": body.len()}).to_string().into_bytes())
            } else if let Some(cid) = path.strip_prefix("/api/ipfs/block/") {
                match s2.lock().unwrap().get(cid) {
                    Some(b) => (200, b.clone()),
                    None => (404, b"{}".to_vec()),
                }
            } else {
                (404, b"{}".to_vec())
            }
        });
        let state = temp_state("reload");
        let room;
        let paste_id;
        {
            let ctrl = Control::open(state.clone(), Some(ipfs_url.clone()), None).unwrap();
            let created = ctrl
                .create_room(r#"{"relay":"http://127.0.0.1:9","peer":"bob"}"#)
                .unwrap();
            room = created["room"].as_str().unwrap().to_string();
            let disposed = ctrl
                .dispose(&room, r#"{"text":"hello from a post"}"#)
                .await
                .unwrap();
            paste_id = disposed["id"].as_str().unwrap().to_string();
            assert_eq!(disposed["posts"], 1);
        }
        // A fresh process loads the same room key and opens the IPFS paste.
        let ctrl = Control::open(state, Some(ipfs_url), None).unwrap();
        let opened = ctrl.open_paste(&room, &paste_id).await.unwrap();
        assert_eq!(opened["text"], "hello from a post");
        let err = ctrl.open_paste(&room, "kzr_missing").await.unwrap_err();
        assert!(err.contains("unknown paste"));
        let err = ctrl.dispose(&room, r#"{"cursor":5}"#).await.unwrap_err();
        assert!(err.contains("relay fetch"));
    }

    #[tokio::test]
    async fn rooms_and_posts_carry_tags_and_pii_blocks_publication() {
        let ctrl = Control::open(temp_state("tags"), Some("http://127.0.0.1:9".into()), None).unwrap();
        let created = ctrl
            .create_room(r#"{"name":"Research Room","tags":["Rust","LEAN","rust"],"peer":"alice"}"#)
            .unwrap();
        assert_eq!(created["tags"], json!(["rust", "lean"]));
        let room = created["room"].as_str().unwrap().to_string();

        let info = ctrl.room_info(&room).unwrap();
        assert_eq!(info["name"], "Research Room");
        assert!(info.get("code").is_none(), "room facts must not leak the invite");
        assert_eq!(info["tags"], json!(["rust", "lean"]));

        let found = ctrl.list_rooms(Some("rust"), None).unwrap();
        assert_eq!(found["rooms"].as_array().unwrap().len(), 1);
        assert_eq!(found["rooms"][0]["name"], "Research Room");
        assert_eq!(ctrl.list_rooms(Some("python"), None).unwrap()["rooms"].as_array().unwrap().len(), 0);

        let scan = ctrl.scan(r#"{"text":"contact ada@example.org"}"#).unwrap();
        assert_eq!(scan["clean"], false);
        assert!(scan["pii"].as_array().unwrap().contains(&json!("email")));
        assert!(!scan.to_string().contains("ada@example.org"));

        let err = ctrl
            .dispose(&room, r#"{"text":"contact ada@example.org","title":"bad","tags":["rust"]}"#)
            .await
            .unwrap_err();
        assert!(err.contains("privacy scan refused"), "{err}");
        assert!(err.contains("email"), "{err}");

        let err = ctrl
            .dispose(&room, r#"{"text":"password = hunter2hunter2"}"#)
            .await
            .unwrap_err();
        assert!(err.contains("privacy scan refused"), "{err}");
        assert!(ctrl.list_posts(None, None).unwrap()["posts"].as_array().unwrap().is_empty());
    }
}
