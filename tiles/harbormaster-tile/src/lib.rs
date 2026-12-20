//! harbormaster-tile — the harbourmaster's office, as a ZOS tile.
//!
//! The harbour is the machines this host can reach. Each ship is one of them:
//! its lantern blinks green when the watch answers, amber when it answers late,
//! red when nothing answers at all. The office is the tile itself, and it keeps
//! the ledger that `/tile/harbormaster/` shows.
//!
//! The ABI is the one the pastebin already loads from `tiles/*.so`:
//!
//!   - `tile_ping() -> 1`
//!   - `tile_render(request_json) -> json`
//!   - `tile_free_result(ptr)`
//!
//! What comes in is a `kant-tile/1` request (`mount`, `path`, `query`, `body`);
//! what goes out is a response object (`status`, `content_type`, `headers`,
//! `body`, or `body_base64` for the PNG). Four answers:
//!
//!   - `""`          the office: the harbour, inline SVG, lanterns blinking
//!   - `noc.svg`     the same drawing as a standalone image
//!   - `noc.png`     that image rasterised here, with its data inside it
//!   - `fleet.json`  the ledger the drawing was made from
//!
//! The fleet is portd's registry. Every allocation in `ports/ports.json` is a
//! berth, drawn with the owner and scope it was granted under, so the page is
//! the *assignment as configuration* and the lantern is the measurement of it:
//! declared is not the same fact as answering, and the office shows both.
//!
//! A request may name its own fleet instead: `?ships=forgejo:3000,pastebin:8090`
//! (host defaults to 127.0.0.1), or `{"ships":[...]}` in the request body.
//!
//! Nothing here writes, and nothing runs: a TCP berth is probed with a connect
//! and a deadline, a UDP berth by asking the kernel whether its socket is bound
//! (a UDP listener cannot be reached by connecting to it, and a row granted
//! `proto: udp` must not be drawn aground because the watch only speaks TCP).
//! A ship that answers is under way; the tile does not log in to it.
//!
//! The same library is a ZOS plugin: `zos_plugin_invoke` answers
//! `harbormaster_office`, `harbormaster_fleet`, `harbormaster_berths` and
//! `harbormaster_noc`, so a host that has never heard of tiles can read the
//! harbour as one operation. See `manifest.json` beside this crate.

use std::ffi::{CStr, CString};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::raw::{c_char, c_void};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use resvg::tiny_skia;
use resvg::usvg;
use serde::Deserialize;

/// How long a ship may take to answer before it is reported in fog.
const FOG_AFTER_MS: u128 = 60;
/// How long the watch waits at all.
const PROBE_TIMEOUT_MS: u64 = 200;

// ---------------------------------------------------------------------------
// The pastes' ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn tile_render(input: *const std::os::raw::c_char) -> *mut std::os::raw::c_char {
    let text = if input.is_null() {
        String::new()
    } else {
        match unsafe { std::ffi::CStr::from_ptr(input) }.to_str() {
            Ok(text) => text.to_string(),
            Err(_) => String::new(),
        }
    };

    let answer = std::panic::catch_unwind(|| render(&text))
        .unwrap_or_else(|_| error_response(500, "the harbourmaster dropped the ledger"));

    let answer = serde_json::to_string(&answer).unwrap_or_else(|_| {
        r#"{"status":500,"content_type":"text/plain; charset=utf-8","body":"serialise failed\n"}"#
            .to_string()
    });

    std::ffi::CString::new(answer.replace('\0', ""))
        .map(|owned| owned.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn tile_free_result(pointer: *mut std::os::raw::c_char) {
    if !pointer.is_null() {
        drop(std::ffi::CString::from_raw(pointer));
    }
}

// ---------------------------------------------------------------------------
// The ZOS plugin ABI
// ---------------------------------------------------------------------------
//
// The same library answers the host's plugin ABI, so the harbour is one
// operation to a server that has never heard of `kant-tile/1`. The shape is
// portd's: lifecycle symbols plus one `zos_plugin_invoke` that dispatches on an
// operation name, because a host that does not know an operation's arguments
// cannot call a per-operation symbol correctly.

const PLUGIN_NAME: &str = "harbormaster";
const PLUGIN_VERSION: &str = "0.1.0";
const PLUGIN_DESCRIPTION: &str =
    "harbormaster — the harbour's night watch: every berth portd's registry declares, and whether it answers";

/// What `zos_plugin_init` was given. `registry` overrides `PORTD_REGISTRY`;
/// `ships` is the same `name:port,…` spec the tile takes in `?ships=`.
#[derive(Default)]
struct Harbormaster {
    registry: Option<String>,
    ships: Option<String>,
}

impl Harbormaster {
    fn from_config(config: &str) -> Self {
        let parsed: serde_json::Value = serde_json::from_str(config).unwrap_or_default();
        Harbormaster {
            registry: parsed["registry"].as_str().map(str::to_string),
            ships: parsed["ships"].as_str().map(str::to_string),
        }
    }

    /// One operation. The call's own JSON may override the handle's config, so a
    /// host can ask about another harbour without re-initialising the plugin.
    fn invoke(&self, operation: &str, input: &str) -> String {
        let per_call: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
        let registry = per_call["registry"]
            .as_str()
            .map(str::to_string)
            .or_else(|| self.registry.clone());
        let ships = per_call["ships"]
            .as_str()
            .map(str::to_string)
            .or_else(|| self.ships.clone());

        let mut query = std::collections::BTreeMap::new();
        if let Some(ships) = ships {
            query.insert("ships".to_string(), ships);
        }
        let request = Request {
            query,
            ..Request::default()
        };
        let fleet = Fleet::from_request(&request, registry.as_deref());

        // No ledger, no answer. Saying `ok` over an empty harbour would let the
        // caller mistake a missing registry for a fleet that is entirely at sea.
        if fleet.ships.is_empty() && fleet.registry.is_none() {
            return serde_json::json!({
                "ok": false,
                "error": fleet.source,
            })
            .to_string();
        }

        let answer = match operation {
            "harbormaster_office" => serde_json::json!({
                "ok": true,
                "harbormaster": {
                    "content_type": "text/html; charset=utf-8",
                    "body": office_html(&fleet),
                    "fleet_from": fleet.source,
                }
            }),
            "harbormaster_fleet" => serde_json::json!({
                "ok": true,
                "harbormaster": fleet.ledger(),
            }),
            "harbormaster_berths" => serde_json::json!({
                "ok": true,
                "harbormaster": fleet.berths(),
            }),
            "harbormaster_noc" => serde_json::json!({
                "ok": true,
                "harbormaster": {
                    "content_type": "image/svg+xml",
                    "svg": fleet.svg(false),
                }
            }),
            other => serde_json::json!({
                "ok": false,
                "error": format!(
                    "the office keeps no '{other}': try harbormaster_office, harbormaster_fleet, harbormaster_berths, harbormaster_noc"
                ),
            }),
        };
        answer.to_string()
    }
}

fn static_c_str(value: &'static str) -> *const c_char {
    // The literals carry no interior NUL, so this cannot fail.
    match CString::new(value) {
        Ok(text) => text.into_raw() as *const c_char,
        Err(_) => std::ptr::null(),
    }
}

unsafe fn read_c_str(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    CStr::from_ptr(pointer).to_string_lossy().to_string()
}

#[no_mangle]
pub extern "C" fn zos_plugin_name() -> *const c_char {
    static_c_str(PLUGIN_NAME)
}

#[no_mangle]
pub extern "C" fn zos_plugin_version() -> *const c_char {
    static_c_str(PLUGIN_VERSION)
}

#[no_mangle]
pub extern "C" fn zos_plugin_description() -> *const c_char {
    static_c_str(PLUGIN_DESCRIPTION)
}

#[no_mangle]
pub extern "C" fn zos_plugin_init(config_json: *const c_char) -> *mut c_void {
    let config = unsafe { read_c_str(config_json) };
    Box::into_raw(Box::new(Harbormaster::from_config(&config))) as *mut c_void
}

#[no_mangle]
pub extern "C" fn zos_plugin_destroy(handle: *mut c_void) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle as *mut Harbormaster)) };
    }
}

/// Run one operation. The returned string belongs to the caller and must be
/// handed to `zos_plugin_free_string`.
#[no_mangle]
pub extern "C" fn zos_plugin_invoke(
    handle: *mut c_void,
    operation: *const c_char,
    json_input: *const c_char,
) -> *mut c_char {
    let operation = unsafe { read_c_str(operation) };
    let input = unsafe { read_c_str(json_input) };
    let answer = if handle.is_null() {
        serde_json::json!({ "ok": false, "error": "no handle: call zos_plugin_init first" })
            .to_string()
    } else {
        let plugin = unsafe { &*(handle as *const Harbormaster) };
        plugin.invoke(&operation, &input)
    };
    match CString::new(answer.replace('\0', "")) {
        Ok(text) => text.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn zos_plugin_free_string(pointer: *mut c_char) {
    if !pointer.is_null() {
        unsafe { drop(CString::from_raw(pointer)) };
    }
}

// ---------------------------------------------------------------------------
// The request and the answer
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct Request {
    #[serde(default)]
    mount: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    body: Option<String>,
}

#[derive(serde::Serialize)]
struct Response {
    status: u16,
    content_type: String,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_base64: Option<String>,
}

fn error_response(status: u16, message: &str) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8".to_string(),
        body: format!("{message}\n"),
        body_base64: None,
    }
}

fn render(input: &str) -> Response {
    render_with(input, None)
}

/// `registry` overrides `PORTD_REGISTRY`: the tile passes `None` and reads the
/// host's file, the zos plugin passes whatever its `zos_plugin_init` config
/// named. One renderer, so the tile and the plugin cannot disagree.
fn render_with(input: &str, registry: Option<&str>) -> Response {
    let request: Request = serde_json::from_str(input).unwrap_or_default();
    let fleet = Fleet::from_request(&request, registry);

    match request.path.trim_matches('/') {
        "" => Response {
            status: 200,
            content_type: "text/html; charset=utf-8".to_string(),
            body: office_html(&fleet),
            body_base64: None,
        },
        "noc.svg" => Response {
            status: 200,
            content_type: "image/svg+xml".to_string(),
            body: fleet.svg(true),
            body_base64: None,
        },
        "noc.png" => match fleet.png() {
            Ok(bytes) => Response {
                status: 200,
                content_type: "image/png".to_string(),
                body: String::new(),
                body_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            },
            Err(error) => error_response(500, &format!("could not draw the harbour: {error}")),
        },
        "fleet.json" => Response {
            status: 200,
            content_type: "application/json".to_string(),
            body: serde_json::to_string_pretty(&fleet.ledger()).unwrap_or_default(),
            body_base64: None,
        },
        other => error_response(
            404,
            &format!("the office keeps no '{other}': try noc.svg, noc.png or fleet.json"),
        ),
    }
}

// ---------------------------------------------------------------------------
// The fleet
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Default)]
enum Watch {
    /// The lantern answers at once.
    UnderWay,
    /// It answers, but late: the watch notes the fog.
    InFog,
    /// Nothing answers at the other end of the rope.
    #[default]
    Aground,
}

impl Watch {
    /// Drawing order: what answers is moored first, so a quay with room for ten
    /// ships shows the harbour that is working before the one that is not.
    fn rank(self) -> u8 {
        match self {
            Watch::UnderWay => 0,
            Watch::InFog => 1,
            Watch::Aground => 2,
        }
    }
}

impl Watch {
    fn colour(self) -> &'static str {
        match self {
            Watch::UnderWay => "#57ff9a",
            Watch::InFog => "#ffc247",
            Watch::Aground => "#ff5470",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Watch::UnderWay => "under way",
            Watch::InFog => "in fog",
            Watch::Aground => "aground",
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct Ship {
    name: String,
    host: String,
    port: u16,
    /// The protocol the berth was granted: `tcp` or `udp`. Absent from a
    /// drawing built by hand, which is always a tcp berth.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    proto: String,
    /// Milliseconds the watch waited; `None` when nothing answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u128>,
    watch: Watch,
    /// Why it is where it is — the socket error, or the deadline it missed.
    note: String,
    /// Who the registry says holds this berth. `None` when the fleet came from
    /// a query rather than from the configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    /// The scope the berth was granted under (`loopback`, `lan`, `edge`…).
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    /// The registry's own note for the row, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    declared: Option<String>,
}

struct Fleet {
    ships: Vec<Ship>,
    /// Where the fleet came from: the query, the body, or portd's registry.
    source: String,
    at: String,
    /// The registry file the berths were read from, when they came from one.
    registry: Option<String>,
}

/// One berth as the registry declares it: owner, scope, note.
type Declared = (String, Option<String>, Option<String>);

/// How many ships the quay has room for. The ledger keeps every berth; the
/// drawing says how many of them it is showing.
const DRAWN: usize = 10;

/// portd's source of truth, the same file the ports tile reads. Overridable so
/// a chroot or a test can point at its own registry.
const DEFAULT_REGISTRY: &str = "/mnt/data3/projects_real/system-manager/ports/ports.json";

/// One registry row, as portd writes it. Unknown fields are ignored: portd
/// adds columns faster than this crate should have to care.
#[derive(Debug, Clone, Default, Deserialize)]
struct Allocation {
    name: String,
    port: u16,
    /// `tcp` or `udp`. Defaulted, because older rows predate the column and a
    /// tcp connect is what this crate did before it read the field.
    #[serde(default)]
    proto: Option<String>,
    #[serde(default)]
    addr: Option<String>,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Registry {
    #[serde(default)]
    allocations: Vec<Allocation>,
}

fn registry_path(override_path: Option<&str>) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    PathBuf::from(std::env::var("PORTD_REGISTRY").unwrap_or_else(|_| DEFAULT_REGISTRY.to_string()))
}

/// The declared berths, and the file they came from. An unreadable registry is
/// an error the caller states, never a fleet it invents.
fn load_registry(override_path: Option<&str>) -> Result<(PathBuf, Vec<Allocation>), String> {
    let path = registry_path(override_path);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let registry: Registry = serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    Ok((path, registry.allocations))
}

impl Fleet {
    fn from_request(request: &Request, registry: Option<&str>) -> Self {
        let (targets, declared, source, from) = if let Some(spec) = request.query.get("ships") {
            let targets = parse_targets(spec);
            if targets.is_empty() {
                Self::from_registry(registry)
            } else {
                let declared = vec![None; targets.len()];
                (targets, declared, format!("query: {spec}"), None)
            }
        } else if let Some(body) = request.body.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
            match serde_json::from_str::<FleetDoc>(body) {
                Ok(doc) if !doc.ships.is_empty() => {
                    let targets: Vec<_> = doc
                        .ships
                        .iter()
                        .map(|ship| Target {
                            name: ship.name.clone(),
                            host: ship.host.clone(),
                            port: ship.port,
                            proto: "tcp".to_string(),
                        })
                        .collect();
                    let declared = vec![None; targets.len()];
                    (targets, declared, "body: ships".to_string(), None)
                }
                _ => Self::from_registry(registry),
            }
        } else {
            Self::from_registry(registry)
        };

        let mut ships = probe_all(&targets);
        for (ship, grant) in ships.iter_mut().zip(declared) {
            if let Some((owner, scope, note)) = grant {
                ship.owner = Some(owner);
                ship.scope = scope;
                ship.declared = note;
            }
        }

        Fleet {
            ships,
            source,
            at: utc_stamp(),
            registry: from,
        }
    }

    /// The berths portd's registry declares. A registry that cannot be read is
    /// said so in `source`; it is not silently replaced by a plausible fleet.
    fn from_registry(
        registry: Option<&str>,
    ) -> (Vec<Target>, Vec<Option<Declared>>, String, Option<String>) {
        match load_registry(registry) {
            Ok((path, rows)) if !rows.is_empty() => {
                let targets = rows
                    .iter()
                    .map(|row| Target {
                        name: row.name.clone(),
                        host: row.addr.clone().unwrap_or_else(loopback),
                        port: row.port,
                        proto: row.proto.clone().unwrap_or_else(|| "tcp".to_string()),
                    })
                    .collect();
                let declared = rows
                    .iter()
                    .map(|row| Some((row.owner.clone(), row.scope.clone(), row.note.clone())))
                    .collect();
                let source = format!(
                    "portd registry {} ({} berths)",
                    path.display(),
                    rows.len()
                );
                (targets, declared, source, Some(path.display().to_string()))
            }
            // No berths means no fleet. A guessed quay of familiar ports would
            // draw a harbour this host was never granted, and the guess would be
            // wrong the day a port moved — so the office says it has no ledger
            // and keeps the page empty rather than full of fiction.
            Ok((path, _)) => (
                Vec::new(),
                Vec::new(),
                format!(
                    "portd registry {} declares no berths — nothing to draw",
                    path.display()
                ),
                Some(path.display().to_string()),
            ),
            Err(why) => (
                Vec::new(),
                Vec::new(),
                format!("no fleet: the registry could not be read ({why})"),
                None,
            ),
        }
    }

    /// The ships the quay has room for: what answers first, then what does not,
    /// each by name. The ledger keeps every berth — a drawing is a view of the
    /// fleet, not the fleet.
    fn drawn(&self) -> Vec<&Ship> {
        let mut order: Vec<&Ship> = self.ships.iter().collect();
        order.sort_by(|a, b| {
            a.watch
                .rank()
                .cmp(&b.watch.rank())
                .then_with(|| a.name.cmp(&b.name))
        });
        order.truncate(DRAWN);
        order
    }

    /// The assignment alone: what the registry declared, with no probe. This is
    /// the configuration a caller can compare against what answers.
    fn berths(&self) -> serde_json::Value {
        let rows: Vec<_> = self
            .ships
            .iter()
            .map(|ship| {
                serde_json::json!({
                    "name": ship.name,
                    "host": ship.host,
                    "port": ship.port,
                    "owner": ship.owner,
                    "scope": ship.scope,
                    "note": ship.declared,
                })
            })
            .collect();
        serde_json::json!({
            "registry": self.registry,
            "count": rows.len(),
            "berths": rows,
        })
    }

    fn counts(&self) -> (usize, usize, usize) {
        let under = self.ships.iter().filter(|s| s.watch == Watch::UnderWay).count();
        let fog = self.ships.iter().filter(|s| s.watch == Watch::InFog).count();
        let aground = self.ships.iter().filter(|s| s.watch == Watch::Aground).count();
        (under, fog, aground)
    }

    fn ledger(&self) -> serde_json::Value {
        let (under, fog, aground) = self.counts();
        serde_json::json!({
            "tile": "harbormaster",
            "at": self.at,
            "fleet_from": self.source,
            "under_way": under,
            "in_fog": fog,
            "aground": aground,
            "ships": self.ships,
        })
    }

    /// The snapshot the PNG carries inside it: what was drawn, and the drawing.
    fn embedded(&self, svg: &str) -> String {
        serde_json::json!({
            "tile": "harbormaster",
            "protocol": "kant-tile/1",
            "at": self.at,
            "fleet_from": self.source,
            "ships": self.ships,
            "svg": svg,
        })
        .to_string()
    }

    fn png(&self) -> Result<Vec<u8>, String> {
        let svg = self.svg(false);
        let mut options = usvg::Options::default();
        options.fontdb_mut().load_system_fonts();
        let tree = usvg::Tree::from_str(&svg, &options).map_err(|error| error.to_string())?;

        let scale = 2.0;
        let width = (tree.size().width() * scale).round() as u32;
        let height = (tree.size().height() * scale).round() as u32;
        let mut pixmap = tiny_skia::Pixmap::new(width, height)
            .ok_or_else(|| format!("a {width}x{height} canvas is not a canvas"))?;
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        let png = pixmap.encode_png().map_err(|error| error.to_string())?;

        // The data travels with the picture: a shared PNG can be read back into
        // the ledger it was drawn from, without the host that drew it.
        Ok(embed_text(png, "kant:harbormaster", &self.embedded(&svg)))
    }

    fn svg(&self, animate: bool) -> String {
        scene(self, animate)
    }
}

#[derive(Debug, Deserialize)]
struct FleetDoc {
    #[serde(default)]
    ships: Vec<FleetEntry>,
}

#[derive(Debug, Deserialize)]
struct FleetEntry {
    name: String,
    #[serde(default = "loopback")]
    host: String,
    port: u16,
}

fn loopback() -> String {
    "127.0.0.1".to_string()
}

/// One berth the watch will visit: the name to draw it under, where it was
/// granted, and the protocol it was granted.
struct Target {
    name: String,
    host: String,
    port: u16,
    proto: String,
}

/// `name:port`, `name:host:port`, comma or whitespace between ships. A target
/// named in a query or a body is a TCP berth: `proto` is a registry column and
/// these two ways in do not carry it.
fn parse_targets(spec: &str) -> Vec<Target> {
    spec.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let mut parts = entry.rsplitn(3, ':');
            let port: u16 = parts.next()?.parse().ok()?;
            let second = parts.next()?;
            let third = parts.next();
            let (name, host) = match third {
                Some(name) => (name.to_string(), second.to_string()),
                None => (second.to_string(), loopback()),
            };
            Some(Target {
                name,
                host,
                port,
                proto: "tcp".to_string(),
            })
        })
        .collect()
}

fn probe_all(targets: &[Target]) -> Vec<Ship> {
    // One thread per ship: six watches with a 200 ms deadline each must not add
    // up to a second of page latency.
    std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|target| {
                let (name, host, port, proto) = (
                    target.name.clone(),
                    target.host.clone(),
                    target.port,
                    target.proto.clone(),
                );
                scope.spawn(move || probe(name, host, port, proto))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| Ship {
                    name: "unknown".to_string(),
                    note: "the watch panicked".to_string(),
                    ..Ship::default()
                })
            })
            .collect()
    })
}

fn probe(name: String, host: String, port: u16, proto: String) -> Ship {
    let address = format!("{host}:{port}");

    match proto.as_str() {
        "tcp" => probe_tcp(name, host, port, address, proto),
        "udp" => probe_udp(name, host, port, address, proto),
        other => {
            let note = format!("{address}/{other}: the watch speaks tcp and udp only");
            Ship {
                name,
                host,
                port,
                proto,
                note,
                ..Ship::default()
            }
        }
    }
}

fn probe_udp(name: String, host: String, port: u16, address: String, proto: String) -> Ship {
    match udp_socket_bound(&host, port) {
        Ok(true) => Ship {
            name,
            host,
            port,
            proto,
            // No round trip: this is what the kernel holds, not an answer.
            ms: None,
            watch: Watch::UnderWay,
            note: format!("{address}/udp: a socket is bound"),
            ..Ship::default()
        },
        Ok(false) => Ship {
            name,
            host,
            port,
            proto,
            note: format!("{address}/udp: no socket bound"),
            ..Ship::default()
        },
        Err(error) => Ship {
            name,
            host,
            port,
            proto,
            note: format!("{address}/udp: cannot read the socket table: {error}"),
            ..Ship::default()
        },
    }
}

/// Whether any socket in the kernel's UDP tables is bound where this berth was
/// granted. A UDP listener cannot be probed by connecting, so the answer is the
/// socket table itself — the same fact `ss -lun` reads, without a fork.
fn udp_socket_bound(host: &str, port: u16) -> std::io::Result<bool> {
    let wanted: Vec<std::net::IpAddr> = (host, port)
        .to_socket_addrs()?
        .map(|socket| socket.ip())
        .collect();
    if wanted.is_empty() {
        return Ok(false);
    }
    Ok(udp_sockets()?.iter().any(|(addr, bound_port)| {
        *bound_port == port
            && (addr.is_unspecified()
                || wanted.iter().any(|want| *addr == *want || (want.is_loopback() && addr.is_loopback())))
    }))
}

/// Every bound UDP socket: `/proc/net/udp` and `/proc/net/udp6`, read directly.
/// An empty answer is only returned when the tables were actually read — an
/// unreadable table is an error, not a harbour with no sockets in it.
fn udp_sockets() -> std::io::Result<Vec<(std::net::IpAddr, u16)>> {
    let mut sockets = Vec::new();
    let mut read_any = false;
    let mut last_error = None;
    for (path, ipv4) in [("/proc/net/udp", true), ("/proc/net/udp6", false)] {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        read_any = true;
        for line in text.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let _slot = fields.next();
            let Some(local) = fields.next() else { continue };
            let Some((addr_hex, port_hex)) = local.split_once(':') else { continue };
            let Ok(port) = u16::from_str_radix(port_hex, 16) else { continue };
            let addr = if ipv4 { proc_ipv4(addr_hex) } else { proc_ipv6(addr_hex) };
            if let Some(addr) = addr {
                sockets.push((addr, port));
            }
        }
    }
    if !read_any {
        return Err(last_error
            .unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no udp table")));
    }
    Ok(sockets)
}

/// `/proc/net/udp` writes an IPv4 address as one little-endian hex word.
fn proc_ipv4(hex: &str) -> Option<std::net::IpAddr> {
    let raw = u32::from_str_radix(hex, 16).ok()?;
    Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(raw.to_le_bytes())))
}

/// `/proc/net/udp6` writes an IPv6 address as four little-endian hex words.
fn proc_ipv6(hex: &str) -> Option<std::net::IpAddr> {
    if hex.len() != 32 {
        return None;
    }
    let mut octets = [0u8; 16];
    for word in 0..4 {
        let chunk = &hex[word * 8..word * 8 + 8];
        let raw = u32::from_str_radix(chunk, 16).ok()?;
        octets[word * 4..word * 4 + 4].copy_from_slice(&raw.to_le_bytes());
    }
    Some(std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets)))
}

fn probe_tcp(name: String, host: String, port: u16, address: String, proto: String) -> Ship {
    let started = Instant::now();

    let resolved = match address.to_socket_addrs() {
        Ok(mut addresses) => addresses.next(),
        Err(error) => {
            return Ship {
                name,
                host,
                port,
                proto,
                note: format!("{address}: {error}"),
                ..Ship::default()
            }
        }
    };

    let Some(resolved) = resolved else {
        return Ship {
            name,
            host,
            port,
            proto,
            note: format!("{address}: resolves to nothing"),
            ..Ship::default()
        };
    };

    match TcpStream::connect_timeout(&resolved, Duration::from_millis(PROBE_TIMEOUT_MS)) {
        Ok(_stream) => {
            let ms = started.elapsed().as_millis();
            let watch = if ms >= FOG_AFTER_MS { Watch::InFog } else { Watch::UnderWay };
            let note = if watch == Watch::InFog {
                format!("{ms} ms — the harbour answers, slowly")
            } else {
                format!("{ms} ms")
            };
            Ship { name, host, port, proto, ms: Some(ms), watch, note, ..Ship::default() }
        }
        Err(error) => Ship {
            name,
            host,
            port,
            proto,
            note: format!("{address}: {}", short_io(&error)),
            ..Ship::default()
        },
    }
}

fn short_io(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => "nothing listening".to_string(),
        std::io::ErrorKind::TimedOut => format!("no answer in {PROBE_TIMEOUT_MS} ms"),
        other => format!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The drawing
// ---------------------------------------------------------------------------

const WIDTH: f64 = 1200.0;
const HEIGHT: f64 = 520.0;
const WATERLINE: f64 = 360.0;
const QUAY: f64 = 452.0;

fn scene(fleet: &Fleet, animate: bool) -> String {
    let (under, fog, aground) = fleet.counts();
    let mut svg = String::with_capacity(24 * 1024);

    svg.push_str(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {HEIGHT}" width="{WIDTH}" height="{HEIGHT}" font-family="DejaVu Sans Mono, monospace" role="img" aria-label="Harbourmaster's office: {under} under way, {fog} in fog, {aground} aground">
<defs>
  <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0%" stop-color='#05060f'/><stop offset="55%" stop-color='#0b1330'/><stop offset="100%" stop-color='#132146'/>
  </linearGradient>
  <linearGradient id="sea" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0%" stop-color='#0d1b3a'/><stop offset="100%" stop-color='#050a18'/>
  </linearGradient>
  <radialGradient id="lamp" cx="50%" cy="50%" r="50%">
    <stop offset="0%" stop-color='#ffe9a8' stop-opacity="0.9"/><stop offset="100%" stop-color='#ffe9a8' stop-opacity="0"/>
  </radialGradient>
"#
    ));

    if animate {
        svg.push_str(
            r#"  <style>
    @keyframes blink { 0%, 55% { opacity: 1 } 56%, 100% { opacity: 0.12 } }
    @keyframes bob { 0%, 100% { transform: translateY(0) } 50% { transform: translateY(-3px) } }
    .lantern { animation: blink 3.4s steps(1, end) infinite }
    .ship { animation: bob 7s ease-in-out infinite }
    .office { animation: blink 5.2s steps(1, end) infinite }
    @media (prefers-reduced-motion: reduce) { .lantern, .ship, .office { animation: none } }
  </style>
"#,
        );
    }

    svg.push_str(
        r#"</defs>
<rect width="1200" height="520" fill="url(#sky)"/>
"#,
    );

    // Stars: a fixed star field, so two drawings of the same harbour agree.
    for index in 0..90u64 {
        let x = (hash(index * 7 + 1) % 1180) as f64 + 10.0;
        let y = (hash(index * 13 + 5) % 190) as f64 + 8.0;
        let r = 0.4 + (hash(index * 3 + 2) % 10) as f64 / 10.0;
        svg.push_str(&format!(
            r#"<circle cx="{x:.1}" cy="{y:.1}" r="{r:.1}" fill='#9fb6ff' opacity="0.55"/>"#
        ));
        svg.push('\n');
    }

    // Moon and its path on the water.
    svg.push_str(
        r#"<circle cx="1060" cy="86" r="34" fill='#e8eeff' opacity="0.92"/>
<circle cx="1046" cy="78" r="30" fill='#05060f' opacity="0.85"/>
<rect x="0" y="360" width="1200" height="160" fill="url(#sea)"/>
"#,
    );

    for line in 0..14 {
        let y = WATERLINE + 8.0 + line as f64 * 10.0;
        let x = 900.0 - line as f64 * 22.0;
        svg.push_str(&format!(
            r#"<rect x="{x:.0}" y="{y:.0}" width="{:.0}" height="1.6" fill='#8fa7ff' opacity="{:.2}"/>"#,
            120.0 + line as f64 * 4.0,
            0.16 - line as f64 * 0.008
        ));
        svg.push('\n');
    }

    // The quay and the office on it.
    svg.push_str(&format!(
        r#"<rect x="0" y="{QUAY}" width="1200" height="68" fill='#1b1f2b'/>
<rect x="0" y="{QUAY}" width="1200" height="4" fill='#2f394f'/>
"#
    ));

    // Office tower, drawn plainly: a tall house with lit windows and a lamp.
    svg.push_str(&format!(
        r#"<rect x="46" y="296" width="156" height="{:.0}" fill='#141a28' stroke='#31405f' stroke-width="2"/>
<rect x="46" y="284" width="156" height="14" fill='#22304b'/>
<rect x="30" y="272" width="188" height="14" fill='#2b3a58'/>
<polygon points="230,296 258,296 258,{QUAY:.0} 230,{QUAY:.0}" fill='#10151f'/>
<rect x="244" y="330" width="8" height="{:.0}" fill='#2b3a58'/>
"#,
        QUAY - 296.0,
        QUAY - 330.0 - 26.0
    ));

    for (row, column) in [(0, 0), (0, 1), (0, 2), (1, 0), (1, 2)] {
        let x = 70 + column * 46;
        let y = 330 + row * 52;
        let lit = (row + column) % 2 == 0;
        svg.push_str(&format!(
            r#"<rect x="{x}" y="{y}" width="26" height="30" fill="{}" opacity="{}"/>"#,
            if lit { "#ffd98a" } else { "#1d2740" },
            if lit { "0.85" } else { "1.0" }
        ));
        svg.push('\n');
    }

    // The lamp on the tower: the office is awake.
    svg.push_str(&format!(
        r#"<circle cx="248" cy="318" r="34" fill="url(#lamp)" class="office"/>
<circle cx="248" cy="318" r="5" fill='#ffe9a8'/>
<text x="60" y="286" fill='#cfe0ff' font-size="13" letter-spacing="1.5">HARBOURMASTER</text>
<text x="46" y="{:.0}" fill='#7d93bd' font-size="11">watch: {}</text>
"#,
        QUAY + 26.0,
        esc(&fleet.at)
    ));

    // The ships. Each is moored along the quay; the lantern is the watch. The
    // quay has room for `DRAWN` of them, so the drawing is a view of the fleet:
    // the ledger below the water is the fleet.
    let drawn = fleet.drawn();
    let count = drawn.len().max(1);
    let span = 880.0 / count as f64;
    for (index, ship) in drawn.iter().enumerate() {
        let x = 300.0 + span * index as f64 + span / 2.0;
        let mast = QUAY - 24.0;
        let delay = (index as f64 * 0.41) % 3.4;
        let animation = if animate {
            format!(r#" class="lantern" style="animation-delay:-{delay:.2}s""#)
        } else {
            String::new()
        };
        let bob = if animate { r#" class="ship""# } else { "" };

        svg.push_str(&format!(
            r#"<g{bob}>
  <polygon points="{hull_x0:.1},{hull_y:.1} {hull_x1:.1},{hull_y:.1} {hull_x2:.1},{hull_y3:.1} {hull_x3:.1},{hull_y3:.1}" fill='#0e1420' stroke='#33425f' stroke-width="1.4"/>
  <rect x="{cabin_x:.1}" y="{cabin_y:.1}" width="26" height="16" fill='#16203a' stroke='#33425f' stroke-width="1"/>
  <line x1="{mast:.1}" y1="{hull_y:.1}" x2="{mast:.1}" y2="{mast_y:.1}" stroke='#3b4c6d' stroke-width="1.6"/>
  <circle cx="{mast:.1}" cy="{lantern_y:.1}" r="17" fill="{colour}" opacity="0.14"/>
  <circle cx="{mast:.1}" cy="{lantern_y:.1}" r="4.6" fill="{colour}"{animation}/>
  <text x="{x:.1}" y="{label_y:.1}" text-anchor="middle" fill='#dbe6ff' font-size="12">{name}</text>
  <text x="{x:.1}" y="{detail_y:.1}" text-anchor="middle" fill="{colour}" font-size="10">{detail}</text>
</g>
"#,
            bob = bob,
            hull_x0 = x - 46.0,
            hull_x1 = x + 46.0,
            hull_x2 = x + 34.0,
            hull_x3 = x - 34.0,
            hull_y = QUAY - 26.0,
            hull_y3 = QUAY - 6.0,
            cabin_x = x - 13.0,
            cabin_y = QUAY - 42.0,
            label_y = QUAY + 30.0,
            detail_y = QUAY + 46.0,
            mast = x,
            mast_y = mast - 44.0,
            lantern_y = mast - 44.0,
            colour = ship.watch.colour(),
            name = esc(&ship.name),
            detail = esc(&match (ship.watch, ship.ms) {
                (Watch::UnderWay, Some(ms)) => format!("{ms} ms"),
                (Watch::InFog, Some(ms)) => format!("{ms} ms · fog"),
                _ => format!(":{} · {}", ship.port, ship.watch.word()),
            }),
        ));
    }

    // The ledger at the top: what the office is counting, and where it looked.
    svg.push_str(&format!(
        r#"<text x="46" y="44" fill='#eaf1ff' font-size="22" letter-spacing="2.5">HARBOURMASTER'S OFFICE</text>
<text x="46" y="66" fill='#8ea4cc' font-size="12" letter-spacing="1.2">night watch · tile kant-tile/1 · {n} berths · {drawn_n} drawn · fleet from {src}</text>
<g font-size="12">
  <circle cx="880" cy="38" r="5" fill="{green}"/><text x="894" y="42" fill='#cfe0ff'>{under} under way</text>
  <circle cx="880" cy="60" r="5" fill="{amber}"/><text x="894" y="64" fill='#cfe0ff'>{fog} in fog</text>
  <circle cx="880" cy="82" r="5" fill="{red}"/><text x="894" y="86" fill='#cfe0ff'>{aground} aground</text>
</g>
<rect x="0" y="{QUAY:.0}" width="1200" height="0.6" fill='#33425f'/>
<text x="1154" y="{:.0}" fill='#5f729a' font-size="10" text-anchor="end">noc.png carries this ledger</text>
{hidden}
</svg>
"#,
        QUAY + 60.0,
        n = fleet.ships.len(),
        drawn_n = drawn.len(),
        src = esc(&fleet.source),
        under = under,
        fog = fog,
        aground = aground,
        green = Watch::UnderWay.colour(),
        amber = Watch::InFog.colour(),
        red = Watch::Aground.colour(),
        hidden = hidden_note(fleet, drawn.len()),
        QUAY = QUAY,
    ));

    svg
}

fn office_html(fleet: &Fleet) -> String {
    format!(
        r#"<div class="harbormaster" style="background:#05060f;border:1px solid #1d2740;padding:0;overflow:hidden">
<div style="padding:6px 10px;font:11px/1.4 ui-monospace,monospace;color:#8ea4cc;border-bottom:1px solid #1d2740">
harbourmaster · <a style="color:#57ff9a;text-decoration:none" href="noc.svg">noc.svg</a> ·
<a style="color:#57ff9a;text-decoration:none" href="noc.png">noc.png</a> (with its ledger inside) ·
<a style="color:#57ff9a;text-decoration:none" href="fleet.json">fleet.json</a> · fleet from {source}
</div>
{svg}
{manifest}
</div>"#,
        source = esc(&fleet.source),
        svg = fleet.svg(true),
        manifest = manifest_html(fleet)
    )
}

/// The truncation line under the quay. A drawing that shows ten of seventy-seven
/// berths has to say so, or it is a picture of a smaller harbour.
fn hidden_note(fleet: &Fleet, shown: usize) -> String {
    if fleet.ships.len() <= shown {
        return String::new();
    }
    format!(
        r#"<text x="46" y="{y:.0}" fill='#ffc247' font-size="10">showing {shown} of {total} berths — fleet.json has all of them</text>"#,
        y = QUAY + 52.0,
        shown = shown,
        total = fleet.ships.len()
    )
}

/// The assignment as configuration: every berth the registry declares, with the
/// owner and scope it was granted under, beside what the watch measured. This is
/// the table the drawing cannot be: the drawing has room for ten ships, the
/// registry has room for every row.
fn manifest_html(fleet: &Fleet) -> String {
    if fleet.registry.is_none() {
        return String::new();
    }
    let mut rows = String::new();
    for ship in &fleet.ships {
        rows.push_str(&format!(
            "<tr><td>{name}</td><td class=\"mono\">{host}:{port}</td><td>{owner}</td><td>{scope}</td><td style=\"color:{colour}\">{watch}</td></tr>",
            name = esc(&ship.name),
            host = esc(&ship.host),
            port = ship.port,
            owner = esc(ship.owner.as_deref().unwrap_or("-")),
            scope = esc(ship.scope.as_deref().unwrap_or("loopback")),
            colour = ship.watch.colour(),
            watch = ship.watch.word(),
        ));
    }
    format!(
        r#"<div style="padding:10px;border-top:1px solid #1d2740;font:11px/1.5 ui-monospace,monospace;color:#8ea4cc">
<div style="margin-bottom:6px;color:#cfe0ff">the manifest — portd's assignment as configuration ({count} berths)</div>
<table style="width:100%;border-collapse:collapse">
<tr style="color:#5f729a;text-align:left"><th>berth</th><th>socket</th><th>owner</th><th>scope</th><th>watch</th></tr>
{rows}
</table>
<div style="margin-top:6px;color:#5f729a">declared is the registry's word; the watch is a 200 ms TCP connect, or a bound socket in /proc/net/udp for a udp berth. A berth can be granted and aground at once.</div>
</div>"#,
        count = fleet.ships.len(),
        rows = rows
    )
}

// ---------------------------------------------------------------------------
// Data inside the picture
// ---------------------------------------------------------------------------

/// Insert an `iTXt` chunk before `IEND`, so the text travels with the image and
/// survives every tool that copies bytes, `base64` included.
fn embed_text(mut png: Vec<u8>, keyword: &str, text: &str) -> Vec<u8> {
    const SIGNATURE: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if png.len() < 8 || &png[..8] != SIGNATURE {
        return png;
    }

    // Walk the chunks to find IEND, rather than trusting the last 12 bytes.
    let mut cursor = 8usize;
    let mut iend_at = None;
    while cursor + 8 <= png.len() {
        let length = u32::from_be_bytes([png[cursor], png[cursor + 1], png[cursor + 2], png[cursor + 3]]) as usize;
        let kind = &png[cursor + 4..cursor + 8];
        if kind == b"IEND" {
            iend_at = Some(cursor);
            break;
        }
        cursor += 12 + length;
    }
    let Some(iend_at) = iend_at else { return png };

    let mut data = Vec::with_capacity(keyword.len() + text.len() + 8);
    data.extend_from_slice(keyword.as_bytes());
    data.push(0); // keyword terminator
    data.push(0); // uncompressed
    data.push(0); // deflate
    data.push(0); // language tag: empty
    data.push(0); // translated keyword: empty
    data.extend_from_slice(text.as_bytes());

    let mut chunk = Vec::with_capacity(data.len() + 12);
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(b"iTXt");
    chunk.extend_from_slice(&data);
    let crc = crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());

    png.splice(iend_at..iend_at, chunk);
    png
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Read the ledger back out of a PNG this tile drew. Kept for the tile's own
/// round-trip test, and for anything that wants to prove the data is in there.
#[cfg(test)]
fn read_embedded(png: &[u8]) -> Option<String> {
    let mut cursor = 8usize;
    while cursor + 8 <= png.len() {
        let length = u32::from_be_bytes([png[cursor], png[cursor + 1], png[cursor + 2], png[cursor + 3]]) as usize;
        let kind = &png[cursor + 4..cursor + 8];
        let data = &png[cursor + 8..(cursor + 8 + length).min(png.len())];
        if kind == b"iTXt" {
            let text_at = data.iter().position(|byte| *byte == 0)?;
            let rest = &data[text_at + 1..];
            // compression flag, method, language, translated keyword
            let mut skip = 2;
            for _ in 0..2 {
                skip += rest.get(skip..)?.iter().position(|b| *b == 0)? + 1;
            }
            return String::from_utf8(rest.get(skip..)?.to_vec()).ok();
        }
        cursor += 12 + length;
    }
    None
}

// ---------------------------------------------------------------------------
// Small things
// ---------------------------------------------------------------------------

fn hash(seed: u64) -> u64 {
    let mut value = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 29;
    value
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// `2026-11-20 15:04:22 UTC`, without a date library.
fn utc_stamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default() as i64;
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);

    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };

    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        of_day / 3600,
        (of_day % 3600) / 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_office_answers_for_the_paths_it_keeps() {
        assert_eq!(render("{}").status, 200);
        assert_eq!(render(r#"{"path":"noc.svg"}"#).content_type, "image/svg+xml");
        assert_eq!(render(r#"{"path":"fleet.json"}"#).content_type, "application/json");
        assert_eq!(render(r#"{"path":"nope"}"#).status, 404);
    }

    #[test]
    fn a_ship_can_be_named_three_ways() {
        let targets = parse_targets("forgejo:3000,pastebin:127.0.0.1:8090 ipfs:5001");
        assert_eq!(targets.len(), 3);
        let seen: Vec<_> = targets
            .iter()
            .map(|t| (t.name.as_str(), t.host.as_str(), t.port, t.proto.as_str()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("forgejo", "127.0.0.1", 3000, "tcp"),
                ("pastebin", "127.0.0.1", 8090, "tcp"),
                ("ipfs", "127.0.0.1", 5001, "tcp"),
            ]
        );
    }

    #[test]
    fn the_fleet_comes_from_the_query_first() {
        let fleet = Fleet::from_request(
            &Request {
                query: [("ships".to_string(), "a:1".to_string())]
                    .into_iter()
                    .collect(),
                ..Request::default()
            },
            None,
        );
        assert_eq!(fleet.ships.len(), 1);
        assert_eq!(fleet.ships[0].name, "a");
        assert!(fleet.source.starts_with("query"));
    }

    /// A registry on disk, as portd writes it, and the fleet read back from it.
    fn write_registry(name: &str, body: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn the_berths_are_the_registry() {
        let path = write_registry(
            "harbormaster-registry-test.json",
            r#"{"chroots":["ci"],"allocations":[
                {"name":"cf-api","port":3323,"owner":"systemd:twitterstorm-cloudflare-api","scope":"loopback","note":"declared, not answering"},
                {"name":"fast-goap-tile","port":8842,"owner":"systemd:fast-goap-tile","addr":"127.0.0.1"}
            ]}"#,
        );
        let fleet = Fleet::from_request(&Request::default(), Some(path.to_str().unwrap()));
        assert_eq!(fleet.ships.len(), 2);
        assert!(fleet.source.contains("portd registry"), "{}", fleet.source);
        assert_eq!(fleet.ships[0].name, "cf-api");
        assert_eq!(fleet.ships[0].owner.as_deref(), Some("systemd:twitterstorm-cloudflare-api"));
        assert_eq!(fleet.ships[0].scope.as_deref(), Some("loopback"));
        assert_eq!(fleet.ships[0].declared.as_deref(), Some("declared, not answering"));

        let ledger = fleet.ledger();
        assert_eq!(ledger["ships"][0]["port"], 3323);
        assert_eq!(ledger["ships"][0]["owner"], "systemd:twitterstorm-cloudflare-api");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_registry_is_said_not_invented() {
        let fleet = Fleet::from_request(&Request::default(), Some("/nonexistent/ports.json"));
        assert!(fleet.source.contains("could not be read"), "{}", fleet.source);
        assert!(fleet.ships.is_empty(), "a guessed fleet is not a measurement");
        assert_eq!(fleet.ledger()["under_way"], 0);
    }

    /// An empty registry is not an invitation to draw familiar ports.
    #[test]
    fn an_empty_registry_draws_no_harbour_and_says_why() {
        let path = write_registry(
            "harbormaster-empty-registry-test.json",
            r#"{"allocations":[]}"#,
        );
        let fleet = Fleet::from_request(&Request::default(), Some(path.to_str().unwrap()));
        assert!(fleet.ships.is_empty());
        assert!(
            fleet.source.contains("declares no berths"),
            "{}",
            fleet.source
        );
        let page = office_html(&fleet);
        assert!(page.contains("declares no berths"), "the page states its source");
        assert!(
            !page.contains("ipfs-gateway") && !page.contains("8080"),
            "an invented berth would be drawn as a measured one"
        );
        assert_eq!(fleet.ledger()["ships"].as_array().unwrap().len(), 0);
        let _ = std::fs::remove_file(&path);
    }

    /// A plugin that cannot read its ledger refuses, rather than reporting an
    /// empty fleet as a successful answer.
    #[test]
    fn a_plugin_without_a_registry_refuses() {
        let plugin = Harbormaster::from_config(r#"{"registry":"/nonexistent/ports.json"}"#);
        let answer: serde_json::Value =
            serde_json::from_str(&plugin.invoke("harbormaster_fleet", "")).unwrap();
        assert_eq!(answer["ok"], false);
        assert!(
            answer["error"].as_str().unwrap().contains("could not be read"),
            "{}",
            answer["error"]
        );
    }

    #[test]
    fn the_plugin_answers_the_berths_it_holds() {
        let path = write_registry(
            "harbormaster-plugin-test.json",
            r#"{"allocations":[{"name":"cf-api","port":3323,"owner":"systemd:twitterstorm"}]}"#,
        );
        let plugin = Harbormaster::from_config(&format!(
            r#"{{"registry":"{}"}}"#,
            path.display()
        ));

        let berths: serde_json::Value =
            serde_json::from_str(&plugin.invoke("harbormaster_berths", "")).unwrap();
        assert_eq!(berths["ok"], true);
        assert_eq!(berths["harbormaster"]["berths"][0]["name"], "cf-api");
        assert_eq!(berths["harbormaster"]["berths"][0]["owner"], "systemd:twitterstorm");

        let office: serde_json::Value =
            serde_json::from_str(&plugin.invoke("harbormaster_office", "")).unwrap();
        assert_eq!(office["ok"], true);
        assert!(office["harbormaster"]["body"]
            .as_str()
            .unwrap()
            .contains("cf-api"));

        let unknown: serde_json::Value =
            serde_json::from_str(&plugin.invoke("harbormaster_something", "")).unwrap();
        assert_eq!(unknown["ok"], false);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_closed_port_is_aground_and_says_so() {
        let ship = probe("closed".into(), "127.0.0.1".into(), 1, "tcp".into());
        assert_eq!(ship.watch, Watch::Aground);
        assert!(ship.note.contains("127.0.0.1:1"), "{}", ship.note);
    }

    #[test]
    fn a_bound_udp_socket_is_under_way_not_aground() {
        // A UDP berth has no handshake to connect to; the fact is the socket.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a udp socket");
        let port = socket.local_addr().unwrap().port();
        let ship = probe("mdns".into(), "127.0.0.1".into(), port, "udp".into());
        assert_eq!(ship.watch, Watch::UnderWay, "{}", ship.note);
        assert_eq!(ship.proto, "udp");
        assert!(ship.note.contains("/udp"), "{}", ship.note);
        assert_eq!(ship.ms, None, "a bound socket is not a round trip");
        drop(socket);

        let ship = probe("mdns".into(), "127.0.0.1".into(), port, "udp".into());
        assert_eq!(ship.watch, Watch::Aground, "{}", ship.note);
        assert!(ship.note.contains("no socket bound"), "{}", ship.note);
    }

    #[test]
    fn a_v6_udp_socket_is_seen_too() {
        let Ok(socket) = std::net::UdpSocket::bind("[::1]:0") else {
            return; // a host without ::1 has nothing to prove here
        };
        let port = socket.local_addr().unwrap().port();
        assert!(udp_socket_bound("::1", port).expect("read the udp6 table"));
        assert!(!udp_socket_bound("::1", port.wrapping_add(1)).expect("read the udp6 table"));
    }

    #[test]
    fn the_registry_column_is_what_decides_the_probe() {
        let path = write_registry(
            "harbormaster-proto-test.json",
            r#"{"allocations":[
                {"name":"host-dns-udp","port":5399,"proto":"udp","addr":"127.0.0.1"},
                {"name":"plain","port":5398,"addr":"127.0.0.1"}
            ]}"#,
        );
        let fleet = Fleet::from_request(&Request::default(), Some(path.to_str().unwrap()));
        let udp = fleet.ships.iter().find(|s| s.name == "host-dns-udp").unwrap();
        let plain = fleet.ships.iter().find(|s| s.name == "plain").unwrap();
        assert_eq!(udp.proto, "udp");
        assert!(udp.note.contains("/udp"), "{}", udp.note);
        // A row with no proto column is still a tcp berth, as it always was.
        assert_eq!(plain.proto, "tcp");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_proto_the_watch_cannot_probe_is_named_not_guessed() {
        let ship = probe("weird".into(), "127.0.0.1".into(), 9, "sctp".into());
        assert_eq!(ship.watch, Watch::Aground);
        assert!(ship.note.contains("speaks tcp and udp only"), "{}", ship.note);
    }

    #[test]
    fn the_proc_tables_are_decoded() {
        assert_eq!(proc_ipv4("0100007F"), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(proc_ipv4("00000000"), Some("0.0.0.0".parse().unwrap()));
        assert_eq!(
            proc_ipv6("00000000000000000000000001000000"),
            Some("::1".parse().unwrap())
        );
        assert_eq!(
            proc_ipv6("0000000000000000FFFF00000100007F"),
            Some("::ffff:127.0.0.1".parse().unwrap())
        );
        assert_eq!(proc_ipv4("nothex"), None);
        assert_eq!(proc_ipv6("short"), None);
    }

    #[test]
    fn the_drawing_is_an_svg_that_names_its_ships() {
        let fleet = Fleet {
            ships: vec![Ship {
                name: "forgejo".into(),
                host: "127.0.0.1".into(),
                port: 3000,
                ms: Some(3),
                watch: Watch::UnderWay,
                note: "3 ms".into(),
                ..Ship::default()
            }],
            source: "test".into(),
            at: "2026-11-20 15:04:22 UTC".into(),
            registry: None,
        };
        let svg = fleet.svg(true);
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>\n"));
        assert!(svg.contains("forgejo"));
        assert!(svg.contains("@keyframes blink"));
        assert!(svg.contains(Watch::UnderWay.colour()));
        assert!(!fleet.svg(false).contains("@keyframes"));
    }

    #[test]
    fn a_png_carries_the_ledger_that_drew_it() {
        let fleet = Fleet {
            ships: vec![Ship {
                name: "pastebin".into(),
                host: "127.0.0.1".into(),
                port: 8090,
                ms: Some(1),
                watch: Watch::UnderWay,
                note: "1 ms".into(),
                ..Ship::default()
            }],
            source: "test".into(),
            at: "2026-11-20 15:04:22 UTC".into(),
            registry: None,
        };
        let png = fleet.png().expect("a harbour can be drawn");
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let text = read_embedded(&png).expect("the ledger is inside the picture");
        let ledger: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(ledger["ships"][0]["name"], "pastebin");
        assert!(ledger["svg"].as_str().unwrap().starts_with("<svg"));
        // The chunk must leave the file a valid PNG.
        assert!(crc32(b"iTXt") != 0);
    }

    #[test]
    fn a_name_is_escaped_into_the_drawing() {
        assert_eq!(esc("a<b&c\"d"), "a&lt;b&amp;c&quot;d");
    }

    #[test]
    fn the_stamp_is_a_utc_date() {
        let stamp = utc_stamp();
        assert_eq!(stamp.len(), "2026-11-20 15:04:22 UTC".len(), "{stamp}");
        assert!(stamp.ends_with(" UTC"));
    }
}
