//! The portd client — the pastebin asks the host's registry for a port.
//!
//! portd owns port allocation on this host: it holds the registry
//! (`ports/ports.json`), renders the marked block inside `/etc/services`, and
//! refuses a port that is registered, recorded, or listening. The pastebin
//! spawns processes that listen, so it has to ask, not guess: a number this
//! file picked from a private range is invisible to portd and to every other
//! service on the machine.
//!
//! Only two calls are needed. `allocate` puts a name in the registry and
//! returns the port it chose; `release` gives it back. Reads are open on the
//! loopback API, writes need the bearer token when the daemon was given one
//! (`PORTD_TOKEN`), and this client sends it when it has it.
//!
//! The client is deliberately synchronous and dependency-free: it runs once per
//! tile at registration, before any async work exists, and a `TcpStream` that
//! writes one JSON body and reads one response does not need a runtime. It is
//! the same shape as `src/bin/fabric/http.rs`'s client, which exists for the
//! same reason.

use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Where the host's portd listens. The chroot-parent instance is on
/// `127.64.2.1:8410`; the address every process on this host can use is the
/// loopback one.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8410";

/// What portd demands of an allocation: an owner. The pastebin is a unit, so
/// that is what its allocations are attributed to.
pub const DEFAULT_OWNER: &str = "systemd:kant-pastebin.service";

/// What the registry handed out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    pub name: String,
    pub port: u16,
    pub addr: IpAddr,
    pub owner: String,
    /// False only when the daemon was asked for a dry run; the port is then
    /// free but unrecorded, and another caller may take it.
    pub recorded: bool,
}

/// Why an allocation did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// portd answered and refused. `taken` is the port it says the name
    /// already holds, when the refusal says so — a caller that owns the name
    /// re-uses that port instead of asking for a second one.
    Refused { message: String, taken: Option<u16> },
    /// portd is not there, or not answering anything this client understands.
    Unavailable(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Refused { message, .. } => write!(f, "portd refused: {message}"),
            Error::Unavailable(why) => write!(f, "portd is not answering: {why}"),
        }
    }
}

/// The port a refusal says a name already owns:
/// `name 'kant-tile-x' is already registered on port 8405`.
fn taken_port(message: &str) -> Option<u16> {
    message
        .rsplit_once("already registered on port ")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .and_then(|port| port.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok())
}

pub struct Client {
    /// `host:port` of the loopback API.
    addr: String,
    token: Option<String>,
    owner: String,
    timeout: Duration,
}

impl Client {
    pub fn new(url: &str, token: Option<String>, owner: String, timeout: Duration) -> Result<Self, String> {
        let authority = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("only http:// is supported: {url}"))?;
        let authority = authority.split('/').next().unwrap_or(authority);
        let addr = if authority.rsplit_once(':').map(|(_, p)| p.parse::<u16>().is_ok()).unwrap_or(false) {
            authority.to_string()
        } else {
            format!("{authority}:80")
        };
        Ok(Client { addr, token, owner, timeout })
    }

    /// The client the environment asks for, or `None` when the host has no
    /// portd (`KANT_PORTD=off`) so berths fall back to their own range.
    pub fn from_env() -> Option<Self> {
        if std::env::var("KANT_PORTD").map(|v| v == "off").unwrap_or(false) {
            return None;
        }
        let url = std::env::var("PORTD_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
        let owner = std::env::var("PORTD_OWNER").unwrap_or_else(|_| DEFAULT_OWNER.to_string());
        let token = std::env::var("PORTD_TOKEN").ok().filter(|t| !t.is_empty());
        match Self::new(&url, token, owner, Duration::from_secs(3)) {
            Ok(client) => Some(client),
            Err(why) => {
                log::warn!("PORTD_URL: {why}; berths will allocate locally");
                None
            }
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Ask for `name` on `addr`, preferring `prefer` when the name is new.
    pub fn allocate(
        &self,
        name: &str,
        addr: IpAddr,
        prefer: Option<u16>,
        note: Option<&str>,
        write: bool,
    ) -> Result<Allocation, Error> {
        let mut body = serde_json::json!({
            "name": name,
            "proto": "tcp",
            "owner": self.owner,
            "addr": addr.to_string(),
            "scope": "loopback",
            "write": write,
        });
        if let Some(prefer) = prefer {
            body["prefer"] = serde_json::json!(prefer);
        }
        if let Some(note) = note {
            body["note"] = serde_json::json!(note);
        }

        let (status, raw) = self.post("/ports/allocate", body.to_string().as_bytes())?;
        let json: serde_json::Value = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        if status != 200 {
            let message = json
                .get("error")
                .and_then(|e| e.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| String::from_utf8_lossy(&raw).trim().to_string());
            return Err(Error::Refused { taken: taken_port(&message), message });
        }

        let allocation = json.get("allocation").ok_or_else(|| Error::Unavailable("no allocation in the answer".into()))?;
        let field = |key: &str| allocation.get(key).cloned().unwrap_or(serde_json::Value::Null);
        Ok(Allocation {
            name: field("name").as_str().unwrap_or(name).to_string(),
            port: field("port")
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| Error::Unavailable("allocation without a port".into()))?,
            addr: field("addr")
                .as_str()
                .and_then(|a| a.parse().ok())
                .unwrap_or(addr),
            owner: field("owner").as_str().unwrap_or(&self.owner).to_string(),
            recorded: field("written").as_bool().unwrap_or(false),
        })
    }

    /// Give a name back. Refused while something still listens on its port.
    pub fn release(&self, name: &str) -> Result<(), Error> {
        let body = serde_json::json!({ "name": name }).to_string();
        let (status, raw) = self.post("/ports/release", body.as_bytes())?;
        if status == 200 {
            Ok(())
        } else {
            let message = serde_json::from_slice::<serde_json::Value>(&raw)
                .ok()
                .and_then(|j| j.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or_else(|| String::from_utf8_lossy(&raw).trim().to_string());
            Err(Error::Refused { taken: taken_port(&message), message })
        }
    }

    /// `GET path`, parsed. Reads are open on the loopback API — the registry,
    /// the health line, the audit — so a tile can show what portd knows
    /// without any authority to change it.
    pub fn get_json(&self, path: &str) -> Result<(u16, serde_json::Value), Error> {
        let (status, raw) = self.request("GET", path, &[])?;
        let json = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        Ok((status, json))
    }

    /// Every port the daemon holds: the managed allocations, what `/etc/services`
    /// renders, and whether the two disagree.
    pub fn ports(&self) -> Result<serde_json::Value, Error> {
        let (status, json) = self.get_json("/ports")?;
        if status == 200 {
            Ok(json)
        } else {
            Err(Error::Unavailable(format!("/ports answered {status}")))
        }
    }

    /// The daemon's own account of itself: where its registry, source and
    /// capture file are, and whether writes need a token.
    pub fn health(&self) -> Result<serde_json::Value, Error> {
        let (status, json) = self.get_json("/health")?;
        if status == 200 {
            Ok(json)
        } else {
            Err(Error::Unavailable(format!("/health answered {status}")))
        }
    }

    fn post(&self, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), Error> {
        self.request("POST", path, body)
    }

    fn request(&self, method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), Error> {
        let addr = std::net::ToSocketAddrs::to_socket_addrs(&self.addr.as_str())
            .map_err(|e| Error::Unavailable(format!("{}: {e}", self.addr)))?
            .next()
            .ok_or_else(|| Error::Unavailable(format!("no address for {}", self.addr)))?;
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .map_err(|e| Error::Unavailable(format!("connect {}: {e}", self.addr)))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let auth = match &self.token {
            Some(token) => format!("Authorization: Bearer {token}\r\n"),
            None => String::new(),
        };
        let head = if body.is_empty() {
            // A GET has nothing to declare: no Content-Type, no length.
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\n{auth}Connection: close\r\n\r\n",
                self.addr
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n",
                self.addr,
                body.len()
            )
        };
        stream
            .write_all(head.as_bytes())
            .and_then(|_| stream.write_all(body))
            .map_err(|e| Error::Unavailable(format!("write {}: {e}", self.addr)))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| Error::Unavailable(format!("read {}: {e}", self.addr)))?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| Error::Unavailable("no header terminator".into()))?;
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::Unavailable(format!("bad status line: {head}")))?;
        Ok((status, raw[split + 4..].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A portd that answers one request with `reply`, and hands back the
    /// request it saw.
    fn stub(reply: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            // Read headers, then exactly Content-Length bytes of body.
            loop {
                let n = stream.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + len || n == 0 {
                        break;
                    }
                } else if n == 0 {
                    break;
                }
            }
            tx.send(String::from_utf8_lossy(&raw).to_string()).unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        });
        (url, rx)
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn an_allocation_is_the_port_the_registry_hands_out() {
        let body = r#"{"allocation":{"name":"kant-tile-x","port":8411,"proto":"tcp","addr":"127.64.128.1","owner":"systemd:kant-pastebin.service","scope":"loopback","aliases":[],"written":true},"next":"portd render"}"#;
        let (url, seen) = stub(Box::leak(reply("200 OK", body).into_boxed_str()));
        let client = Client::new(&url, None, DEFAULT_OWNER.into(), Duration::from_secs(3)).unwrap();
        let alloc = client
            .allocate("kant-tile-x", "127.64.128.1".parse().unwrap(), Some(8405), Some("for x"), true)
            .unwrap();

        assert_eq!(alloc.port, 8411);
        assert_eq!(alloc.addr.to_string(), "127.64.128.1");
        assert!(alloc.recorded);
        assert_eq!(alloc.owner, DEFAULT_OWNER);

        // The request carried the owner, the address and the preference.
        let request = seen.recv().unwrap();
        assert!(request.starts_with("POST /ports/allocate "));
        assert!(request.contains("\"owner\":\"systemd:kant-pastebin.service\""));
        assert!(request.contains("\"addr\":\"127.64.128.1\""));
        assert!(request.contains("\"prefer\":8405"));
    }

    #[test]
    fn a_name_the_registry_already_knows_reports_its_port() {
        let body = r#"{"error":"name 'kant-tile-x' is already registered on port 8405"}"#;
        let (url, _seen) = stub(Box::leak(reply("409 Conflict", body).into_boxed_str()));
        let client = Client::new(&url, None, DEFAULT_OWNER.into(), Duration::from_secs(3)).unwrap();
        match client.allocate("kant-tile-x", "127.64.128.1".parse().unwrap(), Some(8405), None, true) {
            Err(Error::Refused { taken, message }) => {
                assert_eq!(taken, Some(8405), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_registry_that_is_not_there_is_unavailable_not_a_refusal() {
        // Bind and drop, so the port is almost certainly nobody's.
        let port = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let client = Client::new(&format!("http://127.0.0.1:{port}"), None, DEFAULT_OWNER.into(), Duration::from_millis(300)).unwrap();
        match client.allocate("kant-tile-x", "127.64.128.1".parse().unwrap(), None, None, true) {
            Err(Error::Unavailable(_)) => {}
            other => panic!("expected an unreachable registry, got {other:?}"),
        }
    }

    #[test]
    fn the_token_goes_out_as_a_bearer_header() {
        let body = r#"{"allocation":{"name":"n","port":8412,"proto":"tcp","addr":"127.0.0.1","owner":"o","scope":"loopback","aliases":[],"written":true}}"#;
        let (url, seen) = stub(Box::leak(reply("200 OK", body).into_boxed_str()));
        let client = Client::new(&url, Some("secret".into()), DEFAULT_OWNER.into(), Duration::from_secs(3)).unwrap();
        client.allocate("n", "127.0.0.1".parse().unwrap(), None, None, true).unwrap();
        assert!(seen.recv().unwrap().contains("Authorization: Bearer secret\r\n"));
    }
}
