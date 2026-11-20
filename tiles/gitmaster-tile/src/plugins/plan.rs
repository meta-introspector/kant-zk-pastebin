//! plan — gitplan.org itself, read as the policy the office measures against.
//!
//! The file lives in the dotagents repo and is the source of the five server
//! properties. This plugin does not paraphrase it: it parses the headings and
//! the numbered policy list so the tile shows the plan's own words, and reports
//! the file's state so a moved or missing plan is visible rather than assumed.

use std::path::Path;

use crate::plugin::{path_state, Ctx, Fact, Finding, Plugin, Status, Table};

pub struct Plan;

#[derive(Debug, PartialEq, Eq)]
pub struct Section {
    pub level: usize,
    pub title: String,
}

/// Org headings: `*` repeated, then a space, then the title. `#+TITLE:` is the
/// document title, not a heading.
pub fn parse_sections(text: &str) -> Vec<Section> {
    let mut out = Vec::new();
    for line in text.lines() {
        if !line.starts_with('*') {
            continue;
        }
        let level = line.chars().take_while(|c| *c == '*').count();
        let rest = line[level..].trim();
        if rest.is_empty() {
            continue;
        }
        out.push(Section {
            level,
            title: rest.to_string(),
        });
    }
    out
}

pub fn parse_title(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("#+TITLE:"))
        .map(|t| t.trim().to_string())
}

/// The numbered list under a heading, as `(number, text)`.
pub fn numbered_items(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let mut chars = trimmed.chars();
        let digits: String = chars.by_ref().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let rest = &trimmed[digits.len()..];
        let rest = match rest.strip_prefix('.') {
            Some(r) => r.trim(),
            None => continue,
        };
        if rest.is_empty() {
            continue;
        }
        out.push((digits, rest.to_string()));
    }
    out
}

/// The five properties: numbered items whose text is upper-case policy.
pub fn five_properties(text: &str) -> Vec<String> {
    numbered_items(text)
        .into_iter()
        .filter(|(_, text)| {
            let first = text.split_whitespace().next().unwrap_or("");
            // "HAS A FORGEJO PROJECT" is a three-letter property, so the bar is
            // two characters, not four.
            first.len() >= 2
                && first
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c == '-' || c == '_')
        })
        .map(|(n, text)| format!("{n}. {text}"))
        .collect()
}

fn facts_for(path: &Path, text: &str) -> Vec<Fact> {
    let sections = parse_sections(text);
    vec![
        Fact::new("path", path.display().to_string()),
        Fact::new("state", path_state(path)),
        Fact::new("lines", text.lines().count().to_string()),
        Fact::new("sections", sections.len().to_string()),
        Fact::new(
            "title",
            parse_title(text).unwrap_or_else(|| "(no #+TITLE:)".to_string()),
        ),
    ]
}

impl Plugin for Plan {
    fn id(&self) -> &'static str {
        "plan"
    }

    fn title(&self) -> &'static str {
        "gitplan.org"
    }

    fn what(&self) -> &'static str {
        "the policy: five server properties, the mirror rule, the open decisions"
    }

    fn probe(&self, cx: &Ctx) -> Finding {
        let path = &cx.plan_path;
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                return Finding::new(
                    Status::Missing,
                    format!("the plan is not readable at {}", path.display()),
                )
                .fact("path", path.display().to_string())
                .fact("error", e.to_string())
                .note("the office measures against gitplan.org; without it the properties are the tile's own, not the plan's")
            }
        };

        let sections = parse_sections(&text);
        let properties = five_properties(&text);

        let mut table = Table::new(&["level", "section"]);
        for section in sections.iter().take(40) {
            table.push(vec![section.level.to_string(), section.title.clone()]);
        }

        let status = if properties.len() >= 5 {
            Status::Up
        } else {
            Status::Degraded
        };
        let mut finding = Finding::new(
            status,
            format!(
                "{} sections, {} numbered policy properties",
                sections.len(),
                properties.len()
            ),
        );
        for fact in facts_for(path, &text) {
            finding = finding.fact(fact.key, fact.value);
        }
        finding
            .fact("properties", properties.join(" | "))
            .table(table)
            .note("parsed at request time; the plan is a file in the dotagents repo")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "#+TITLE: gitplan — build, deploy and serve policy\n\n* Principles\n\n  1. Everything is built from git, with nix, against nora.\n\n* THE SERVER POLICY — every systemd service should carry five properties\n\n  1. BUILT VIA PIPELIGHT — the owning repo has a pipelight.toml.\n  2. HAS A FORGEJO PROJECT — the code lives in a mdupont/* repo.\n\n** Measured baseline\n\n| Property | Coverage |\n";

    #[test]
    fn headings_are_parsed_with_levels() {
        let sections = parse_sections(SAMPLE);
        assert_eq!(sections[0].level, 1);
        assert_eq!(sections[0].title, "Principles");
        assert_eq!(sections[2].level, 2);
        assert_eq!(sections[2].title, "Measured baseline");
        // A '#+TITLE:' line is not a heading.
        assert!(sections.iter().all(|s| !s.title.contains("build, deploy")));
    }

    #[test]
    fn five_properties_keeps_only_the_policy_items() {
        let props = five_properties(SAMPLE);
        assert_eq!(props.len(), 2, "got {props:?}");
        assert!(props[0].starts_with("1. BUILT VIA PIPELIGHT"));
        // The lower-case principle is not a property.
        assert!(props.iter().all(|p| !p.contains("Everything is built")));
    }

    #[test]
    fn title_is_read_and_absent_cleanly() {
        assert_eq!(
            parse_title(SAMPLE).unwrap(),
            "gitplan — build, deploy and serve policy"
        );
        assert_eq!(parse_title("no title here"), None);
    }
}
