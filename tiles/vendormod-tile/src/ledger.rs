//! ledger — what rbit vendors, what the registry has onboarded, and what is left.
//!
//! Two onboarding facts are measured separately, because they are separate:
//!
//!   - **vendored by path**: a directory under `vendor/rust/` that some
//!     dependency resolves to, and that `[patch.crates-io]` plus `exclude` keep
//!     out of the workspace build graph;
//!   - **registered**: an entry in the vendormod registry whose path segment is
//!     the project. The registry indexes its own `source_dir`, so absence there
//!     is not evidence that modules are missing.
//!
//! The third list is the work: third-party crates the workspace still takes from
//! a registry, ordered by how many members depend on them. That is what
//! "continue vendorizing" means concretely, and nothing here claims a crate is
//! vendored unless a path in the manifest says so.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::manifest::{Manifest, Spec};

/// Where the rbit checkout lives, in the order worth trying.
pub fn roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("KANT_RBIT") {
        let explicit = explicit.trim().to_string();
        if !explicit.is_empty() {
            out.push(PathBuf::from(explicit));
        }
    }
    for path in [
        "/mnt/data3/kant/rgit/src-zip/rbit-main",
        "/mnt/data3/projects_real/rbit",
    ] {
        out.push(PathBuf::from(path));
    }
    out
}

/// The first root that carries a `[workspace]` at its own `Cargo.toml`.
pub fn workspace() -> Option<PathBuf> {
    roots().into_iter().find(|root| {
        std::fs::read_to_string(root.join("Cargo.toml"))
            .map(|text| Manifest::parse(&text).table("workspace").is_some())
            .unwrap_or(false)
    })
}

/// Directories that hold a published registry.
pub fn known_registries() -> Vec<PathBuf> {
    [
        "/mnt/data3/projects_real/cargo-vendormod",
        "/mnt/data3/projects_real/cargo-clean/vendormod-registry",
        "/mnt/data3/projects_real/cargo-vendormod/vendormod-registry",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

pub fn registry_path(dir: &Path) -> Option<PathBuf> {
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

/// Does a registry name mean rbit itself? A substring test is wrong: the
/// registry really does hold `submodules/arbitrary`, which contains "rbit" and
/// is not rbit. Only a whole path segment counts.
pub fn names_rbit(name: &str) -> bool {
    name.rsplit('/').next().is_some_and(|segment| {
        let segment = segment.to_ascii_lowercase();
        segment == "rbit" || segment.starts_with("rbit-") || segment.starts_with("rbit_")
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Registry {
    pub path: String,
    pub source_dir: String,
    pub modules: usize,
    pub rbit_entries: usize,
}

pub fn read_registry(path: &Path) -> Option<Registry> {
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let entries = value.get("submodules")?.as_array()?;
    let rbit_entries = entries
        .iter()
        .filter(|entry| {
            ["name", "path"]
                .iter()
                .filter_map(|key| entry.get(*key).and_then(|value| value.as_str()))
                .any(names_rbit)
        })
        .count();
    Some(Registry {
        path: path.display().to_string(),
        source_dir: value
            .get("source_dir")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string(),
        modules: entries.len(),
        rbit_entries,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Member {
    pub name: String,
    pub path: String,
    /// `bin (rbit)` when the crate ships a binary, else `lib`.
    pub kind: String,
    pub dependencies: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Vendored {
    pub name: String,
    /// Whether `[patch.crates-io]` points the crate at that path.
    pub patched: bool,
    /// Whether `[workspace] exclude` keeps it out of the build graph.
    pub excluded: bool,
    pub modules: usize,
    /// Crates in the workspace that resolve a dependency to this path.
    pub users: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThirdParty {
    pub name: String,
    /// How many workspace members depend on it.
    pub members: usize,
    /// The requirements written across members, deduplicated.
    pub versions: Vec<String>,
    /// Whether some member resolves it to a `vendor/` path.
    pub vendored: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Ledger {
    pub root: String,
    pub version: String,
    pub members: Vec<Member>,
    pub vendored: Vec<Vendored>,
    pub third_party: Vec<ThirdParty>,
    pub workspace_dependencies: usize,
    pub registry: Option<Registry>,
    /// Things this measurement could not read, reported rather than dropped.
    pub unread: Vec<String>,
}

impl Ledger {
    pub fn vendored_count(&self) -> usize {
        self.vendored.len()
    }

    pub fn third_party_count(&self) -> usize {
        self.third_party.len()
    }

    /// Third-party crates still taken from a registry, most depended-on first.
    pub fn remaining(&self) -> Vec<&ThirdParty> {
        self.third_party
            .iter()
            .filter(|dep| !dep.vendored)
            .collect()
    }

    pub fn all_pinned(&self) -> bool {
        !self.vendored.is_empty() && self.vendored.iter().all(|module| module.patched && module.excluded)
    }

    pub fn registered(&self) -> usize {
        self.registry
            .as_ref()
            .map(|registry| registry.rbit_entries)
            .unwrap_or(0)
    }
}

/// Measure one workspace. `None` when no checkout carries a `[workspace]`.
pub fn build() -> Option<Ledger> {
    let root = workspace()?;
    let root_text = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let root_manifest = Manifest::parse(&root_text);
    let mut unread = Vec::new();

    let workspace_deps: BTreeMap<String, String> = root_manifest
        .table("workspace.dependencies")
        .cloned()
        .unwrap_or_default();
    let patch: BTreeMap<String, String> = root_manifest
        .table("patch.crates-io")
        .cloned()
        .unwrap_or_default();
    let exclude = root_manifest.array("workspace", "exclude");
    // Manifest values are kept as written, so a version arrives quoted.
    let version = root_manifest
        .table("workspace.package")
        .and_then(|entries| entries.get("version").cloned())
        .map(|value| value.trim_matches('"').to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // Members, and every dependency each one declares.
    let mut members = Vec::new();
    let mut third: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    let mut vendored_users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for member_path in root_manifest.array("workspace", "members") {
        let manifest_path = root.join(&member_path).join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            unread.push(format!("{member_path}/Cargo.toml"));
            continue;
        };
        let manifest = Manifest::parse(&text);
        let name = manifest
            .get("package", "name")
            .map(|value| value.trim_matches('"').to_string())
            .unwrap_or_else(|| member_path.clone());
        let bins: Vec<String> = manifest
            .tables
            .iter()
            .filter(|(table, _)| table.starts_with("bin#"))
            .filter_map(|(_, entries)| entries.get("name"))
            .map(|value| value.trim_matches('"').to_string())
            .collect();

        let mut count = 0;
        for (_, entries) in manifest.dependency_tables() {
            for (key, value) in entries {
                count += 1;
                let spec = match Spec::parse(value) {
                    Spec::Workspace => workspace_deps
                        .get(key)
                        .map(|inherited| Spec::parse(inherited))
                        .unwrap_or_else(|| Spec::Unknown(format!("workspace = true, but no [workspace.dependencies] {key}"))),
                    other => other,
                };
                let package = Spec::package(value, key);
                match spec {
                    Spec::Path(path) => {
                        if let Some(module) = vendored_module_of(&path) {
                            vendored_users.entry(module).or_default().insert(name.clone());
                        }
                    }
                    Spec::Registry(requirement) => {
                        let entry = third.entry(package).or_default();
                        if !requirement.is_empty() {
                            entry.0.insert(requirement);
                        }
                        entry.1.insert(name.clone());
                    }
                    Spec::Unknown(why) => unread.push(format!("{member_path}: {package} ({why})")),
                    Spec::Workspace => {}
                }
            }
        }

        members.push(Member {
            name,
            path: member_path,
            kind: match bins.as_slice() {
                [] => "lib".to_string(),
                [one] => format!("bin ({one})"),
                many => format!("bin ({})", many.join(", ")),
            },
            dependencies: count,
        });
    }
    members.sort_by(|a, b| a.path.cmp(&b.path));

    // Vendored modules are directories with a manifest under vendor/rust.
    let mut vendored = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root.join("vendor/rust")) {
        let mut dirs: Vec<_> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.join("Cargo.toml").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            let module = dir
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            let patched = patch.get(&module).is_some_and(|value| {
                matches!(Spec::parse(value), Spec::Path(path) if path.contains("vendor"))
            });
            let excluded = exclude
                .iter()
                .any(|entry| entry.rsplit('/').next() == Some(module.as_str()));
            let modules = dir
                .join("src")
                .is_dir()
                .then(|| count_files(&dir))
                .unwrap_or(0);
            vendored.push(Vendored {
                users: vendored_users
                    .get(&module)
                    .map(|users| users.iter().cloned().collect())
                    .unwrap_or_default(),
                name: module,
                patched,
                excluded,
                modules,
            });
        }
    }
    let vendored_names: BTreeSet<String> =
        vendored.iter().map(|module| module.name.clone()).collect();

    let mut third_party: Vec<ThirdParty> = third
        .into_iter()
        .map(|(name, (versions, users))| ThirdParty {
            vendored: vendored_names.contains(&name),
            members: users.len(),
            versions: versions.into_iter().collect(),
            name,
        })
        .collect();
    third_party.sort_by(|a, b| {
        b.members
            .cmp(&a.members)
            .then_with(|| a.name.cmp(&b.name))
    });

    let registry = known_registries()
        .into_iter()
        .find_map(|dir| registry_path(&dir).and_then(|path| read_registry(&path)));

    Some(Ledger {
        root: root.display().to_string(),
        version,
        members,
        vendored,
        third_party,
        workspace_dependencies: workspace_deps.len(),
        registry,
        unread,
    })
}

/// `vendor/rust/gix-utils` → `gix-utils`; anything else is not a vendored module.
fn vendored_module_of(path: &str) -> Option<String> {
    let rest = path.strip_prefix("vendor/rust/")?;
    let module = rest.split('/').next()?;
    (!module.is_empty()).then(|| module.to_string())
}

fn count_files(dir: &Path) -> usize {
    let mut files = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files += 1;
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_name_is_a_whole_segment() {
        assert!(names_rbit("rust/rbit"));
        assert!(names_rbit("submodules/rbit-server"));
        assert!(names_rbit("rbit_runner"));
        // The registry holds this; a substring test counted it and flipped a
        // degraded host to "up".
        assert!(!names_rbit("submodules/arbitrary"));
        assert!(!names_rbit("rust/ipld-core"));
    }

    #[test]
    fn a_vendored_module_is_a_path_under_vendor_rust() {
        assert_eq!(vendored_module_of("vendor/rust/gix-utils"), Some("gix-utils".to_string()));
        assert_eq!(
            vendored_module_of("vendor/rust/sqlx-sqlite/src").as_deref(),
            Some("sqlx-sqlite")
        );
        assert_eq!(vendored_module_of("crates/rbit-core"), None);
        assert_eq!(vendored_module_of("../outside"), None);
    }

    #[test]
    fn the_ledger_measures_the_checkout_it_is_given() {
        // The rbit checkout is a fixture of this host, not of the test: when it
        // is absent the test says so instead of asserting a number it never saw.
        match build() {
            Some(ledger) => {
                assert!(!ledger.members.is_empty());
                assert_eq!(ledger.vendored_count(), 2, "gix-utils and sqlx-sqlite");
                assert!(ledger.all_pinned(), "both vendored modules are patched and excluded");
                assert!(ledger.third_party_count() > ledger.vendored_count());
            }
            None => eprintln!("no rbit workspace on this host — ledger not asserted"),
        }
    }
}
