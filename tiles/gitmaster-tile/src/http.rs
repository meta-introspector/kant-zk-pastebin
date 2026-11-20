//! http — the smallest client that can ask a loopback service a question.
//!
//! nora, forgejo, the pipelight front and the SPARQL endpoint are all on
//! 127.0.0.1. Pulling an HTTP stack into a tile that makes five requests would
//! cost more build time than it saves, so this speaks HTTP/1.1 with
//! `Connection: close` and reads to EOF. It does not follow redirects, does not
//! reuse connections, and does not retry: a probe that needs a retry is a
//! finding, not a hidden success.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// A URL split into what this client needs.
#[derive(Debug, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parse `http://host:port/path`, defaulting the port to 80.
pub fn parse_url(url: &str) -> Result<Url, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("only http:// is supported, not {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| format!("bad port in {url}"))?,
        ),
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(format!("no host in {url}"));
    }
    Ok(Url {
        host,
        port,
        path: path.to_string(),
    })
}

/// Split a raw response into (status, body).
pub fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "no header terminator".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body = String::from_utf8_lossy(&raw[split + 4..]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("unparseable status line: {}", head.lines().next().unwrap_or("")))?;
    Ok((status, body))
}

/// One request. `method` is `GET` or `POST`; `body` is only sent for POST.
pub fn request(
    method: &str,
    url: &str,
    body: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let target = parse_url(url)?;
    let addr: SocketAddr = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {e}", target.host))?
        .next()
        .ok_or_else(|| format!("{} resolves to nothing", target.host))?;

    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();

    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: */*\r\n",
        target.path, target.host, target.port
    );
    if let Some((content_type, payload)) = body {
        head.push_str(&format!(
            "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");
    let mut request = head.into_bytes();
    if let Some((_, payload)) = body {
        request.extend_from_slice(payload.as_bytes());
    }
    stream
        .write_all(&request)
        .map_err(|e| format!("write: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {e}"))?;
    parse_response(&raw)
}

pub fn get(url: &str, timeout: Duration) -> Result<(u16, String), String> {
    request("GET", url, None, timeout)
}

pub fn post_json(url: &str, body: &str, timeout: Duration) -> Result<(u16, String), String> {
    request(
        "POST",
        url,
        Some(("application/sparql-query", body)),
        timeout,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_splits_host_port_path() {
        assert_eq!(
            parse_url("http://127.0.0.1:4000/health").unwrap(),
            Url {
                host: "127.0.0.1".into(),
                port: 4000,
                path: "/health".into()
            }
        );
        assert_eq!(
            parse_url("http://example.test").unwrap(),
            Url {
                host: "example.test".into(),
                port: 80,
                path: "/".into()
            }
        );
        assert!(parse_url("https://127.0.0.1/").is_err());
    }

    #[test]
    fn response_splits_head_and_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        let (status, body) = parse_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"a\":1}");
        assert!(parse_response(b"garbage").is_err());
    }
}
