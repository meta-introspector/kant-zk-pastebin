//! What `~/projects/fast` is, measured rather than described.
//!
//! Every number this module produces is read from this host at request time:
//! the unit files in `deploy/units/`, `/proc/net/tcp{,6}` for what is actually
//! listening, `nix/flake.lock`, the workspace manifest, forgejo's own version
//! endpoint, the chroot roots on disk, and pipelight's logs.
//!
//! Two rules shape how:
//!
//!   - **Nothing is spawned.** The host's web tier must not fork; the pipeline
//!     tile established that, and a reading tile has no reason to be the
//!     exception. "Is the unit up" is therefore asked as "is its port
//!     listening", which is the part that matters to a caller anyway, and comes
//!     from `/proc` instead of `systemctl`.
//!   - **Absent is not the same as broken.** A crate that nora's index does not
//!     name is `Absent`; an index that does not answer is `Unknown`, and the
//!     page says which. Reporting the first as the second would turn an
//!     onboarding gap into an outage.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pipeline::api;

/// The workspace this tile onboards. A rebuild against another checkout is a
/// flag, not a fork: `FAST_ROOT`.
pub fn root() -> PathBuf {
    env_or("FAST_ROOT", "/home/mdupont/projects/fast").into()
}

fn env_or(key: &str, fallback: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| fallback.to_string())
}

/// The registry the crates would be published to — nora, as `host:port` plus the
/// sparse-index prefix, the same two facts `scripts/publish-to-nora.sh` uses.
pub fn nora_api() -> String {
    env_or("NORA_API", "127.0.0.1:4000")
}

pub fn nora_index_path() -> String {
    env_or("NORA_INDEX_PATH", "/cargo/index")
}

/// Forgejo's API root. It is the one service in the stack that answers on an
/// IPv6 socket as well as IPv4 (see `ipv6`), so it is also the proof that the
/// host's v6 stack is not merely configured.
pub fn forgejo_api() -> String {
    env_or("FORGEJO_API", "127.0.0.1:3000")
}

// ---------------------------------------------------------------------------
// Listening sockets, from /proc
// ---------------------------------------------------------------------------

/// Every port with a listening socket, IPv4 and IPv6.
pub fn listeners() -> BTreeSet<u16> {
    let mut ports = listeners_in(&read("/proc/net/tcp").unwrap_or_default());
    ports.extend(listeners_in(&read("/proc/net/tcp6").unwrap_or_default()));
    ports
}

/// `/proc/net/tcp{,6}` rows: `sl local_address rem_address st …`, state `0A` is
/// LISTEN and the local port is the hex after the colon.
fn listeners_in(table: &str) -> BTreeSet<u16> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 4 || fields[3] != "0A" {
                return None;
            }
            let (_, port) = fields[1].rsplit_once(':')?;
            u16::from_str_radix(port, 16).ok()
        })
        .collect()
}

pub struct Ipv6 {
    /// Addresses with global scope, from `/proc/net/if_inet6` (scope `00`).
    pub global: Vec<String>,
    pub listeners: usize,
    /// Interfaces carrying a link-local address, which is every interface that
    /// has v6 at all.
    pub link_local: usize,
}

pub fn ipv6() -> Ipv6 {
    let table = read("/proc/net/if_inet6").unwrap_or_default();
    let listeners = listeners_in(&read("/proc/net/tcp6").unwrap_or_default()).len();
    Ipv6 {
        global: global_v6(&table),
        listeners,
        link_local: link_local_v6(&table),
    }
}

/// `addr ifindex prefixlen scope flags devname`, one per interface address.
fn global_v6(table: &str) -> Vec<String> {
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 5 || fields[3] != "00" {
                return None;
            }
            Some(format_addr(fields[0]))
        })
        .collect()
}

fn link_local_v6(table: &str) -> usize {
    table
        .lines()
        .filter(|line| line.split_whitespace().nth(3) == Some("20"))
        .count()
}

/// 32 hex characters, no colons, into the eight groups an address is written in,
/// with the longest run of zero groups collapsed to `::` the way every other
/// interface prints it. Joining without that turns `fd00:64:4::1` into
/// `fd00:64:4:::::1`, which is not an address anyone can paste.
fn format_addr(hex: &str) -> String {
    let groups: Vec<String> = hex
        .as_bytes()
        .chunks(4)
        .filter(|chunk| chunk.len() == 4)
        .map(|chunk| {
            let text = std::str::from_utf8(chunk).unwrap_or("0");
            format!("{:x}", u16::from_str_radix(text, 16).unwrap_or(0))
        })
        .collect();
    if groups.len() != 8 {
        return groups.join(":");
    }

    let (mut best, mut run) = (0usize, 0usize);
    let mut index = 0;
    while index < 8 {
        if groups[index] != "0" {
            index += 1;
            continue;
        }
        let start = index;
        while index < 8 && groups[index] == "0" {
            index += 1;
        }
        if index - start > run {
            run = index - start;
            best = start;
        }
    }
    if run < 2 {
        return groups.join(":");
    }
    format!(
        "{}::{}",
        groups[..best].join(":"),
        groups[best + run..].join(":")
    )
}

// ---------------------------------------------------------------------------
// Services: the units this repository declares
// ---------------------------------------------------------------------------

pub struct Service {
    pub unit: String,
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub listening: bool,
}

/// The units in `deploy/units/`, with the bind and port read out of their
/// `ExecStart`. One unit file is one service here; a unit whose command carries
/// no `--port` is listed with none rather than guessed at.
pub fn services(root: &Path, listeners: &BTreeSet<u16>) -> Vec<Service> {
    let dir = root.join("deploy/units");
    // Top level only: `deploy/units/ci/` holds `ci-*` variants of the same
    // services on the same ports, so counting them too would show two rows for
    // one listener and make the port column look doubled.
    let mut units = unit_files(&dir);
    units.sort();

    units
        .iter()
        .map(|path| {
            let text = read(&path.display().to_string()).unwrap_or_default();
            let port = flag_value(&text, "--port").and_then(|port| port.parse().ok());
            Service {
                unit: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?")
                    .to_string(),
                // `--host` and `--bind` are the same decision under two names in
                // this repository (`findings-server` and `noc-task-manager` take
                // `--host`), so both are read rather than one being guessed.
                bind: flag_value(&text, "--bind").or_else(|| flag_value(&text, "--host")),
                port,
                listening: port.is_some_and(|port| listeners.contains(&port)),
            }
        })
        .collect()
}

fn unit_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("service"))
        .collect()
}

/// The value of `--flag VALUE` or `--flag=VALUE` in a unit file.
fn flag_value(text: &str, flag: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        while let Some(word) = words.next() {
            if word == flag {
                return words.next().map(|value| value.to_string());
            }
            if let Some(value) = word.strip_prefix(&format!("{flag}=")) {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// The `fast-*.service` files installed on the host. Declared and installed are
/// two different sets, and the difference is the onboarding finding: a service
/// that runs and is not in `deploy/units/` cannot be redeployed from this
/// repository, and one declared here that is not installed was never deployed.
pub fn installed() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/etc/systemd/system") else {
        return Vec::new();
    };
    let mut units: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(|name| name.to_string()))
        .filter(|name| name.starts_with("fast-") && name.ends_with(".service"))
        .collect();
    units.sort();
    units
}

// ---------------------------------------------------------------------------
// Nix: what the flake pins
// ---------------------------------------------------------------------------

pub struct Input {
    pub name: String,
    pub kind: String,
    pub detail: String,
}

pub struct Nix {
    pub flake: bool,
    pub inputs: Vec<Input>,
    /// `nix/manifests/*.roots` — a root set is how a store path is kept alive,
    /// so its presence is what says the profile was pinned rather than rebuilt.
    pub manifests: Vec<String>,
}

pub fn nix(root: &Path) -> Nix {
    let lock = root.join("nix/flake.lock");
    let manifests = std::fs::read_dir(root.join("nix/manifests"))
        .map(|entries| {
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(|name| name.to_string()))
                .collect();
            names.sort();
            names
        })
        .unwrap_or_default();
    Nix {
        flake: root.join("nix/flake.nix").is_file(),
        inputs: lock
            .is_file()
            .then(|| read(&lock.display().to_string()))
            .flatten()
            .map(|text| inputs_of(&text))
            .unwrap_or_default(),
        manifests,
    }
}

/// `flake.lock` is JSON: a `nodes` map whose non-root entries carry what they
/// are locked to. The root node is the flake itself and has no `locked`.
fn inputs_of(lock: &str) -> Vec<Input> {
    let Ok(document) = serde_json::from_str::<serde_json::Value>(lock) else {
        return Vec::new();
    };
    let Some(nodes) = document.get("nodes").and_then(|nodes| nodes.as_object()) else {
        return Vec::new();
    };
    let mut inputs: Vec<Input> = nodes
        .iter()
        .filter_map(|(name, node)| {
            let locked = node.get("locked")?;
            let kind = locked.get("type").and_then(|value| value.as_str())?.to_string();
            let detail = match kind.as_str() {
                "github" | "gitlab" => {
                    let owner = locked.get("owner").and_then(|v| v.as_str()).unwrap_or("?");
                    let repo = locked.get("repo").and_then(|v| v.as_str()).unwrap_or("?");
                    let rev = locked.get("rev").and_then(|v| v.as_str()).unwrap_or("");
                    format!("{owner}/{repo} {}", &rev[..rev.len().min(10)])
                }
                "path" => locked.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                _ => locked
                    .get("rev")
                    .and_then(|v| v.as_str())
                    .map(|rev| rev[..rev.len().min(10)].to_string())
                    .unwrap_or_default(),
            };
            Some(Input {
                name: name.clone(),
                kind,
                detail,
            })
        })
        .collect();
    inputs.sort_by(|a, b| a.name.cmp(&b.name));
    inputs
}

// ---------------------------------------------------------------------------
// Nora: are the workspace's crates published anywhere?
// ---------------------------------------------------------------------------

pub enum Presence {
    Published(Vec<String>),
    Absent,
    /// The index did not answer. Distinct from `Absent` on purpose.
    Unknown(String),
}

pub struct CrateFact {
    pub name: String,
    pub presence: Presence,
}

/// The workspace members, from `crates/Cargo.toml`.
pub fn members(root: &Path) -> Vec<String> {
    read(&root.join("crates/Cargo.toml").display().to_string())
        .map(|text| members_of(&text))
        .unwrap_or_default()
}

fn members_of(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut inside = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with("members") {
            inside = true;
            continue;
        }
        if inside {
            if line.starts_with(']') {
                break;
            }
            let name = line.trim_matches(|c| c == '"' || c == ',' || c == ' ' || c == '\'');
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// The path a cargo client asks for in a sparse index: 1 → `1/x`, 2 → `2/xx`,
/// 3 → `3/x/xxx`, 4+ → `xx/yy/name`. Same rule as the publish script.
pub fn sparse_path(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    match chars.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", chars[0]),
        _ => format!(
            "{}/{}/{name}",
            chars[..2].iter().collect::<String>(),
            chars[2..4].iter().collect::<String>()
        ),
    }
}

pub fn crates(root: &Path) -> Vec<CrateFact> {
    let address = nora_api();
    let prefix = nora_index_path();
    members(root)
        .into_iter()
        .map(|name| {
            let path = format!("{prefix}/{}", sparse_path(&name));
            let presence = match api::call(&address, "GET", &path, None, Duration::from_millis(700)) {
                Ok((200, body)) => Presence::Published(versions_of(&body)),
                Ok((404, _)) => Presence::Absent,
                Ok((status, _)) => Presence::Unknown(format!("index answered {status}")),
                Err(reason) => Presence::Unknown(reason),
            };
            CrateFact { name, presence }
        })
        .collect()
}

fn versions_of(document: &str) -> Vec<String> {
    document
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|doc| {
            doc.get("vers")
                .and_then(|value| value.as_str())
                .map(|version| version.to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Forgejo
// ---------------------------------------------------------------------------

pub enum Forge {
    Up(String),
    Down(String),
}

pub fn forgejo() -> Forge {
    match api::call(
        &forgejo_api(),
        "GET",
        "/api/v1/version",
        None,
        Duration::from_millis(700),
    ) {
        Ok((200, body)) => match version_of(&body) {
            Some(version) => Forge::Up(version),
            None => Forge::Down(format!("answered 200 without a version: {}", body.trim())),
        },
        Ok((status, _)) => Forge::Down(format!("answered {status}")),
        Err(reason) => Forge::Down(reason),
    }
}

fn version_of(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("version")?
        .as_str()
        .map(|version| version.to_string())
}

// ---------------------------------------------------------------------------
// Chroots
// ---------------------------------------------------------------------------

pub struct Chroot {
    pub path: String,
    pub entries: usize,
    /// A store inside the root: the profile's own `nix`, not the host's.
    pub nix: bool,
}

/// The roots under `/mnt/data3` named `chroot-*`. `CHROOT.md` calls them
/// "a system-manager profile under its own root", and the shape that makes it
/// one is `etc/` plus a store of its own — so that is what gets counted.
pub fn chroots() -> Vec<Chroot> {
    let base = env_or("CHROOT_BASE", "/mnt/data3");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut roots: Vec<Chroot> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("chroot-"))
        })
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let path = entry.path();
            Chroot {
                entries: std::fs::read_dir(&path).map(|dir| dir.count()).unwrap_or(0),
                nix: path.join("nix").is_dir(),
                path: path.display().to_string(),
            }
        })
        .collect();
    roots.sort_by(|a, b| a.path.cmp(&b.path));
    roots
}

// ---------------------------------------------------------------------------
// Pipelines: the same reader the pipeline tile uses
// ---------------------------------------------------------------------------

pub struct PipelineFact {
    pub name: String,
    pub steps: usize,
    pub state: String,
    pub progress: String,
    pub started: Option<String>,
}

/// `pipelight.toml` plus the last recorded run per pipeline. This is
/// `pipeline::model` rather than a second parser: two readers of pipelight's
/// log format would disagree eventually, and the stale-run rule (`pid` gone →
/// `stale`) is already decided there.
pub fn pipelines(root: &Path) -> Vec<PipelineFact> {
    let declared = read(&root.join("pipelight.toml").display().to_string())
        .map(|text| pipeline::model::declared(&text))
        .unwrap_or_default();
    let runs = pipeline::model::load_runs(root);
    declared
        .iter()
        .map(|pipeline| {
            let run = runs.iter().find(|run| run.name == pipeline.name);
            PipelineFact {
                name: pipeline.name.clone(),
                steps: pipeline.steps.len(),
                state: run.map(|run| run.state).unwrap_or("never run").to_string(),
                progress: run
                    .map(|run| run.progress())
                    .unwrap_or_else(|| format!("0/{}", pipeline.steps.len())),
                started: run.map(|run| run.started.clone()),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listening_port_is_read_out_of_the_proc_table() {
        let table = "  sl  local_address rem_address   st\n\
                      0: 0100007F:1F90 00000000:0000 0A 0:0 0:0 00:0 0 0 0\n\
                      1: 0100007F:1F90 0100007F:D431 01 0:0 0:0 00:0 0 0 0\n\
                      2: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 0:0\n";
        let ports = listeners_in(table);
        assert!(ports.contains(&8080), "LISTEN row must count: {ports:?}");
        assert!(ports.contains(&3000), "v6 LISTEN row must count");
        // The `01` row is an established connection to 8080, not a listener.
        assert_eq!(ports.len(), 2, "{ports:?}");
    }

    #[test]
    fn only_global_v6_addresses_are_counted_as_global() {
        let table = "fe8000000000000032c4a7270f6d699a 03 40 20 80     wlo1\n\
                     00000000000000000000000000000001 01 80 10 80       lo\n\
                     fd000064000400000000000000000001 01 80 00 80       lo\n";
        assert_eq!(global_v6(table), vec!["fd00:64:4::1"]);
        // A loopback-shaped address collapses to `::1`, not `::::::1`.
        assert_eq!(format_addr("00000000000000000000000000000001"), "::1");
        assert_eq!(format_addr("fe80000000000000000000000000abcd"), "fe80::abcd");
        assert_eq!(link_local_v6(table), 1);
    }

    #[test]
    fn a_unit_flag_is_read_in_both_spellings() {
        let unit = "[Service]\nExecStart=/opt/fast/bin/goap-tile --bind 0.0.0.0 --port 8842 --x 1\n";
        assert_eq!(flag_value(unit, "--port").as_deref(), Some("8842"));
        assert_eq!(flag_value(unit, "--bind").as_deref(), Some("0.0.0.0"));
        let inline = "ExecStart=/opt/fast/bin/tile-service --port=8870\n";
        assert_eq!(flag_value(inline, "--port").as_deref(), Some("8870"));
        assert_eq!(flag_value(unit, "--missing"), None);
    }

    #[test]
    fn a_comment_does_not_supply_a_port() {
        let unit = "# --port 9999 was the old one\nExecStart=/opt/fast/bin/x --port 8870\n";
        assert_eq!(flag_value(unit, "--port").as_deref(), Some("8870"));
    }

    #[test]
    fn the_flake_lock_names_its_inputs_and_skips_the_root() {
        let lock = r#"{"nodes":{"root":{"inputs":{}},"nixpkgs":{"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"f4a03c008912345"}},"terrars":{"locked":{"type":"path","path":"./vendor/terrars"}}}}"#;
        let inputs = inputs_of(lock);
        assert_eq!(inputs.len(), 2, "root has no locked");
        assert_eq!(inputs[0].name, "nixpkgs");
        assert_eq!(inputs[0].kind, "github");
        assert!(inputs[0].detail.starts_with("NixOS/nixpkgs"));
        assert_eq!(inputs[1].detail, "./vendor/terrars");
    }

    #[test]
    fn workspace_members_are_read_from_the_manifest() {
        let manifest = "[workspace]\nmembers = [\n    \"blaze-build\",\n    \"tile-service\",\n]\n\n[workspace.package]\n";
        assert_eq!(members_of(manifest), vec!["blaze-build", "tile-service"]);
    }

    #[test]
    fn a_sparse_path_follows_cargos_rule() {
        assert_eq!(sparse_path("a"), "1/a");
        assert_eq!(sparse_path("ab"), "2/ab");
        assert_eq!(sparse_path("abc"), "3/a/abc");
        assert_eq!(sparse_path("nora-tile"), "no/ra/nora-tile");
        assert_eq!(sparse_path("tile-service"), "ti/le/tile-service");
    }

    #[test]
    fn versions_are_read_from_the_index_document() {
        let document = "{\"name\":\"nora-tile\",\"vers\":\"0.1.0\",\"yanked\":false}\n{\"name\":\"nora-tile\",\"vers\":\"0.2.0\",\"yanked\":true}\n";
        assert_eq!(versions_of(document), vec!["0.1.0", "0.2.0"]);
        assert!(versions_of("").is_empty());
    }

    #[test]
    fn forgejos_version_is_read_or_its_absence_reported() {
        assert_eq!(version_of("{\"version\":\"15.0.11\"}").as_deref(), Some("15.0.11"));
        assert_eq!(version_of("<html>login</html>"), None);
    }
}
