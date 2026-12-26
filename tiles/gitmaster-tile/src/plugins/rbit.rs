//! rbit, decomposed — one plugin per workspace member.
//!
//! The forge is not one source. It is a 30-member workspace where each crate is
//! a domain (`rbit-core`, `rbit-git`, `rbit-storage`, …) and each tool is a
//! probe over the same model. A single `rgit` plugin can only say "the binary is
//! built"; it cannot say which module a fact belongs to. So every member is a
//! plugin of its own, `/plugins/<crate>`, reading its own manifest and its own
//! source, and the rgit page is the tree those plugins hang from.
//!
//! Nothing here links against rbit: the decomposition is read from the
//! workspace on disk (`members`, package manifests, `src/`), which is the same
//! evidence a zos plugin host would load a `cdylib` from. A module that is not
//! on disk is `Missing`, never guessed.

use std::path::{Path, PathBuf};

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};
use crate::plugins::rgit;

/// Crates rbit vendors by path instead of by version — its vendormod substrate.
pub const VENDORED: [&str; 2] = ["gix-utils", "sqlx-sqlite"];

/// What a package manifest says about itself, without a TOML parser.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    /// `version.workspace = true` — the version lives in the workspace root.
    pub version_inherited: bool,
    pub bins: Vec<String>,
    pub lib: bool,
    pub deps: Vec<String>,
}

/// Read the handful of fields this tile needs. Every value is a literal in the
/// file; nothing is inferred.
pub fn parse_manifest(text: &str) -> Manifest {
    let mut out = Manifest::default();
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            section = trimmed
                .trim_matches('[')
                .trim_matches(']')
                .trim()
                .to_string();
            if section == "lib" {
                out.lib = true;
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match section.as_str() {
            "package" => match key {
                "name" => out.name = value.trim_matches('"').to_string(),
                "description" => out.description = value.trim_matches('"').to_string(),
                "version" => out.version = Some(value.trim_matches('"').to_string()),
                _ => {}
            },
            "dependencies" => {
                // `serde.workspace = true` and `x = { workspace = true }` are
                // the same fact: x is a dependency.
                let name = key.split(['.', ' ']).next().unwrap_or(key);
                if !name.is_empty() {
                    out.deps.push(name.to_string());
                }
            }
            "bin" => {
                if key == "name" {
                    out.bins.push(value.trim_matches('"').to_string());
                }
            }
            _ => {}
        }
        if section == "package" && key == "version.workspace" && value == "true" {
            out.version_inherited = true;
        }
    }
    out
}

/// Workspace members, in the order the root manifest lists them.
pub fn members(root: &Path) -> Vec<PathBuf> {
    let Ok(manifest) = std::fs::read_to_string(root.join("Cargo.toml")) else {
        return Vec::new();
    };
    let mut inside = false;
    let mut out = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("members") {
            inside = true;
            continue;
        }
        if inside {
            if trimmed.starts_with(']') {
                break;
            }
            if let Some(member) = trimmed.trim_end_matches(',').trim().strip_prefix('"') {
                let member = member.trim_end_matches('"');
                if !member.is_empty() {
                    out.push(root.join(member));
                }
            }
        }
    }
    out
}

/// Count lines and files under `src/`, bounded so a huge tree cannot stall a
/// probe: the first `CAP` files are enough to rank a module.
pub fn source_size(dir: &Path) -> (usize, usize) {
    const CAP: usize = 2000;
    let mut lines = 0;
    let mut files = 0;
    let mut stack = vec![dir.join("src")];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files += 1;
                if files <= CAP {
                    lines += std::fs::read_to_string(&path)
                        .map(|text| text.lines().count())
                        .unwrap_or(0);
                }
            }
        }
    }
    (lines, files)
}

/// One workspace member, read from disk.
#[derive(Debug, Clone)]
pub struct Module {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub lines: usize,
    pub files: usize,
}

impl Module {
    /// The route name: the package name, which is unique in a workspace.
    pub fn slug(&self) -> &str {
        &self.manifest.name
    }

    pub fn first_party_deps(&self) -> Vec<&str> {
        self.manifest
            .deps
            .iter()
            .map(String::as_str)
            .filter(|dep| dep.starts_with("rbit-"))
            .collect()
    }

    pub fn vendored_deps(&self) -> Vec<&str> {
        self.manifest
            .deps
            .iter()
            .map(String::as_str)
            .filter(|dep| VENDORED.contains(dep))
            .collect()
    }
}

/// Every member that carries a manifest, sorted by name so the tree is stable.
pub fn discover(root: &Path) -> Vec<Module> {
    let mut out: Vec<Module> = members(root)
        .into_iter()
        .filter_map(|dir| {
            let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
            let manifest = parse_manifest(&text);
            if manifest.name.is_empty() {
                return None;
            }
            let (lines, files) = source_size(&dir);
            Some(Module {
                dir,
                manifest,
                lines,
                files,
            })
        })
        .collect();
    out.sort_by(|a, b| a.slug().cmp(b.slug()));
    out
}

/// The workspace this host has, if any.
pub fn workspace() -> Option<PathBuf> {
    rgit::known_sources()
        .into_iter()
        .find(|candidate| !members(candidate).is_empty())
}

/// The modules of the workspace this host has.
pub fn modules() -> Vec<Module> {
    workspace().map(|root| discover(&root)).unwrap_or_default()
}

/// One member, as a plugin of its own.
pub struct RbitModule {
    pub slug: String,
}

impl RbitModule {
    pub fn new(slug: impl Into<String>) -> RbitModule {
        RbitModule {
            slug: slug.into(),
        }
    }
}

impl Plugin for RbitModule {
    fn id(&self) -> &str {
        &self.slug
    }

    fn title(&self) -> &str {
        &self.slug
    }

    fn what(&self) -> &str {
        "one rbit workspace member: its own manifest, its own source, its own evidence"
    }

    fn probe(&self, _cx: &Ctx) -> Finding {
        let Some(root) = workspace() else {
            return Finding::new(
                Status::Missing,
                "no rbit workspace on this host — nothing to decompose",
            )
            .fact("route", self.slug.clone());
        };
        let Some(module) = discover(&root)
            .into_iter()
            .find(|module| module.slug() == self.slug)
        else {
            return Finding::new(
                Status::Missing,
                format!("{} is not a member of {}", self.slug, root.display()),
            )
            .fact("workspace", root.display().to_string())
            .fact("manifest", path_state(&root.join("Cargo.toml")).to_string());
        };
        finding_for(&module, &root)
    }
}

/// The evidence for one member. Split out so a page that shows all thirty
/// modules reads the workspace once instead of thirty times.
pub fn finding_for(module: &Module, root: &Path) -> Finding {
    let manifest = &module.manifest;
        let version = manifest
            .version
            .clone()
            .or_else(|| {
                std::fs::read_to_string(root.join("Cargo.toml"))
                    .ok()
                    .and_then(|text| rgit::workspace_version(&text))
            })
            .unwrap_or_else(|| "unknown".into());
        let kind = if manifest.bins.is_empty() {
            "lib".to_string()
        } else if manifest.lib {
            "lib + bin".to_string()
        } else {
            format!("bin ({})", manifest.bins.join(", "))
        };
        // A member is only as built as the workspace binary around it.
        let built = rgit::build_dirs(root)
            .iter()
            .flat_map(|dir| rgit::BINARY_NAMES.iter().map(move |name| dir.join(name)))
            .find(|path| path.is_file());

        let vendored = module.vendored_deps();
        let mut table = Table::new(&["dependency", "kind"]);
        for dep in &manifest.deps {
            let kind = if VENDORED.contains(&dep.as_str()) {
                "vendored by path"
            } else if dep.starts_with("rbit-") {
                "first-party"
            } else {
                "third-party"
            };
            table.push(vec![dep.clone(), kind.to_string()]);
        }

        let mut finding = Finding::new(
            Status::if_built(built.is_some()),
            format!(
                "{} — {}",
                manifest.name,
                if manifest.description.is_empty() {
                    "no description in its manifest".to_string()
                } else {
                    manifest.description.clone()
                }
            ),
        )
        .fact("workspace", root.display().to_string())
        .fact("manifest", module.dir.join("Cargo.toml").display().to_string())
        .fact("manifest state", path_state(&module.dir.join("Cargo.toml")).to_string())
        .fact("version", version)
        .fact("kind", kind)
        .fact("source", format!("{} lines in {} files", module.lines, module.files))
        .fact("direct deps", manifest.deps.len().to_string())
        .fact(
            "first-party deps",
            module.first_party_deps().join(", ").replace("rbit-", ""),
        );
        if manifest.version_inherited {
            finding = finding.fact("version source", "workspace.package");
        }
        if !vendored.is_empty() {
            finding = finding.fact("vendored modules", vendored.join(", "));
        }
        if !table.is_empty() {
            finding = finding.table(table);
        }
        if let Some(binary) = built {
            finding = finding.fact("workspace binary", binary.display().to_string());
        }
        finding.note(
            "the decomposition is read from the workspace on disk: a member's manifest, its source, its dependencies. \
             It does not claim the crate was compiled on its own — only the workspace binary is built here",
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gmt-rbit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_manifest_is_read_field_by_field() {
        let manifest = parse_manifest(
            "[package]\nname = \"rbit-core\"\ndescription = \"Domain model\"\nversion.workspace = true\n\n\
             [[bin]]\nname = \"rbit\"\npath = \"src/main.rs\"\n\n\
             [dependencies]\nrbit-access.workspace = true\ngix-utils = { path = \"vendor/rust/gix-utils\" }\nserde.workspace = true\n",
        );
        assert_eq!(manifest.name, "rbit-core");
        assert_eq!(manifest.description, "Domain model");
        assert!(manifest.version_inherited);
        assert_eq!(manifest.bins, vec!["rbit"]);
        assert_eq!(manifest.deps, vec!["rbit-access", "gix-utils", "serde"]);
    }

    #[test]
    fn members_are_read_in_order_and_only_from_the_members_array() {
        let root = scratch("members");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"crates/a\",\n    \"tools/b\",\n]\nexclude = [\"vendor/rust/x\"]\n",
        )
        .unwrap();
        assert_eq!(
            members(&root),
            vec![root.join("crates/a"), root.join("tools/b")]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_skips_members_without_a_manifest_and_sorts_by_name() {
        let root = scratch("discover");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"crates/b\",\n    \"crates/a\",\n    \"crates/empty\",\n]\n",
        )
        .unwrap();
        for name in ["a", "b"] {
            let dir = root.join("crates").join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"rbit-{name}\"\nversion = \"0.3.0\"\n"),
            )
            .unwrap();
            std::fs::write(dir.join("src/lib.rs"), "fn main() {}\n").unwrap();
        }
        std::fs::create_dir_all(root.join("crates/empty")).unwrap();

        let found = discover(&root);
        assert_eq!(
            found.iter().map(|m| m.slug()).collect::<Vec<_>>(),
            vec!["rbit-a", "rbit-b"]
        );
        assert_eq!(found[0].lines, 1);
        assert_eq!(found[0].files, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vendored_and_first_party_deps_are_told_apart() {
        let module = Module {
            dir: PathBuf::from("/nonexistent"),
            manifest: parse_manifest(
                "[package]\nname = \"rbit-git\"\n\n[dependencies]\nrbit-core.workspace = true\ngix-utils = \"0.1\"\nserde.workspace = true\n",
            ),
            lines: 0,
            files: 0,
        };
        assert_eq!(module.first_party_deps(), vec!["rbit-core"]);
        assert_eq!(module.vendored_deps(), vec!["gix-utils"]);
    }

    #[test]
    fn a_module_that_is_not_a_member_is_missing_not_guessed() {
        let root = scratch("not-a-member");
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(members(&root).is_empty());
        assert!(discover(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_module_route_is_a_real_workspace_member() {
        // The registry resolves these by name; a name that does not exist would
        // be a 404 dressed up as a plugin.
        for module in modules() {
            assert!(!module.slug().is_empty());
            assert!(module.dir.join("Cargo.toml").is_file());
        }
    }
}
