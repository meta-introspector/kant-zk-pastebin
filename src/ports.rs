//! Portd integration — ports as tiles, tiles as ports, and both as routes.
//!
//! Why here: `ports/ports.json` is the only honest list of what the host
//! listens on, and the pastebin is already the service that turns documents
//! into tiles (`/tile/ipfs`, `/tile/nginx-fronts`) and into IPFS objects
//! (`ipfs::ipfs_add`). A second renderer elsewhere would be a second
//! description of the same sockets, which is the drift portd exists to prevent.
//!
//! This module never writes the registry: `portd` owns it, and a second writer
//! would be a second source of truth. What it does write is *assignments* — which
//! task or post belongs to which address — because that is pastebin data, not
//! port data. Assignments are mirrored to peer relays as
//! [`crate::model::MeshMessageKind::PortRoute`] messages, so a relay that never
//! held the registry can still say which port a post arrived on.
//!
//! # One address space
//!
//! The two halves are the same thing seen from different ends. A *port* is a
//! socket with a tile describing it; a *tile* is a surface with no socket of its
//! own — it answers on this process's port, but it is still something a task can
//! be attached to and a relay can route to. So [`resolve`] looks a name up in the
//! registry first and in [`TILE_ENDPOINTS`] second, and everything downstream
//! (tile rendering, IPFS sharing, assignment, mesh routing) takes a resolved
//! [`Address`] rather than a raw name. Adding a tile route to `main.rs` and
//![`TILE_ENDPOINTS`] is therefore all it takes for that tile to be assignable,
//! shareable and routable — there is no second copy of the routing logic.

use crate::model::{MeshMessage, MeshMessageKind};
use chrono::Utc;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;

/// Where portd keeps its source of truth. Overridable so tests and a chroot
/// copy of the service can point at their own registry.
const DEFAULT_REGISTRY: &str = "/mnt/data3/projects_real/system-manager/ports/ports.json";

/// Assignments live next to the service's other data on the fast disk. The
/// directory is created on first write; when it cannot be written the
/// assignments stay in memory for the life of the process rather than failing
/// the request, because losing a route is cheaper than refusing to record one.
const DEFAULT_ASSIGNMENTS: &str = "/mnt/data3/kant-pastebin/ports/assignments.json";

fn default_proto() -> String {
    "tcp".to_string()
}

fn default_addr_kind() -> String {
    "port".to_string()
}

/// One registry row, as portd writes it.
///
/// Unknown fields are ignored on purpose: portd adds columns (addresses,
/// aliases, notes) faster than this struct should have to care, and a strict
/// deserializer would turn every addition into a 500 on the tile.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Allocation {
    pub name: String,
    pub port: u16,
    #[serde(default = "default_proto")]
    pub proto: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub managed: Option<bool>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub justification: Option<String>,
    #[serde(default)]
    pub addr: Option<String>,
}

/// portd's forwarder entry: portd listens on `alloc` and relays to `upstream`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Route {
    #[serde(default)]
    pub alloc: String,
    #[serde(default)]
    pub upstream: String,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Registry {
    #[serde(default)]
    pub allocations: Vec<Allocation>,
    #[serde(default)]
    pub routes: Vec<Route>,
}

impl Registry {
    fn find(&self, name: &str) -> Option<&Allocation> {
        self.allocations.iter().find(|a| a.name == name)
    }

    fn route_for(&self, name: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.alloc == name)
    }
}

fn registry_path() -> PathBuf {
    PathBuf::from(
        std::env::var("PORTD_REGISTRY").unwrap_or_else(|_| DEFAULT_REGISTRY.to_string()),
    )
}

fn assignments_path() -> PathBuf {
    PathBuf::from(
        std::env::var("PORTD_ASSIGNMENTS").unwrap_or_else(|_| DEFAULT_ASSIGNMENTS.to_string()),
    )
}

/// Read and parse the registry.
pub fn load() -> Result<Registry, String> {
    let path = registry_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))
}

/// A link a user can actually follow. Loopback-only allocations are still
/// described with their socket, because pretending they are reachable from a
/// browser would be the lie that sends someone chasing a 404.
fn socket(alloc: &Allocation) -> String {
    let host = alloc
        .addr
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    format!("{host}:{}", alloc.port)
}

/// The address this process answers on, so a tile can name a URL a user can
/// follow. A wildcard bind is rewritten to loopback: `0.0.0.0` in a link is not
/// clickable, and the tile is read by a browser on this host.
fn self_base() -> String {
    let raw = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".to_string());
    let host = raw.trim_start_matches("http://").trim_end_matches('/');
    match host.strip_prefix("0.0.0.0:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => host.to_string(),
    }
}

/// A tile this process serves that is not the description of someone else's
/// socket. These are ports in every sense the routing system cares about — a
/// name, a URL, a thing tasks attach to — except that the socket is shared with
/// every other tile, so there is no allocation for portd to own.
///
/// Names are flat (`tile-ipfs`, not `tile/ipfs`) because they are route
/// parameters: a slash would have to be percent-encoded by every client.
pub struct TileEndpoint {
    pub name: &'static str,
    pub path: &'static str,
    pub note: &'static str,
}

pub const TILE_ENDPOINTS: &[TileEndpoint] = &[
    TileEndpoint {
        name: "tile-ports",
        path: "/tile/ports",
        note: "portd's registry as a tile: this table",
    },
    TileEndpoint {
        name: "tile-ipfs",
        path: "/tile/ipfs",
        note: "IPFS daemon state, pins and peers",
    },
    TileEndpoint {
        name: "tile-nginx-fronts",
        path: "/tile/nginx-fronts",
        note: "every live front from nginx-fronts.service",
    },
    TileEndpoint {
        name: "tile-task-attachments",
        path: "/tile/task-attachments",
        note: "files attached to tasks, with their CIDs",
    },
    TileEndpoint {
        name: "tile-sparql-query",
        path: "/tile/sparql-query",
        note: "SPARQL 1.1 over the nginx-fronts model",
    },
    TileEndpoint {
        name: "tile-ipld-query",
        path: "/tile/ipld-query",
        note: "IPLD path queries over stored CARs",
    },
    TileEndpoint {
        name: "tile-web-tiles",
        path: "/web-tiles",
        note: "every web surface in the nginx tree, with its generated mount",
    },
];

/// One name the pastebin can route to, whichever half of the address space it
/// came from. Serialized (not just returned) because it is what a peer relay
/// needs to render a route without holding the registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Address {
    /// The registry allocation name, or the flat tile name.
    pub name: String,
    /// `port` or `tile`.
    pub kind: String,
    /// What a browser would open.
    pub url: String,
    /// `<host>:<port>` for a port; `None` for a tile, which has no socket of
    /// its own. Not defaulted to the shared socket, because that would claim a
    /// dedicated berth that portd does not list.
    pub socket: Option<String>,
    pub path: Option<String>,
    pub note: Option<String>,
}

/// Resolve a name to an address: registry first, tile endpoints second.
///
/// A tile is also accepted by its path (`/tile/ipfs` or `tile/ipfs`), because
/// that is what a user copies out of the address bar when they want to attach a
/// task to the thing they are looking at.
pub fn resolve(registry: &Registry, target: &str) -> Option<Address> {
    if let Some(alloc) = registry.find(target) {
        let sock = socket(alloc);
        return Some(Address {
            name: alloc.name.clone(),
            kind: "port".to_string(),
            url: format!("http://{sock}"),
            socket: Some(sock),
            path: None,
            note: alloc.note.clone(),
        });
    }
    let want = target.trim_start_matches('/');
    TILE_ENDPOINTS
        .iter()
        .find(|e| e.name == want || e.path.trim_start_matches('/') == want)
        .map(|e| Address {
            name: e.name.to_string(),
            kind: "tile".to_string(),
            url: format!("http://{}{}", self_base(), e.path),
            socket: None,
            path: Some(e.path.to_string()),
            note: Some(e.note.to_string()),
        })
}

/// The tile for one allocation. Deterministic: the same registry row always
/// produces byte-identical JSON, so the IPFS CID of a shared tile only changes
/// when the port itself changes.
pub fn tile_for(registry: &Registry, alloc: &Allocation) -> Value {
    let route = registry.route_for(&alloc.name);
    json!({
        "schema": "dasl.tile.port/1",
        "kind": "port",
        "name": alloc.name,
        "title": format!("{} :{}", alloc.name, alloc.port),
        "port": alloc.port,
        "proto": alloc.proto,
        "scope": alloc.scope.clone().unwrap_or_else(|| "loopback".to_string()),
        "owner": alloc.owner,
        "managed": alloc.managed.unwrap_or(false),
        "socket": socket(alloc),
        "url": format!("http://{}", socket(alloc)),
        "route": route.map(|r| json!({ "upstream": r.upstream, "note": r.note })),
        "note": alloc.note,
        "justification": alloc.justification,
        "links": {
            "self": format!("/api/ports/{}", alloc.name),
            "tile": format!("/api/ports/{}/tile", alloc.name),
            "page": format!("/tile/ports/{}", alloc.name),
            "assignments": format!("/api/ports/{}/assignments", alloc.name),
        },
        "renderer": "/tile/ports",
    })
}

/// The tile for a tile endpoint, in the same schema as a port tile so a
/// consumer never has to branch on which half of the address space it got.
/// `port`, `socket` and `route` are `null` rather than borrowed from the shared
/// socket: the absence is the fact that portd has no berth to show.
pub fn tile_for_endpoint(endpoint: &TileEndpoint) -> Value {
    let url = format!("http://{}{}", self_base(), endpoint.path);
    json!({
        "schema": "dasl.tile.port/1",
        "kind": "tile",
        "name": endpoint.name,
        "title": format!("{} → {}", endpoint.name, endpoint.path),
        "port": Value::Null,
        "proto": "http",
        "scope": "loopback",
        "owner": "pastebin",
        "managed": true,
        "socket": Value::Null,
        "path": endpoint.path,
        "url": url,
        "route": Value::Null,
        "note": endpoint.note,
        "justification": "served by this process on its own port; addressed by path",
        "links": {
            "self": format!("/api/ports/{}", endpoint.name),
            "tile": format!("/api/ports/{}/tile", endpoint.name),
            "page": format!("/tile/ports/{}", endpoint.name),
            "assignments": format!("/api/ports/{}/assignments", endpoint.name),
            "render": endpoint.path,
        },
        "renderer": endpoint.path,
    })
}

/// The tile behind an address, whichever half it came from.
pub fn tile_for_address(registry: &Registry, address: &Address) -> Value {
    if address.kind == "port" {
        if let Some(alloc) = registry.find(&address.name) {
            return tile_for(registry, alloc);
        }
    }
    match TILE_ENDPOINTS.iter().find(|e| e.name == address.name) {
        Some(endpoint) => tile_for_endpoint(endpoint),
        // An address that resolves but no longer has a tile can only be a
        // registry row deleted between the two reads; describe it from the
        // address rather than inventing a socket.
        None => json!({
            "schema": "dasl.tile.port/1",
            "kind": address.kind,
            "name": address.name,
            "port": Value::Null,
            "url": address.url,
            "socket": address.socket,
            "path": address.path,
            "note": address.note,
        }),
    }
}

// ─── Assignments ──────────────────────────────────────────────────────────

/// Which task or post belongs to which address.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Assignment {
    /// The address name: a registry allocation or a tile name. Still called
    /// `port` on the wire because peers already send and parse that field.
    pub port: String,
    /// `port` or `tile`, so a reader knows which half `port` names without
    /// re-resolving it. Defaulted for assignments written before tiles were
    /// addressable — those were all ports.
    #[serde(default = "default_addr_kind")]
    pub addr_kind: String,
    /// `task` or `post`. A closed set in [`add_assignment`], because a typo in
    /// an open string would silently produce an unroutable assignment.
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub note: Option<String>,
    pub created_at: String,
    /// `local`, or `remote:<relay id>` for an assignment learned over the mesh.
    #[serde(default)]
    pub source: Option<String>,
}

static ASSIGNMENTS: Lazy<Mutex<Option<Vec<Assignment>>>> = Lazy::new(|| Mutex::new(None));

/// Load once, then keep in memory. The file is small and append-mostly.
fn assignment_store() -> std::sync::MutexGuard<'static, Option<Vec<Assignment>>> {
    let mut guard = ASSIGNMENTS.lock().unwrap();
    if guard.is_none() {
        let path = assignments_path();
        let loaded = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Assignment>>(&t).ok())
            .unwrap_or_default();
        *guard = Some(loaded);
    }
    guard
}

/// Persist best-effort. A failed write is logged, not returned: the assignment
/// is still routable in this process, and refusing it would hide the port from
/// the user who just asked for it.
fn persist(items: &[Assignment]) {
    let path = assignments_path();
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::warn!("ports: cannot create {}: {e}", dir.display());
            return;
        }
    }
    match serde_json::to_string_pretty(items) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&path, text) {
                log::warn!("ports: cannot write {}: {e}", path.display());
            }
        }
        Err(e) => log::warn!("ports: cannot serialize assignments: {e}"),
    }
}

pub fn all_assignments() -> Vec<Assignment> {
    assignment_store().clone().unwrap_or_default()
}

pub fn assignments_for(port: &str) -> Vec<Assignment> {
    all_assignments()
        .into_iter()
        .filter(|a| a.port == port)
        .collect()
}

/// Record an assignment. Deduplicated on `(port, kind, id)` so a retried POST
/// is idempotent — a client that lost the response should not create a second
/// route for the same post.
pub fn add_assignment(
    registry: &Registry,
    target: &str,
    kind: &str,
    id: &str,
    note: Option<String>,
    source: Option<String>,
) -> Result<Assignment, String> {
    if kind != "task" && kind != "post" {
        return Err(format!("kind must be 'task' or 'post', not '{kind}'"));
    }
    if id.trim().is_empty() {
        return Err("id must not be empty".to_string());
    }
    let address = resolve(registry, target).ok_or_else(|| {
        format!(
            "no allocation named '{target}' in {} and no tile by that name",
            registry_path().display()
        )
    })?;

    let candidate = Assignment {
        port: address.name.clone(),
        addr_kind: address.kind.clone(),
        kind: kind.to_string(),
        id: id.to_string(),
        note,
        created_at: Utc::now().to_rfc3339(),
        source,
    };

    let mut guard = assignment_store();
    let items = guard.get_or_insert_with(Vec::new);
    if let Some(existing) = items
        .iter()
        .find(|a| a.port == candidate.port && a.kind == candidate.kind && a.id == candidate.id)
    {
        return Ok(existing.clone());
    }
    items.push(candidate.clone());
    persist(items);
    Ok(candidate)
}

/// Accept route assignments learned from a peer relay.
///
/// The payload is whatever [`route_payload`] produced. A malformed payload is
/// an error the caller logs; dropping it silently would make a delivery look
/// successful on the sending side while nothing was recorded here.
pub fn record_remote(payload: &str, from: &str) -> Result<usize, String> {
    let parsed: Value = serde_json::from_str(payload).map_err(|e| format!("payload: {e}"))?;
    let list = match parsed.get("assignments") {
        Some(Value::Array(items)) => items.clone(),
        _ => vec![parsed],
    };

    let mut added = 0usize;
    let mut guard = assignment_store();
    let items = guard.get_or_insert_with(Vec::new);
    for item in list {
        let mut a: Assignment = match serde_json::from_value(item) {
            Ok(a) => a,
            Err(e) => {
                log::warn!("ports: bad remote assignment from {from}: {e}");
                continue;
            }
        };
        if items
            .iter()
            .any(|x| x.port == a.port && x.kind == a.kind && x.id == a.id)
        {
            continue;
        }
        a.source = Some(format!("remote:{from}"));
        items.push(a);
        added += 1;
    }
    if added > 0 {
        persist(items);
    }
    Ok(added)
}

/// The message body a relay sends for an assignment: the assignment plus the
/// tile it points at, so the receiver can render the route without the registry.
/// The tile is resolved from the sending relay's registry or its tile table, so a
/// peer that only ever holds the address table can still draw it.
pub fn route_payload(registry: &Registry, assignment: &Assignment) -> Value {
    let tile = resolve(registry, &assignment.port).map(|a| tile_for_address(registry, &a));
    json!({
        "assignments": [assignment],
        "tile": tile,
        "relay": std::env::var("MESH_RELAY_ID").unwrap_or_else(|_| "relay-local".to_string()),
    })
}

/// A mesh message carrying a route payload.
pub fn route_message(from: &str, payload: &str) -> MeshMessage {
    MeshMessage {
        id: uuid::Uuid::new_v4().to_string(),
        from: from.to_string(),
        to: None,
        kind: MeshMessageKind::PortRoute,
        payload: payload.to_string(),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    }
}

/// Share an address as an IPFS post.
///
/// The post is the tile JSON itself: pretty-printed so a human fetching it from
/// a gateway can read it, and deterministic so re-sharing an unchanged port
/// yields the same CID instead of a new pin every time.
pub fn share_tile(registry: &Registry, target: &str) -> Result<Value, String> {
    let address = resolve(registry, target)
        .ok_or_else(|| format!("no allocation or tile named '{target}'"))?;
    let tile = tile_for_address(registry, &address);
    let body = serde_json::to_string_pretty(&tile).map_err(|e| format!("serialize tile: {e}"))?;

    // A CID that resolves to nothing is worse than no CID: report the absence
    // and let the caller decide, the same rule ipfs::ipfs_add follows.
    let ipfs_cid = crate::ipfs::ipfs_add(&body);
    let local_cid = crate::ipfs::local_cid(body.as_bytes());

    Ok(json!({
        "port": address.name,
        "kind": address.kind,
        "address": address,
        "tile": tile,
        "post": {
            "body": body,
            "local_cid": local_cid,
            "ipfs_cid": ipfs_cid,
            "url": ipfs_cid.as_ref().map(|c| format!("/ipfs/{c}")),
            "tile_url": format!("/api/ports/{}/tile", target.trim_start_matches('/')),
        },
        "shared": ipfs_cid.is_some(),
    }))
}

// ─── Rendering ────────────────────────────────────────────────────────────

const TILE_CSS: &str = r#"
  body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }
  h1 { color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }
  h2 { color: #4cc9f0; font-size: 1.05em; margin-top: 28px; }
  .muted { color: #6c757d; }
  table { width: 100%; border-collapse: collapse; font-size: 0.9em; }
  th, td { text-align: left; padding: 6px 8px; border-bottom: 1px solid #0f3460; }
  th { color: #4cc9f0; font-weight: 600; }
  .mono { font-family: ui-monospace, monospace; }
  .tag { display: inline-block; padding: 2px 8px; margin: 2px; background: #0f3460; border-radius: 12px; font-size: 0.8em; }
  pre { background: #0f0f1e; padding: 10px; border-radius: 6px; overflow-x: auto; font-size: 0.8em; }
  a { color: #4cc9f0; }
"#;

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `kind:id` tags for one address, or a placeholder. Shared by both tables so a
/// tile's assignments look exactly like a port's — that is the whole point.
fn assignment_tags(list: &[Assignment], name: &str) -> String {
    let tags: Vec<String> = list
        .iter()
        .filter(|a| a.port == name)
        .map(|a| {
            format!(
                "<span class=\"tag\">{}:{}</span>",
                html_escape(&a.kind),
                html_escape(&a.id)
            )
        })
        .collect();
    if tags.is_empty() {
        "<span class=\"muted\">-</span>".to_string()
    } else {
        tags.join(" ")
    }
}

/// Render the ports tile: every allocation in the registry and every tile this
/// process serves, both as rows in the same shape, with the assignments that
/// point at each.
pub fn render_tile() -> String {
    let registry = match load() {
        Ok(r) => r,
        Err(e) => {
            return format!(
                "<!DOCTYPE html><html><body><h1>ports tile</h1><p style=\"color:#f44336\">registry unreadable: {}</p></body></html>",
                html_escape(&e)
            )
        }
    };

    let assignment_list = all_assignments();
    let mut port_rows = String::new();
    for alloc in &registry.allocations {
        let route = registry.route_for(&alloc.name);
        port_rows.push_str(&format!(
            "<tr><td><a href=\"/tile/ports/{n}\">{n}</a></td><td class=\"mono\">{sock}</td><td>{proto}</td><td>{scope}</td><td>{owner}</td><td>{route}</td><td>{tags}</td></tr>",
            n = html_escape(&alloc.name),
            sock = html_escape(&socket(alloc)),
            proto = html_escape(&alloc.proto),
            scope = html_escape(alloc.scope.as_deref().unwrap_or("loopback")),
            owner = html_escape(&alloc.owner),
            route = route
                .map(|r| format!("→ <span class=\"mono\">{}</span>", html_escape(&r.upstream)))
                .unwrap_or_else(|| "<span class=\"muted\">-</span>".to_string()),
            tags = assignment_tags(&assignment_list, &alloc.name),
        ));
    }

    let mut tile_rows = String::new();
    for endpoint in TILE_ENDPOINTS {
        let url = format!("http://{}{}", self_base(), endpoint.path);
        tile_rows.push_str(&format!(
            "<tr><td><a href=\"/tile/ports/{n}\">{n}</a></td><td class=\"mono\"><a href=\"{path}\">{path}</a></td><td class=\"mono\">{url}</td><td>{note}</td><td>{tags}</td></tr>",
            n = html_escape(endpoint.name),
            path = html_escape(endpoint.path),
            url = html_escape(&url),
            note = html_escape(endpoint.note),
            tags = assignment_tags(&assignment_list, endpoint.name),
        ));
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Ports Tile</title>
<style>{css}</style>
</head>
<body>
  <h1>🔌 Ports ({count} in {reg})</h1>
  <p class="muted">Read from portd's registry. Nothing here writes it — portd is the owner. Share one as an IPFS post with <span class="mono">POST /api/ports/&lt;name&gt;/share</span>, and attach a task or post with <span class="mono">POST /api/ports/&lt;name&gt;/assign</span>.</p>
  <h2>Ports, as tiles</h2>
  <table>
    <tr><th>name</th><th>socket</th><th>proto</th><th>scope</th><th>owner</th><th>route</th><th>assignments</th></tr>
    {port_rows}
  </table>
  <h2>Tiles, as ports ({tile_count})</h2>
  <p class="muted">These have no berth of their own: they answer on this process's socket and are addressed by path. They are assignable and routable exactly like the ports above.</p>
  <table>
    <tr><th>name</th><th>path</th><th>url</th><th>note</th><th>assignments</th></tr>
    {tile_rows}
  </table>
</body>
</html>"#,
        css = TILE_CSS,
        count = registry.allocations.len(),
        reg = html_escape(&registry_path().display().to_string()),
        port_rows = port_rows,
        tile_count = TILE_ENDPOINTS.len(),
        tile_rows = tile_rows,
    )
}

/// One address as a page: the tile JSON, where it is served, and what is routed
/// to it. Ports and tiles get the same page because the two are the same kind of
/// thing here; only the `kind` line and the socket/path row differ.
pub fn render_address(target: &str) -> Option<String> {
    // A tile endpoint must render even when the registry is unreadable: the
    // registry is not what makes the tile exist.
    let registry = load().unwrap_or_default();
    let address = resolve(&registry, target)?;
    let tile = tile_for_address(&registry, &address);
    let body = serde_json::to_string_pretty(&tile).unwrap_or_else(|_| "{}".to_string());
    let assigned = assignment_tags(&all_assignments(), &address.name);
    let location = match (&address.socket, &address.path) {
        (Some(sock), _) => format!("socket <span class=\"mono\">{}</span>", html_escape(sock)),
        (None, Some(path)) => format!("path <span class=\"mono\">{}</span>", html_escape(path)),
        _ => "<span class=\"muted\">unlisted</span>".to_string(),
    };

    Some(format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>{name} — port tile</title>
<style>{css}</style>
</head>
<body>
  <h1>🔌 {name}</h1>
  <p class="muted">kind <span class="mono">{kind}</span> · {location} · <a href="{url}">{url}</a></p>
  <p>{note}</p>
  <p>assignments: {assigned}</p>
  <h2>Tile</h2>
  <pre>{body}</pre>
  <h2>Routes</h2>
  <pre>curl -X POST http://{base}/api/ports/{name}/share
curl -X POST http://{base}/api/ports/{name}/assign -H 'content-type: application/json' -d '{{"kind":"task","id":"task-1"}}'
curl http://{base}/api/ports/{name}/tile</pre>
</body>
</html>"#,
        name = html_escape(&address.name),
        css = TILE_CSS,
        kind = html_escape(&address.kind),
        location = location,
        url = html_escape(&address.url),
        note = html_escape(address.note.as_deref().unwrap_or("")),
        assigned = assigned,
        body = html_escape(&body),
        base = html_escape(&self_base()),
    ))
}

/// Where the registry was read from, for `/api/ports` to name its source.
pub fn source() -> String {
    registry_path().display().to_string()
}

/// The assignments file in use, for diagnostics.
pub fn assignments_source() -> String {
    assignments_path().display().to_string()
}

// ─── HTTP handlers ────────────────────────────────────────────────────────

pub mod handlers {
    use super::*;
    use crate::mesh::MeshState;
    use actix_web::{web, HttpResponse};
    use std::sync::Arc;

    /// GET /tile/ports — HTML tile
    pub async fn tile() -> HttpResponse {
        HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .body(render_tile())
    }

    /// GET /tile/ports/{name} — one port or tile as a page
    pub async fn address_page(path: web::Path<String>) -> HttpResponse {
        let name = path.into_inner();
        match render_address(&name) {
            Some(page) => HttpResponse::Ok()
                .content_type("text/html; charset=utf-8")
                .body(page),
            None => HttpResponse::NotFound()
                .content_type("text/html; charset=utf-8")
                .body(format!(
                    "<!DOCTYPE html><html><body><h1>no address named '{}'</h1><p><a href=\"/tile/ports\">ports tile</a></p></body></html>",
                    html_escape(&name)
                )),
        }
    }

    /// GET /api/ports — every allocation, plus every tile, with their tiles
    pub async fn list() -> HttpResponse {
        match load() {
            Ok(registry) => {
                let ports: Vec<Value> = registry
                    .allocations
                    .iter()
                    .map(|a| {
                        json!({
                            "name": a.name,
                            "port": a.port,
                            "proto": a.proto,
                            "scope": a.scope.clone().unwrap_or_else(|| "loopback".to_string()),
                            "owner": a.owner,
                            "socket": socket(a),
                            "tile": tile_for(&registry, a),
                        })
                    })
                    .collect();
                let tiles: Vec<Value> = TILE_ENDPOINTS
                    .iter()
                    .map(|e| {
                        json!({
                            "name": e.name,
                            "path": e.path,
                            "url": format!("http://{}{}", self_base(), e.path),
                            "tile": tile_for_endpoint(e),
                        })
                    })
                    .collect();
                HttpResponse::Ok().json(json!({
                    "registry": source(),
                    "count": ports.len(),
                    "ports": ports,
                    "tiles": tiles,
                    "assignments": all_assignments(),
                }))
            }
            Err(e) => HttpResponse::ServiceUnavailable().json(json!({ "error": e, "registry": source() })),
        }
    }

    /// GET /api/ports/{name} — one address, its tile and its assignments. Works
    /// for a registry allocation and for a tile endpoint; `kind` says which.
    pub async fn get(path: web::Path<String>) -> HttpResponse {
        let name = path.into_inner();
        let registry = match load() {
            Ok(r) => r,
            Err(e) => return HttpResponse::ServiceUnavailable().json(json!({ "error": e })),
        };
        match resolve(&registry, &name) {
            Some(address) => HttpResponse::Ok().json(json!({
                "registry": source(),
                "kind": address.kind,
                "address": address,
                "allocation": registry.find(&address.name),
                "tile": tile_for_address(&registry, &address),
                "assignments": assignments_for(&address.name),
            })),
            None => HttpResponse::NotFound().json(json!({
                "error": format!("no allocation named '{name}'"),
                "registry": source(),
                "tiles": TILE_ENDPOINTS.iter().map(|e| e.name).collect::<Vec<_>>(),
            })),
        }
    }

    /// GET /api/ports/{name}/tile — just the tile
    pub async fn tile_json(path: web::Path<String>) -> HttpResponse {
        let name = path.into_inner();
        let registry = match load() {
            Ok(r) => r,
            Err(e) => return HttpResponse::ServiceUnavailable().json(json!({ "error": e })),
        };
        match resolve(&registry, &name) {
            Some(address) => HttpResponse::Ok().json(tile_for_address(&registry, &address)),
            None => HttpResponse::NotFound().json(json!({ "error": format!("no allocation or tile named '{name}'") })),
        }
    }

    /// GET /api/ports/{name}/assignments — routes attached to one address
    pub async fn assignments_for_port(path: web::Path<String>) -> HttpResponse {
        let name = path.into_inner();
        let canonical = load()
            .ok()
            .and_then(|r| resolve(&r, &name))
            .map(|a| a.name)
            .unwrap_or(name);
        HttpResponse::Ok().json(json!({
            "port": canonical,
            "assignments": assignments_for(&canonical),
        }))
    }

    /// GET /api/ports/assignments — every assignment this relay knows
    pub async fn assignments() -> HttpResponse {
        HttpResponse::Ok().json(json!({
            "source": assignments_source(),
            "assignments": all_assignments(),
        }))
    }

    /// POST /api/ports/{name}/share — the tile as an IPFS post
    pub async fn share(path: web::Path<String>) -> HttpResponse {
        let name = path.into_inner();
        let registry = match load() {
            Ok(r) => r,
            Err(e) => return HttpResponse::ServiceUnavailable().json(json!({ "error": e })),
        };
        match super::share_tile(&registry, &name) {
            Ok(body) => HttpResponse::Ok().json(body),
            Err(e) => HttpResponse::NotFound().json(json!({ "error": e })),
        }
    }

    /// Body of an assign request.
    #[derive(serde::Deserialize)]
    pub struct AssignRequest {
        /// `task` or `post`.
        pub kind: String,
        /// The task id or post id (a paste id or CID).
        pub id: String,
        #[serde(default)]
        pub note: Option<String>,
    }

    /// POST /api/ports/{name}/assign — attach a task or post to an address and
    /// announce the route to peer relays.
    pub async fn assign(
        path: web::Path<String>,
        body: web::Json<AssignRequest>,
        mesh: web::Data<Arc<MeshState>>,
    ) -> HttpResponse {
        let name = path.into_inner();
        let registry = match load() {
            Ok(r) => r,
            Err(e) => return HttpResponse::ServiceUnavailable().json(json!({ "error": e })),
        };

        // Resolve before recording so an unknown name is a 404 and a bad body is
        // a 400: the two are different mistakes and a client fixes them in
        // different places.
        let address = match resolve(&registry, &name) {
            Some(a) => a,
            None => {
                return HttpResponse::NotFound().json(json!({
                    "error": format!("no allocation named '{name}'"),
                    "tiles": TILE_ENDPOINTS.iter().map(|e| e.name).collect::<Vec<_>>(),
                }))
            }
        };

        let assignment = match add_assignment(
            &registry,
            &name,
            &body.kind,
            &body.id,
            body.note.clone(),
            Some("local".to_string()),
        ) {
            Ok(a) => a,
            Err(e) => return HttpResponse::BadRequest().json(json!({ "error": e })),
        };

        let payload = route_payload(&registry, &assignment).to_string();
        let relay_id = std::env::var("MESH_RELAY_ID").unwrap_or_else(|_| "relay-local".to_string());
        let delivered = mesh.publish_port_route(&relay_id, &payload).await;

        HttpResponse::Ok().json(json!({
            "ok": true,
            "kind": address.kind,
            "address": address,
            "assignment": assignment,
            "tile": tile_for_address(&registry, &address),
            "relays": delivered
                .iter()
                .map(|(url, ok)| json!({ "relay": url, "delivered": ok }))
                .collect::<Vec<_>>(),
        }))
    }
}
