//! onboard — the five surfaces a module has to reach, measured one at a time.
//!
//! "Onboarded" is not one fact. A crate can be vendored by path, absent from the
//! module registry, unpublishable to nora, invisible inside the build chroot and
//! unknown to systemd all at once, and each of those is a different fix. This
//! module asks every surface the same question — does it name these modules? —
//! and answers with what it read:
//!
//!   vendormod   the module registry: entries whose path segment is the project
//!   nora        the crate registry: a sparse-index document per module
//!   flake.nix   a `flake.nix` in each member, for a hermetic build
//!   chroot      whether the checkout is reachable from the build chroot's root
//!   systemd     a unit for the server, and the tile's own plugin drop-in
//!
//! Nothing here registers anything. It reports, so that "continue vendorizing"
//! and "onboarded" can be told apart.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

/// Anything slower than this is reported as unreachable rather than waited for.
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);


#[derive(Debug, Clone, Serialize)]
pub struct Cell {
    pub substrate: &'static str,
    /// `up`, `warn`, `gone` or `unknown` — the same lamps the rest of the tile uses.
    pub state: &'static str,
    pub evidence: String,
    /// The step that would turn this row green, phrased as work, not a promise.
    pub next: String,
}

fn cell(substrate: &'static str, state: &'static str, evidence: String, next: impl Into<String>) -> Cell {
    Cell {
        substrate,
        state,
        evidence,
        next: next.into(),
    }
}

/// Measure every surface for the modules the workspace lists.
pub fn matrix(root: &Path, members: &[crate::ledger::Member], registered: usize, registry_total: usize) -> Vec<Cell> {
    let mut cells = vec![
        vendormod_cell(registered, registry_total),
        nora_cell(members),
        flake_cell(root, members),
        chroot_cell(root),
        systemd_cell(),
    ];
    cells.shrink_to_fit();
    cells
}

fn vendormod_cell(registered: usize, total: usize) -> Cell {
    if registered == 0 {
        return cell(
            "vendormod",
            "gone",
            format!("0 of {total} registry entries name rbit"),
            "append the workspace members to the registry (or scan the checkout with `cargo-vendormod ingest`)",
        );
    }
    cell(
        "vendormod",
        "up",
        format!("{registered} of {total} registry entries name rbit"),
        "none — the registry names the project",
    )
}

/// The sparse index path cargo would request: `ab/cd/name`, with the short-name
/// rules (`3/a/name`, `2/name`, `1/name`).
pub fn index_path(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    match chars.len() {
        0 => name.to_string(),
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{}", chars[0], name),
        _ => format!(
            "{}/{}/{}",
            chars[..2].iter().collect::<String>(),
            chars[2..4].iter().collect::<String>(),
            name
        ),
    }
}

/// Where nora answers: `KANT_NORA_INDEX`, else this host's local registry.
fn nora_index() -> String {
    std::env::var("KANT_NORA_INDEX")
        .unwrap_or_else(|_| "http://127.0.0.1:4000/cargo/index/".to_string())
}

/// One GET, status only. `None` means the index could not be reached at all,
/// which is a different fact from "the crate is not there".
fn get_status(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    let address = (host, port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&address, PROBE_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT)).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    // Read to the end of the status line rather than to EOF: `Connection: close`
    // is a promise the peer may keep late, and waiting for it made every probe
    // cost the full read timeout (30 modules then outran the sweep budget).
    let mut raw = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];
    while !raw.windows(2).any(|window| window == b"\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
        if raw.len() > 4096 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw);
    head.lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()
}

fn nora_cell(members: &[crate::ledger::Member]) -> Cell {
    let base = nora_index();
    let started = Instant::now();

    // One request per module, all at once. Sequentially this is 30 round trips,
    // and nora answers a missing crate in 12–27 ms, which alone outran the
    // sweep budget; in parallel the whole probe is one timeout wide.
    let answers: Vec<(&str, Option<u16>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = members
            .iter()
            .map(|member| {
                let url = format!("{base}{}", index_path(&member.name));
                let name = member.name.as_str();
                scope.spawn(move || (name, get_status(&url)))
            })
            .collect();
        handles.into_iter().filter_map(|handle| handle.join().ok()).collect()
    });

    let elapsed = started.elapsed();
    let probed = answers.len();
    let unreachable = answers.iter().filter(|(_, status)| status.is_none()).count();
    let mut present: Vec<&str> = answers
        .iter()
        .filter(|(_, status)| *status == Some(200))
        .map(|(name, _)| *name)
        .collect();
    present.sort_unstable();

    if probed == 0 || unreachable == probed {
        return cell(
            "nora",
            "unknown",
            format!("{base} did not answer; 0 of {} modules could be asked about ({elapsed:?})", members.len()),
            "bring the crate registry up, then re-measure — an unreachable index proves nothing about the crates",
        );
    }
    if present.is_empty() {
        return cell(
            "nora",
            "gone",
            format!(
                "0 of {probed} modules have an index document in {base} ({elapsed:?}, {unreachable} unreachable)"
            ),
            "publish each crate (`cargo publish --registry nora`) in dependency order; the index has no document for any of them",
        );
    }
    cell(
        "nora",
        if present.len() == probed { "up" } else { "warn" },
        format!(
            "{} of {probed} modules have an index document in {base} ({}) ({elapsed:?})",
            present.len(),
            present.iter().take(6).copied().collect::<Vec<_>>().join(", ")
        ),
        if present.len() == probed {
            "none — every module is published".to_string()
        } else {
            "publish the rest in dependency order".to_string()
        },
    )
}

fn flake_cell(root: &Path, members: &[crate::ledger::Member]) -> Cell {
    let with_flake: Vec<&str> = members
        .iter()
        .filter(|member| root.join(&member.path).join("flake.nix").is_file())
        .map(|member| member.name.as_str())
        .collect();
    let root_flake = root.join("flake.nix").is_file();
    if with_flake.len() == members.len() && !members.is_empty() {
        return cell(
            "flake.nix",
            "up",
            format!("{} of {} members carry a flake.nix (workspace root: {})", with_flake.len(), members.len(), if root_flake { "yes" } else { "no" }),
            "none",
        );
    }
    cell(
        "flake.nix",
        if with_flake.is_empty() { "gone" } else { "warn" },
        format!(
            "{} of {} members carry a flake.nix (workspace root: {})",
            with_flake.len(),
            members.len(),
            if root_flake { "yes" } else { "no" }
        ),
        "generate a per-module flake so each crate builds without the workspace's path deps",
    )
}

/// Where the build chroot's root is: `KANT_CHROOT_ROOT`, else this host's.
fn chroot_root() -> PathBuf {
    PathBuf::from(
        std::env::var("KANT_CHROOT_ROOT")
            .unwrap_or_else(|_| "/mnt/data3/chroot/data/chroot".to_string()),
    )
}

/// A host path as it would appear inside the chroot: `/mnt/data3/...` is mounted
/// at the chroot's root as `/...`, which is how `/kant` exists there and
/// `/mnt` does not.
pub fn inner_path(host: &str) -> String {
    host.strip_prefix("/mnt/data3").unwrap_or(host).to_string()
}

fn chroot_cell(root: &Path) -> Cell {
    let chroot = chroot_root();
    let inside = inner_path(&root.display().to_string());
    let checkout = chroot.join(inside.trim_start_matches('/'));
    if !chroot.is_dir() {
        return cell(
            "chroot",
            "unknown",
            format!("no chroot root at {}", chroot.display()),
            "point KANT_CHROOT_ROOT at the build chroot to measure this",
        );
    }
    if checkout.is_dir() {
        let binary = checkout.join("target/release/rbit");
        return cell(
            "chroot",
            if binary.is_file() { "up" } else { "warn" },
            format!(
                "{inside} is visible inside {} (binary: {})",
                chroot.display(),
                if binary.is_file() { "present" } else { "not built there" }
            ),
            if binary.is_file() {
                "none — the checkout and binary are reachable in the chroot".to_string()
            } else {
                "build the binary inside the chroot, or bind its target/release".to_string()
            },
        );
    }
    cell(
        "chroot",
        "gone",
        format!("{inside} is not visible under {}", chroot.display()),
        format!("bind-mount the checkout at {}/{inside} so a chrooted build can read it", chroot.display()),
    )
}

fn systemd_cell() -> Cell {
    let units: Vec<String> = std::fs::read_dir("/etc/systemd/system")
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(|name| name.to_string()))
                .filter(|name| name.starts_with("rbit") && (name.ends_with(".service") || name.ends_with(".socket")))
                .collect()
        })
        .unwrap_or_default();
    let drop_in = Path::new("/etc/systemd/system/kant-pastebin.service.d/zzzzzz-tiles-dir.conf").is_file();
    let plugin = if drop_in {
        "the tile's own plugin registration is a TILES_DIR drop-in"
    } else {
        "the tile's plugin registration is not installed"
    };
    if units.is_empty() {
        return cell(
            "systemd",
            "gone",
            format!("no rbit unit in /etc/systemd/system; {plugin}"),
            "write rbit.service on a port that is not forgejo's :3000, and start it only when asked",
        );
    }
    cell(
        "systemd",
        "warn",
        format!("units: {}; {plugin}", units.join(", ")),
        "a unit file is not a running service — start it deliberately",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_path_follows_cargo_rules() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("rbit-core"), "rb/it/rbit-core");
        assert_eq!(index_path("serde"), "se/rd/serde");
    }

    #[test]
    fn the_chroot_path_keeps_what_is_mounted_there() {
        assert_eq!(inner_path("/mnt/data3/kant/rgit/src-zip/rbit-main"), "/kant/rgit/src-zip/rbit-main");
        assert_eq!(inner_path("/srv/other"), "/srv/other");
    }

    #[test]
    fn an_empty_registry_is_gone_not_up() {
        let cell = vendormod_cell(0, 3023);
        assert_eq!(cell.state, "gone");
        assert!(cell.next.contains("append"));
        assert_eq!(vendormod_cell(30, 3023).state, "up");
    }

    #[test]
    fn an_unreachable_index_is_unknown_not_missing() {
        std::env::set_var("KANT_NORA_INDEX", "http://127.0.0.1:1/cargo/index/");
        let members = vec![crate::ledger::Member {
            name: "rbit-core".to_string(),
            path: "crates/rbit-core".to_string(),
            kind: "lib".to_string(),
            dependencies: 3,
        }];
        let cell = nora_cell(&members);
        assert_eq!(cell.state, "unknown", "a refused port must not be reported as 0 crates");
        std::env::remove_var("KANT_NORA_INDEX");
    }
}

