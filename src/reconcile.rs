//! Reconcile the parsed file tree with the gateway/store: mint lazy ids and
//! refresh the SQLite snapshot. The file always wins; nothing here writes back
//! except an explicit, user-initiated id assignment.

use std::path::Path;

use crate::error::RoadResult;
use crate::model::{Mark, NodeKind, Tree};
use crate::obsidian::{Edit, Gateway};
use crate::store::Store;

/// Outcome of loading the current tree.
pub struct Loaded {
    pub tree: Tree,
    pub text: String,
    pub mtime_ms: i64,
    pub size: u64,
}

/// Read + parse the roadmap file.
pub fn load(path: &Path) -> RoadResult<Loaded> {
    let text = std::fs::read_to_string(path)?;
    let meta = std::fs::metadata(path)?;
    let mtime_ms = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let tree = crate::parser::parse(&text);
    Ok(Loaded { tree, text, mtime_ms, size: meta.len() })
}

/// Refresh the DB snapshot from a parsed tree. Pure read-of-file → write-of-DB.
pub fn snapshot(store: &Store, tree: &Tree) -> RoadResult<()> {
    store.reconcile_tree(tree)
}

/// Ensure a node has an id, minting one when absent. The id is appended to the
/// task line as an inline `[[rN]]` wikilink (which is also the human-clickable
/// detail link) AND its detail note is created immediately. Registered in the
/// store. This is the ONLY place new ids originate.
pub fn ensure_id(
    gateway: &Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
    target_chain: &str,
    target_line: usize,
) -> RoadResult<String> {
    // Find the node in the current tree by chain + line.
    let chain = loaded
        .tree
        .chains
        .iter()
        .find(|c| c.title == target_chain)
        .ok_or_else(|| crate::RoadError::NotFound(format!("chain {target_chain}")))?;
    let node = find_by_line(&chain.children, target_line)
        .ok_or_else(|| crate::RoadError::NotFound(format!("line {target_line}")))?;
    if let Some(id) = &node.id {
        return Ok(id.as_str().to_string());
    }

    // Mint next id = max(file ids, registry) + 1.
    let mut max_file = 0u64;
    for r in loaded.tree.walk() {
        if let Some(id) = &r.node.id {
            max_file = max_file.max(id.num().unwrap_or(0));
        }
    }
    let next = max_file.max(store.max_node_num()?) + 1;
    let id = format!("r{next}");

    // Append the inline wikilink to the task line and create its detail note
    // together (a node is born with both). The detail note must exist for the
    // inline link to resolve in Obsidian.
    let rel = crate::details::ensure(gateway, roadmap_path, &id, &node.text)?;
    gateway.apply(&[Edit::AttachId { line: target_line, id: id.clone() }])?;

    // Re-read and confirm the id landed on the intended node (match by text).
    let after = load(roadmap_path)?;
    let attached_ok = after
        .tree
        .find(&id)
        .map(|r| r.node.text == node.text)
        .unwrap_or(false);
    if !attached_ok {
        return Err(crate::RoadError::Stale(format!(
            "id {id} did not attach to the intended node; refresh and retry (detail note at {rel})"
        )));
    }

    // Register immediately so a concurrent re-parse sees it even before refresh.
    let parent = None::<String>;
    let mark = node.mark.as_ref().map(Mark::as_char).unwrap_or(' ');
    let kind = if node.kind == NodeKind::Task { "task" } else { "group" };
    store.upsert_node(&id, kind, target_chain, parent.as_deref(), target_line as i64, target_line as i64 + 1, &node.indent, mark, &node.text)?;
    store.set_detail_path(&id, &rel)?;
    Ok(id)
}

fn find_by_line(nodes: &[crate::model::Node], line: usize) -> Option<&crate::model::Node> {
    for n in nodes {
        if n.line == line {
            return Some(n);
        }
        if let Some(found) = find_by_line(&n.children, line) {
            return Some(found);
        }
    }
    None
}
