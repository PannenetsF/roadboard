//! Per-task detail notes live in the vault (`work/roadmap-details/rN.md`),
//! lazily created. Humans write/read them; agents never auto-write results
//! there (run comments stay in the sidecar DB).

use crate::error::RoadResult;
use crate::obsidian::Gateway;
use crate::paths::detail_path;
use std::path::Path;

/// Vault-relative detail path, e.g. `work/roadmap-details/r12.md`.
pub fn rel_path(roadmap_abs: &Path, id: &str) -> String {
    let p = detail_path(roadmap_abs, id);
    // Strip the vault root (two levels above roadmap's dir): .../obsidian.
    let vault_root = roadmap_abs
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    p.strip_prefix(&vault_root)
        .map(|x| x.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| format!("work/roadmap-details/{id}.md"))
}

/// Initial content for a freshly created detail note.
pub fn initial_content(id: &str, title: &str) -> String {
    format!(
        "---\nid: {id}\ntags:\n  - roadboard-detail\n---\n# {title}\n\n\
         <!-- 人写的任务描述/结论。roadboard 不自动写本文件；run 记录在 sidecar。 -->\n"
    )
}

/// Create the detail note if absent (via the gateway). Returns the relative path.
pub fn ensure(gateway: &Gateway, roadmap_abs: &Path, id: &str, title: &str) -> RoadResult<String> {
    let rel = rel_path(roadmap_abs, id);
    gateway.ensure_detail(&rel, &initial_content(id, title))?;
    Ok(rel)
}
