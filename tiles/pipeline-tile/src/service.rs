//! The one process that may start a pipeline.
//!
//! The pastebin's web tier renders pages and must not spawn anything, so a tile
//! that has a Run button needs a separate server behind it. This is that server,
//! and the allowlist is the security boundary: a name that is not both declared
//! in `pipelight.toml` and named to `--allow` cannot be started by any caller,
//! whatever the URL says. `--allow` is a decision made when the service starts
//! (by whoever started it), not a parameter of a request.
//!
//! Endpoints:
//!
//!   GET  /health                    {"status":"ok","pipelines":N,"root":"…"}
//!   GET  /api/pipelines             declared pipelines, the allowlist, last run
//!   GET  /api/pipelines/<name>      one pipeline
//!   GET  /api/pipelines/<name>/logs the running output, or the last run's
//!   POST /api/pipelines/<name>/run  202 while it runs
//!   OPTIONS *                       CORS preflight (the tile and wasm client)
//!
//! A run's output is streamed into a bounded buffer as it happens, because the
//! reason to have a service at all is that a build takes minutes and the page
//! that started it is still open, polling.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model;

/// How much of a running command's output is kept. A tail is what a person
/// reads; the full log stays in pipelight's own files.
const TAIL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Config {
    pub root: PathBuf,
    pub pipelight: PathBuf,
    pub allow: Vec<String>,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
struct Live {
    pid: u32,
    state: String,
    exit: Option<i32>,
    started: u64,
    tail: Arc<Mutex<String>>,
}

pub struct Service {
    config: Config,
    live: Mutex<BTreeMap<String, Live>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Service {
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            config,
            live: Mutex::new(BTreeMap::new()),
        })
    }

    fn declared(&self) -> Vec<model::Pipeline> {
        std::fs::read_to_string(self.config.root.join("pipelight.toml"))
            .map(|text| model::declared(&text))
            .unwrap_or_default()
    }

    fn allowed(&self, name: &str) -> bool {
        self.config.allow.iter().any(|allowed| allowed == name)
            && self.declared().iter().any(|pipeline| pipeline.name == name)
    }

    fn list(&self) -> serde_json::Value {
        let runs = model::load_runs(&self.config.root);
        let live = self.live.lock().ok();
        let pipelines: Vec<serde_json::Value> = self
            .declared()
            .iter()
            .map(|pipeline| {
                let run = runs.iter().find(|run| run.name == pipeline.name);
                let running = live
                    .as_ref()
                    .and_then(|live| live.get(&pipeline.name))
                    .filter(|entry| entry.state == "running");
                serde_json::json!({
                    "name": pipeline.name,
                    "allowed": self.allowed(&pipeline.name),
                    "declared": true,
                    "steps": pipeline.steps.iter().map(|step| step.name.clone()).collect::<Vec<_>>(),
                    "nora": pipeline.touches_nora(),
                    "state": match (running, run) {
                        (Some(_), _) => "running",
                        (None, Some(run)) => run.state,
                        (None, None) => "never run",
                    },
                    "started": run.map(|run| run.started.clone()).unwrap_or_default(),
                    "finished": run.and_then(|run| run.ended.clone()),
                    "pid": running.map(|entry| entry.pid).or_else(|| run.and_then(|run| run.pid)),
                    "progress": run.map(|run| run.progress()).unwrap_or_else(|| "0/0".to_string()),
                })
            })
            .collect();
        serde_json::json!({
            "root": self.config.root.display().to_string(),
            "pipelight": self.config.pipelight.display().to_string(),
            "allow": self.config.allow,
            "pipelines": pipelines,
        })
    }

    fn logs(&self, name: &str) -> Option<serde_json::Value> {
        if let Ok(live) = self.live.lock() {
            if let Some(entry) = live.get(name) {
                let output = entry.tail.lock().map(|tail| tail.clone()).unwrap_or_default();
                return Some(serde_json::json!({
                    "name": name,
                    "state": entry.state,
                    "exit": entry.exit,
                    "pid": entry.pid,
                    "started": entry.started,
                    "output": output,
                }));
            }
        }
        let run = model::load_run(&self.config.root, name)?;
        let output = run
            .steps
            .iter()
            .filter(|step| !step.output.is_empty())
            .map(|step| format!("--- {} ({}) ---\n{}", step.name, step.state, step.output))
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(serde_json::json!({
            "name": name,
            "state": run.state,
            "exit": serde_json::Value::Null,
            "pid": run.pid,
            "started": run.started,
            "output": output,
        }))
    }

    /// Start a pipeline. The only place in this plugin that spawns anything.
    fn start(self: &Arc<Self>, name: &str) -> Result<(u16, serde_json::Value), (u16, String)> {
        if !self.allowed(name) {
            let declared = self.declared().iter().any(|p| p.name == name);
            return Err((
                if declared { 403 } else { 404 },
                match declared {
                    true => format!("'{name}' is declared but not in this service's allowlist"),
                    false => format!("no pipeline named '{name}' in pipelight.toml"),
                },
            ));
        }
        if let Ok(live) = self.live.lock() {
            if let Some(entry) = live.get(name) {
                if entry.state == "running" {
                    return Ok((
                        202,
                        serde_json::json!({"name": name, "state": "running", "pid": entry.pid, "already": true}),
                    ));
                }
            }
        }

        let child = Command::new(&self.config.pipelight)
            .arg("--attach")
            .arg("run")
            .arg(name)
            .current_dir(&self.config.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| (500, format!("could not exec {}: {error}", self.config.pipelight.display())))?;

        let pid = child.id();
        let tail = Arc::new(Mutex::new(String::new()));
        let mut child = child;

        if let Some(stream) = child.stdout.take() {
            pump(stream, Arc::clone(&tail));
        }
        if let Some(stream) = child.stderr.take() {
            pump(stream, Arc::clone(&tail));
        }

        if let Ok(mut live) = self.live.lock() {
            live.insert(
                name.to_string(),
                Live {
                    pid,
                    state: "running".to_string(),
                    exit: None,
                    started: now(),
                    tail: Arc::clone(&tail),
                },
            );
        }

        let service = Arc::clone(self);
        let name_owned = name.to_string();
        std::thread::spawn(move || {
            let status = child.wait();
            let code = status.ok().and_then(|status| status.code()).unwrap_or(-1);
            if let Ok(mut live) = service.live.lock() {
                if let Some(entry) = live.get_mut(&name_owned) {
                    entry.state = if code == 0 { "ok" } else { "failed" }.to_string();
                    entry.exit = Some(code);
                }
            }
        });

        Ok((
            202,
            serde_json::json!({"name": name, "state": "running", "pid": pid, "already": false}),
        ))
    }

    fn route(
        self: &Arc<Self>,
        method: &str,
        path: &str,
    ) -> (u16, String, &'static str) {
        let path = path.split('?').next().unwrap_or("/");
        let segments: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

        if method == "OPTIONS" {
            return (204, String::new(), "text/plain");
        }
        match (method, segments.as_slice()) {
            ("GET", ["health"]) => (
                200,
                serde_json::json!({
                    "status": "ok",
                    "pipelines": self.declared().len(),
                    "root": self.config.root.display().to_string(),
                    "allow": self.config.allow,
                })
                .to_string(),
                "application/json",
            ),
            ("GET", ["api", "pipelines"]) => (200, self.list().to_string(), "application/json"),
            ("GET", ["api", "pipelines", name]) => match self.logs(name) {
                Some(logs) => (200, logs.to_string(), "application/json"),
                None => (404, format!("no run of '{name}' yet"), "text/plain"),
            },
            ("GET", ["api", "pipelines", name, "logs"]) => match self.logs(name) {
                Some(logs) => (200, logs.to_string(), "application/json"),
                None => (404, format!("no run of '{name}' yet"), "text/plain"),
            },
            ("POST", ["api", "pipelines", name, "run"]) => {
                if !valid_name(name) {
                    return (400, "that is not a pipeline name".to_string(), "text/plain");
                }
                match self.start(name) {
                    Ok((status, body)) => (status, body.to_string(), "application/json"),
                    Err((status, message)) => (status, message, "text/plain"),
                }
            }
            _ => (404, format!("no route for {method} {path}"), "text/plain"),
        }
    }
}

/// A pipeline name is a URL segment and a process argument; both are checked
/// before it reaches either.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && name != "."
        && name != ".."
}

fn pump<R: Read + Send + 'static>(mut stream: R, tail: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if let Ok(mut text) = tail.lock() {
                        text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                        if text.len() > TAIL_BYTES {
                            let cut = text.len() - TAIL_BYTES;
                            let boundary = text[cut..].find('\n').map(|at| cut + at + 1).unwrap_or(cut);
                            text.drain(..boundary);
                        }
                    }
                }
            }
        }
    });
}

fn respond(mut stream: TcpStream, status: u16, body: &str, content_type: &str) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

/// Serve until the process is stopped. Blocking by design: the caller is a
/// service, and its liveness is the caller's business.
pub fn serve(config: Config) -> Result<(), String> {
    let address = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&address).map_err(|error| format!("cannot bind {address}: {error}"))?;
    let root = config.root.display().to_string();
    let service = Service::new(config);
    eprintln!(
        "pipeline service on http://{address} — root {root}, allow {:?}",
        service.config.allow
    );
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let service = Arc::clone(&service);
        std::thread::spawn(move || {
            let mut raw = Vec::new();
            let mut buffer = [0u8; 2048];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        raw.extend_from_slice(&buffer[..read]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() > 16 * 1024 {
                            break;
                        }
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).to_string();
            let mut lines = text.lines();
            let request = lines.next().unwrap_or("");
            let mut parts = request.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("/");
            let (status, body, content_type) = service.route(method, path);
            respond(stream, status, &body, content_type);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pipeline_shaped_names_get_through() {
        assert!(valid_name("publish-nora-tiles"));
        assert!(valid_name("git2nora"));
        assert!(!valid_name(""));
        assert!(!valid_name(".."));
        assert!(!valid_name("a b"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[test]
    fn an_allowed_name_must_be_declared_too() {
        let config = Config {
            root: PathBuf::from("/nonexistent"),
            pipelight: PathBuf::from("/bin/true"),
            allow: vec!["build-pastebin".to_string()],
            host: "127.0.0.1".to_string(),
            port: 0,
        };
        let service = Service::new(config);
        // Not declared (no pipelight.toml there), so not allowed either.
        assert!(!service.allowed("build-pastebin"));
    }

    #[test]
    fn an_unknown_route_is_a_404_not_an_empty_list() {
        let service = Service::new(Config {
            root: PathBuf::from("/nonexistent"),
            pipelight: PathBuf::from("/bin/true"),
            allow: vec![],
            host: "127.0.0.1".to_string(),
            port: 0,
        });
        let (status, _, _) = service.route("GET", "/nope");
        assert_eq!(status, 404);
    }
}
