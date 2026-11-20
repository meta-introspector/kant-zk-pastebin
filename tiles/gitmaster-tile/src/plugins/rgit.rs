//! rgit — the Rust-side git hosting, looked for rather than assumed.
//!
//! The forge on this host is called `rbit` (`rbit-server` ships the `rbit`
//! binary); `rgit` is what people call it. An earlier version of this plugin
//! only looked for a binary literally named `rgit`, found nothing, and said
//! `missing` while 52 MB of Rust git-forge source sat on disk in a paste. So
//! the lookup is now by project: a binary (`rgit` or `rbit`) if one is built,
//! otherwise the source workspace, which is a real finding with a version and a
//! crate count — not the same thing as absence.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};

pub struct Rgit;

/// Binary names that mean "the Rust forge", in the order worth trying.
pub const BINARY_NAMES: [&str; 2] = ["rgit", "rbit"];

/// Where cargo leaves a release binary: `target/`, or whatever `build-dir` in
/// the repository's own `.cargo/config.toml` redirected it to.
pub fn build_dirs(root: &Path) -> [PathBuf; 2] {
    [root.join("target/release"), root.join(".cargo-build/release")]
}

pub fn known_binaries() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("KANT_RGIT_BIN") {
        out.push(PathBuf::from(explicit));
    }
    for name in BINARY_NAMES {
        out.push(PathBuf::from(format!("/home/mdupont/bin/{name}")));
        out.push(PathBuf::from(format!("/usr/local/bin/{name}")));
        out.push(PathBuf::from(format!("/usr/bin/{name}")));
    }
    let sources = known_sources();
    for source in &sources {
        for dir in build_dirs(source) {
            for name in BINARY_NAMES {
                out.push(dir.join(name));
            }
        }
    }
    out
}

/// Source workspaces, the one from the paste included.
pub fn known_sources() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("KANT_RGIT_SRC") {
        out.push(PathBuf::from(explicit));
    }
    for path in [
        "/mnt/data3/kant/rgit/src-zip/rbit-main",
        "/mnt/data3/projects_real/rbit",
        "/mnt/data3/projects_real/rgit",
        "/mnt/data1/projects/rbit",
        "/home/mdupont/rbit",
        "/home/mdupont/rgit",
        "/mnt/data3/kant/rgit",
    ] {
        out.push(PathBuf::from(path));
    }
    out
}

/// The workspace version from `[workspace.package]`, without a TOML parser.
pub fn workspace_version(cargo_toml: &str) -> Option<String> {
    let mut in_section = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed == "[workspace.package]";
            continue;
        }
        if in_section {
            if let Some(rest) = trimmed.strip_prefix("version") {
                let rest = rest.trim_start().strip_prefix('=')?.trim();
                return Some(rest.trim_matches('"').to_string());
            }
        }
    }
    None
}

/// First-party crates in `crates/`: directories that carry a manifest.
pub fn crate_count(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root.join("crates")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.path().join("Cargo.toml").is_file())
        .count()
}

/// Crate names, so the page can say what kind of thing this is.
pub fn crate_names(root: &Path, cap: usize) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join("crates")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("Cargo.toml").is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names.truncate(cap);
    names
}

/// Processes whose name is one of `BINARY_NAMES`, read from `/proc`.
pub fn running_processes() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_string_lossy().parse().ok()?;
            let comm = std::fs::read_to_string(entry.path().join("comm")).ok()?;
            let comm = comm.trim();
            BINARY_NAMES.contains(&comm).then_some(pid)
        })
        .collect()
}

fn version_of(program: &Path) -> Option<String> {
    let output = Command::new("timeout")
        .arg("2")
        .arg(program)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// What a source tree looks like: version, crate count, whether it was built.
pub struct Source {
    pub path: PathBuf,
    pub version: Option<String>,
    pub crates: usize,
    pub names: Vec<String>,
    pub vendored: bool,
    pub lockfile: bool,
    pub built: Option<PathBuf>,
}

pub fn inspect_source(root: &Path) -> Option<Source> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    if !manifest.contains("rbit") && !manifest.contains("rgit") {
        return None;
    }
    let built = build_dirs(root)
        .iter()
        .flat_map(|dir| BINARY_NAMES.iter().map(move |name| dir.join(name)))
        .find(|p| p.is_file());
    Some(Source {
        path: root.to_path_buf(),
        version: workspace_version(&manifest),
        crates: crate_count(root),
        names: crate_names(root, 8),
        vendored: root.join("vendor/rust").is_dir(),
        lockfile: root.join("Cargo.lock").is_file(),
        built,
    })
}

impl Plugin for Rgit {
    fn id(&self) -> &'static str {
        "rgit"
    }

    fn title(&self) -> &'static str {
        "rgit (rbit)"
    }

    fn what(&self) -> &'static str {
        "the Rust git forge: a built binary, a measured source tree, or an honest absence"
    }

    fn probe(&self, _cx: &Ctx) -> Finding {
        let mut table = Table::new(&["searched", "state"]);
        let mut binaries: Vec<PathBuf> = known_binaries();
        for name in BINARY_NAMES {
            if let Some(path) = crate::plugins::pipelight::find_in_path(name) {
                binaries.push(path);
            }
        }

        let mut built: Option<(PathBuf, String)> = None;
        for binary in &binaries {
            let state = path_state(binary);
            table.push(vec![binary.display().to_string(), state.to_string()]);
            if state == "file" && built.is_none() {
                if let Some(version) = version_of(binary) {
                    built = Some((binary.clone(), version));
                }
            }
        }

        let mut source: Option<Source> = None;
        for candidate in known_sources() {
            match inspect_source(&candidate) {
                Some(found) => {
                    table.push(vec![
                        format!("{} (source)", candidate.display()),
                        format!("{} crates", found.crates),
                    ]);
                    if source.is_none() {
                        source = Some(found);
                    }
                }
                None => {
                    // Only mention misses for the one path that is expected to
                    // exist, or the table becomes a list of guesses.
                    if candidate.starts_with("/mnt/data3/kant/rgit/src-zip") {
                        table.push(vec![
                            candidate.display().to_string(),
                            path_state(&candidate).to_string(),
                        ]);
                    }
                }
            }
        }

        let processes = running_processes();
        if let Some((path, version)) = built {
            let mut finding =
                Finding::new(Status::Up, format!("{version} at {}", path.display()))
                    .fact("binary", path.display().to_string())
                    .fact("processes", processes.len().to_string())
                    .table(table.clone())
                    .note("a binary that answers --version is built; it is not proof that it serves git");
            if let Some(src) = &source {
                finding = finding
                    .fact("source", src.path.display().to_string())
                    .fact(
                        "workspace version",
                        src.version.clone().unwrap_or_else(|| "unknown".into()),
                    )
                    .fact("first-party crates", src.crates.to_string());
            }
            return finding;
        }

        match source {
            Some(src) => {
                let version = src.version.clone().unwrap_or_else(|| "unknown".into());
                let mut finding = Finding::new(
                    Status::Degraded,
                    format!(
                        "rbit {version} source present ({} crates), no built binary",
                        src.crates
                    ),
                )
                .fact("source", src.path.display().to_string())
                .fact("workspace version", version)
                .fact("first-party crates", src.crates.to_string())
                .fact("lockfile", if src.lockfile { "yes" } else { "no" }.to_string())
                .fact("vendored deps", if src.vendored { "yes" } else { "no" }.to_string())
                .fact("processes", processes.len().to_string())
                .table(table)
                .note(
                    "degraded, not up: source is not a service. Build `rbit-server` or set KANT_RGIT_BIN to measure it",
                );
                if let Some(path) = src.built {
                    finding = finding.fact("built binary", path.display().to_string());
                }
                if !src.names.is_empty() {
                    finding = finding.fact("crates", src.names.join(", "));
                }
                finding
            }
            None => {
                let git = version_of(Path::new("/usr/bin/git"))
                    .or_else(|| version_of(Path::new("/usr/local/bin/git")))
                    .unwrap_or_else(|| "git --version failed".to_string());
                Finding::new(
                    Status::Missing,
                    "no rgit or rbit on this host — the mirrors are read by plain git",
                )
                .fact("searched", binaries.len().to_string())
                .fact("git", git)
                .fact("processes", processes.len().to_string())
                .table(table)
                .note(
                    "missing is the finding: nothing here should be reported as rgit-backed until it is installed",
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gmt-rgit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn the_workspace_version_comes_from_its_own_section() {
        let manifest = "[package]\nversion = \"9.9.9\"\n\n[workspace.package]\nversion = \"0.3.0\"\nedition = \"2024\"\n";
        assert_eq!(workspace_version(manifest).as_deref(), Some("0.3.0"));
        assert_eq!(workspace_version("[package]\nname = \"x\"\n"), None);
    }

    #[test]
    fn crates_are_counted_only_when_they_carry_a_manifest() {
        let root = scratch("crates");
        for name in ["rbit-core", "rbit-git"] {
            std::fs::create_dir_all(root.join("crates").join(name)).unwrap();
            std::fs::write(root.join("crates").join(name).join("Cargo.toml"), "[package]\n").unwrap();
        }
        std::fs::create_dir_all(root.join("crates/not-a-crate")).unwrap();
        assert_eq!(crate_count(&root), 2);
        assert_eq!(crate_names(&root, 8), vec!["rbit-core", "rbit-git"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_tree_is_not_a_source() {
        let root = scratch("empty");
        assert!(inspect_source(&root).is_none());
        assert_eq!(crate_count(&root), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_non_rbit_manifest_is_not_a_source() {
        let root = scratch("not-rbit");
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(inspect_source(&root).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inspecting_a_real_workspace_reads_version_and_crates() {
        let root = scratch("workspace");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/rbit-server\"]\n\n[workspace.package]\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("crates/rbit-server")).unwrap();
        std::fs::write(root.join("crates/rbit-server/Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();

        let source = inspect_source(&root).expect("workspace");
        assert_eq!(source.version.as_deref(), Some("0.3.0"));
        assert_eq!(source.crates, 1);
        assert!(source.lockfile);
        assert!(source.built.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
