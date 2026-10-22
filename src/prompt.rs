//! Assemble the prompt sent to a dispatched agent.
//!
//! Mirrors herdr-board's two-layer shape:
//! - USER prompt: chain path, task, the detail note's `## Description` section
//!   inlined, open subtasks, recent comments (so retries/later runs see prior
//!   results), an optional one-shot operator note, and a closeout line at the
//!   very end (the strongest instruction-following position).
//! - SYSTEM prompt: the stage's system-prompt file (if any) followed by an
//!   unconditional reporting-protocol trailer.

use crate::config::Stage;
use crate::model::{Mark, NodeKind, Tree};

/// Number of trailing comments folded into a run prompt (herdr-board uses 20).
pub const MAX_PROMPT_COMMENTS: usize = 20;

pub struct PromptInputs<'a> {
    pub tree: &'a Tree,
    pub id: &'a str,
    /// Body of the detail note's `## Description` section, inlined verbatim.
    /// None/empty omits the section; the file path is never sent.
    pub description: Option<&'a str>,
    /// One-shot operator instructions captured at dispatch; persisted only in
    /// the run snapshot (sidecar), never written back to the vault.
    pub operator_note: Option<&'a str>,
    pub stage: Option<&'a Stage>,
    /// Prior comments on this node (author, body), oldest first. Only the last
    /// [`MAX_PROMPT_COMMENTS`] are included.
    pub comments: &'a [(String, String)],
}

pub struct BuiltPrompt {
    /// The user-facing task prompt (positional arg to `herdr agent prompt`).
    pub prompt: String,
    /// System prompt: stage file (if any) + the unconditional protocol trailer.
    pub system: Option<String>,
}

/// Appended to every run's system prompt, regardless of stage config.
const PROTOCOL_TRAILER: &str = "## roadboard protocol\n\
You are running a roadboard task ($ROADBOARD_NODE_ID is preset). When the task's \
goal is met you MUST finish with exactly two commands: first \
`roadboard comment \"<your results, files touched, findings>\"`, then \
`roadboard done --outcome ok`. If the goal was NOT met — something failed or you \
got stuck — use `roadboard done --outcome fail --summary \"<why>\"`. Always comment \
before done. Never move/cancel/retry the node yourself, and never edit roadmap.md \
or roadmap-details/. Finishing or going idle WITHOUT `roadboard done` leaves the \
node unreviewed — a run is never auto-completed; the human checks the final box.";

/// One-line close-out reminder placed at the END of the user prompt. The system
/// trailer alone is not enough: weaker models drift after a few turns, and the
/// end of the user prompt is where instruction following is strongest.
const CLOSEOUT: &str = "(When the task goal is met, finish with \
`roadboard comment \"<results>\"` then `roadboard done --outcome ok` — or \
`--outcome fail` if the goal was not met. Without `roadboard done` the node is \
left waiting for human review.)";

/// Closing line for a handoff to a herdr-projects coordinator. A coordinator
/// is not a dispatched roadboard agent: it has no run id and must NOT call
/// `roadboard done` (that verb only closes a real run). Results come back as a
/// normal chat reply; the human keeps the roadmap state transition.
fn coordinator_closeout(id: &str) -> String {
    format!(
        "(This is a roadboard roadmap handoff for node {id}. Work toward the goal using your \
         normal project/thread workflow. When the goal is met — or you are blocked — report the \
         outcome in your reply so the human can review it. Do not edit roadmap.md or \
         roadmap-details/ yourself; the human flips the roadmap mark.)"
    )
}

/// Assemble the prompt for a coordinator handoff: same chain/description/
/// checklist/comments/note context as a dispatch, but a chat-oriented closeout
/// and no system-prompt protocol trailer.
pub fn build_coordinator(i: &PromptInputs<'_>) -> Option<String> {
    let r = i.tree.find(i.id)?;
    if r.node.kind != NodeKind::Task {
        return None;
    }
    Some(assemble(i, None, &coordinator_closeout(i.id)).prompt)
}

pub fn build(i: &PromptInputs<'_>) -> Option<BuiltPrompt> {
    let r = i.tree.find(i.id)?;
    if r.node.kind != NodeKind::Task {
        return None;
    }
    Some(assemble(i, Some(PROTOCOL_TRAILER), CLOSEOUT))
}

fn assemble(i: &PromptInputs<'_>, system_trailer: Option<&str>, closeout: &str) -> BuiltPrompt {
    let r = i.tree.find(i.id).expect("caller validated node id");
    let node = r.node;
    let mut p = String::new();
    // 1. chain + ancestors
    let mut path: Vec<&str> = vec![r.chain];
    for a in &r.ancestors {
        path.push(a.text.as_str());
    }
    p.push_str(&format!("Work chain: {}\n", path.join(" > ")));

    // 2. node text + id
    p.push_str(&format!("Task: {} ({})\n\n", node.text, i.id));

    // 3. description: the detail note's `## Description` section, inlined.
    //    No file path is ever given — only this section reaches the agent.
    if let Some(desc) = i.description.map(str::trim).filter(|s| !s.is_empty()) {
        p.push_str("## Description\n");
        p.push_str(desc);
        p.push_str("\n\n");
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

    // 5. prior comments (context for retries / later stages).
    if !i.comments.is_empty() {
        let start = i.comments.len().saturating_sub(MAX_PROMPT_COMMENTS);
        p.push_str("## Prior comments\n");
        for (author, body) in &i.comments[start..] {
            p.push_str(&format!("{author}: {body}\n"));
        }
        p.push('\n');
    }

    // 6. stage one-liner (the stage system text goes in the system prompt).
    if let Some(st) = i.stage {
        p.push_str(&format!("Stage: {}\n\n", st.name));
    }

    // 7. one-shot operator instructions for THIS run (after the durable context,
    //    just before the closeout reminder).
    if let Some(note) = i.operator_note.map(str::trim).filter(|s| !s.is_empty()) {
        p.push_str("## Operator note\n");
        p.push_str(note);
        p.push_str("\n\n");
    }

    // 8. closeout at the very end of the user prompt.
    p.push_str(closeout);

    // System = stage file content (if any) + the protocol trailer, when this is
    // a dispatched run. A coordinator handoff carries no injected system.
    let system = match system_trailer {
        None => None,
        Some(trailer) => {
            let stage_sys = i.stage.and_then(|st| {
                st.system_prompt_file.as_ref().map(|f| {
                    std::fs::read_to_string(f).unwrap_or_else(|_| {
                        format!(
                            "# stage {}\n(system prompt file missing: {})\n",
                            st.name,
                            f.display()
                        )
                    })
                })
            });
            Some(match stage_sys {
                Some(s) => format!("{s}\n\n{trailer}"),
                None => trailer.to_string(),
            })
        }
    };

    BuiltPrompt { prompt: p, system }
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
        assert!(
            build(&PromptInputs {
                tree: &tree,
                id: "r9",
                description: None,
                operator_note: None,
                stage: None,
                comments: &[]
            })
            .is_none()
        );
    }

    #[test]
    fn unknown_id_returns_none() {
        let tree = mixed_tree();
        assert!(
            build(&PromptInputs {
                tree: &tree,
                id: "r404",
                description: None,
                operator_note: None,
                stage: None,
                comments: &[]
            })
            .is_none()
        );
    }

    #[test]
    fn sections_in_order() {
        let tree = mixed_tree();
        let st = stage("impl", None);
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: Some("Ship the widget with tests"),
            operator_note: Some("focus on the flaky edge case"),
            stage: Some(&st),
            comments: &[],
        })
        .unwrap();

        let p = &built.prompt;
        let i_chain = p.find("Work chain: Chain A > parent group").unwrap();
        let i_task = p.find("Task: do the thing (r1)").unwrap();
        let i_desc_h = p.find("## Description").unwrap();
        let i_desc = p.find("Ship the widget with tests").unwrap();
        let i_check = p
            .find("Unfinished sub-tasks (treat as an acceptance checklist):")
            .unwrap();
        let i_stage = p.find("Stage: impl").unwrap();
        let i_note_h = p.find("## Operator note").unwrap();
        let i_note = p.find("focus on the flaky edge case").unwrap();
        let i_closeout = p.find("(When the task goal is met").unwrap();
        assert!(i_chain < i_task);
        assert!(i_task < i_desc_h);
        assert!(i_desc_h < i_desc);
        assert!(i_desc < i_check);
        assert!(i_check < i_stage);
        assert!(i_stage < i_note_h);
        assert!(i_note_h < i_note);
        assert!(i_note < i_closeout);
        // Closeout is the tail of the user prompt.
        assert!(p.ends_with("left waiting for human review.)"));
        // The protocol trailer lives in the system prompt.
        let sys = built.system.as_deref().unwrap();
        assert!(sys.contains("## roadboard protocol"));
        assert!(sys.contains("roadboard done --outcome ok"));
    }

    #[test]
    fn description_inlined_and_never_a_file_path() {
        let tree = mixed_tree();
        let with = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: Some("Ship the widget with tests"),
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(
            with.prompt
                .contains("## Description\nShip the widget with tests")
        );
        assert!(!with.prompt.contains("First read the task detail note"));
        assert!(!with.prompt.contains("roadmap-details/"));
        let without = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(!without.prompt.contains("## Description"));
        assert!(!without.prompt.contains("First read the task detail note"));
        // Blank/whitespace descriptions are omitted.
        let blank = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: Some("   \n "),
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(!blank.prompt.contains("## Description"));
    }

    #[test]
    fn operator_note_present_and_absent() {
        let tree = mixed_tree();
        let with = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: Some("only touch src/foo.rs"),
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(
            with.prompt
                .contains("## Operator note\nonly touch src/foo.rs")
        );
        let without = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(!without.prompt.contains("## Operator note"));
    }

    #[test]
    fn checklist_excludes_done_and_cancelled() {
        let tree = mixed_tree();
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        let p = &built.prompt;
        for included in [
            "open child",
            "ready child",
            "started child",
            "blocked child",
            "review child",
        ] {
            assert!(
                p.contains(&format!("- [ ] {included}")),
                "missing {included}"
            );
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
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(!built.prompt.contains("Unfinished sub-tasks"));
    }

    #[test]
    fn no_stage_means_no_stage_line_but_protocol_trailer_still_present() {
        let tree = mixed_tree();
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &[],
        })
        .unwrap();
        assert!(!built.prompt.contains("Stage: "));
        // The reporting protocol is now in the system prompt, always present.
        let sys = built
            .system
            .as_deref()
            .expect("system trailer always present");
        assert!(sys.contains("## roadboard protocol"));
        // User prompt ends with the closeout reminder.
        assert!(built.prompt.contains("(When the task goal is met"));
    }

    #[test]
    fn prior_comments_are_included_and_capped() {
        let tree = mixed_tree();
        let comments: Vec<(String, String)> = (0..25)
            .map(|n| (format!("agent:r{n}"), format!("comment {n}")))
            .collect();
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: None,
            comments: &comments,
        })
        .unwrap();
        // Only the last MAX_PROMPT_COMMENTS (20) are included.
        assert!(!built.prompt.contains("comment 0"));
        assert!(built.prompt.contains("comment 5"));
        assert!(built.prompt.contains("comment 24"));
        assert!(built.prompt.contains("## Prior comments"));
    }

    #[test]
    fn system_prompt_file_read_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("sys.md");
        std::fs::write(&f, "STAGE SYSTEM PROMPT").unwrap();
        let tree = mixed_tree();
        let st = stage("impl", Some(f.clone()));
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: Some(&st),
            comments: &[],
        })
        .unwrap();
        let sys = built.system.as_deref().unwrap();
        assert!(sys.starts_with("STAGE SYSTEM PROMPT"));
        assert!(
            sys.contains("## roadboard protocol"),
            "system appends the trailer: {sys}"
        );
    }

    #[test]
    fn missing_system_prompt_file_falls_back_without_panic() {
        let tree = mixed_tree();
        let missing = Path::new("/nonexistent/roadboard/missing-sys.md");
        let st = stage("impl", Some(missing.to_path_buf()));
        let built = build(&PromptInputs {
            tree: &tree,
            id: "r1",
            description: None,
            operator_note: None,
            stage: Some(&st),
            comments: &[],
        })
        .unwrap();
        let sys = built.system.expect("fallback text must be provided");
        assert!(sys.contains("impl"), "fallback names the stage: {sys}");
        assert!(
            sys.contains("missing-sys.md"),
            "fallback names the file: {sys}"
        );
        assert!(sys.contains("system prompt file missing"));
    }

    #[test]
    fn node_kind_is_task() {
        // Sanity: the parsed r1 really is a task.
        let tree = mixed_tree();
        assert_eq!(tree.find("r1").unwrap().node.kind, NodeKind::Task);
    }
}
