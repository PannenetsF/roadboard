//! Assemble the prompt sent to a dispatched agent. Five sections, in order:
//!   1. chain title + ancestor path
//!   2. node line text + id
//!   3. pointer to read the detail note (if present)
//!   4. unfinished descendant checklist
//!   5. stage system prompt + the reporting contract

use crate::config::Stage;
use crate::model::{Mark, NodeKind, Tree};

pub struct PromptInputs<'a> {
    pub tree: &'a Tree,
    pub id: &'a str,
    pub detail_rel: Option<&'a str>,
    pub stage: Option<&'a Stage>,
}

pub struct BuiltPrompt {
    /// The user-facing task prompt (positional arg to `herdr agent prompt`).
    pub prompt: String,
    /// Stage system-prompt text (written to a snapshot file, passed via
    /// `--append-system-prompt-file`); None when the stage has none.
    pub system: Option<String>,
}

const CONTRACT: &str = "Reporting rules (follow exactly):\n\
- Report progress ONLY through `roadboard comment`; when finished call `roadboard done --outcome ok|fail --summary \"…\"`.\n\
- Always comment before done; ok/fail is a semantic verdict, not a recovered tool error.\n\
- Never move/cancel/retry the node yourself, and never edit roadmap.md or roadmap-details/.\n\
- If blocked on a human decision: explain it in a comment, then `roadboard done --outcome fail`.\n\
- You may advance the node at most to review; the human checks the final box.";

pub fn build(i: &PromptInputs<'_>) -> Option<BuiltPrompt> {
    let r = i.tree.find(i.id)?;
    let node = r.node;
    if node.kind != NodeKind::Task {
        return None;
    }

    let mut p = String::new();
    // 1. chain + ancestors
    let mut path: Vec<&str> = vec![r.chain];
    for a in &r.ancestors {
        path.push(a.text.as_str());
    }
    p.push_str(&format!("Work chain: {}\n", path.join(" > ")));

    // 2. node text + id
    p.push_str(&format!("Task: {} ({})\n\n", node.text, i.id));

    // 3. detail pointer
    if let Some(rel) = i.detail_rel {
        p.push_str(&format!(
            "First read the task detail note (vault-relative path): {rel}. If instructions there (cwd/harness/etc.) conflict with this prompt, the detail note wins; note any conflict in a comment.\n\n"
        ));
    }

    // 4. unfinished descendants (done/cancelled are excluded)
    let open: Vec<_> = node
        .children
        .iter()
        .flat_map(subtree)
        .filter(|n| {
            n.kind == NodeKind::Task
                && !n
                    .mark
                    .as_ref()
                    .is_some_and(|m| matches!(m, Mark::Done | Mark::Cancelled))
        })
        .collect();
    if !open.is_empty() {
        p.push_str("Unfinished sub-tasks (treat as an acceptance checklist):\n");
        for n in open {
            p.push_str(&format!("\t- [ ] {}\n", n.text));
        }
        p.push('\n');
    }

    // 5. stage one-liner + contract
    if let Some(st) = i.stage {
        p.push_str(&format!("Stage: {}\n", st.name));
    }
    p.push_str(CONTRACT);

    let system = i.stage.and_then(|st| {
        st.system_prompt_file.as_ref().map(|f| {
            std::fs::read_to_string(f)
                .unwrap_or_else(|_| format!("# stage {}\n(system prompt file missing: {})\n", st.name, f.display()))
        })
    });

    Some(BuiltPrompt { prompt: p, system })
}

fn subtree(n: &crate::model::Node) -> Vec<&crate::model::Node> {
    let mut out = vec![n];
    for c in &n.children {
        out.extend(subtree(c));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;
    use std::path::{Path, PathBuf};

    /// A tree with one chain, a group parent, and a task `r1` carrying
    /// descendants in every mark state.
    fn mixed_tree() -> Tree {
        let doc = "## Chain A\n\
                   - parent group\n\
                   \t- [ ] do the thing\n\
                   \t\t^r1\n\
                   \t\t- [ ] open child\n\
                   \t\t- [>] ready child\n\
                   \t\t- [/] started child\n\
                   \t\t- [!] blocked child\n\
                   \t\t- [?] review child\n\
                   \t\t- [x] done child\n\
                   \t\t- [-] cancelled child\n";
        crate::parser::parse(doc)
    }

    fn stage(name: &str, sys: Option<PathBuf>) -> Stage {
        Stage {
            name: name.into(),
            trigger: crate::config::Trigger::Manual,
            system_prompt_file: sys,
            require_children_done: false,
            on_success: "?".into(),
            on_fail: "!".into(),
            harness: None,
            timeout_minutes: None,
        }
    }

    #[test]
    fn group_node_returns_none() {
        let doc = "## Chain A\n- a group\n\t^r9\n\t- [ ] child\n";
        let tree = crate::parser::parse(doc);
        assert!(build(&PromptInputs { tree: &tree, id: "r9", detail_rel: None, stage: None }).is_none());
    }

    #[test]
    fn unknown_id_returns_none() {
        let tree = mixed_tree();
        assert!(build(&PromptInputs { tree: &tree, id: "r404", detail_rel: None, stage: None }).is_none());
    }

    #[test]
    fn five_sections_in_order() {
        let tree = mixed_tree();
        let st = stage("impl", None);
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            detail_rel: Some("work/roadmap-details/r1.md"),
            stage: Some(&st),
        })
        .unwrap();

        let p = &built.prompt;
        let i_chain = p.find("Work chain: Chain A > parent group").unwrap();
        let i_task = p.find("Task: do the thing (r1)").unwrap();
        let i_detail = p.find("First read the task detail note (vault-relative path): work/roadmap-details/r1.md").unwrap();
        let i_check = p.find("Unfinished sub-tasks (treat as an acceptance checklist):").unwrap();
        let i_stage = p.find("Stage: impl").unwrap();
        let i_contract = p.find("Reporting rules (follow exactly):").unwrap();
        assert!(i_chain < i_task);
        assert!(i_task < i_detail);
        assert!(i_detail < i_check);
        assert!(i_check < i_stage);
        assert!(i_stage < i_contract);
        // Contract is the tail.
        assert!(p.ends_with("the human checks the final box."));
    }

    #[test]
    fn detail_pointer_present_and_absent() {
        let tree = mixed_tree();
        let with = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: Some("work/roadmap-details/r1.md"), stage: None }).unwrap();
        assert!(with.prompt.contains("First read the task detail note"));
        let without = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: None }).unwrap();
        assert!(!without.prompt.contains("First read the task detail note"));
    }

    #[test]
    fn checklist_excludes_done_and_cancelled() {
        let tree = mixed_tree();
        let built = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: None }).unwrap();
        let p = &built.prompt;
        for included in ["open child", "ready child", "started child", "blocked child", "review child"] {
            assert!(p.contains(&format!("- [ ] {included}")), "missing {included}");
        }
        assert!(!p.contains("done child"));
        assert!(!p.contains("cancelled child"));
        // The node itself is not a checklist item.
        assert!(!p.contains("- [ ] do the thing"));
    }

    #[test]
    fn no_checklist_when_all_descendants_closed() {
        let doc = "## C\n- [ ] only task\n\t^r1\n\t- [x] a\n\t- [-] b\n";
        let tree = crate::parser::parse(doc);
        let built = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: None }).unwrap();
        assert!(!built.prompt.contains("Unfinished sub-tasks"));
    }

    #[test]
    fn no_stage_means_no_stage_line_and_no_system() {
        let tree = mixed_tree();
        let built = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: None }).unwrap();
        assert!(!built.prompt.contains("Stage: "));
        assert!(built.system.is_none());
        // Contract is always present.
        assert!(built.prompt.contains("Reporting rules (follow exactly):"));
    }

    #[test]
    fn system_prompt_file_read_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("sys.md");
        std::fs::write(&f, "STAGE SYSTEM PROMPT").unwrap();
        let tree = mixed_tree();
        let st = stage("impl", Some(f.clone()));
        let built = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: Some(&st) }).unwrap();
        assert_eq!(built.system.as_deref(), Some("STAGE SYSTEM PROMPT"));
    }

    #[test]
    fn missing_system_prompt_file_falls_back_without_panic() {
        let tree = mixed_tree();
        let missing = Path::new("/nonexistent/roadboard/missing-sys.md");
        let st = stage("impl", Some(missing.to_path_buf()));
        let built = build(&PromptInputs { tree: &tree, id: "r1", detail_rel: None, stage: Some(&st) }).unwrap();
        let sys = built.system.expect("fallback text must be provided");
        assert!(sys.contains("impl"), "fallback names the stage: {sys}");
        assert!(sys.contains("missing-sys.md"), "fallback names the file: {sys}");
        assert!(sys.contains("system prompt file missing"));
    }

    #[test]
    fn node_kind_is_task() {
        // Sanity: the parsed r1 really is a task.
        let tree = mixed_tree();
        assert_eq!(tree.find("r1").unwrap().node.kind, NodeKind::Task);
    }
}
