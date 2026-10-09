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

const CONTRACT: &str = "汇报规则（必须遵守）：\n\
- 只能通过 `roadboard comment` 汇报进展，完成时调用 `roadboard done --outcome ok|fail --summary \"…\"`。\n\
- done 之前必须先 comment；ok/fail 是语义裁决，不是工具报错。\n\
- 不要自己移动/取消/重跑，不要编辑 roadmap.md 或 roadmap-details/。\n\
- 阻塞需要人决策时：comment 说明，然后 `roadboard done --outcome fail`。\n\
- 你最多把任务推进到待验收；最终勾选完成由人决定。";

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
    p.push_str(&format!("工作链：{}\n", path.join(" > ")));

    // 2. node text + id
    p.push_str(&format!("任务：{}（{}）\n\n", node.text, i.id));

    // 3. detail pointer
    if let Some(rel) = i.detail_rel {
        p.push_str(&format!(
            "先阅读任务描述文件（vault 相对路径）：{rel}。若其中的 cwd/harness 等前置说明与本提示冲突，以描述文件为准并在 comment 中说明。\n\n"
        ));
    }

    // 4. unfinished descendants
    let open: Vec<_> = node
        .children
        .iter()
        .flat_map(subtree)
        .filter(|n| n.kind == NodeKind::Task && !n.mark.as_ref().is_some_and(Mark::is_done))
        .collect();
    if !open.is_empty() {
        p.push_str("未完成的子任务（作为验收清单）：\n");
        for n in open {
            p.push_str(&format!("\t- [ ] {}\n", n.text));
        }
        p.push('\n');
    }

    // 5. stage one-liner + contract
    if let Some(st) = i.stage {
        p.push_str(&format!("当前阶段：{}\n", st.name));
    }
    p.push_str(CONTRACT);

    let system = i.stage.and_then(|st| {
        st.system_prompt_file.as_ref().map(|f| {
            std::fs::read_to_string(f)
                .unwrap_or_else(|_| format!("# stage {}\n(系统提示文件缺失：{})\n", st.name, f.display()))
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
