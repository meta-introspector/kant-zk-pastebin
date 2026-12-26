//! manifest — just enough TOML to read a Cargo manifest without guessing.
//!
//! The tile needs four things from a manifest: which tables hold dependencies,
//! whether a dependency is a registry version, a path inside the workspace, or a
//! path into `vendor/`, and — for the root — the member list and the
//! `[patch.crates-io]` entries that pin a vendored module. Pulling a TOML crate
//! in for that would cost more build time than the parse is worth, so this reads
//! the subset rbit actually writes and refuses to invent the rest: a value it
//! cannot classify becomes `Unknown`, which the ledger reports instead of
//! counting as vendored.

use std::collections::BTreeMap;

/// A parsed manifest: table path → key → raw value text (a quoted string, an
/// inline table, or a bare token). `[[bin]]` headers become `bin#0`, `bin#1`, so
/// a crate with several binaries does not overwrite its own entries.
#[derive(Debug, Default, Clone)]
pub struct Manifest {
    pub tables: BTreeMap<String, BTreeMap<String, String>>,
}

/// How a dependency is satisfied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spec {
    /// `{ path = "..." }` — a directory, so who owns it decides everything.
    Path(String),
    /// `{ workspace = true }` — resolved against `[workspace.dependencies]`.
    Workspace,
    /// A registry requirement, with the version text if one was written.
    Registry(String),
    /// The value could not be read as any of the above.
    Unknown(String),
}

impl Spec {
    pub fn parse(value: &str) -> Spec {
        let value = value.trim();
        if value.starts_with('{') {
            if let Some(path) = field(value, "path") {
                return Spec::Path(path);
            }
            if field(value, "workspace").as_deref() == Some("true") {
                return Spec::Workspace;
            }
            if value.contains("workspace") {
                // `workspace = false` is not inheritance, but an unreadable
                // inline table should not quietly become a registry crate.
                if !value.contains("workspace = false") && !value.contains("workspace=false") {
                    return Spec::Unknown(value.to_string());
                }
            }
            return Spec::Registry(field(value, "version").unwrap_or_default());
        }
        if let Some(stripped) = value.strip_prefix('"') {
            return Spec::Registry(stripped.trim_end_matches('"').to_string());
        }
        if value.is_empty() {
            return Spec::Unknown(value.to_string());
        }
        Spec::Registry(value.to_string())
    }

    /// The crate this dependency names, which a rename (`package = "x"`) can
    /// separate from the key it is written under.
    pub fn package(value: &str, key: &str) -> String {
        field(value, "package").unwrap_or_else(|| key.to_string())
    }
}

impl Manifest {
    pub fn parse(text: &str) -> Self {
        let mut tables: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current = String::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut pending_key: Option<String> = None;
        let mut pending_value = String::new();

        for raw in text.lines() {
            let line = strip_comment(raw);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(key) = &pending_key {
                pending_value.push('\n');
                pending_value.push_str(line);
                if balanced(&pending_value) {
                    insert(&mut tables, &current, key.clone(), pending_value.trim().to_string());
                    pending_key = None;
                    pending_value.clear();
                }
                continue;
            }

            if line.starts_with("[[") && line.ends_with("]]") {
                let name = line[2..line.len() - 2].trim().to_string();
                let index = counts.entry(name.clone()).or_insert(0);
                current = format!("{name}#{index}");
                *index += 1;
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                current = line[1..line.len() - 1].trim().to_string();
                continue;
            }

            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_string();
            let value = value.trim().to_string();
            if balanced(&value) {
                insert(&mut tables, &current, key, value);
            } else {
                pending_key = Some(key);
                pending_value = value;
            }
        }

        Manifest { tables }
    }

    pub fn get(&self, table: &str, key: &str) -> Option<&str> {
        self.tables
            .get(table)
            .and_then(|entries| entries.get(key))
            .map(|value| value.as_str())
    }

    pub fn table(&self, table: &str) -> Option<&BTreeMap<String, String>> {
        self.tables.get(table)
    }

    /// Every dependency table: `dependencies`, `dev-dependencies`,
    /// `build-dependencies`, and the `[target.'cfg(...)'.dependencies]` forms.
    pub fn dependency_tables(&self) -> Vec<(&String, &BTreeMap<String, String>)> {
        self.tables
            .iter()
            .filter(|(name, _)| {
                name.ends_with("dependencies")
                    || name.contains(".dependencies")
                    || name.ends_with("build-dependencies")
            })
            .collect()
    }

    /// The strings in an array value such as `members = ["crates/a", ...]`.
    pub fn array(&self, table: &str, key: &str) -> Vec<String> {
        let Some(value) = self.get(table, key) else {
            return Vec::new();
        };
        value
            .split('"')
            .enumerate()
            .filter(|(index, _)| index % 2 == 1)
            .map(|(_, piece)| piece.trim().to_string())
            .filter(|piece| !piece.is_empty())
            .collect()
    }
}

/// Store one entry, expanding the dotted keys Cargo allows
/// (`serde_json.workspace = true`) into the inline table they mean, and merging
/// a second dotted field (`foo.version = "1"` after `foo.features = [...]`)
/// instead of letting the last line win.
fn insert(
    tables: &mut BTreeMap<String, BTreeMap<String, String>>,
    table: &str,
    key: String,
    value: String,
) {
    let dotted = key.rsplit_once('.').filter(|(name, field)| {
        !name.is_empty() && is_dependency_table(table) && field.chars().all(|c| c.is_ascii_lowercase() || c == '_')
    });
    let Some((name, field)) = dotted else {
        tables.entry(table.to_string()).or_default().insert(key, value);
        return;
    };

    let entries = tables.entry(table.to_string()).or_default();
    let expanded = format!("{field} = {value}");
    match entries.get_mut(name) {
        Some(existing) if existing.trim_start().starts_with('{') => {
            let inner = existing.trim().trim_start_matches('{').trim_end_matches('}').trim();
            let joined = if inner.is_empty() {
                format!("{{ {expanded} }}")
            } else {
                format!("{{ {inner}, {expanded} }}")
            };
            *existing = joined;
        }
        _ => {
            entries.insert(name.to_string(), format!("{{ {expanded} }}"));
        }
    }
}

fn is_dependency_table(table: &str) -> bool {
    table.ends_with("dependencies")
}

/// Read `key = "value"` or `key = bare` from an inline table.
fn field(table: &str, key: &str) -> Option<String> {
    let bytes = table.as_bytes();
    let mut from = 0;
    while let Some(offset) = table[from..].find(key) {
        let start = from + offset;
        let end = start + key.len();
        let boundary = start == 0
            || !matches!(bytes[start - 1] as char, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-');
        let trailing = table[end..].trim_start();
        if boundary {
            if let Some(rest) = trailing.strip_prefix('=') {
                let rest = rest.trim_start();
                if let Some(quoted) = rest.strip_prefix('"') {
                    if let Some(close) = quoted.find('"') {
                        return Some(quoted[..close].to_string());
                    }
                }
                let bare: String = rest
                    .chars()
                    .take_while(|c| !matches!(c, ',' | '}' | ']'))
                    .collect();
                let bare = bare.trim();
                if !bare.is_empty() {
                    return Some(bare.to_string());
                }
            }
        }
        from = end;
    }
    None
}

/// Drop a `#` comment that is not inside a string.
fn strip_comment(line: &str) -> String {
    let mut in_string = false;
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '"' => {
                in_string = !in_string;
                out.push(c);
            }
            '#' if !in_string => break,
            _ => out.push(c),
        }
    }
    out
}

/// Whether every bracket opened in the text has been closed.
fn balanced(text: &str) -> bool {
    let mut depth: i32 = 0;
    let mut in_string = false;
    for c in text.chars() {
        match c {
            '"' => in_string = !in_string,
            '[' | '{' if !in_string => depth += 1,
            ']' | '}' if !in_string => depth -= 1,
            _ => {}
        }
    }
    depth <= 0 && !in_string
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dependency_is_classified_by_what_it_names() {
        assert_eq!(
            Spec::parse(r#"{ path = "vendor/rust/gix-utils" }"#),
            Spec::Path("vendor/rust/gix-utils".to_string())
        );
        assert_eq!(Spec::parse("{ workspace = true, features = [\"json\"] }"), Spec::Workspace);
        assert_eq!(Spec::parse("1.53"), Spec::Registry("1.53".to_string()));
        assert_eq!(
            Spec::parse(r#"{ version = "0.8", features = ["macros"] }"#),
            Spec::Registry("0.8".to_string())
        );
    }

    #[test]
    fn a_rename_names_the_crate_not_the_key() {
        assert_eq!(
            Spec::package(r#"{ package = "real-name", version = "1" }"#, "alias"),
            "real-name"
        );
        assert_eq!(Spec::package("1.0", "plain"), "plain");
    }

    #[test]
    fn a_workspace_member_list_spans_lines() {
        let manifest = Manifest::parse(
            "[workspace]\nmembers = [\n    \"crates/a\",\n    \"crates/b\",\n]\nexclude = [\"vendor/rust/x\"]\n",
        );
        assert_eq!(manifest.array("workspace", "members"), vec!["crates/a", "crates/b"]);
        assert_eq!(manifest.array("workspace", "exclude"), vec!["vendor/rust/x"]);
    }

    #[test]
    fn comments_and_renamed_tables_do_not_become_dependencies() {
        let manifest = Manifest::parse(
            "[dependencies]\n# a comment\nserde = { version = \"1\", features = [\"derive\"] } # trailing\n\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
        );
        let names: Vec<&str> = manifest
            .dependency_tables()
            .iter()
            .flat_map(|(_, entries)| entries.keys().map(|key| key.as_str()))
            .collect();
        assert!(names.contains(&"serde"));
        assert!(names.contains(&"libc"));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn a_dotted_key_is_the_field_it_names() {
        // rbit writes `serde_json.workspace = true`; reading that key whole made
        // every inherited dependency a crate called "serde_json.workspace".
        let manifest = Manifest::parse(
            "[dependencies]\nserde_json.workspace = true\ntokio = { workspace = true, features = [\"rt\"] }\n",
        );
        assert_eq!(
            Spec::parse(manifest.get("dependencies", "serde_json").unwrap()),
            Spec::Workspace
        );
        assert_eq!(
            Spec::parse(manifest.get("dependencies", "tokio").unwrap()),
            Spec::Workspace
        );
        assert!(manifest.get("dependencies", "serde_json.workspace").is_none());
    }

    #[test]
    fn two_binaries_do_not_overwrite_each_other() {
        let manifest = Manifest::parse("[[bin]]\nname = \"rbit\"\npath = \"src/main.rs\"\n\n[[bin]]\nname = \"rbit-admin\"\n");
        // Values are kept as written; the reader strips quotes, so the raw
        // text is what a second `[[bin]]` must not overwrite.
        assert_eq!(manifest.get("bin#0", "name"), Some("\"rbit\""));
        assert_eq!(manifest.get("bin#1", "name"), Some("\"rbit-admin\""));
    }
}
