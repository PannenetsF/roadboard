//! Execution-location resolution for a dispatched node.
//!
//! Precedence (highest first):
//!   1. the node's own detail-note frontmatter (`cwd` / `harness` /
//!      `timeout_minutes`);
//!   2. the nearest ancestor task/group that has a detail note binding;
//!   3. the chain-level `[[chains]]` config whose name matches the `## heading`;
//!   4. the global `[dispatch]` config defaults (and, for workspace, the
//!      currently focused herdr workspace).
//!
//! Detail frontmatter is a tiny, deliberately hand-parsed subset of YAML: only
//! top-level scalar keys `cwd`, `harness`, `timeout_minutes`, `workspace`,
//! `machine` are read, so the project needs no YAML dependency.
//!
//! Bindings are execution settings living partly in vault detail notes. A `~`
//! prefix in `cwd` is expanded from $HOME of the machine that runs the agent:
//! when the node is bound to a remote machine the tilde is LEFT UNTOUCHED (the
//! remote herdr server / remote shell expands it), never against this Mac.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::model::Tree;

/// A fully resolved "where and how to run" for one node.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ResolvedBinding {
    pub cwd: Option<PathBuf>,
    pub harness: Option<String>,
    pub timeout_minutes: Option<u64>,
    /// Pinned herdr workspace id (detail/ancestor/chain). When set it beats the
    /// workspace the dispatching client runs in.
    pub workspace: Option<String>,
    /// Remote herdr machine label (detail/ancestor/chain). None = the local
    /// server. When set, `cwd` is a REMOTE path and is not tilde-expanded here.
    pub machine: Option<String>,
    /// herdr-projects slug to hand the node off to (via its registered
    /// coordinator) instead of spawning a road-rN agent. Inherited like cwd.
    pub project: Option<String>,
    /// Where each field came from, for the dry-run preview/debugging.
    pub sources: Sources,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Sources {
    pub cwd: Option<BindingSource>,
    pub harness: Option<BindingSource>,
    pub timeout_minutes: Option<BindingSource>,
    pub workspace: Option<BindingSource>,
    pub machine: Option<BindingSource>,
    pub project: Option<BindingSource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingSource {
    /// The node's own detail note (id given).
    Detail(String),
    /// A detail note of an ancestor task/group (id given).
    Ancestor(String),
    /// `[[chains]]` config matching the chain title.
    Chain,
    /// `[dispatch]` global default.
    Defaults,
}

impl BindingSource {
    /// Used in dry-run plain-text output.
    #[allow(dead_code)]
    fn label(&self) -> String {
        match self {
            BindingSource::Detail(id) => format!("detail:{id}"),
            BindingSource::Ancestor(id) => format!("ancestor:{id}"),
            BindingSource::Chain => "chain config".into(),
            BindingSource::Defaults => "defaults".into(),
        }
    }
}

/// Parse the supported scalar keys out of a markdown file's leading YAML
/// frontmatter. Missing file → empty map (notes are optional).
pub fn parse_frontmatter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(rest) = text.strip_prefix("---") else {
        return out;
    };
    // Closing fence on its own line.
    let end = rest.find("\n---");
    let block = match end {
        Some(i) => &rest[..i],
        None => return out,
    };
    for raw in block.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        // Only read scalar `key: value`; nested maps/lists are ignored.
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if matches!(
                key,
                "cwd" | "harness" | "timeout_minutes" | "workspace" | "machine" | "project"
            ) {
                out.insert(
                    key.to_string(),
                    v.trim().trim_matches('"').trim_matches('\'').to_string(),
                );
            }
        }
    }
    out
}

fn expand_tilde(p: &str) -> PathBuf {
    let p = p.trim();
    if let Some(rest) = p.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if p == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(p)
}

/// A detail binding read from a note, if that note exists.
fn detail_binding(detail_abs: &Path) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(detail_abs).ok()?;
    let fm = parse_frontmatter(&text);
    (!fm.is_empty()).then_some(fm)
}

/// Resolve execution settings for node `id`. `detail_for(id) -> PathBuf` maps a
/// node id to its detail note (provided by the caller so this module stays
/// filesystem-layout agnostic).
pub fn resolve<F>(tree: &Tree, cfg: &Config, id: &str, detail_for: &F) -> ResolvedBinding
where
    F: Fn(&str) -> PathBuf,
{
    let mut out = ResolvedBinding::default();

    // 1/2. Node's own detail, then nearest ancestor that carries a binding.
    if let Some(r) = tree.find(id) {
        // Own note.
        apply_detail(&mut out, detail_for(id), id, false);

        // Walk ancestors nearest-first (NodeRef.ancestors is nearest first);
        // only fill fields still unset.
        for anc in r.ancestors {
            if let Some(aid) = anc.id.as_ref() {
                apply_detail(&mut out, detail_for(aid.as_str()), aid.as_str(), true);
            }
        }

        // 3. Chain config.
        if let Some(ch) = cfg.chain(r.chain) {
            if out.cwd.is_none()
                && let Some(c) = &ch.cwd
            {
                out.cwd = Some(c.clone());
                out.sources.cwd = Some(BindingSource::Chain);
            }
            if out.harness.is_none()
                && let Some(h) = &ch.harness
            {
                out.harness = Some(h.clone());
                out.sources.harness = Some(BindingSource::Chain);
            }
            if out.timeout_minutes.is_none()
                && let Some(t) = ch.timeout_minutes
            {
                out.timeout_minutes = Some(t);
                out.sources.timeout_minutes = Some(BindingSource::Chain);
            }
            if out.workspace.is_none()
                && let Some(w) = &ch.workspace
                && !w.trim().is_empty()
            {
                out.workspace = Some(w.trim().to_string());
                out.sources.workspace = Some(BindingSource::Chain);
            }
            if out.machine.is_none()
                && let Some(m) = &ch.machine
                && !m.trim().is_empty()
            {
                out.machine = Some(m.trim().to_string());
                out.sources.machine = Some(BindingSource::Chain);
            }
        }
    }

    // 4. Global dispatch defaults.
    if out.cwd.is_none() {
        let d = cfg.dispatch.cwd.clone();
        if !d.as_os_str().is_empty() {
            out.cwd = Some(d);
            out.sources.cwd = Some(BindingSource::Defaults);
        }
    }
    if out.harness.is_none() && !cfg.dispatch.harness.is_empty() {
        out.harness = Some(cfg.dispatch.harness.clone());
        out.sources.harness = Some(BindingSource::Defaults);
    }
    if out.timeout_minutes.is_none() {
        out.timeout_minutes = Some(cfg.dispatch.default_timeout_minutes);
        out.sources.timeout_minutes = Some(BindingSource::Defaults);
    }

    // Tilde expansion is decided by the FINAL machine: expand against THIS
    // Mac's $HOME only for a local binding. A remote cwd keeps its leading `~`
    // verbatim for the remote server/shell to expand.
    if out.machine.is_none()
        && let Some(c) = out.cwd.take()
    {
        out.cwd = Some(expand_tilde(&c.to_string_lossy()));
    }

    out
}

fn apply_detail(out: &mut ResolvedBinding, detail_abs: PathBuf, id: &str, ancestor: bool) {
    let Some(fm) = detail_binding(&detail_abs) else {
        return;
    };
    let src = if ancestor {
        BindingSource::Ancestor(id.to_string())
    } else {
        BindingSource::Detail(id.to_string())
    };
    if out.cwd.is_none()
        && let Some(c) = fm.get("cwd")
        && !c.trim().is_empty()
    {
        // Keep the cwd RAW here (no tilde expansion): the final machine in
        // resolve() decides whether to expand it against this Mac or pass it
        // verbatim to a remote host.
        out.cwd = Some(PathBuf::from(c.trim()));
        out.sources.cwd = Some(src.clone());
    }
    if out.harness.is_none()
        && let Some(h) = fm.get("harness")
        && !h.trim().is_empty()
    {
        out.harness = Some(h.trim().to_string());
        out.sources.harness = Some(src.clone());
    }
    if out.timeout_minutes.is_none()
        && let Some(t) = fm.get("timeout_minutes")
        && let Ok(n) = t.trim().parse::<u64>()
    {
        out.timeout_minutes = Some(n);
        out.sources.timeout_minutes = Some(src.clone());
    }
    if out.workspace.is_none()
        && let Some(w) = fm.get("workspace")
        && !w.trim().is_empty()
    {
        out.workspace = Some(w.trim().to_string());
        out.sources.workspace = Some(src.clone());
    }
    if out.machine.is_none()
        && let Some(mch) = fm.get("machine")
        && !mch.trim().is_empty()
    {
        out.machine = Some(mch.trim().to_string());
        out.sources.machine = Some(src.clone());
    }
    if out.project.is_none()
        && let Some(p) = fm.get("project")
        && !p.trim().is_empty()
    {
        out.project = Some(p.trim().to_string());
        out.sources.project = Some(src);
    }
}

impl ResolvedBinding {
    /// One-line, human-readable source attribution for dry-run output.
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(c) = &self.cwd {
            v.push(format!(
                "cwd     {}  ({})",
                c.display(),
                src(&self.sources.cwd)
            ));
        } else {
            v.push("cwd     <unset — will use focused workspace or fail>".into());
        }
        if let Some(h) = &self.harness {
            v.push(format!("harness {}  ({})", h, src(&self.sources.harness)));
        }
        if let Some(t) = self.timeout_minutes {
            v.push(format!(
                "timeout {} min  ({})",
                t,
                src(&self.sources.timeout_minutes)
            ));
        }
        if let Some(w) = &self.workspace {
            v.push(format!(
                "workspace {}  ({})",
                w,
                src(&self.sources.workspace)
            ));
        }
        match &self.machine {
            Some(m) => v.push(format!("machine @{}  ({})", m, src(&self.sources.machine))),
            None => v.push("machine <local>".into()),
        }
        match &self.project {
            Some(p) => v.push(format!("project {}  ({})", p, src(&self.sources.project))),
            None => v.push("project <none — Enter spawns a road-rN agent>".into()),
        }
        v
    }
}

fn src(s: &Option<BindingSource>) -> &'static str {
    match s {
        Some(BindingSource::Detail(_)) => "own detail note",
        Some(BindingSource::Ancestor(_)) => "ancestor detail note",
        Some(BindingSource::Chain) => "chain config",
        Some(BindingSource::Defaults) => "global defaults",
        None => "-",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChainBinding, Config, DispatchConfig};
    use crate::model::{Chain, Mark, Node, NodeId, NodeKind};
    use std::fs;

    fn task(id: Option<&str>, text: &str, children: Vec<Node>) -> Node {
        Node {
            id: id.map(|s| NodeId(s.to_string())),
            kind: NodeKind::Task,
            line: 0,
            indent: "\t".into(),
            text: text.into(),
            mark: Some(Mark::Open),
            children,
        }
    }
    fn group(id: Option<&str>, text: &str, children: Vec<Node>) -> Node {
        Node {
            id: id.map(|s| NodeId(s.to_string())),
            kind: NodeKind::Group,
            line: 0,
            indent: String::new(),
            text: text.into(),
            mark: None,
            children,
        }
    }

    fn cfg(cwd: &str, chain: Option<ChainBinding>) -> Config {
        Config {
            vault_name: "obsidian".into(),
            path: "/vault/work/roadmap.md".into(),
            obsidian_bin: "obsidian".into(),
            herdr_bin: "herdr".into(),
            dispatch: DispatchConfig {
                harness: "claude".into(),
                cwd: cwd.into(),
                default_timeout_minutes: 30,
                extra_agent_args: vec![],
            },
            stages: vec![],
            chains: chain.into_iter().collect(),
            web: crate::config::WebConfig::default(),
        }
    }

    #[test]
    fn own_detail_overrides_ancestor_chain_and_defaults() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        // parent group r1 binds cwd /parent + harness pi
        fs::write(
            details.join("r1.md"),
            "---\nid: r1\ncwd: /parent\nharness: pi\n---\n",
        )
        .unwrap();
        // child r2 overrides only cwd
        fs::write(details.join("r2.md"), "---\nid: r2\ncwd: /child\n---\n").unwrap();

        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![group(Some("r1"), "g", vec![task(Some("r2"), "t", vec![])])],
            }],
        };
        let chain = ChainBinding {
            name: "C".into(),
            cwd: Some("/chain".into()),
            harness: Some("codex".into()),
            timeout_minutes: Some(9),
            workspace: None,
            machine: None,
        };
        let c = cfg("/default", Some(chain));
        let r2 = resolve(&tree, &c, "r2", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r2.cwd.unwrap(), std::path::PathBuf::from("/child"));
        // harness inherited from ancestor r1 (pi), timeout from chain (9).
        assert_eq!(r2.harness.as_deref(), Some("pi"));
        assert_eq!(r2.timeout_minutes, Some(9));

        let r1 = resolve(&tree, &c, "r1", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r1.cwd.unwrap(), std::path::PathBuf::from("/parent"));
        assert_eq!(r1.harness.as_deref(), Some("pi"));
        assert_eq!(r1.timeout_minutes, Some(9));
    }

    #[test]
    fn own_detail_pins_workspace_over_chain() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        fs::write(details.join("r7.md"), "---\nid: r7\nworkspace: wS\n---\n").unwrap();
        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![task(Some("r7"), "t", vec![])],
            }],
        };
        let chain = ChainBinding {
            name: "C".into(),
            cwd: None,
            harness: None,
            timeout_minutes: None,
            workspace: Some("wR".into()),
            machine: None,
        };
        let c = cfg("/default", Some(chain));
        let r = resolve(&tree, &c, "r7", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r.workspace.as_deref(), Some("wS"));
        assert!(matches!(
            r.sources.workspace,
            Some(BindingSource::Detail(_))
        ));
    }

    #[test]
    fn workspace_falls_back_to_chain_when_unbound() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![task(Some("r8"), "t", vec![])],
            }],
        };
        let chain = ChainBinding {
            name: "C".into(),
            cwd: None,
            harness: None,
            timeout_minutes: None,
            workspace: Some("wR".into()),
            machine: None,
        };
        let c = cfg("/default", Some(chain));
        let r = resolve(&tree, &c, "r8", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r.workspace.as_deref(), Some("wR"));
        assert!(matches!(r.sources.workspace, Some(BindingSource::Chain)));
    }

    #[test]
    fn remote_machine_keeps_remote_tilde_verbatim() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        // Detail binds BOTH machine and a ~ cwd; the tilde must survive for the
        // REMOTE host instead of being expanded against this Mac's HOME.
        fs::write(
            details.join("r1.md"),
            "---\nid: r1\nmachine: ec2-a\ncwd: ~/repo\n---\n",
        )
        .unwrap();
        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![task(Some("r1"), "t", vec![])],
            }],
        };
        let c = cfg("/default", None);
        let r = resolve(&tree, &c, "r1", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r.machine.as_deref(), Some("ec2-a"));
        assert_eq!(r.cwd.unwrap().to_string_lossy(), "~/repo");
        assert!(matches!(r.sources.machine, Some(BindingSource::Detail(_))));
        assert!(matches!(r.sources.cwd, Some(BindingSource::Detail(_))));
    }

    #[test]
    fn chain_machine_is_inherited_and_local_tilde_expands() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        // A child with NO detail inherits the chain machine.
        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![task(Some("r2"), "t", vec![])],
            }],
        };
        let chain = ChainBinding {
            name: "C".into(),
            cwd: Some("~/chain-repo".into()),
            harness: None,
            timeout_minutes: None,
            workspace: None,
            machine: Some("ec2-b".into()),
        };
        let c = cfg("/default", Some(chain));
        let r = resolve(&tree, &c, "r2", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r.machine.as_deref(), Some("ec2-b"));
        // Remote tilde stays verbatim.
        assert_eq!(r.cwd.unwrap().to_string_lossy(), "~/chain-repo");
        assert!(matches!(r.sources.machine, Some(BindingSource::Chain)));

        // Same chain cwd with NO machine: local tilde expands against $HOME.
        let local_chain = ChainBinding {
            name: "C".into(),
            cwd: Some("~/chain-repo".into()),
            harness: None,
            timeout_minutes: None,
            workspace: None,
            machine: None,
        };
        let c2 = cfg("/default", Some(local_chain));
        let r2 = resolve(&tree, &c2, "r2", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(
            r2.cwd.unwrap().to_string_lossy(),
            format!("{home}/chain-repo")
        );
    }

    #[test]
    fn falls_back_to_chain_then_defaults() {
        let t = tempfile::tempdir().unwrap();
        let details = t.path().join("roadmap-details");
        fs::create_dir_all(&details).unwrap();
        let tree = Tree {
            title: None,
            line_count: 0,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![task(Some("r9"), "t", vec![])],
            }],
        };
        let chain = ChainBinding {
            name: "C".into(),
            cwd: Some("/chain".into()),
            harness: None,
            timeout_minutes: None,
            workspace: None,
            machine: None,
        };
        let c = cfg("/default", Some(chain));
        let r = resolve(&tree, &c, "r9", &|id: &str| {
            details.join(format!("{id}.md"))
        });
        assert_eq!(r.cwd.unwrap(), std::path::PathBuf::from("/chain"));
        assert_eq!(r.harness.as_deref(), Some("claude")); // defaults
        assert_eq!(r.timeout_minutes, Some(30)); // defaults
    }
}
