//! Per-task detail notes live in the vault (`work/roadmap-details/rN.md`),
//! lazily created. Humans write/read them; agents never auto-write results
//! there (run comments stay in the sidecar DB).

use crate::error::{RoadError, RoadResult};
use crate::obsidian::Gateway;
use crate::paths::detail_path;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The one detail-note section whose body is inlined into a run prompt. Only
/// this exact level-2 heading is recognized; everything else in the note stays
/// out of the prompt.
pub const DESCRIPTION_HEADING: &str = "## Description";
const PLACEHOLDER: &str = "<!-- Human-written task description. Only this section is sent to a dispatched agent; roadboard never writes results here. -->";
const OLD_PLACEHOLDER: &str = "<!-- Human-written task description/notes. roadboard never writes this file; run records live in the sidecar. -->";

pub(crate) fn revision(content: Option<&str>) -> String {
    match content {
        Some(text) => format!("{:x}", Sha256::digest(text.as_bytes())),
        None => "missing".into(),
    }
}

fn note_parts(text: &str) -> RoadResult<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let Some(opening) = lines.next().filter(|line| line.trim_end() == "---") else {
        return Ok(("", text));
    };
    let mut offset = opening.len();
    for line in lines {
        offset += line.len();
        if line.trim_end() == "---" {
            let rest = &text[offset..];
            if rest.starts_with("# ") {
                offset += rest.split_inclusive('\n').next().unwrap().len();
                let rest = &text[offset..];
                offset += rest.len() - rest.trim_start_matches(['\n', '\r']).len();
            }
            return Ok(text.split_at(offset));
        }
    }
    Err(RoadError::other(
        "Unclosed note frontmatter. Repair it in Obsidian.",
    ))
}

pub(crate) fn editable_body(text: &str) -> RoadResult<String> {
    let (_, body) = note_parts(text)?;
    let body = body.replace("\r\n", "\n");
    if body.trim() == OLD_PLACEHOLDER
        || body
            .trim()
            .strip_prefix(DESCRIPTION_HEADING)
            .is_some_and(|rest| rest.trim() == PLACEHOLDER)
    {
        return Ok(String::new());
    }
    Ok(body)
}

pub(crate) fn save_body(
    gateway: &Gateway,
    roadmap: &Path,
    id: &str,
    title: &str,
    expected: &str,
    body: &str,
) -> RoadResult<String> {
    let rel = rel_path(roadmap, id)?;
    let path = gateway.vault_root.join(&rel);
    let existing = match std::fs::read_to_string(&path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if revision(existing.as_deref()) != expected {
        return Err(RoadError::Stale("note changed since opening".into()));
    }
    let create = existing.is_none();
    let original = existing.unwrap_or_else(|| initial_content(id, title));
    let (header, _) = note_parts(&original)?;
    if header.is_empty()
        && body
            .lines()
            .next()
            .is_some_and(|line| line.trim_end() == "---")
    {
        return Err(RoadError::other("Edit frontmatter in Obsidian."));
    }
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut updated = header.to_owned();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push_str(newline);
    }
    updated.push_str(&body.replace("\r\n", "\n").replace('\n', newline));
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push_str(newline);
    }
    if create {
        gateway.ensure_detail(&rel, &updated)?;
    } else {
        gateway.write_detail(&rel, &original, &updated)?;
    }
    if std::fs::read_to_string(&path)? != updated {
        return Err(RoadError::Stale("could not verify the saved note".into()));
    }
    Ok(updated)
}

/// Extract the body under [`DESCRIPTION_HEADING`]. Fence-aware: a `##` line
/// inside a ``` code block is never treated as a heading. The section ends at
/// the next ATX heading (any level) or EOF. Returns None when the heading is
/// absent or its body is blank.
pub fn extract_description(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let start = find_description_heading(&lines)?;
    let end = section_end(&lines, start);
    let raw = lines[start + 1..end].join("\n");
    // A section holding only the template's HTML-comment placeholder is empty.
    let body = strip_html_comments(&raw).trim().to_string();
    if body.is_empty() {
        None
    } else {
        // Preserve the author's verbatim text (comments and all), trimmed.
        Some(raw.trim().to_string())
    }
}

/// Remove `<!-- ... -->` blocks (including across newlines) so a comment-only
/// section can be recognized as empty.
fn strip_html_comments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with("<!--") {
            if let Some(rel) = s[i + 4..].find("-->") {
                i += 4 + rel + 3;
                continue;
            }
            // Unterminated comment: drop the rest.
            break;
        }
        out.push(s[i..].chars().next().unwrap());
        i += s[i..].chars().next().unwrap().len_utf8();
    }
    out
}

/// Read a detail note from disk and extract its description. Any I/O failure or
/// missing section yields None (dispatch simply omits the section).
pub fn read_description(abs: &Path) -> Option<String> {
    let text = std::fs::read_to_string(abs).ok()?;
    extract_description(&text)
}

/// Index of the exact `## Description` heading line outside code fences.
fn find_description_heading(lines: &[&str]) -> Option<usize> {
    let mut in_fence = false;
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && is_description_heading(line) {
            return Some(i);
        }
    }
    None
}

fn is_description_heading(line: &str) -> bool {
    let t = line.trim_start();
    // Exactly two hashes: `### Description` is a different heading, not this one.
    t.starts_with("## ")
        && !t.starts_with("###")
        && t[3..]
            .trim_end_matches('#')
            .trim()
            .eq_ignore_ascii_case("description")
}

/// First ATX-heading line at or after `start + 1` that ends the section, with
/// fence tracking beginning just below `start` (which is itself outside a fence
/// when it was found by [`find_description_heading`]).
fn section_end(lines: &[&str], start: usize) -> usize {
    let mut in_fence = false;
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && is_atx_heading(line) {
            return i;
        }
    }
    lines.len()
}

fn is_atx_heading(line: &str) -> bool {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|b| *b == b'#').count();
    (1..=6).contains(&hashes)
        && t.as_bytes()
            .get(hashes)
            .is_some_and(|b| *b == b' ' || *b == b'\t')
}

/// Replace the `## Description` section body, or append the section at the end.
/// Fence-aware for both locating the old section and detecting the boundary.
pub fn upsert_description_section(text: &str, body: &str) -> String {
    let body = body.trim();
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(start) = find_description_heading(&lines) {
        let end = section_end(&lines, start);
        // Keep one blank line separating the section from the following heading.
        let mut new_section: Vec<&str> = vec![DESCRIPTION_HEADING, body];
        if end < lines.len() {
            new_section.push("");
        }
        lines.splice(start..end, new_section);
        return lines.join("\n") + "\n";
    }
    // No section yet: append at the end with clean blank-line separation.
    let prefix = if text.is_empty() {
        String::new()
    } else if text.ends_with('\n') {
        if text.ends_with("\n\n") {
            String::new()
        } else {
            "\n".to_string()
        }
    } else {
        "\n\n".to_string()
    };
    format!("{text}{prefix}{DESCRIPTION_HEADING}\n{body}\n")
}

/// Write (or create) the `## Description` section of a node's detail note.
pub fn set_description(
    gateway: &Gateway,
    roadmap_abs: &Path,
    id: &str,
    title: &str,
    body: &str,
) -> RoadResult<()> {
    if body.trim().is_empty() {
        return Err(RoadError::Other("description is empty".into()));
    }
    let rel = rel_path(roadmap_abs, id)?;
    gateway.ensure_detail(&rel, &initial_content(id, title))?;
    let abs = gateway.vault_root.join(&rel);
    let text = std::fs::read_to_string(&abs)?;
    let updated = upsert_description_section(&text, body);
    gateway.write_detail(&rel, &text, &updated)?;
    Ok(())
}

/// Vault-relative detail path, e.g. `work/roadmap-details/r12.md`. Errors on an
/// invalid id so `..` / absolute / foreign tokens can never form a path.
pub fn rel_path(roadmap_abs: &Path, id: &str) -> RoadResult<String> {
    if !crate::parser::is_valid_id(id) {
        return Err(RoadError::Other(format!("invalid node id {id:?}")));
    }
    let p = detail_path(roadmap_abs, id);
    // Strip the vault root (two levels above roadmap's dir): .../obsidian.
    let vault_root = roadmap_abs
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    p.strip_prefix(&vault_root)
        .map(|x| x.to_string_lossy().replace('\\', "/"))
        .map_err(|_| RoadError::Other(format!("detail path escaped vault for id {id:?}")))
}

/// Initial content for a freshly created detail note. The id is validated by the
/// caller; the title is placed only in a heading (it is the node's own text).
pub fn initial_content(id: &str, title: &str) -> String {
    // Keep the title on one physical line so it can't terminate frontmatter.
    let safe_title = title.replace(['\n', '\r'], " ");
    format!(
        "---\nid: {id}\ntags:\n  - roadboard-detail\n---\n# {safe_title}\n\n\
         ## Description\n\n\
         {PLACEHOLDER}\n"
    )
}

/// Create the detail note if absent (via the gateway). Returns the relative path.
pub fn ensure(gateway: &Gateway, roadmap_abs: &Path, id: &str, title: &str) -> RoadResult<String> {
    let rel = rel_path(roadmap_abs, id)?;
    gateway.ensure_detail(&rel, &initial_content(id, title))?;
    Ok(rel)
}

/// Set (or replace) a scalar key in a detail note's leading YAML frontmatter,
/// creating the note (with an empty frontmatter) when absent. Human-initiated
/// binding from the TUI: the value lands in the vault note. Only known binding
/// keys are accepted.
pub fn set_binding(
    gateway: &Gateway,
    roadmap_abs: &Path,
    id: &str,
    title: &str,
    key: &str,
    value: &str,
) -> RoadResult<()> {
    if !matches!(
        key,
        "cwd" | "harness" | "timeout_minutes" | "workspace" | "machine" | "project"
    ) {
        return Err(RoadError::Other(format!("unknown binding key {key}")));
    }
    set_bindings(gateway, roadmap_abs, id, title, &[(key, value)])
}

/// Set several scalar frontmatter keys in ONE read-modify-write (used by the
/// remote TUI bind which records machine+cwd atomically). Only known binding
/// keys are accepted.
pub fn set_bindings(
    gateway: &Gateway,
    roadmap_abs: &Path,
    id: &str,
    title: &str,
    pairs: &[(&str, &str)],
) -> RoadResult<()> {
    for (k, _) in pairs {
        if !matches!(
            *k,
            "cwd" | "harness" | "timeout_minutes" | "workspace" | "machine" | "project"
        ) {
            return Err(RoadError::Other(format!("unknown binding key {k}")));
        }
    }
    let rel = rel_path(roadmap_abs, id)?;
    // Ensure the note exists first so we can read-modify-write it.
    gateway.ensure_detail(&rel, &initial_content(id, title))?;
    let abs = gateway.vault_root.join(&rel);
    let original = std::fs::read_to_string(&abs)?;
    let mut text = original.clone();
    for (k, v) in pairs {
        if !v.trim().is_empty() {
            text = upsert_frontmatter(&text, k, v);
        }
    }
    gateway.write_detail(&rel, &original, &text)?;
    Ok(())
}

/// Remove a scalar binding key from a detail note's leading YAML frontmatter.
/// If the detail note does not exist yet, this is a no-op (no empty file is created).
pub fn clear_binding(
    gateway: &Gateway,
    roadmap_abs: &Path,
    id: &str,
    key: &str,
) -> RoadResult<()> {
    if !matches!(
        key,
        "cwd" | "harness" | "timeout_minutes" | "workspace" | "machine" | "project"
    ) {
        return Err(RoadError::Other(format!("unknown binding key {key}")));
    }
    let rel = rel_path(roadmap_abs, id)?;
    let abs = gateway.vault_root.join(&rel);
    if !abs.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&abs)?;
    let updated = remove_frontmatter_key(&text, key);
    if updated != text {
        gateway.write_detail(&rel, &text, &updated)?;
    }
    Ok(())
}

/// Remove a scalar `key: ...` line from the leading YAML frontmatter block, if
/// present. Preserves all other frontmatter entries and body content.
fn remove_frontmatter_key(text: &str, key: &str) -> String {
    if let Some(rest) = text.strip_prefix("---")
        && let Some(rel_end) = rest.find("\n---")
    {
        let inner = if rel_end == 0 {
            ""
        } else {
            rest[1..rel_end].trim_start_matches('\n')
        };
        let body = &rest[rel_end + 4..]; // skip the closing "\n---"
        let body = body.strip_prefix('\n').unwrap_or(body);

        let lines: Vec<&str> = inner
            .lines()
            .filter(|l| !l.split_once(':').is_some_and(|(k, _)| k.trim() == key))
            .collect();
        if lines.is_empty() {
            return body.to_string();
        }
        return format!("---\n{}\n---\n{}", lines.join("\n"), body);
    }
    text.to_string()
}

/// Insert/replace `key: value` in the leading frontmatter block. Creates the
/// block at the very top when missing.
fn upsert_frontmatter(text: &str, key: &str, value: &str) -> String {
    let esc = value.replace('"', "\\\"");
    let new_line = format!("{key}: \"{esc}\"");

    if let Some(rest) = text.strip_prefix("---")
        && let Some(rel_end) = rest.find("\n---")
    {
        // Inner block WITHOUT the leading newline (after the opening fence).
        let inner = rest[1..rel_end].trim_start_matches('\n');
        let body = &rest[rel_end + 4..]; // skip the closing "\n---"
        let body = body.strip_prefix('\n').unwrap_or(body);

        let mut lines: Vec<&str> = inner.lines().collect();
        let mut found = false;
        for l in lines.iter_mut() {
            if l.trim_start().starts_with(&format!("{key}:")) {
                *l = &new_line;
                found = true;
            }
        }
        if !found {
            lines.push(&new_line);
        }
        return format!("---\n{}\n---\n{}", lines.join("\n"), body);
    }

    // No frontmatter: create one at the very top.
    format!("---\n{new_line}\n---\n{text}")
}

#[cfg(test)]
mod tests {
    use super::{
        extract_description, remove_frontmatter_key, upsert_description_section, upsert_frontmatter,
    };
    use crate::binding::parse_frontmatter;

    #[test]
    fn inserts_into_existing_frontmatter_without_clobbering_list() {
        let text = "---\nid: r1\ntags:\n  - roadboard-detail\n---\n# Title\n\nbody\n";
        let out = upsert_frontmatter(text, "cwd", "/repo");
        let fm = parse_frontmatter(&out);
        assert_eq!(fm.get("cwd").map(String::as_str), Some("/repo"));
        // list line preserved intact
        assert!(
            out.contains("- roadboard-detail"),
            "list line clobbered: {out}"
        );
        // body preserved and closing fence intact
        assert!(out.contains("# Title"), "body lost: {out}");
        assert_eq!(out.matches("---").count(), 2, "fences:\n{out}");
    }

    #[test]
    fn replaces_existing_scalar() {
        let text = "---\nid: r1\ncwd: /old\n---\n# T\n";
        let out = upsert_frontmatter(text, "cwd", "/new");
        assert!(out.contains("cwd: \"/new\""), "replace failed: {out}");
        assert!(!out.contains("/old"), "old value remains: {out}");
    }

    #[test]
    fn creates_frontmatter_when_absent() {
        let text = "# Just a heading\n\ntext\n";
        let out = upsert_frontmatter(text, "cwd", "/repo");
        assert!(
            out.starts_with("---\ncwd: \"/repo\"\n---\n"),
            "create failed: {out}"
        );
        assert!(out.contains("# Just a heading"));
    }

    #[test]
    fn extracts_description_body_verbatim_until_next_heading() {
        let text = "---\nid: r1\n---\n# Title\n\n## Notes\nkeep out\n\n## Description\nLine one\nLine two\n\n## Other\nnope\n";
        assert_eq!(
            extract_description(text).as_deref(),
            Some("Line one\nLine two")
        );
    }

    #[test]
    fn description_ends_at_subheading_and_eof() {
        // A level-3 heading also terminates the section.
        let text = "## Description\nbody\n### Sub\ndeeper\n";
        assert_eq!(extract_description(text).as_deref(), Some("body"));
        // EOF terminates too.
        assert_eq!(
            extract_description("## Description\ntail\n").as_deref(),
            Some("tail")
        );
    }

    #[test]
    fn heading_inside_fence_is_ignored() {
        let text = "## Description\n```\n## Description\nfake\n```\nreal body\n## Next\n";
        assert_eq!(
            extract_description(text).as_deref(),
            Some("```\n## Description\nfake\n```\nreal body")
        );
    }

    #[test]
    fn missing_or_blank_description_is_none() {
        assert!(extract_description("# Title\nno section\n").is_none());
        assert!(extract_description("## Description\n\n## Other\n").is_none());
        // The template's HTML-comment placeholder counts as blank.
        assert!(extract_description("## Description\n<!-- placeholder -->\n").is_none());
        // Level-3 heading does not match.
        assert!(extract_description("### Description\nx\n").is_none());
    }

    #[test]
    fn upsert_appends_section_when_absent() {
        let out = upsert_description_section("# T\n\nbody\n", "new desc");
        assert_eq!(out, "# T\n\nbody\n\n## Description\nnew desc\n");
    }

    #[test]
    fn upsert_replaces_existing_section_idempotently() {
        let text = "## Description\nold\n\n## Keep\nme\n";
        let once = upsert_description_section(text, "fresh");
        assert_eq!(once, "## Description\nfresh\n\n## Keep\nme\n");
        let twice = upsert_description_section(&once, "fresh");
        assert_eq!(twice, once, "second upsert must be stable");
    }

    #[test]
    fn removes_frontmatter_key_preserving_other_keys_and_body() {
        let text = "---\nid: r1\ntags:\n  - roadboard-detail\nproject: \"nix-hm\"\nmachine: \"devbox\"\n---\n# Title\n\nbody\n";
        let out = remove_frontmatter_key(text, "project");
        let fm = parse_frontmatter(&out);
        assert!(fm.get("project").is_none(), "project should be removed: {out}");
        assert_eq!(fm.get("machine").map(String::as_str), Some("devbox"));
        assert!(out.contains("id: r1"));
        assert!(out.contains("- roadboard-detail"));
        assert!(out.contains("# Title\n\nbody\n"));
        // Removing a missing key is a no-op.
        assert_eq!(remove_frontmatter_key(&out, "project"), out);
    }
}
