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
