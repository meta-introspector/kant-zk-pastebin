//! The tile and the CLI both talk to the pipeline service over loopback HTTP.
//!
//! This is the same split the host insists on: the web tier renders and asks,
//! and one process — the service — is the only thing that starts a pipeline. A
//! call that cannot reach it is an error with the address in it, never an empty
//! result.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Where the service listens unless `PIPELINE_API` says otherwise.
pub const DEFAULT_SERVICE: &str = "127.0.0.1:8092";

pub fn service_address() -> String {
    std::env::var("PIPELINE_API").unwrap_or_else(|_| DEFAULT_SERVICE.to_string())
}

/// One request, one response. `path` starts with `/`.
pub fn call(
    address: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let target = address
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut parts = target.rsplitn(2, ':');
    let port = parts.next().and_then(|p| p.parse::<u16>().ok());
    let host = parts.next().unwrap_or(target);
    let (port, host) = match port {
        Some(port) => (port, host.to_string()),
        None => return Err(format!("'{address}' is not host:port")),
    };

    let socket = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}:{port}: {error}"))?
        .next()
        .ok_or_else(|| format!("{host}:{port} resolved to nothing"))?;

    let mut stream = TcpStream::connect_timeout(&socket, timeout)
        .map_err(|error| format!("nothing listening on {host}:{port}: {error}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write to {host}:{port} failed: {error}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("read from {host}:{port} failed: {error}"))?;
    let text = String::from_utf8_lossy(&raw).to_string();
    split(&text).ok_or_else(|| format!("{host}:{port} answered without a status line"))
}

fn split(text: &str) -> Option<(u16, String)> {
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_is_a_status_and_a_body() {
        let (status, body) = split("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").expect("split");
        assert_eq!(status, 200);
        assert_eq!(body, "{}");
    }

    #[test]
    fn a_garbage_address_is_an_error_not_a_panic() {
        let error = call("nonsense", "GET", "/health", None, Duration::from_millis(50))
            .expect_err("should fail");
        assert!(error.contains("host:port") || error.contains("nothing listening"));
    }
}
