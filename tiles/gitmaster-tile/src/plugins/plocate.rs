//! plocate — the filesystem index, as the tile's search plugin.
//!
//! The index is `root:plocate 0640` and the unit carries
//! `SupplementaryGroups=plocate`, so the tile can query it where a shell user
//! cannot. That asymmetry is worth reporting: "Permission denied" here means the
//! process, not the file, is wrong.

use std::process::Command;

use crate::plugin::{Ctx, Finding, Plugin, Status, Table};

pub struct Plocate;

/// Newer plocate builds print statistics; this one (1.1.15) has no such flag,
/// so the tile reads the database's own size and asks a term to prove access.
/// Kept for the builds that do support it: the "Indexed N files, M names" line.
pub fn parse_index_stats(text: &str) -> (Option<u64>, Option<u64>) {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.trim_start().starts_with("indexed") {
            continue;
        }
        // plocate groups digits with commas: "2,343,912 files" is one number.
        let plain: String = line.chars().filter(|c| *c != ',').collect();
        let numbers: Vec<u64> = plain
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        return (
            numbers.first().copied(),
            numbers.get(1).copied(),
        );
    }
    (None, None)
}

fn version() -> Option<String> {
    let output = Command::new("plocate").arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().next().map(|l| l.trim().to_string())
}

fn run(args: &[&str]) -> Result<String, String> {
    let output = Command::new("plocate")
        .args(args)
        .output()
        .map_err(|e| format!("plocate could not be run: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "plocate {} -> {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// A search, for the tile's `/plugins/plocate?q=` path.
pub fn search(term: &str, limit: usize) -> Result<(usize, Vec<String>), String> {
    let count = run(&["-c", term])?;
    let total: usize = count.trim().parse().unwrap_or(0);
    let listing = run(&["-i", "-l", "200", "--", term])?;
    let hits: Vec<String> = listing
        .lines()
        .take(limit)
        .map(|l| l.to_string())
        .collect();
    Ok((total, hits))
}

impl Plugin for Plocate {
    fn id(&self) -> &'static str {
        "plocate"
    }

    fn title(&self) -> &'static str {
        "plocate"
    }

    fn what(&self) -> &'static str {
        "the filesystem index: what it holds, and whether this process may read it"
    }

    fn probe(&self, _cx: &Ctx) -> Finding {
        let mut table = Table::new(&["query", "count"]);

        // Querying is the only honest accessibility test: the database is
        // `root:plocate 0640`, so existence says nothing about permission.
        let probe_count = match run(&["-c", "nginx"]) {
            Ok(count) => count.trim().to_string(),
            Err(e) => {
                return Finding::new(Status::Missing, "the plocate index is not queryable here")
                    .fact("error", e)
                    .note("the unit needs SupplementaryGroups=plocate; without it the database is not readable")
            }
        };
        let db_bytes: Option<u64> =
            std::fs::metadata("/var/lib/plocate/plocate.db").ok().map(|m| m.len());

        for term in ["nginx", "pipelight", "gitplan", "harbormaster"] {
            match run(&["-c", term]) {
                Ok(count) => table.push(vec![term.to_string(), count.trim().to_string()]),
                Err(e) => table.push(vec![term.to_string(), format!("error: {e}")]),
            }
        }

        let size_mb = db_bytes.map(|bytes| bytes as f64 / 1_048_576.0);

        Finding::new(
            Status::Up,
            format!(
                "index answers (nginx: {}); database {}",
                probe_count,
                size_mb
                    .map(|mb| format!("{mb:.0} MiB"))
                    .unwrap_or_else(|| "size unknown".into()),
            ),
        )
        .fact("database bytes", db_bytes.map(|b| b.to_string()).unwrap_or_else(|| "?".into()))
        .fact("plocate version", version().unwrap_or_else(|| "?".into()))
        .table(table)
        .note("a count is not a hit list: counts come from plocate -c, paths only on ?q=")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_stats_take_the_indexed_line() {
        let text = "Database /var/lib/plocate/plocate.db:\nIndexed 2,343,912 files, 8,221,004 names\n";
        assert_eq!(parse_index_stats(text), (Some(2_343_912), Some(8_221_004)));
    }

    #[test]
    fn stats_without_the_line_are_none_not_zero() {
        assert_eq!(parse_index_stats("nothing here"), (None, None));
    }
}
