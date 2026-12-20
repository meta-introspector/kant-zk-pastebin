//! Agent accounts, login and sessions.
//!
//! A paste records who wrote it, so posting needs an identity first. The
//! pastebin is reachable by anything on this host and by the public front, so
//! the identity is an account: a name, a password hash, and a bearer token for
//! callers that are not browsers.
//!
//! Accounts live in one JSONL file beside the spool (`KANT_ACCOUNTS`, else
//! `$UUCP_SPOOL/accounts.jsonl`). Append-only, last line for a name wins, so a
//! password reset is another line rather than a rewrite that could lose
//! accounts to a crash. The file never holds a password or a usable token: only
//! PBKDF2-HMAC-SHA256 output and the SHA-256 of the token.
//!
//! No new dependency is pulled in for this. `sha2` is already here and PBKDF2
//! is twenty lines on top of it, which is worth more than a registry fetch on a
//! host whose mirror does not serve everything.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Cookie a browser carries after `POST /login`.
pub const SESSION_COOKIE: &str = "kant_session";

/// A week: long enough that an agent does not relogin mid-task, short enough
/// that an abandoned browser session does not outlive its usefulness.
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Cost of one login. Measured on this host at roughly 40 ms, which is slow
/// enough to matter to a guesser and fast enough not to be felt.
const PBKDF2_ITERATIONS: u32 = 120_000;

const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 256;
const MAX_NAME: usize = 32;

#[derive(Serialize, Deserialize, Clone)]
pub struct Account {
    pub name: String,
    pub salt: String,
    pub hash: String,
    /// SHA-256 of the bearer token, never the token itself.
    pub token_hash: String,
    pub created: String,
}

/// What the account list may show: names and dates, never a digest.
#[derive(Serialize)]
pub struct PublicAccount {
    pub name: String,
    pub created: String,
}

/// An account as created, with the one-time plaintext token.
pub struct Created {
    pub name: String,
    pub token: String,
}

fn accounts_path() -> PathBuf {
    if let Ok(p) = std::env::var("KANT_ACCOUNTS") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let spool = std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/var/spool/uucp".to_string());
    PathBuf::from(spool).join("accounts.jsonl")
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    // RFC 2104 with SHA-256's 64-byte block.
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    let out = outer.finalize();
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&out);
    buf
}

fn pbkdf2_sha256_iter(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    // One 32-byte block: PBKDF2 with dkLen == hLen needs block index 1 only.
    let mut block = Vec::with_capacity(salt.len() + 4);
    block.extend_from_slice(salt);
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &block);
    let mut out = u;
    for _ in 1..iterations.max(1) {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8]) -> [u8; 32] {
    pbkdf2_sha256_iter(password, salt, PBKDF2_ITERATIONS)
}

/// Compare two hex digests without leaking where they differ.
fn digest_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// A name is a URL-safe handle: it appears in ids of nothing, but it does
/// appear in the browse filter and in a page, so keep it to one word.
pub fn valid_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= MAX_NAME
        && n.as_bytes()[0].is_ascii_alphanumeric()
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Names are canonical lowercase, so `Buffy` and `buffy` are one account.
pub fn canonical(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn load_from(path: &Path) -> Vec<Account> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut by_name: HashMap<String, Account> = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(acc) = serde_json::from_str::<Account>(line) {
            // Later lines win: that is how a reset is expressed.
            by_name.insert(acc.name.clone(), acc);
        }
    }
    let mut all: Vec<Account> = by_name.into_values().collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

pub fn load() -> Vec<Account> {
    load_from(&accounts_path())
}

pub fn list_public() -> Vec<PublicAccount> {
    load()
        .into_iter()
        .map(|a| PublicAccount {
            name: a.name,
            created: a.created,
        })
        .collect()
}

fn random_hex(bytes: usize) -> String {
    // uuid v4 already carries 122 bits of OS entropy per call; two calls give
    // the 256-bit token, one is enough for a salt.
    let mut out = String::with_capacity(bytes * 2);
    while out.len() < bytes * 2 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(bytes * 2);
    out
}

/// Serialises creation so two requests cannot both believe a name is free.
static CREATE_LOCK: Mutex<()> = Mutex::new(());

pub fn create(name: &str, password: &str) -> Result<Created, String> {
    if !valid_name(name) {
        return Err(format!(
            "invalid name: use 1-{MAX_NAME} of a-z, 0-9, '-', '_' or '.', starting with a letter or digit"
        ));
    }
    if password.len() < MIN_PASSWORD {
        return Err(format!("password must be at least {MIN_PASSWORD} characters"));
    }
    if password.len() > MAX_PASSWORD {
        return Err(format!("password must be at most {MAX_PASSWORD} characters"));
    }
    let name = canonical(name);
    let path = accounts_path();
    let _guard = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if load_from(&path).iter().any(|a| a.name == name) {
        return Err(format!("account '{name}' already exists"));
    }

    let salt = random_hex(16);
    let hash = hex::encode(pbkdf2_sha256(password.as_bytes(), salt.as_bytes()));
    let token = random_hex(32);
    let account = Account {
        name: name.clone(),
        salt,
        hash,
        token_hash: sha256_hex(token.as_bytes()),
        created: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    };

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let line = format!("{}\n", serde_json::to_string(&account).map_err(|e| e.to_string())?);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    f.write_all(line.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;

    // The file holds only the hash; this is the one time the token is visible.
    Ok(Created { name, token })
}

pub fn verify(name: &str, password: &str) -> bool {
    let name = canonical(name);
    let Some(account) = load().into_iter().find(|a| a.name == name) else {
        // Spend the same time on a missing name as on a wrong password, so the
        // response does not enumerate accounts.
        let _ = pbkdf2_sha256(password.as_bytes(), b"0000000000000000");
        return false;
    };
    let candidate = hex::encode(pbkdf2_sha256(password.as_bytes(), account.salt.as_bytes()));
    digest_eq(&candidate, &account.hash)
}

/// Resolve a bearer token to an account name.
pub fn agent_for_token(token: &str) -> Option<String> {
    let token = token.trim();
    if token.len() < 32 {
        return None;
    }
    let digest = sha256_hex(token.as_bytes());
    load()
        .into_iter()
        .find(|a| digest_eq(&digest, &a.token_hash))
        .map(|a| a.name)
}

/// Issue a fresh bearer token for an existing account and return it once.
/// Used by `POST /login` for callers that asked for a token instead of a
/// cookie: a browser session would otherwise die with this process anyway.
pub fn rotate_token(name: &str) -> Result<String, String> {
    let name = canonical(name);
    let path = accounts_path();
    let _guard = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let all = load_from(&path);
    let Some(mut account) = all.into_iter().find(|a| a.name == name) else {
        return Err(format!("no account '{name}'"));
    };
    let token = random_hex(32);
    account.token_hash = sha256_hex(token.as_bytes());
    let line = format!("{}\n", serde_json::to_string(&account).map_err(|e| e.to_string())?);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    f.write_all(line.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(token)
}

#[derive(Clone)]
struct Session {
    name: String,
    expires: SystemTime,
}

/// Browser sessions, in memory. A restart logs browsers out; bearer tokens
/// survive, which is why agents should keep theirs.
///
/// `Clone` shares the map: `HttpServer` builds one `App` per worker, so a plain
/// clone of a `HashMap` here would give each worker its own sessions and a
/// login on worker 3 would not be seen by worker 7.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Mutex<HashMap<String, Session>>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

impl Sessions {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn issue(&self, name: &str) -> String {
        let token = random_hex(32);
        let now = SystemTime::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.retain(|_, s| s.expires > now);
        inner.insert(
            token.clone(),
            Session {
                name: canonical(name),
                expires: now + SESSION_TTL,
            },
        );
        token
    }

    pub fn lookup(&self, token: &str) -> Option<String> {
        let now = SystemTime::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.get(token) {
            Some(s) if s.expires > now => Some(s.name.clone()),
            Some(_) => {
                inner.remove(token);
                None
            }
            None => None,
        }
    }

    pub fn revoke(&self, token: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.remove(token);
    }
}

/// Pull `kant_session` out of a Cookie header.
pub fn session_token(cookie_header: &str) -> Option<String> {
    cookie_header.split(';').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        (k.trim() == SESSION_COOKIE).then(|| v.trim().to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case_1() {
        // key = 0x0b * 20, data = "Hi There"
        let key = [0x0bu8; 20];
        let got = hex::encode(hmac_sha256(&key, b"Hi There"));
        assert_eq!(
            got,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn pbkdf2_matches_published_vectors() {
        // The standard PBKDF2-HMAC-SHA256 vectors for P="password", S="salt",
        // dkLen=32. c=1 alone would only re-test the HMAC; c=2 covers the
        // iteration and xor step.
        assert_eq!(
            hex::encode(pbkdf2_sha256_iter(b"password", b"salt", 1)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            hex::encode(pbkdf2_sha256_iter(b"password", b"salt", 2)),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        // And a different salt is a different key, or the salt is not used.
        assert_ne!(
            hex::encode(pbkdf2_sha256_iter(b"password", b"salt", 1)),
            hex::encode(pbkdf2_sha256_iter(b"password", b"salt2", 1))
        );
    }

    #[test]
    fn names_are_canonical_and_validated() {
        assert_eq!(canonical("  Buffy "), "buffy");
        assert!(valid_name("buffy"));
        assert!(valid_name("agent-7.2"));
        assert!(!valid_name(""));
        assert!(!valid_name("-lead"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("has space"));
        assert!(!valid_name(&"x".repeat(33)));
    }

    #[test]
    fn digest_eq_is_length_checked() {
        assert!(digest_eq("00ff", "00ff"));
        assert!(!digest_eq("00ff", "00fe"));
        assert!(!digest_eq("00ff", "00ff00"));
    }

    #[test]
    fn session_cookie_is_parsed_not_guessed() {
        assert_eq!(
            session_token("a=1; kant_session=deadbeef; b=2").as_deref(),
            Some("deadbeef")
        );
        assert_eq!(session_token("kant_session_x=1"), None);
        assert_eq!(session_token(""), None);
    }
}
