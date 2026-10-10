//! Per-task detail notes live in the vault (`work/roadmap-details/rN.md`),
//! lazily created. Humans write/read them; agents never auto-write results
//! there (run comments stay in the sidecar DB).

use crate::error::{RoadError, RoadResult};
use crate::obsidian::Gateway;
use crate::paths::detail_path;
use std::path::Path;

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
         <!-- Human-written task description/notes. roadboard never writes this file; run records live in the sidecar. -->\n"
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
    if !matches!(key, "cwd" | "harness" | "timeout_minutes") {
        return Err(RoadError::Other(format!("unknown binding key {key}")));
    }
    let rel = rel_path(roadmap_abs, id)?;
    // Ensure the note exists first so we can read-modify-write it.
    gateway.ensure_detail(&rel, &initial_content(id, title))?;
    let abs = gateway.vault_root.join(&rel);
    let text = std::fs::read_to_string(&abs)?;
    let updated = upsert_frontmatter(&text, key, value);
    // Write through the gateway's confined direct path (detail files are normal
    // vault notes; reuse ensure_detail's confinement by writing the file via a
    // small gateway helper).
    gateway.write_detail(&rel, &updated)?;
    Ok(())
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
    use super::upsert_frontmatter;
    use crate::binding::parse_frontmatter;

    #[test]
    fn inserts_into_existing_frontmatter_without_clobbering_list() {
        let text = "---\nid: r1\ntags:\n  - roadboard-detail\n---\n# Title\n\nbody\n";
        let out = upsert_frontmatter(text, "cwd", "/repo");
        let fm = parse_frontmatter(&out);
        assert_eq!(fm.get("cwd").map(String::as_str), Some("/repo"));
        // list line preserved intact
        assert!(out.contains("- roadboard-detail"), "list line clobbered: {out}");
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
        assert!(out.starts_with("---\ncwd: \"/repo\"\n---\n"), "create failed: {out}");
        assert!(out.contains("# Just a heading"));
    }
}
