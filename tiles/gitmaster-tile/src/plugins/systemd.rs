//! systemd — the fleet, and whether each unit's ExecStart still resolves.
//!
//! gitplan.org's conformance check starts here: "resolve ExecStart and classify
//! the path". A path in `/nix/store` that no longer exists is the nix-GC class
//! that has already taken services down on this host, and a path in a
//! repository checkout is a unit running something no pipeline built.

use std::path::Path;
use std::process::Command;

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};

pub struct Systemd;

/// `systemctl show -p ExecStart --value` answers
/// `{ path=/usr/sbin/nginx ; argv[]=/usr/sbin/nginx -c … ; … }`.
pub fn exec_start_path(show_output: &str) -> Option<String> {
    let start = show_output.find("path=")? + "path=".len();
    let rest = &show_output[start..];
    let end = rest.find(';').unwrap_or(rest.len());
    let path = rest[..end].trim();
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// The running services, from `list-units --no-legend --plain`.
pub fn running_units() -> Result<Vec<String>, String> {
    let output = Command::new("systemctl")
        .args([
            "list-units",
            "--type=service",
            "--state=running",
            "--no-legend",
            "--plain",
            "--no-pager",
        ])
        .output()
        .map_err(|e| format!("systemctl could not be run: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl list-units failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.ends_with(".service"))
        .map(|unit| unit.to_string())
        .collect())
}

pub fn exec_start_of(unit: &str) -> Option<String> {
    let output = Command::new("systemctl")
        .args(["show", unit, "-p", "ExecStart", "--value"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    exec_start_path(&String::from_utf8_lossy(&output.stdout))
}

/// Units whose ExecStart is a path this project owns, rather than a distro path.
pub fn is_ours(path: &str) -> bool {
    path.starts_with("/mnt/")
        || path.starts_with("/home/")
        || path.starts_with("/opt/")
        || path.starts_with("/run/system-manager/")
        || path.starts_with("/nix/store/")
}

impl Plugin for Systemd {
    fn id(&self) -> &'static str {
        "systemd"
    }

    fn title(&self) -> &'static str {
        "systemd"
    }

    fn what(&self) -> &'static str {
        "the fleet: running units, and whether each ExecStart still resolves"
    }

    fn probe(&self, _cx: &Ctx) -> Finding {
        let units = match running_units() {
            Ok(units) => units,
            Err(e) => {
                return Finding::new(Status::Unknown, "the unit list is not readable from here")
                    .fact("error", e)
            }
        };

        let mut table = Table::new(&["unit", "exec", "state"]);
        let mut ours = 0usize;
        let mut broken = Vec::new();

        for unit in units.iter() {
            let path = match exec_start_of(unit) {
                Some(path) => path,
                None => continue,
            };
            if !is_ours(&path) {
                continue;
            }
            ours += 1;
            let state = path_state(Path::new(&path));
            if state != "file" {
                broken.push(format!("{unit} -> {path} ({state})"));
            }
            if table.rows.len() < 20 {
                table.push(vec![unit.clone(), path, state.to_string()]);
            }
        }

        let status = if !broken.is_empty() {
            Status::Degraded
        } else {
            Status::Up
        };

        let mut finding = Finding::new(
            status,
            format!(
                "{} running services, {} with an ExecStart this project owns, {} not resolving",
                units.len(),
                ours,
                broken.len()
            ),
        )
        .fact("units", units.len().to_string())
        .fact("ours", ours.to_string())
        .fact("not resolving", broken.len().to_string());
        if !broken.is_empty() {
            finding = finding.fact("broken", broken.join(" | "));
        }
        finding.table(table).note(
            "a resolving path is not a working service: this checks the file, not the process's health",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_start_is_read_out_of_the_systemd_braces() {
        let line = "{ path=/usr/sbin/nginx ; argv[]=/usr/sbin/nginx -c /etc/nginx.conf ; ignore_errors=no ; start_time=[n/a] }";
        assert_eq!(exec_start_path(line).unwrap(), "/usr/sbin/nginx");
        // A unit with no ExecStart at all.
        assert_eq!(exec_start_path("{ path= ; argv[]= }"), None);
        assert_eq!(exec_start_path("garbage"), None);
    }

    #[test]
    fn ownership_is_about_where_the_binary_lives() {
        assert!(is_ours("/mnt/data3/kant/pastebin-tiles-bin/kant-pastebin"));
        assert!(is_ours("/run/system-manager/sw/bin/pipelight"));
        assert!(!is_ours("/usr/sbin/nginx"));
    }
}
