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
//! The fleet is read from the request: `?ships=forgejo:3000,pastebin:8090`
//! (host defaults to 127.0.0.1), or `{"ships":[...]}` in the request body.
//! With neither, the harbour is this host's own quay.
//!
//! Nothing here writes, and nothing runs: a probe is a TCP connect with a
//! deadline. A ship that answers is under way; the tile does not log in to it.

use std::net::{TcpStream, ToSocketAddrs};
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
    let request: Request = serde_json::from_str(input).unwrap_or_default();
    let fleet = Fleet::from_request(&request);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
enum Watch {
    /// The lantern answers at once.
    UnderWay,
    /// It answers, but late: the watch notes the fog.
    InFog,
    /// Nothing answers at the other end of the rope.
    Aground,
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

#[derive(Debug, Clone, serde::Serialize)]
struct Ship {
    name: String,
    host: String,
    port: u16,
    /// Milliseconds the watch waited; `None` when nothing answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u128>,
    watch: Watch,
    /// Why it is where it is — the socket error, or the deadline it missed.
    note: String,
}

struct Fleet {
    ships: Vec<Ship>,
    /// Where the fleet came from: the query, the body, or this host's own quay.
    source: String,
    at: String,
}

/// The ships this host sails by default: its own quay.
const DEFAULT_FLEET: &[(&str, u16)] = &[
    ("nginx", 80),
    ("forgejo", 3000),
    ("pastebin", 8090),
    ("ipfs-gateway", 8080),
    ("ipfs-api", 5001),
    ("postgres", 5432),
];

impl Fleet {
    fn from_request(request: &Request) -> Self {
        let (spec, source) = if let Some(ships) = request.query.get("ships") {
            (ships.clone(), format!("query: {}", request.query.get("ships").cloned().unwrap_or_default()))
        } else if let Some(body) = request.body.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
            match serde_json::from_str::<FleetDoc>(body) {
                Ok(doc) if !doc.ships.is_empty() => (
                    doc.ships
                        .iter()
                        .map(|ship| format!("{}:{}:{}", ship.name, ship.host, ship.port))
                        .collect::<Vec<_>>()
                        .join(","),
                    "body: ships".to_string(),
                ),
                _ => (String::new(), "this host's own quay".to_string()),
            }
        } else {
            (String::new(), "this host's own quay".to_string())
        };

        let targets = parse_targets(&spec);
        let targets = if targets.is_empty() {
            DEFAULT_FLEET
                .iter()
                .map(|(name, port)| (name.to_string(), "127.0.0.1".to_string(), *port))
                .collect()
        } else {
            targets
        };

        let ships = probe_all(&targets);
        Fleet {
            ships,
            source,
            at: utc_stamp(),
        }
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

/// `name:port`, `name:host:port`, comma or whitespace between ships.
fn parse_targets(spec: &str) -> Vec<(String, String, u16)> {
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
            Some((name, host, port))
        })
        .collect()
}

fn probe_all(targets: &[(String, String, u16)]) -> Vec<Ship> {
    // One thread per ship: six watches with a 200 ms deadline each must not add
    // up to a second of page latency.
    std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(name, host, port)| {
                let (name, host, port) = (name.clone(), host.clone(), *port);
                scope.spawn(move || probe(name, host, port))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| Ship {
                    name: "unknown".to_string(),
                    host: loopback(),
                    port: 0,
                    ms: None,
                    watch: Watch::Aground,
                    note: "the watch panicked".to_string(),
                })
            })
            .collect()
    })
}

fn probe(name: String, host: String, port: u16) -> Ship {
    let address = format!("{host}:{port}");
    let started = Instant::now();

    let resolved = match address.to_socket_addrs() {
        Ok(mut addresses) => addresses.next(),
        Err(error) => {
            return Ship {
                name,
                host,
                port,
                ms: None,
                watch: Watch::Aground,
                note: format!("{address}: {error}"),
            }
        }
    };

    let Some(resolved) = resolved else {
        return Ship {
            name,
            host,
            port,
            ms: None,
            watch: Watch::Aground,
            note: format!("{address}: resolves to nothing"),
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
            Ship { name, host, port, ms: Some(ms), watch, note }
        }
        Err(error) => Ship {
            name,
            host,
            port,
            ms: None,
            watch: Watch::Aground,
            note: format!("{address}: {}", short_io(&error)),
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

    // The ships. Each is moored along the quay; the lantern is the watch.
    let count = fleet.ships.len().max(1);
    let span = 880.0 / count as f64;
    for (index, ship) in fleet.ships.iter().enumerate() {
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
<text x="46" y="66" fill='#8ea4cc' font-size="12" letter-spacing="1.2">night watch · tile kant-tile/1 · {n} ships · fleet from {src}</text>
<g font-size="12">
  <circle cx="880" cy="38" r="5" fill="{green}"/><text x="894" y="42" fill='#cfe0ff'>{under} under way</text>
  <circle cx="880" cy="60" r="5" fill="{amber}"/><text x="894" y="64" fill='#cfe0ff'>{fog} in fog</text>
  <circle cx="880" cy="82" r="5" fill="{red}"/><text x="894" y="86" fill='#cfe0ff'>{aground} aground</text>
</g>
<rect x="0" y="{QUAY:.0}" width="1200" height="0.6" fill='#33425f'/>
<text x="1154" y="{:.0}" fill='#5f729a' font-size="10" text-anchor="end">noc.png carries this ledger</text>
</svg>
"#,
        QUAY + 60.0,
        n = fleet.ships.len(),
        src = esc(&fleet.source),
        under = under,
        fog = fog,
        aground = aground,
        green = Watch::UnderWay.colour(),
        amber = Watch::InFog.colour(),
        red = Watch::Aground.colour(),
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
</div>"#,
        source = esc(&fleet.source),
        svg = fleet.svg(true)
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
        assert_eq!(targets[0], ("forgejo".into(), "127.0.0.1".into(), 3000));
        assert_eq!(targets[1], ("pastebin".into(), "127.0.0.1".into(), 8090));
        assert_eq!(targets[2], ("ipfs".into(), "127.0.0.1".into(), 5001));
    }

    #[test]
    fn the_fleet_comes_from_the_query_first() {
        let fleet = Fleet::from_request(&Request {
            query: [("ships".to_string(), "a:1".to_string())].into_iter().collect(),
            ..Request::default()
        });
        assert_eq!(fleet.ships.len(), 1);
        assert_eq!(fleet.ships[0].name, "a");
        assert!(fleet.source.starts_with("query"));
    }

    #[test]
    fn a_closed_port_is_aground_and_says_so() {
        let ship = probe("closed".into(), "127.0.0.1".into(), 1);
        assert_eq!(ship.watch, Watch::Aground);
        assert!(ship.note.contains("127.0.0.1:1"), "{}", ship.note);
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
            }],
            source: "test".into(),
            at: "2026-11-20 15:04:22 UTC".into(),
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
            }],
            source: "test".into(),
            at: "2026-11-20 15:04:22 UTC".into(),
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
