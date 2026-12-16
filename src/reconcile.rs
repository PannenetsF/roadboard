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
    Ok(Loaded {
        tree,
        text,
        mtime_ms,
        size: meta.len(),
    })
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
        .find(|section| {
            section.title == target_chain && find_by_line(&section.children, target_line).is_some()
        })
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
    let mut next = max_file.max(store.max_node_num()?) + 1;
    while crate::paths::detail_path(roadmap_path, &format!("r{next}")).try_exists()? {
        next += 1;
    }
    let id = format!("r{next}");

    // Append the inline wikilink to the task line and create its detail note
    // together (a node is born with both). The detail note must exist for the
    // inline link to resolve in Obsidian.
    let rel = crate::details::ensure(gateway, roadmap_path, &id, &node.text)?;
    if node.kind == NodeKind::Group {
        let heading = loaded.text.lines().nth(chain.line).unwrap();
        let original = loaded.text.lines().nth(target_line).unwrap();
        gateway.apply(&[
            Edit::ReplaceLine {
                line: chain.line,
                expected: heading.into(),
                text: heading.into(),
            },
            Edit::ReplaceLine {
                line: target_line,
                expected: original.into(),
                text: format!("{}  [[{id}]]", original.trim_end()),
            },
        ])?;
    } else {
        gateway.apply(&[Edit::AttachId {
            line: target_line,
            id: id.clone(),
        }])?;
    }

    // Re-read and confirm the id landed on the intended node (match by text).
    let after = load(roadmap_path)?;
    let attached_ok = after
        .tree
        .find(&id)
        .map(|entry| entry.node.text == node.text && entry.node.kind == node.kind)
        .unwrap_or(false);
    if !attached_ok {
        return Err(crate::RoadError::Stale(format!(
            "id {id} did not attach to the intended node; refresh and retry (detail note at {rel})"
        )));
    }

    // Register immediately so a concurrent re-parse sees it even before refresh.
    let parent = None::<String>;
    let mark = node.mark.as_ref().map(Mark::as_char).unwrap_or(' ');
    let kind = if node.kind == NodeKind::Task {
        "task"
    } else {
        "group"
    };
    store.upsert_node(
        &id,
        kind,
        target_chain,
        parent.as_deref(),
        target_line as i64,
        target_line as i64 + 1,
        &node.indent,
        mark,
        &node.text,
    )?;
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

/// The first source line strictly after a node's entire subtree (its own line
/// and all descendants), computed from the raw line slice. `indent` is the
/// node's own indent string. Subtree ends just before the next line whose
/// indent is <= the node's and that is a bullet/heading (not fence/prose).
/// First source line strictly after a node's entire subtree (its own line and
/// all descendants), computed from the raw line slice. Like the parser this is
/// fence-aware: bullets/headings inside a ``` block never terminate the range,
/// and a fence-open line inside the subtree is part of it (so deleting the node
/// can't leave an unmatched fence that swallows the rest of the file).
fn subtree_end_line(raw: &[String], node: &crate::model::Node) -> usize {
    let depth = node.indent.chars().count();
    let mut in_fence = false;
    let mut i = node.line + 1;
    while i < raw.len() {
        let l = raw[i].as_str();
        if l.trim_start().starts_with("```") {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence {
            i += 1;
            continue;
        }
        let trimmed = l.trim_start();
        if trimmed.starts_with("## ") {
            break;
        }
        if trimmed.starts_with("- ") {
            let d = l.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            if d <= depth {
                break;
            }
        }
        i += 1;
    }
    i
}

struct TaskInsertion {
    line: usize,
    indent: String,
    edits: Vec<Edit>,
}

pub(crate) struct BranchTarget<'a> {
    pub chain: &'a str,
    pub line: usize,
    pub expected: &'a str,
    pub after: bool,
}

pub(crate) fn create_branch_task(
    gateway: &Gateway,
    store: &Store,
    roadmap_path: &Path,
    target: BranchTarget<'_>,
    text: &str,
) -> RoadResult<String> {
    let BranchTarget {
        chain,
        line,
        expected,
        after,
    } = target;
    let loaded = load(roadmap_path)?;
    let changed = || crate::RoadError::Stale("branch changed; refresh and retry".into());
    let section = loaded
        .tree
        .chains
        .iter()
        .rev()
        .find(|section| section.line <= line)
        .filter(|section| section.title == chain)
        .ok_or_else(changed)?;
    let lines: Vec<String> = loaded.text.lines().map(str::to_owned).collect();
    let mut edits = Vec::new();
    let mut guard_line = |index| -> RoadResult<()> {
        let raw = lines.get(index).ok_or_else(changed)?;
        edits.push(Edit::ReplaceLine {
            line: index,
            expected: raw.clone(),
            text: raw.clone(),
        });
        Ok(())
    };
    guard_line(section.line)?;
    let (insert_line, indent) = if line == section.line {
        if after || expected != section.title || !section.children.is_empty() {
            return Err(changed());
        }
        (line + 1, String::new())
    } else {
        let group = find_by_line(&section.children, line)
            .filter(|node| {
                node.kind == NodeKind::Group
                    && node.id.is_none()
                    && node.text == expected
                    && (after || node.children.is_empty())
            })
            .ok_or_else(changed)?;
        guard_line(line)?;
        if after {
            let end = subtree_end_line(&lines, group);
            if end < lines.len() {
                guard_line(end)?;
            }
            (end, group.indent.clone())
        } else {
            (line + 1, format!("{}\t", group.indent))
        }
    };
    insert_task(
        gateway,
        store,
        &loaded,
        roadmap_path,
        text,
        TaskInsertion {
            line: insert_line,
            indent,
            edits,
        },
    )
}

/// Create a new task relative to `target_id`.
///
/// - `as_child=true`: first child (one indent deeper), inserted right after
///   the target bullet line;
/// - `as_child=false`: next sibling, inserted just after the target's whole
///   subtree.
///
/// Mints a fresh inline id, writes the bullet line, and creates its detail
/// note. Returns the new id.
pub fn create_task(
    gateway: &crate::obsidian::Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
    target_id: &str,
    text: &str,
    as_child: bool,
) -> RoadResult<String> {
    let raw: Vec<String> = loaded.text.lines().map(str::to_owned).collect();

    let target = loaded
        .tree
        .find(target_id)
        .ok_or_else(|| crate::RoadError::NotFound(format!("node {target_id}")))?
        .node
        .clone();

    let (insert_line, indent) = if as_child {
        // One level deeper than the target; if it already has children, the new
        // node becomes the FIRST child (before existing ones).
        let deeper = format!("\t{}", target.indent);
        (target.line + 1, deeper)
    } else {
        // After the target's whole subtree, same indent.
        (subtree_end_line(&raw, &target), target.indent.clone())
    };

    // Legacy-anchor migration: when adding a child under a node whose id lives
    // ONLY on a standalone `^id` line, attaching the child between the bullet and
    // that anchor would break id attachment. Inline-ize the parent first so its
    // id follows the bullet regardless of inserted children.
    let mut pre_edits: Vec<crate::obsidian::Edit> = Vec::new();
    if as_child {
        let parent_line = raw.get(target.line).map(String::as_str).unwrap_or("");
        let inline_re = regex::Regex::new(&format!(
            r"\[\[{}(?:\|[^]]*)?\]\]",
            regex::escape(target_id)
        ))
        .unwrap();
        if !inline_re.is_match(parent_line) {
            pre_edits.push(crate::obsidian::Edit::AttachId {
                line: target.line,
                id: target_id.to_string(),
            });
        }
    }

    insert_task(
        gateway,
        store,
        loaded,
        roadmap_path,
        text,
        TaskInsertion {
            line: insert_line,
            indent,
            edits: pre_edits,
        },
    )
}

fn insert_task(
    gateway: &Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &Path,
    text: &str,
    mut insertion: TaskInsertion,
) -> RoadResult<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(['\n', '\r']) {
        return Err(crate::RoadError::Other(
            "task title must be a single non-empty line".into(),
        ));
    }
    let max_file = loaded
        .tree
        .walk()
        .filter_map(|entry| entry.node.id.as_ref()?.num())
        .max()
        .unwrap_or(0);
    let next = max_file.max(store.max_node_num()?) + 1;
    let id = format!("r{next}");
    let bullet = format!("- [ ] {text}  [[{id}]]");
    if bullet.len() > 4096 {
        return Err(crate::RoadError::Other("task title too long".into()));
    }
    let rel = crate::details::ensure(gateway, roadmap_path, &id, text)?;
    insertion.edits.push(Edit::InsertLine {
        line: insertion.line,
        text: bullet,
        indent: insertion.indent,
    });
    gateway.apply(&insertion.edits)?;

    // Confirm the new node parses with its id.
    let after = load(roadmap_path)?;
    let parsed_ok = after
        .tree
        .find(&id)
        .is_some_and(|entry| entry.node.text == text && entry.node.line == insertion.line);
    if !parsed_ok {
        return Err(crate::RoadError::Stale(format!(
            "new task {id} did not land as intended; refresh and retry (detail at {rel})"
        )));
    }
    Ok(id)
}

/// Create a new `## title` chain topic at the END of the roadmap file,
/// optionally with a first open task (inline id + detail note minted like
/// [`create_task`]). Returns the chain title and, when a task was created, its
/// new id. A blank line separates the new heading from preceding content.
pub fn create_chain(
    gateway: &crate::obsidian::Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
    title: &str,
    first_task: Option<&str>,
) -> RoadResult<(String, Option<String>)> {
    let title = title.trim();
    if title.is_empty() {
        return Err(crate::RoadError::Other("chain title is empty".into()));
    }
    if title.contains('\n') || title.starts_with('#') || title.len() > 200 {
        return Err(crate::RoadError::Other(format!(
            "invalid chain title {title:?}"
        )));
    }
    let raw: Vec<String> = std::fs::read_to_string(roadmap_path)?
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();

    let mut id: Option<String> = None;
    let mut edits: Vec<crate::obsidian::Edit> = Vec::new();

    // Edits splice sequentially against the live line array in both apply
    // paths, so append indices advance as lines are inserted.
    let mut at = raw.len();
    if raw.last().is_none_or(|l| !l.trim().is_empty()) {
        edits.push(crate::obsidian::Edit::InsertLine {
            line: at,
            text: String::new(),
            indent: String::new(),
        });
        at += 1;
    }
    edits.push(crate::obsidian::Edit::InsertLine {
        line: at,
        text: format!("## {title}"),
        indent: String::new(),
    });
    at += 1;

    if let Some(task) = first_task.map(str::trim).filter(|s| !s.is_empty()) {
        let mut max_file = 0u64;
        for r in loaded.tree.walk() {
            if let Some(existing) = &r.node.id {
                max_file = max_file.max(existing.num().unwrap_or(0));
            }
        }
        let next = max_file.max(store.max_node_num()?) + 1;
        let new_id = format!("r{next}");

        // Detail note first so the inline link resolves once the line lands.
        crate::details::ensure(gateway, roadmap_path, &new_id, task)?;
        edits.push(crate::obsidian::Edit::InsertLine {
            line: at,
            text: format!("- [ ] {task}  [[{new_id}]]"),
            indent: String::new(),
        });
        id = Some(new_id);
    }

    gateway.apply(&edits)?;

    // Confirm the new chain (and task) actually landed and parses.
    let after = load(roadmap_path)?;
    let chain_ok = after.tree.chains.last().is_some_and(|c| c.title == title);
    let node_ok = match &id {
        Some(new_id) => after
            .tree
            .find(new_id)
            .map(|r| r.node.text == first_task.unwrap_or("").trim())
            .unwrap_or(false),
        None => true,
    };
    if !chain_ok || !node_ok {
        return Err(crate::RoadError::Stale(format!(
            "new chain {title:?} did not land as intended; refresh and retry"
        )));
    }
    Ok((title.to_string(), id))
}

/// Count task nodes that carry no id yet (used for the cold-start prompt).
pub fn unid_task_count(tree: &crate::model::Tree) -> usize {
    tree.walk()
        .filter(|r| r.node.kind == NodeKind::Task && r.node.id.is_none())
        .count()
}

/// Assign inline ids (+ detail notes) to EVERY task that lacks one, in a single
/// batched apply. Returns the ids minted. Attach only appends to existing
/// lines, so line indices never move.
pub fn ensure_all_ids(
    gateway: &crate::obsidian::Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
) -> RoadResult<Vec<String>> {
    let mut pending: Vec<(usize, String)> = Vec::new();
    for r in loaded.tree.walk() {
        if r.node.kind == NodeKind::Task && r.node.id.is_none() {
            pending.push((r.node.line, r.node.text.clone()));
        }
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }

    let mut max_file = 0u64;
    for r in loaded.tree.walk() {
        if let Some(id) = &r.node.id {
            max_file = max_file.max(id.num().unwrap_or(0));
        }
    }
    let base = max_file.max(store.max_node_num()?);

    pending.sort_by_key(|(line, _)| *line);
    let mut assigned: Vec<(usize, String)> = Vec::new(); // (line, id)
    for (i, (line, text)) in pending.iter().enumerate() {
        let id = format!("r{}", base + 1 + i as u64);
        let _rel = crate::details::ensure(gateway, roadmap_path, &id, text)?;
        assigned.push((*line, id));
    }

    let edits: Vec<crate::obsidian::Edit> = assigned
        .iter()
        .rev()
        .map(|(line, id)| crate::obsidian::Edit::AttachId {
            line: *line,
            id: id.clone(),
        })
        .collect();
    gateway.apply(&edits)?;

    let after = load(roadmap_path)?;
    store.reconcile_tree(&after.tree)?;
    Ok(assigned.into_iter().map(|(_, id)| id).collect())
}

/// Rename a topic/group without touching its descendants or racing a live edit.
pub fn rename_title(
    gateway: &Gateway,
    loaded: &Loaded,
    chain: &str,
    line: usize,
    expected: &str,
    text: &str,
) -> RoadResult<()> {
    let text = text.trim();
    if text.is_empty()
        || text.contains(['\n', '\r'])
        || text.starts_with('#')
        || text.starts_with('[')
        || text.len() > 200
    {
        return Err(crate::RoadError::Other(
            "title must be a single non-empty line (max 200 bytes), without leading # or [".into(),
        ));
    }
    let section = loaded
        .tree
        .chains
        .iter()
        .find(|c| c.title == chain && (c.line == line || find_by_line(&c.children, line).is_some()))
        .ok_or_else(|| crate::RoadError::Stale("topic changed; refresh and retry".into()))?;
    let raw = loaded
        .text
        .lines()
        .nth(line)
        .ok_or_else(|| crate::RoadError::Stale("title line missing".into()))?;
    let replacement = if section.line == line && section.title == expected {
        format!("## {text}")
    } else if let Some(node) = find_by_line(&section.children, line)
        .filter(|n| n.kind == NodeKind::Group && n.text == expected)
    {
        let body = raw[node.indent.len()..]
            .strip_prefix('-')
            .unwrap_or("")
            .trim_start();
        let prefix_len = raw.len() - body.len();
        format!("{}{text}{}", &raw[..prefix_len], &body[expected.len()..])
    } else {
        return Err(crate::RoadError::Stale(
            "title changed; refresh and retry".into(),
        ));
    };
    gateway.apply(&[Edit::ReplaceLine {
        line,
        expected: raw.into(),
        text: replacement,
    }])?;
    Ok(())
}

/// Rename a node's visible text; bracket mark and trailing inline id preserved.
pub fn rename_task(
    gateway: &crate::obsidian::Gateway,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
    id: &str,
    text: &str,
) -> RoadResult<()> {
    let text = text.trim();
    if text.is_empty() || text.contains(['\n', '\r']) || text.len() > 4096 {
        return Err(crate::RoadError::Other(
            "title must be a single non-empty line (max 4096 bytes)".into(),
        ));
    }
    if loaded.tree.find(id).is_none() {
        return Err(crate::RoadError::NotFound(format!("node {id}")));
    }
    gateway.apply(&[crate::obsidian::Edit::ReplaceText {
        anchor: id.to_string(),
        text: text.to_string(),
    }])?;
    let after = load(roadmap_path)?;
    let ok = after
        .tree
        .find(id)
        .map(|r| r.node.text == text)
        .unwrap_or(false);
    if !ok {
        return Err(crate::RoadError::Stale(
            "rename did not land; refresh and retry".into(),
        ));
    }
    Ok(())
}

/// Soft-delete: set the mark to cancelled ('-'); structure preserved.
pub fn soft_delete(
    gateway: &crate::obsidian::Gateway,
    loaded: &Loaded,
    id: &str,
) -> RoadResult<()> {
    let r = loaded
        .tree
        .find(id)
        .ok_or_else(|| crate::RoadError::NotFound(format!("node {id}")))?;
    let cur = r
        .node
        .mark
        .as_ref()
        .map(crate::model::Mark::as_char)
        .unwrap_or(' ');
    gateway.apply(&[crate::obsidian::Edit::SetMark {
        anchor: id.to_string(),
        expected: Some(cur),
        mark: '-',
    }])?;
    Ok(())
}

/// Hard-delete: remove the node's bullet line and all descendant lines.
/// Refuses when the node OR ANY descendant has an open run in the ledger.
pub fn hard_delete(
    gateway: &crate::obsidian::Gateway,
    store: &Store,
    loaded: &Loaded,
    roadmap_path: &std::path::Path,
    id: &str,
) -> RoadResult<(usize, Vec<String>)> {
    let node = loaded
        .tree
        .find(id)
        .ok_or_else(|| crate::RoadError::NotFound(format!("node {id}")))?
        .node
        .clone();

    // Re-read the raw file under the caller-held snapshot and compute the range;
    // check open runs for every node that will be removed.
    let raw: Vec<String> = std::fs::read_to_string(roadmap_path)?
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    let end = subtree_end_line(&raw, &node);
    let range = node.line..end;

    // Collect ids of any node whose bullet line falls inside the removal range
    // (target + descendants) and refuse if any has an open run.
    for r in loaded.tree.walk() {
        if let Some(nid) = &r.node.id
            && range.contains(&r.node.line)
            && store.open_run(nid.as_str())?.is_some()
        {
            return Err(crate::RoadError::Dispatch(format!(
                "cannot hard-delete {id}: subtree node {nid_str} has an open run",
                nid_str = nid.as_str()
            )));
        }
    }

    // Remember removed ids so we can unregister them afterward.
    let removed_ids: Vec<String> = loaded
        .tree
        .walk()
        .filter(|r| range.contains(&r.node.line))
        .filter_map(|r| r.node.id.as_ref().map(|i| i.as_str().to_string()))
        .collect();

    let targets: Vec<usize> = range.clone().collect();
    let n = targets.len();
    gateway.apply(&[crate::obsidian::Edit::RemoveLines { lines: targets }])?;

    // Confirm the target id is gone from the re-parsed file.
    let after = load(roadmap_path)?;
    if after.tree.find(id).is_some() {
        return Err(crate::RoadError::Stale(format!(
            "hard delete of {id} did not complete; refresh and retry"
        )));
    }

    // Unregister removed nodes from the ledger so their ids can be reused safely
    // and stale detail notes are removed from the vault.
    for nid in &removed_ids {
        let _ = store.delete_node_if_present(nid);
        if let Ok(rel) = crate::details::rel_path(roadmap_path, nid) {
            let abs = gateway.vault_root.join(&rel);
            let _ = std::fs::remove_file(abs);
        }
    }
    Ok((n, removed_ids))
}
