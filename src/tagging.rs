// Tagging - Auto-tagging, content analysis, and text utilities
use std::collections::HashMap;
use once_cell::sync::Lazy;
use regex_lite::Regex;

/// Regex for matching IPFS CIDv0 (Qm...) and CIDv1 (bafy...) in text
pub static CID_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?:Qm|baf[ya][^ ]{44})").unwrap());

/// Extract IPFS CIDs from text content
pub fn extract_cids(content: &str) -> Vec<String> {
    let mut cids = Vec::new();
    for cap in CID_REGEX.captures_iter(content) {
        if let Some(m) = cap.get(0) {
            cids.push(m.as_str().to_string());
        }
    }
    cids
}

/// Check if a CID is potentially dangerous based on known patterns
pub fn is_cid_dangerous(cid: &str) -> bool {
    // Check for known malicious patterns in CID structure
    let dangerous_prefixes = ["bafybeiem", "bafybeian", "bafybeibm"];
    for prefix in &dangerous_prefixes {
        if cid.starts_with(prefix) {
            return true;
        }
    }
    // Check for short CIDs (likely invalid)
    if cid.len() < 46 {
        return true;
    }
    false
}

/// Auto-detect and auto-tag CIDs in content, returning HTML links for safe CIDs
pub fn auto_link_cids(content: &str, base_path: &str) -> String {
    let cids = extract_cids(content);
    let mut result = content.to_string();
    let mut cid_tags = Vec::new();
    
    for cid in &cids {
        if is_cid_dangerous(cid) {
            cid_tags.push(format!("<span class=\"cid-danger\">{}</span>", cid));
        } else {
            let short = cid.get(..16).unwrap_or(cid);
            let link = format!("<a href=\"{}/ipfs/{}\" target=\"_blank\" class=\"cid-link\">{}</a>", 
                base_path.trim_end_matches('/'), cid, short);
            cid_tags.push(link);
            // Also add as a tag
            let tag = format!("cid:{}", short);
            // We don't auto-add to keywords to avoid clutter, but we could
        }
    }
    
    // Replace CIDs in original content with linked versions
    // Simple approach: replace each CID occurrence
    for cid in &cids {
        if !is_cid_dangerous(cid) {
            let short = cid.get(..16).unwrap_or(cid);
            let replacement = format!("<a href=\"{}/ipfs/{}\" target=\"_blank\" class=\"cid-link\">{}</a>", 
                base_path.trim_end_matches('/'), cid, short);
            result = result.replace(cid, &replacement);
        }
    }
    
    result
}

pub fn slugify(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>()
        .split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// Longest slug kept in a spool filename.
///
/// The filename doubles as the paste id and as a URL path segment, and titles
/// are unbounded (an HTML `<title>` can be a whole sentence). Keep the head of
/// the slug, which is the part that carries meaning; the CID token in the name
/// is what actually identifies the paste.
pub const MAX_SLUG_BYTES: usize = 48;

pub fn bounded_slug(slug: &str) -> String {
    if slug.len() <= MAX_SLUG_BYTES {
        return slug.to_string();
    }
    let mut end = MAX_SLUG_BYTES;
    while end > 0 && !slug.is_char_boundary(end) {
        end -= 1;
    }
    slug[..end].trim_end_matches('_').to_string()
}

pub fn extract_ngrams(text: &str, n: usize, top: usize) -> Vec<(String, usize)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for i in 0..words.len().saturating_sub(n - 1) {
        let ngram = words[i..i + n].join(" ").to_lowercase();
        *counts.entry(ngram).or_insert(0) += 1;
    }
    let mut ngrams: Vec<(String, usize)> = counts.into_iter().collect();
    ngrams.sort_by(|a, b| b.1.cmp(&a.1));
    ngrams.truncate(top);
    ngrams
}

pub fn auto_tag(content: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let lower = content.to_lowercase();

    if lower.contains("<html") || lower.contains("<!doctype") {
        tags.push("html".to_string());
        if let Some(title) = extract_html_title(content) {
            tags.push(format!("title:{}", title));
        }
        for meta in extract_html_meta(content) {
            tags.push(format!("meta:{}", meta));
        }
    }

    if lower.contains("rust") || lower.contains("cargo") {
        tags.push("rust".to_string());
    }
    if lower.contains("python") || lower.contains("pip") {
        tags.push("python".to_string());
    }
    if lower.contains("javascript") || lower.contains("npm") {
        tags.push("javascript".to_string());
    }
    if lower.contains("fn ") || lower.contains("impl ") {
        tags.push("code".to_string());
    }
    if lower.contains("error") || lower.contains("exception") {
        tags.push("error".to_string());
    }
    if lower.contains("todo") || lower.contains("fixme") {
        tags.push("todo".to_string());
    }
    if lower.contains("http") || lower.contains("api") {
        tags.push("api".to_string());
    }
    if lower.contains("docker") || lower.contains("kubernetes") {
        tags.push("devops".to_string());
    }
    if lower.contains("http://") || lower.contains("https://") {
        tags.push("url".to_string());
    }

    if lower.contains("github.com") || lower.contains("gitlab.com") || lower.contains("git@") {
        tags.push("git".to_string());
        for line in content.lines() {
            if let Some(repo) = extract_repo_name(line) {
                tags.push(format!("repo:{}", repo));
            }
        }
    }

    tags
}

pub fn extract_html_title(html: &str) -> Option<String> {
    let start = html.find("<title>")?;
    let end = html[start..].find("</title>")?;
    Some(html[start + 7..start + end].trim().to_string())
}

pub fn extract_html_meta(html: &str) -> Vec<String> {
    let mut metas = Vec::new();
    for line in html.lines() {
        if line.contains("<meta") && line.contains("name=") && line.contains("content=") {
            if let Some(name) = extract_attr(line, "name") {
                if let Some(content) = extract_attr(line, "content") {
                    metas.push(format!("{}:{}", name, content));
                }
            }
        }
    }
    metas
}

fn extract_attr(line: &str, attr: &str) -> Option<String> {
    let pattern = format!("{}=\"", attr);
    let start = line.find(&pattern)? + pattern.len();
    let end = line[start..].find('"')?;
    Some(line[start..start + end].to_string())
}

fn extract_repo_name(line: &str) -> Option<String> {
    if let Some(start) = line
        .find("github.com/")
        .or_else(|| line.find("gitlab.com/"))
    {
        let after = &line[start..];
        let parts: Vec<&str> = after.split('/').collect();
        if parts.len() >= 3 {
            return Some(format!(
                "{}/{}",
                parts[1],
                parts[2].split_whitespace().next()?
            ));
        }
    }
    if let Some(start) = line.find("git@") {
        let after = &line[start..];
        if let Some(colon_pos) = after.find(':') {
            let repo_part = &after[colon_pos + 1..];
            let repo = repo_part
                .split_whitespace()
                .next()?
                .trim_end_matches(".git");
            return Some(repo.to_string());
        }
    }
    None
}

pub fn auto_describe(content: &str) -> String {
    let lines: Vec<&str> = content.lines().take(3).collect();
    let preview = lines.join(" ").chars().take(100).collect::<String>();
    if preview.len() < content.len() {
        format!("{}...", preview)
    } else {
        preview
    }
}

pub fn extract_html_text(html: &str) -> String {
    let mut text = String::new();
    let mut chars = html.chars().peekable();
    let mut skip_until_close = false;

    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for c in chars.by_ref() {
                tag.push(c);
                if c == '>' {
                    break;
                }
            }
            let lower = tag.to_lowercase();
            if lower.starts_with("script") || lower.starts_with("style") {
                skip_until_close = true;
            } else if lower.starts_with("/script") || lower.starts_with("/style") {
                skip_until_close = false;
            } else if !skip_until_close {
                if tag == "br" || tag == "br/" || tag == "br /" {
                    text.push('\n');
                } else if tag == "p" || tag == "/p" || tag == "div" || tag == "/div" {
                    text.push('\n');
                }
            }
        } else if !skip_until_close {
            text.push(ch);
        }
    }

    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
