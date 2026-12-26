//! Nora packages: tags, workflow routes, and the link to rooms by tag.
//!
//! The request: "tag and route nora packages to workflows that involve
//! composable parts for publishing", connect packages to rooms via tags, and
//! share a room as a channel whose members derive the decode key from the
//! invite.
//!
//! What is real here:
//!
//!   - a package is checked against the Nora registry's sparse index
//!     (`GET {NORA_URL}/cargo/index/{path}`); a name the index does not hold is
//!     refused, not stored;
//!   - a workflow is a declared pipeline from `pipelight.toml`, and its parts
//!     are the pipeline's steps (`[[pipelines.steps]]`); a route to a name that
//!     is not declared is refused;
//!   - a package is connected to a room when the package tags and the room
//!     tags share a tag;
//!   - state lives in a 0600 JSON file, written by atomic rename.
//!
//! Nothing here runs a pipeline or decrypts a file: routing records the
//! mapping, and the room control plane seals and opens room files.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::room_control::{clean_tag, clean_tags};

const DEFAULT_NORA: &str = "http://127.0.0.1:4000";
const DEFAULT_WORKFLOWS: &str = "/mnt/data3/kant/pastebin-tiles-prod/pipelight.toml";
const MAX_CRATE_NAME: usize = 64;

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageRecord {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub updated: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Route {
    pub tag: String,
    pub workflow: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct State {
    #[serde(default)]
    packages: BTreeMap<String, PackageRecord>,
    #[serde(default)]
    routes: Vec<Route>,
}

/// One declared pipeline and the parts (steps) it is composed of.
#[derive(Clone, Debug)]
pub struct Workflow {
    pub name: String,
    pub parts: Vec<String>,
    pub publishes: bool,
}

fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CRATE_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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

fn version_key(vers: &str) -> Vec<u64> {
    vers.split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// `GET {NORA_URL}/cargo/index/{path}` — the sparse index lines for one crate.
/// No shell, no CLI: the index is the registry's own answer.
async fn nora_versions(client: &reqwest::Client, nora_url: &str, name: &str) -> Result<Vec<String>, String> {
    let path = crate::plugins::git2nora::index_path_for(name);
    let url = format!(
        "{}/cargo/index/{}",
        nora_url.trim_end_matches('/'),
        path
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Nora index {url}: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Nora index {url}: {e}"))?;
    if status.as_u16() == 404 {
        return Err(format!(
            "package '{name}' is not published in Nora (GET /cargo/index/{path} → 404)"
        ));
    }
    if !status.is_success() {
        return Err(format!(
            "Nora index /cargo/index/{path} answered HTTP {}: {}",
            status.as_u16(),
            text.trim().chars().take(200).collect::<String>()
        ));
    }
    let mut versions: Vec<String> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter_map(|v| v.get("vers").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .collect();
    versions.sort_by(|a, b| version_key(a).cmp(&version_key(b)));
    versions.dedup();
    Ok(versions)
}

/// The package routing store: tags on Nora packages and tag → workflow routes.
pub struct PackageRoutes {
    state_path: PathBuf,
    nora_url: String,
    workflows_toml: PathBuf,
    client: reqwest::Client,
    state: Mutex<State>,
}

impl PackageRoutes {
    pub fn open(
        state_path: PathBuf,
        nora_url: Option<String>,
        workflows_toml: Option<PathBuf>,
    ) -> Result<PackageRoutes, String> {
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
        let nora_url = nora_url
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("NORA_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_NORA.to_string());
        let workflows_toml = workflows_toml.unwrap_or_else(|| {
            std::env::var("PACKAGE_WORKFLOWS_TOML")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var("PIPELIGHT_ROOT")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|r| PathBuf::from(r).join("pipelight.toml"))
                })
                .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKFLOWS))
        });
        Ok(PackageRoutes {
            state_path,
            nora_url,
            workflows_toml,
            client,
            state: Mutex::new(state),
        })
    }

    pub fn state_path(&self) -> &PathBuf {
        &self.state_path
    }

    pub fn workflows_toml(&self) -> &PathBuf {
        &self.workflows_toml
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

    /// Every declared pipeline, with its parts (steps) in file order.
    pub fn workflows(&self) -> Result<Vec<Workflow>, String> {
        let text = fs::read_to_string(&self.workflows_toml).map_err(|e| {
            format!(
                "read workflows {}: {e}",
                self.workflows_toml.display()
            )
        })?;
        let doc: toml::Value = toml::from_str(&text)
            .map_err(|e| format!("{} is not valid TOML: {e}", self.workflows_toml.display()))?;
        let mut out = Vec::new();
        let Some(pipes) = doc.get("pipelines").and_then(|v| v.as_array()) else {
            return Ok(out);
        };
        for pipeline in pipes {
            let name = pipeline
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            let mut parts = Vec::new();
            let mut command_text = String::new();
            if let Some(steps) = pipeline.get("steps").and_then(|v| v.as_array()) {
                for step in steps {
                    if let Some(step_name) = step.get("name").and_then(|v| v.as_str()) {
                        if !step_name.trim().is_empty() {
                            parts.push(step_name.trim().to_string());
                        }
                    }
                    if let Some(cmds) = step.get("commands").and_then(|v| v.as_array()) {
                        for cmd in cmds {
                            if let Some(s) = cmd.as_str() {
                                command_text.push_str(s);
                                command_text.push('\n');
                            }
                        }
                    }
                }
            }
            let lower_name = name.to_ascii_lowercase();
            let lower_cmds = command_text.to_ascii_lowercase();
            let publishes = lower_name.contains("publish")
                || lower_name.contains("nora")
                || lower_name.contains("export")
                || lower_cmds.contains("cargo publish")
                || lower_cmds.contains("publish-to-nora")
                || lower_cmds.contains("--registry nora");
            out.push(Workflow {
                name: name.to_string(),
                parts,
                publishes,
            });
        }
        Ok(out)
    }

    pub fn workflows_json(&self) -> Result<Value, String> {
        let workflows = self.workflows()?;
        let list: Vec<Value> = workflows
            .iter()
            .map(|w| {
                json!({
                    "name": w.name,
                    "parts": w.parts,
                    "publishes": w.publishes,
                })
            })
            .collect();
        Ok(json!({
            "ok": true,
            "source": self.workflows_toml.display().to_string(),
            "workflows": list,
            "total": list.len(),
        }))
    }

    fn workflows_for_tags(&self, routes: &[Route], tags: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for tag in tags {
            for route in routes.iter().filter(|r| &r.tag == tag) {
                if !out.contains(&route.workflow) {
                    out.push(route.workflow.clone());
                }
            }
        }
        out
    }

    fn package_json(&self, routes: &[Route], rec: &PackageRecord) -> Value {
        let workflows = self.workflows_for_tags(routes, &rec.tags);
        let matched: Vec<&Route> = routes
            .iter()
            .filter(|r| rec.tags.iter().any(|t| t == &r.tag))
            .collect();
        json!({
            "name": rec.name,
            "version": rec.version,
            "tags": rec.tags,
            "workflows": workflows,
            "routes": matched,
            "updated": rec.updated,
        })
    }

    /// `GET /api/packages?tag=&workflow=` — tagged packages with their routes.
    pub fn list_packages(&self, tag: Option<&str>, workflow: Option<&str>) -> Result<Value, String> {
        let tag = tag
            .map(|t| t.trim().trim_start_matches('#').to_lowercase())
            .filter(|t| !t.is_empty());
        let workflow = workflow
            .map(|w| w.trim().to_lowercase())
            .filter(|w| !w.is_empty());
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let mut packages: Vec<PackageRecord> = state.packages.values().cloned().collect();
        packages.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.name.cmp(&b.name)));
        let out: Vec<Value> = packages
            .into_iter()
            .filter(|p| {
                if let Some(want) = &tag {
                    if !p.tags.iter().any(|t| t == want || t.contains(want)) {
                        return false;
                    }
                }
                if let Some(want) = &workflow {
                    let ws = self.workflows_for_tags(&state.routes, &p.tags);
                    if !ws.iter().any(|w| w.to_lowercase() == *want) {
                        return false;
                    }
                }
                true
            })
            .map(|p| self.package_json(&state.routes, &p))
            .collect();
        let routes: Vec<Value> = state
            .routes
            .iter()
            .map(|r| json!({ "tag": r.tag, "workflow": r.workflow }))
            .collect();
        Ok(json!({
            "ok": true,
            "packages": out,
            "routes": routes,
            "total": out.len(),
        }))
    }

    /// `POST /api/packages/tag`: `{package, tags}` — check the package in
    /// Nora, store its tags, and report the workflows its tags route to.
    pub async fn tag_package(&self, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let name = str_field(&map, "package")?
            .or(str_field(&map, "name")?)
            .map(|s| s.trim().to_string())
            .ok_or("tagging needs a package name: {\"package\": \"...\", \"tags\": [\"...\"]}")?;
        if !valid_crate_name(&name) {
            return Err(format!(
                "'{name}' is not a crate name: letters, digits, '-' and '_' only"
            ));
        }
        let tags = tags_field(&map, "tags")?;
        let versions = nora_versions(&self.client, &self.nora_url, &name).await?;
        let newest = versions.last().cloned().ok_or_else(|| {
            format!("package '{name}' is published in Nora but the index lists no version")
        })?;
        let record = PackageRecord {
            name: name.clone(),
            version: newest.clone(),
            tags: tags.clone(),
            updated: now_rfc3339(),
        };
        let (package, routes) = {
            let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
            state.packages.insert(name.clone(), record.clone());
            self.save_locked(&state)?;
            let routes = state.routes.clone();
            (self.package_json(&routes, &record), routes)
        };
        let matched: Vec<&Route> = routes
            .iter()
            .filter(|r| tags.iter().any(|t| t == &r.tag))
            .collect();
        Ok(json!({
            "ok": true,
            "package": package,
            "version": newest,
            "workflows": package["workflows"],
            "routes": matched,
        }))
    }

    /// `POST /api/packages/route`: `{tags: [...], workflow}` or
    /// `{tag, workflow}` — route a tag to a declared workflow.
    pub fn route_tag(&self, input: &str) -> Result<Value, String> {
        let map = parse_object(input)?;
        let workflow = str_field(&map, "workflow")?
            .or(str_field(&map, "pipeline")?)
            .map(|s| s.trim().to_string())
            .ok_or("routing needs a workflow: {\"tag\": \"...\", \"workflow\": \"...\"}")?;
        let mut tags = tags_field(&map, "tags")?;
        if tags.is_empty() {
            if let Some(tag) = str_field(&map, "tag")? {
                if let Some(clean) = clean_tag(&tag) {
                    tags.push(clean);
                }
            }
        }
        if tags.is_empty() {
            return Err("routing needs at least one tag".to_string());
        }
        let workflows = self.workflows()?;
        if !workflows.iter().any(|w| w.name == workflow) {
            let names: Vec<String> = workflows.iter().map(|w| w.name.clone()).collect();
            return Err(format!(
                "workflow '{workflow}' is not declared in {} (declared: {})",
                self.workflows_toml.display(),
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            ));
        }
        let routes_for_tags = {
            let mut state = self.state.lock().map_err(|_| "state lock poisoned")?;
            for tag in &tags {
                if !state
                    .routes
                    .iter()
                    .any(|r| &r.tag == tag && r.workflow == workflow)
                {
                    state.routes.push(Route {
                        tag: tag.clone(),
                        workflow: workflow.clone(),
                    });
                }
            }
            self.save_locked(&state)?;
            let affected: Vec<Value> = state
                .packages
                .values()
                .filter(|p| p.tags.iter().any(|t| tags.contains(t)))
                .map(|p| self.package_json(&state.routes, p))
                .collect();
            json!({
                "ok": true,
                "tags": tags,
                "workflow": workflow,
                "packages": affected,
            })
        };
        Ok(routes_for_tags)
    }

    /// Packages whose tags share a tag with `room_tags` — the connection
    /// between a package and a room.
    pub fn packages_for_tags(&self, room_tags: &[String]) -> Result<Vec<Value>, String> {
        let wanted: Vec<String> = clean_tags(room_tags.to_vec());
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let state = self.state.lock().map_err(|_| "state lock poisoned")?;
        let mut out = Vec::new();
        for rec in state.packages.values() {
            let matched: Vec<String> = rec
                .tags
                .iter()
                .filter(|t| wanted.contains(t))
                .cloned()
                .collect();
            if matched.is_empty() {
                continue;
            }
            let mut value = self.package_json(&state.routes, rec);
            value["matched_tags"] = json!(matched);
            out.push(value);
        }
        out.sort_by(|a, b| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        });
        Ok(out)
    }

    /// Stored tags for one package, for merging when it is sealed into a room.
    pub fn tags_for_package(&self, name: &str) -> Vec<String> {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.packages.get(name).map(|p| p.tags.clone()))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "package-routes-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_workflows(dir: &PathBuf) -> PathBuf {
        let path = dir.join("pipelight.toml");
        fs::write(
            &path,
            r#"
[[pipelines]]
name = "publish-nora-tiles"

[[pipelines.steps]]
name = "build"
commands = ["cargo build"]

[[pipelines.steps]]
name = "publish"
commands = ["cargo publish --registry nora"]

[[pipelines]]
name = "build-pastebin"

[[pipelines.steps]]
name = "compile"
commands = ["nix build"]
"#,
        )
        .unwrap();
        path
    }

    fn spawn_nora(versions: Vec<String>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = versions
            .iter()
            .map(|v| format!("{{\"name\":\"demo-pkg\",\"vers\":\"{v}\"}}"))
            .collect::<Vec<_>>()
            .join("\n");
        let handle = thread::spawn(move || {
            for conn in listener.incoming().take(8) {
                let Ok(mut s) = conn else { break };
                let mut buf = [0u8; 2048];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("");
                let out = if path == "/cargo/index/de/mo/demo-pkg" {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = std::io::Write::write_all(&mut s, out.as_bytes());
            }
        });
        (format!("http://{}", addr), handle)
    }

    #[test]
    fn workflows_carry_their_parts_and_publishing_flag() {
        let dir = temp_dir("wf");
        let toml = write_workflows(&dir);
        let routes = PackageRoutes::open(dir.join("state.json"), None, Some(toml)).unwrap();
        let wf = routes.workflows().unwrap();
        assert_eq!(wf.len(), 2);
        assert_eq!(wf[0].name, "publish-nora-tiles");
        assert_eq!(wf[0].parts, vec!["build", "publish"]);
        assert!(wf[0].publishes);
        assert_eq!(wf[1].parts, vec!["compile"]);
        assert!(!wf[1].publishes);
    }

    #[test]
    fn a_route_must_name_a_declared_workflow() {
        let dir = temp_dir("route");
        let toml = write_workflows(&dir);
        let routes = PackageRoutes::open(dir.join("state.json"), None, Some(toml)).unwrap();
        let err = routes
            .route_tag(r#"{"tag":"nora","workflow":"missing"}"#)
            .unwrap_err();
        assert!(err.contains("not declared"), "{err}");
        let ok = routes
            .route_tag(r##"{"tag":"#Nora","workflow":"publish-nora-tiles"}"##)
            .unwrap();
        assert_eq!(ok["tags"], json!(["nora"]));
        let listed = routes.list_packages(None, None).unwrap();
        assert_eq!(listed["routes"][0]["tag"], "nora");
    }

    #[tokio::test]
    async fn tagging_checks_nora_and_last_tag_routes_to_the_workflow() {
        let dir = temp_dir("tag");
        let toml = write_workflows(&dir);
        let (nora, _handle) = spawn_nora(vec!["0.1.0".into(), "0.2.0".into()]);
        let routes = PackageRoutes::open(
            dir.join("state.json"),
            Some(nora.clone()),
            Some(toml),
        )
        .unwrap();
        let err = routes
            .tag_package(r#"{"package":"not-there","tags":["nora"]}"#)
            .await
            .unwrap_err();
        assert!(err.contains("not published in Nora"), "{err}");
        // A route is needed before the workflow appears on the package.
        routes
            .route_tag(r#"{"tag":"nora","workflow":"publish-nora-tiles"}"#)
            .unwrap();
        let tagged = routes
            .tag_package(r#"{"package":"demo-pkg","tags":["Nora","room:abc"]}"#)
            .await
            .unwrap();
        assert_eq!(tagged["version"], "0.2.0");
        assert_eq!(tagged["package"]["workflows"], json!(["publish-nora-tiles"]));
        assert_eq!(
            routes.tags_for_package("demo-pkg"),
            vec!["nora".to_string(), "room:abc".to_string()]
        );
        let connected = routes
            .packages_for_tags(&["room:abc".to_string()])
            .unwrap();
        assert_eq!(connected.len(), 1);
        assert_eq!(connected[0]["matched_tags"], json!(["room:abc"]));
        assert!(routes
            .packages_for_tags(&["other".to_string()])
            .unwrap()
            .is_empty());
        // The state file is 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("state.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn nora_404_is_an_error_not_a_record() {
        let dir = temp_dir("missing");
        let toml = write_workflows(&dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = thread::spawn(move || {
            for conn in listener.incoming().take(4) {
                let Ok(mut s) = conn else { break };
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let _ = std::io::Write::write_all(
                    &mut s,
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let routes = PackageRoutes::open(
            dir.join("state.json"),
            Some(format!("http://{}", addr)),
            Some(toml),
        )
        .unwrap();
        let err = routes
            .tag_package(r#"{"package":"nope","tags":["x"]}"#)
            .await
            .unwrap_err();
        assert!(err.contains("not published in Nora"), "{err}");
        assert_eq!(routes.list_packages(None, None).unwrap()["total"], 0);
    }

    #[test]
    fn tags_are_cleaned_like_room_tags() {
        let dir = temp_dir("clean");
        let toml = write_workflows(&dir);
        let routes = PackageRoutes::open(dir.join("state.json"), None, Some(toml)).unwrap();
        let out = routes
            .route_tag(r##"{"tags":["#Room:One", "bad tag!", "room:one"],"workflow":"publish-nora-tiles"}"##)
            .unwrap();
        assert_eq!(out["tags"], json!(["room:one", "badtag"]));
    }
}
