//! ZOS plugin: room-zos — create and join Kant rooms.
//!
//! A Kant room needs no server to *exist*: it is named by the witness of a
//! shared 32-byte secret (`room = witness(secret)`, 64 hex characters). A
//! relay only holds the mailbox after lines are posted to that name. This
//! plugin does the client-side part as ZOS FFI operations, byte-compatible
//! with `web/kant-net.mjs` / `web/kant-cli.mjs` and `kant-p2p/src/wire.rs`:
//!
//! - `room_create` — a fresh secret, its room, the `kzinvite` code and the
//!   share link `<origin>#<code>`. Input is optional JSON:
//!   `{"relay": "...", "origin": "...", "peer": "...", "secret": "<hex>"}`;
//!   `secret` is for tests or re-creating a known room. Unset keys come from
//!   the manifest `config`, then from the defaults below.
//! - `room_join` — read a `kzinvite` code, a share link, or text that holds
//!   one, and answer `{room, relay, peer, code, link}`. The secret is never
//!   returned on its own; it stays inside the code.
//! - `room_link` — take a code or link and re-emit the share link, optionally
//!   with another origin/relay/peer.
//! - `room_fetch` — poll a relay over plain HTTP (`http://127.0.0.1:8787`) for
//!   `GET {relay}/room/{room}?cursor=N`, answering cursor and line count.
//!   `https://` is refused with a sentence: no TLS stack is linked.
//!
//! Every operation answers `{"ok": true, …}` or `{"ok": false, "error": "…"}`
//! and never panics across the FFI boundary.
//!
//! The wire format (tag and fields as lowercase hex joined with `:`):
//! `kzinvite` : ascii(relay) : raw(secret 32 bytes) : ascii(peer) [: addrs…]

use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::raw::{c_char, c_void};
use std::time::Duration;

use serde_json::{json, Value};

const NAME: &str = "room-zos";
const VERSION: &str = "0.1.0";
const DEFAULT_RELAY: &str = "https://kant.cicada71.net";
const DEFAULT_ORIGIN: &str = "https://kant.cicada71.net/";
const TAG_INVITE: &[u8] = b"kzinvite";
const SECRET_LEN: usize = 32;

// ------------------------------------------------------------------ config

#[derive(Clone, Debug, Default)]
pub struct Config {
    relay: Option<String>,
    origin: Option<String>,
    peer: Option<String>,
}

fn build_config(raw: &str) -> Result<Config, String> {
    if raw.trim().is_empty() {
        return Ok(Config::default());
    }
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("config is not JSON: {e}"))?;
    let object = value.as_object().ok_or("config is not an object")?;
    let pick = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.is_empty() => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(other) => Err(format!("config {key} must be a string, got {other}")),
        }
    };
    Ok(Config {
        relay: pick("relay")?,
        origin: pick("origin")?,
        peer: pick("peer")?,
    })
}

// ------------------------------------------------------------------ witness

const FNV_OFFSET: u64 = 14_695_981_039_346_656_037;
const FNV_PRIME: u64 = 1_099_511_628_211;

/// One FNV-1a round over `bytes`, 64 bits (`Kant.Bytes.fnv1a`).
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Four salted rounds, big-endian: 32 bytes (`Kant.Bytes.digest`).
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

/// ASCII-byte projection, the same masked conversion the JS and Lean do.
pub fn ascii_bytes(s: &str) -> Vec<u8> {
    s.chars().map(|c| (c as u32 & 0xff) as u8).collect()
}

pub fn ascii_chars(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

// ------------------------------------------------------------------ invite

/// Encode an envelope as `hex(tag):hex(field)…`.
pub fn envelope_encode(tag: &[u8], fields: &[Vec<u8>]) -> String {
    let mut parts = Vec::with_capacity(fields.len() + 1);
    parts.push(hex_encode(tag));
    for f in fields {
        parts.push(hex_encode(f));
    }
    parts.join(":")
}

/// Strict decode: even-length lowercase/uppercase hex fields, non-empty tag.
pub fn envelope_decode(s: &str) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let mut parts = s.split(':');
    let tag = parts
        .next()
        .and_then(hex_decode)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "not an envelope: the first field is not hex".to_string())?;
    let mut fields = Vec::new();
    for p in parts {
        fields.push(hex_decode(p).ok_or_else(|| "not an envelope: a field is not hex".to_string())?);
    }
    Ok((tag, fields))
}

/// The decoded room invitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub relay: String,
    pub secret: Vec<u8>,
    pub peer: String,
    /// Trailing address fields, kept verbatim as hex so a re-encode is lossless.
    pub addrs: Vec<Vec<u8>>,
}

impl Invite {
    pub fn room(&self) -> String {
        witness(&self.secret)
    }

    pub fn encode(&self) -> String {
        let mut fields: Vec<Vec<u8>> = vec![
            ascii_bytes(&self.relay),
            self.secret.clone(),
            ascii_bytes(&self.peer),
        ];
        fields.extend(self.addrs.iter().cloned());
        envelope_encode(TAG_INVITE, &fields)
    }
}

pub fn decode_invite(code: &str) -> Result<Invite, String> {
    let (tag, fields) = envelope_decode(code.trim())?;
    if tag != TAG_INVITE {
        return Err(format!(
            "not an invitation: tag is {:?}, expected kzinvite",
            String::from_utf8_lossy(&tag)
        ));
    }
    if fields.len() < 3 {
        return Err(format!(
            "not an invitation: {} fields, expected at least 3 (relay, secret, peer)",
            fields.len()
        ));
    }
    let secret = fields[1].clone();
    if secret.is_empty() || secret.len() > 1024 {
        return Err(format!(
            "not an invitation: the secret is {} bytes, expected 1..=1024",
            secret.len()
        ));
    }
    Ok(Invite {
        relay: ascii_chars(&fields[0]),
        secret,
        peer: ascii_chars(&fields[2]),
        addrs: fields[3..].to_vec(),
    })
}

/// Pull a `kzinvite` code out of a link or a sentence.
///
/// A link carries the code after `#`; a bare code may be pasted with spaces
/// around it, or inside text. The tag's hex (`6b7a696e76697465`) is the
/// anchor, so what is found is a real envelope and nothing else is guessed.
pub fn find_code(text: &str) -> Option<String> {
    const TAG_HEX: &str = "6b7a696e76697465";
    let lower = text.to_ascii_lowercase();
    let at = lower.find(TAG_HEX)?;
    let rest = &text[at..];
    let end = rest
        .find(|c: char| !(c.is_ascii_hexdigit() || c == ':'))
        .unwrap_or(rest.len());
    let code = &rest[..end];
    if code.is_empty() {
        None
    } else {
        Some(code.to_string())
    }
}

// ------------------------------------------------------------------ helpers

fn random_hex(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf).map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(hex_encode(&buf))
}

fn random_secret() -> Result<Vec<u8>, String> {
    let mut buf = [0u8; SECRET_LEN];
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf).map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf.to_vec())
}

/// Input as a JSON object when it looks like one; otherwise `None`.
fn json_input(input: &str) -> Result<Option<serde_json::Map<String, Value>>, String> {
    let t = input.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if !t.starts_with('{') {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(t).map_err(|e| format!("input is not JSON: {e}"))?;
    match v {
        Value::Object(m) => Ok(Some(m)),
        _ => Err("input must be a JSON object".to_string()),
    }
}

fn str_field(
    map: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> Result<Option<String>, String> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("{key} must be a string, got {other}")),
    }
}

fn trim_origin(origin: &str) -> String {
    origin.trim().to_string()
}

fn link_of(origin: &str, code: &str) -> String {
    format!("{}#{}", trim_origin(origin), code)
}

fn invite_json(inv: &Invite, origin: &str) -> Value {
    let code = inv.encode();
    json!({
        "ok": true,
        "room": inv.room(),
        "relay": inv.relay,
        "peer": inv.peer,
        "code": code,
        "link": link_of(origin, &code),
    })
}

// ------------------------------------------------------------------ verbs

/// `room_create`: fresh secret (or a given one) -> room, code, link.
pub fn room_create(config: &Config, input: &str) -> Result<Value, String> {
    let map = json_input(input)?;
    // Plain non-JSON text is taken as the peer name, so the ZOS command line
    // (`room_create alice`) does something sensible.
    let bare = input.trim();
    let peer = match str_field(map.as_ref(), "peer")? {
        Some(p) => p,
        None if map.is_none() && !bare.is_empty() => bare.to_string(),
        None => match &config.peer {
            Some(p) => p.clone(),
            None => format!("agent-{}", random_hex(4)?),
        },
    };
    let relay = str_field(map.as_ref(), "relay")?
        .or_else(|| config.relay.clone())
        .unwrap_or_else(|| DEFAULT_RELAY.to_string());
    let origin = str_field(map.as_ref(), "origin")?
        .or_else(|| config.origin.clone())
        .unwrap_or_else(|| DEFAULT_ORIGIN.to_string());
    let secret = match str_field(map.as_ref(), "secret")? {
        Some(hex) => {
            let bytes = hex_decode(&hex).ok_or("secret must be even-length hex")?;
            if bytes.is_empty() || bytes.len() > 1024 {
                return Err(format!("secret is {} bytes, expected 1..=1024", bytes.len()));
            }
            bytes
        }
        None => random_secret()?,
    };
    let inv = Invite { relay, secret, peer, addrs: Vec::new() };
    Ok(invite_json(&inv, &origin))
}

/// `room_join`: a link, a code, or text containing one -> room, relay, peer.
pub fn room_join(config: &Config, input: &str) -> Result<Value, String> {
    let map = json_input(input)?;
    let text = match str_field(map.as_ref(), "invite")? {
        Some(t) => t,
        None if map.is_none() => input.trim().to_string(),
        None => return Err("room_join needs an invitation link or code".to_string()),
    };
    if text.is_empty() {
        return Err("room_join needs an invitation link or code".to_string());
    }
    let code = find_code(&text).ok_or("no kzinvite invitation found in the input")?;
    let inv = decode_invite(&code)?;
    let origin = str_field(map.as_ref(), "origin")?
        .or_else(|| config.origin.clone())
        .unwrap_or_else(|| DEFAULT_ORIGIN.to_string());
    Ok(invite_json(&inv, &origin))
}

/// `room_link`: code or link in, share link out, with optional overrides.
pub fn room_link(config: &Config, input: &str) -> Result<Value, String> {
    let map = json_input(input)?;
    let text = match str_field(map.as_ref(), "invite")? {
        Some(t) => t,
        None if map.is_none() => input.trim().to_string(),
        None => return Err("room_link needs an invitation link or code".to_string()),
    };
    let code = find_code(&text).ok_or("no kzinvite invitation found in the input")?;
    let mut inv = decode_invite(&code)?;
    if let Some(relay) = str_field(map.as_ref(), "relay")? {
        inv.relay = relay;
    }
    if let Some(peer) = str_field(map.as_ref(), "peer")? {
        inv.peer = peer;
    }
    let origin = str_field(map.as_ref(), "origin")?
        .or_else(|| config.origin.clone())
        .unwrap_or_else(|| DEFAULT_ORIGIN.to_string());
    Ok(invite_json(&inv, &origin))
}

/// `room_fetch`: GET {relay}/room/{room}?cursor=N over plain HTTP.
pub fn room_fetch(config: &Config, input: &str) -> Result<Value, String> {
    let map = json_input(input)?;
    let invite_text = str_field(map.as_ref(), "invite")?;
    let (relay, room) = if let Some(text) = &invite_text {
        let code = find_code(text).ok_or("no kzinvite invitation found in the input")?;
        let inv = decode_invite(&code)?;
        (str_field(map.as_ref(), "relay")?.unwrap_or_else(|| inv.relay.clone()), inv.room())
    } else {
        let relay = str_field(map.as_ref(), "relay")?
            .or_else(|| config.relay.clone())
            .unwrap_or_else(|| DEFAULT_RELAY.to_string());
        let room = str_field(map.as_ref(), "room")?
            .ok_or("room_fetch needs either an invite link/code or a room id")?;
        (relay, room)
    };
    if room.is_empty() || room.len() > 128 || !room.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("room must be 1..=128 ASCII alphanumeric characters".to_string());
    }
    let cursor = match map.as_ref().and_then(|m| m.get("cursor")) {
        None | Some(Value::Null) => 0u64,
        Some(Value::Number(n)) => n.as_u64().ok_or("cursor must be a non-negative integer")?,
        Some(Value::String(s)) => s.parse::<u64>().map_err(|_| "cursor must be a non-negative integer")?,
        Some(other) => return Err(format!("cursor must be a number, got {other}")),
    };
    let base = relay.trim_end_matches('/');
    let url = format!("{base}/room/{room}?cursor={cursor}");
    let (status, body) = http_get(&url)?;
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("relay answered status {status} with non-JSON: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "relay answered status {status}: {}",
            parsed.get("error").and_then(|v| v.as_str()).unwrap_or("no error text")
        ));
    }
    let next = parsed.get("cursor").and_then(|v| v.as_u64()).unwrap_or(cursor);
    let lines = parsed.get("lines").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    let truncated = parsed.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(json!({
        "ok": true,
        "relay": relay,
        "room": room,
        "cursor": next,
        "lines": lines,
        "truncated": truncated,
    }))
}

/// Minimal HTTP/1.1 GET for plain `http://` URLs. Loopback and LAN relays only:
/// `https://` is refused by name rather than half-implemented.
fn http_get(url: &str) -> Result<(u16, Vec<u8>), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "only plain http:// relays are supported (https needs TLS, which this plugin does not link)".to_string())?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hostport.is_empty() {
        return Err("the URL has no host".to_string());
    }
    let addr: SocketAddr = match hostport.parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => {
            let target = if hostport.contains(':') {
                hostport.to_string()
            } else {
                format!("{hostport}:80")
            };
            target
                .to_socket_addrs()
                .map_err(|e| format!("resolve {target}: {e}"))?
                .next()
                .ok_or_else(|| format!("resolve {target}: no address"))?
        }
    };
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {hostport}\r\nAccept: application/json\r\nConnection: close\r\nUser-Agent: room-zos/{VERSION}\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).map_err(|e| format!("write: {e}"))?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| format!("read: {e}"))?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let payload = &raw[split + 4..];
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        Ok((status, decode_chunked(payload)))
    } else {
        Ok((status, payload.to_vec()))
    }
}

fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = String::from_utf8_lossy(&rest[..nl]).trim().to_string();
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = nl + 2;
        let end = (start + size).min(rest.len());
        out.extend_from_slice(&rest[start..end]);
        let skip = (end + 2).min(rest.len());
        if skip >= rest.len() {
            break;
        }
        rest = &rest[skip..];
    }
    out
}

// ------------------------------------------------------------------ dispatch

pub fn run(config: &Config, operation: &str, input: &str) -> Result<Value, String> {
    match operation {
        "room_create" => room_create(config, input),
        "room_join" => room_join(config, input),
        "room_link" => room_link(config, input),
        "room_fetch" => room_fetch(config, input),
        other => Err(format!(
            "unknown operation: {other} (known: room_create, room_join, room_link, room_fetch)"
        )),
    }
}

// ------------------------------------------------------------------ FFI

const NAME_C: &[u8] = b"room-zos\0";
const VERSION_C: &[u8] = b"0.1.0\0";
const DESCRIPTION_C: &[u8] =
    b"room-zos \xe2\x80\x94 create and join Kant rooms: witness, kzinvite code, share link, relay poll\0";

#[no_mangle]
pub extern "C" fn zos_plugin_name() -> *const c_char {
    NAME_C.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_version() -> *const c_char {
    VERSION_C.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_description() -> *const c_char {
    DESCRIPTION_C.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn zos_plugin_init(config_json: *const c_char) -> *mut c_void {
    let result = std::panic::catch_unwind(|| {
        let raw = read_string(config_json);
        build_config(&raw)
    });
    match result {
        Ok(Ok(config)) => Box::into_raw(Box::new(config)) as *mut c_void,
        Ok(Err(e)) => {
            eprintln!("{NAME}: init refused: {e}");
            std::ptr::null_mut()
        }
        Err(_) => {
            eprintln!("{NAME}: init panicked");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle as *mut Config) });
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(unsafe { CString::from_raw(ptr) });
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_invoke(
    handle: *mut c_void,
    operation: *const c_char,
    input: *const c_char,
) -> *mut c_char {
    let answer = std::panic::catch_unwind(|| {
        if handle.is_null() {
            return json!({ "ok": false, "error": "no handle: zos_plugin_init refused this plugin's config" });
        }
        let config = unsafe { &*(handle as *const Config) };
        let operation = read_string(operation);
        let input = read_string(input);
        match run(config, &operation, &input) {
            Ok(value) => value,
            Err(e) => json!({ "ok": false, "error": e }),
        }
    })
    .unwrap_or_else(|_| json!({ "ok": false, "error": "the plugin panicked; no answer" }));
    match CString::new(answer.to_string()) {
        Ok(text) => text.into_raw(),
        Err(_) => CString::new(r#"{"ok":false,"error":"answer contains a NUL"}"#)
            .expect("literal")
            .into_raw(),
    }
}

fn read_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    // Vector from web/docs/DISCOVERY-AND-CHAT.md: secret "kant-zk demo secret".
    const VEC_SECRET: &[u8] = b"kant-zk demo secret";
    const VEC_ROOM: &str = "bd71dd50a1ee00eaa91ea3fb701d151f8bc3059f81b1766c51ea8736f88acec1";
    const VEC_CODE: &str = "6b7a696e76697465:68747470733a2f2f72656c61792e6578616d706c652e6f7267:6b616e742d7a6b2064656d6f20736563726574:616c696365:032f646e73342f72656c61792e6578616d706c652e6f72672f7463702f3434332f777373:0269726f687469636b657431";

    #[test]
    fn witness_matches_js_and_lean_vector() {
        assert_eq!(witness(VEC_SECRET), VEC_ROOM);
    }

    #[test]
    fn invite_decodes_and_roundtrips_byte_identically() {
        let inv = decode_invite(VEC_CODE).unwrap();
        assert_eq!(inv.room(), VEC_ROOM);
        assert_eq!(inv.relay, "https://relay.example.org");
        assert_eq!(inv.peer, "alice");
        assert_eq!(inv.addrs.len(), 2);
        assert_eq!(inv.encode(), VEC_CODE);
    }

    #[test]
    fn create_produces_a_32_byte_secret_room_and_link() {
        let cfg = Config::default();
        let out = room_create(&cfg, r#"{"relay":"http://127.0.0.1:8787","peer":"alice"}"#).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["relay"], "http://127.0.0.1:8787");
        assert_eq!(out["peer"], "alice");
        let room = out["room"].as_str().unwrap();
        assert_eq!(room.len(), 64);
        assert!(room.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(out.get("secret").is_none());
        let code = out["code"].as_str().unwrap();
        let inv = decode_invite(code).unwrap();
        assert_eq!(inv.secret.len(), 32);
        assert_eq!(inv.room(), room);
        assert!(out["link"].as_str().unwrap().starts_with("https://kant.cicada71.net/#"));
        let joined = room_join(&cfg, out["link"].as_str().unwrap()).unwrap();
        assert_eq!(joined["room"], room);
        assert_eq!(joined["relay"], "http://127.0.0.1:8787");
        assert_eq!(joined["peer"], "alice");
    }

    #[test]
    fn create_with_given_secret_matches_the_vector() {
        let hex = hex_encode(VEC_SECRET);
        let input = json!({
            "relay": "https://relay.example.org",
            "peer": "alice",
            "secret": hex,
        })
        .to_string();
        let out = room_create(&Config::default(), &input).unwrap();
        assert_eq!(out["room"], VEC_ROOM);
        // The link form carries no direct addresses, so it is the first four
        // fields of the vector code (which also names two addresses).
        let want = VEC_CODE.splitn(5, ':').take(4).collect::<Vec<_>>().join(":");
        assert_eq!(out["code"], want);
    }

    #[test]
    fn join_finds_a_code_inside_a_sentence_or_link() {
        let cfg = Config::default();
        let text = format!("come in here: https://kant.cicada71.net/#{VEC_CODE} .");
        let out = room_join(&cfg, &text).unwrap();
        assert_eq!(out["room"], VEC_ROOM);
        assert_eq!(out["peer"], "alice");
        assert_eq!(out["relay"], "https://relay.example.org");
    }

    #[test]
    fn join_refuses_junk_and_wrong_tags() {
        let cfg = Config::default();
        assert!(room_join(&cfg, "not a code").is_err());
        let other = envelope_encode(b"kzchat", &[vec![1, 2, 3]]);
        assert!(room_join(&cfg, &other).is_err());
        let empty_secret = envelope_encode(TAG_INVITE, &[b"http://r".to_vec(), Vec::new(), b"p".to_vec()]);
        assert!(room_join(&cfg, &empty_secret).is_err());
    }

    #[test]
    fn link_overrides_origin_relay_and_peer() {
        let cfg = Config::default();
        let input = json!({
            "invite": VEC_CODE,
            "origin": "https://example.org/",
            "relay": "http://127.0.0.1:8787",
            "peer": "bob",
            "addrs_ignored": true,
        })
        .to_string();
        let out = room_link(&cfg, &input).unwrap();
        assert_eq!(out["room"], VEC_ROOM);
        assert_eq!(out["peer"], "bob");
        assert_eq!(out["relay"], "http://127.0.0.1:8787");
        assert!(out["link"].as_str().unwrap().starts_with("https://example.org/#6b7a696e76697465:"));
        assert_eq!(decode_invite(out["code"].as_str().unwrap()).unwrap().addrs.len(), 2);
    }

    #[test]
    fn fetch_refuses_https_with_a_sentence() {
        let cfg = Config::default();
        let err = room_fetch(&cfg, &format!("{{\"invite\":\"{VEC_CODE}\"}}")).unwrap_err();
        assert!(err.contains("https"), "unexpected error: {err}");
    }

    #[test]
    fn fetch_reads_an_http_relay_room() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("GET /room/"), "request was: {req}");
            let body = r#"{"cursor":3,"lines":["a","b","c"],"truncated":false}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        let input = json!({
            "invite": VEC_CODE,
            "relay": format!("http://127.0.0.1:{port}"),
            "cursor": 0,
        })
        .to_string();
        let out = room_fetch(&Config::default(), &input).unwrap();
        handle.join().unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["cursor"], 3);
        assert_eq!(out["lines"], 3);
        assert_eq!(out["room"], VEC_ROOM);
    }

    #[test]
    fn config_parses_and_refuses_bad_types() {
        let cfg = build_config(r#"{"relay":"http://127.0.0.1:8787","origin":"https://x/"}"#).unwrap();
        assert_eq!(cfg.relay.as_deref(), Some("http://127.0.0.1:8787"));
        assert!(build_config(r#"{"relay": 5}"#).is_err());
        assert!(build_config("not json").is_err());
        assert!(build_config("").is_ok());
    }

    #[test]
    fn dispatch_answers_unknown_operations() {
        let err = run(&Config::default(), "nope", "").unwrap_err();
        assert!(err.contains("room_create"));
    }
}
