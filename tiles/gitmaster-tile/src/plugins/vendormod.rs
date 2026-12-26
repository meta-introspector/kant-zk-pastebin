//! vendormod — the vendored modules a project carries, and who has onboarded it.
//!
//! rbit does not take `gix-utils` and `sqlx-sqlite` from a registry: it carries
//! them in `vendor/rust/` and pins them by path in the workspace manifest, and
//! excludes them from the workspace. cargo-vendormod is the tool that owns that
//! substrate on this host — it scans projects, registers their modules and
//! publishes the module tree as tiles. So "onboarded with vendormod" is two
//! measurable things, and this plugin reports both instead of asserting either:
//!
//!   - does the project carry vendored modules, and are they pinned by path?
//!   - does the vendormod registry name the project at all?
//!
//! A project can satisfy the first and not the second; that is a `Degraded`
//! finding, not a pass.

use std::path::{Path, PathBuf};

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};

/// Where the cargo-vendormod checkout lives, in the order worth trying.
pub fn known_tools() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("KANT_VENDORMOD") {
        out.push(PathBuf::from(explicit));
    }
    for path in [
        "/mnt/data3/projects_real/cargo-vendormod",
        "/home/mdupont/projects/cargo-clean/tools/cargo-vendormod",
    ] {
        out.push(PathBuf::from(path));
    }
    out
}

/// Directories that hold a published registry, whether or not the tool's own
/// checkout is readable: the registry is the artifact worth reading.
pub fn known_registries() -> Vec<PathBuf> {
    [
        "/mnt/data3/projects_real/cargo-clean/vendormod-registry",
        "/mnt/data3/projects_real/cargo-vendormod/vendormod-registry",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// The registry document inside a given directory.
pub fn registry(dir: &Path) -> Option<PathBuf> {
    for relative in [
        "vendormod-registry/vendormod-registry.json",
        "vendormod-registry.json",
    ] {
        let path = dir.join(relative);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Registry summary: what it scanned and how many modules it holds.
pub struct Registry {
    pub path: PathBuf,
    pub source_dir: String,
    pub modules: usize,
    /// Whether any entry's name contains the project we care about.
    pub rbit_entries: usize,
}

pub fn read_registry(path: &Path) -> Option<Registry> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let modules = value
        .get("submodules")
        .and_then(|v| v.as_array())
        .map(|list| list.len())
        .unwrap_or(0);
    let rbit_entries = value
        .get("submodules")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter(|entry| {
                    ["name", "path"]
                        .iter()
                        .filter_map(|key| entry.get(*key).and_then(|v| v.as_str()))
                        .any(names_rbit)
                })
                .count()
        })
        .unwrap_or(0);
    Some(Registry {
        path: path.to_path_buf(),
        source_dir: value
            .get("source_dir")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        modules,
        rbit_entries,
    })
}

/// Does a registry name or path mean rbit itself? A substring test is wrong
/// here: `submodules/arbitrary` contains "rbit" and is not rbit. Only a path
/// segment that *is* the project counts.
pub fn names_rbit(name: &str) -> bool {
    name.rsplit('/').next().is_some_and(|segment| {
        let segment = segment.to_ascii_lowercase();
        segment == "rbit" || segment.starts_with("rbit-") || segment.starts_with("rbit_")
    })
}

/// Modules a project vendors by path: directories under `vendor/rust/` plus the
/// `exclude` entries that keep them out of the workspace.
pub fn vendored_modules(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join("vendor/rust")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().join("Cargo.toml").is_file())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// Whether the workspace pins a module by path, e.g.
/// `gix-utils = { path = "vendor/rust/gix-utils" }`.
pub fn pinned_by_path(root: &Path, module: &str) -> bool {
    let Ok(manifest) = std::fs::read_to_string(root.join("Cargo.toml")) else {
        return false;
    };
    manifest
        .lines()
        .any(|line| line.contains(module) && line.contains("path") && line.contains("vendor"))
}

pub struct Vendormod;

impl Plugin for Vendormod {
    fn id(&self) -> &str {
        "vendormod"
    }

    fn title(&self) -> &str {
        "vendormod"
    }

    fn what(&self) -> &str {
        "the vendored modules a workspace carries, and whether the vendormod registry has onboarded it"
    }

    fn probe(&self, _cx: &Ctx) -> Finding {
        let mut table = Table::new(&["vendormod", "state"]);
        let mut tool: Option<PathBuf> = None;
        let mut tool_present = false;
        for candidate in known_tools() {
            let state = path_state(&candidate);
            let is_dir = std::fs::metadata(&candidate).is_ok_and(|meta| meta.is_dir());
            let opens = is_dir && std::fs::read_dir(&candidate).is_ok();
            tool_present |= is_dir;
            let shown = if is_dir && !opens {
                // A directory this user cannot open is not a tool it can use;
                // a symlink into a home directory it cannot traverse reports
                // as a broken link, so name the real problem.
                "dir, unreadable here".to_string()
            } else {
                state.to_string()
            };
            if opens && tool.is_none() {
                tool = Some(candidate.clone());
            }
            table.push(vec![candidate.display().to_string(), shown]);
        }

        // The registry first from the checkout, then from whichever published
        // copy is readable. A registry found without a tool is still a fact.
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(tool) = &tool {
            candidates.push(tool.clone());
        }
        candidates.extend(known_registries());
        let registry = candidates.into_iter().find_map(|dir| {
            let path = registry(&dir)?;
            let registry = read_registry(&path)?;
            table.push(vec![
                path.display().to_string(),
                format!("{} modules", registry.modules),
            ]);
            Some(registry)
        });

        let workspace = crate::plugins::rbit::workspace();
        let vendored = workspace
            .as_deref()
            .map(vendored_modules)
            .unwrap_or_default();
        let mut pinned = Vec::new();
        if let Some(root) = &workspace {
            for module in &vendored {
                pinned.push((module.clone(), pinned_by_path(root, module)));
                table.push(vec![
                    format!("vendor/rust/{module}"),
                    if pinned_by_path(root, module) {
                        "pinned by path".to_string()
                    } else {
                        "present, not pinned".to_string()
                    },
                ]);
            }
        }

        let Some(root) = workspace else {
            return Finding::new(Status::Missing, "no workspace on this host to onboard")
                .table(table)
                .note("vendormod is measured on the workspace that carries vendored modules; none was found");
        };

        let registered = registry
            .as_ref()
            .map(|registry| registry.rbit_entries)
            .unwrap_or(0);
        let all_pinned = !pinned.is_empty() && pinned.iter().all(|(_, pinned)| *pinned);
        let status = if !tool_present && registry.is_none() {
            Status::Missing
        } else if vendored.is_empty() {
            Status::Degraded
        } else if registered > 0 && all_pinned {
            Status::Up
        } else {
            Status::Degraded
        };

        let headline = match (tool.is_some(), vendored.len(), registered) {
            (false, _, _) if tool_present => {
                "the cargo-vendormod checkout is here but not readable by the tile's user; a published registry is"
                    .to_string()
            }
            (false, _, _) => "cargo-vendormod is not on this host — no registry either".to_string(),
            (true, 0, _) => format!(
                "vendormod is here, but {} vendors nothing",
                root.display()
            ),
            (true, n, 0) => format!(
                "rbit vendors {n} module{} by path, not in the registry",
                if n == 1 { "" } else { "s" }
            ),
            (true, n, r) => format!(
                "rbit vendors {n} module{} and the registry names it {r}×",
                if n == 1 { "" } else { "s" }
            ),
        };

        let mut finding = Finding::new(status, headline)
            .table(table)
            .fact("workspace", root.display().to_string())
            .fact("vendor dir", path_state(&root.join("vendor/rust")).to_string())
            .fact(
                "vendored modules",
                if vendored.is_empty() {
                    "none".to_string()
                } else {
                    vendored.join(", ")
                },
            )
            .fact(
                "pinned by path",
                format!("{} of {}", pinned.iter().filter(|(_, p)| *p).count(), pinned.len()),
            );
        finding = match &tool {
            Some(tool) => finding.fact("cargo-vendormod", tool.display().to_string()),
            None => finding.fact(
                "cargo-vendormod",
                "not readable by the tile's user; a published registry is read instead",
            ),
        };
        if let Some(registry) = &registry {
            finding = finding
                .fact("registry", registry.path.display().to_string())
                .fact("registry modules", registry.modules.to_string())
                .fact("registry source", registry.source_dir.clone())
                .fact("registry entries naming rbit", registry.rbit_entries.to_string());
        }

        finding.note(
            "two separate onboardings, reported separately: a project can carry vendored modules and pin them by path \
             while the vendormod registry still has no entry for it. The registry indexes its own source_dir, so absence \
             there is not evidence the modules are missing",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gmt-vendormod-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_registry_is_summarised_and_rbit_entries_counted() {
        let root = scratch("registry");
        std::fs::create_dir_all(root.join("vendormod-registry")).unwrap();
        let path = root.join("vendormod-registry/vendormod-registry.json");
        std::fs::write(
            &path,
            r#"{"source_dir":"/home/mdupont/dasl","submodules":[{"name":"rust/ipld-core"},{"name":"rust/rbit-x"}]}"#,
        )
        .unwrap();
        assert_eq!(registry(&root).as_deref(), Some(path.as_path()));
        let registry = read_registry(&path).expect("registry");
        assert_eq!(registry.modules, 2);
        assert_eq!(registry.rbit_entries, 1);
        assert_eq!(registry.source_dir, "/home/mdupont/dasl");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vendored_modules_need_a_manifest_and_pinning_needs_a_path() {
        let root = scratch("vendor");
        for module in ["gix-utils", "sqlx-sqlite"] {
            let dir = root.join("vendor/rust").join(module);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        }
        std::fs::create_dir_all(root.join("vendor/rust/not-a-module")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nexclude = [\"vendor/rust/gix-utils\"]\n\n[patch.crates-io]\ngix-utils = { path = \"vendor/rust/gix-utils\" }\n",
        )
        .unwrap();

        assert_eq!(vendored_modules(&root), vec!["gix-utils", "sqlx-sqlite"]);
        assert!(pinned_by_path(&root, "gix-utils"));
        assert!(!pinned_by_path(&root, "sqlx-sqlite"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_that_merely_contains_rbit_is_not_rbit() {
        // The registry really does hold `submodules/arbitrary`; a substring test
        // counted it as an rbit entry and turned a degraded host into "up".
        assert!(names_rbit("rust/rbit"));
        assert!(names_rbit("submodules/rbit-server"));
        assert!(names_rbit("rbit_runner"));
        assert!(!names_rbit("submodules/arbitrary"));
        assert!(!names_rbit("rust/ipld-core"));
    }

    #[test]
    fn a_missing_tool_is_missing_not_a_quiet_pass() {
        let root = scratch("no-tool");
        assert!(registry(&root).is_none());
        assert_eq!(path_state(&root.join("nope")), "missing");
        let _ = std::fs::remove_dir_all(&root);
    }
}
