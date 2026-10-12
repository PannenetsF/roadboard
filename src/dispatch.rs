//! Phase B: dispatch one node into a real, visible herdr agent pane.
//!
//! Flow: resolve workspace → reuse or split a stable `road-rN` pane → start the
//! harness with a snapshot system-prompt file → submit prompt → wait for settle
//! → persist outcome. The daemon drives this; the agent itself reports via the
//! `roadboard` CLI (skill), which calls back over the socket.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::config::{Config, Stage};
use crate::error::{RoadError, RoadResult};
use crate::herdr_cli::HerdrCli;
use crate::model::Tree;
use crate::obsidian::{Edit, Gateway};
use crate::paths::Paths;
use crate::prompt;
use crate::store::Store;

const PANE_PREFIX: &str = "road-";

pub struct Dispatcher<'a> {
    pub cfg: &'a Config,
    pub paths: &'a Paths,
    pub herdr: &'a HerdrCli,
    pub gateway: &'a Gateway,
    pub store: &'a Mutex<Store>,
}

impl<'a> Dispatcher<'a> {
    /// Dispatch node `id`. `workspace_id` comes from the TUI pane's env (never
    /// guessed). When None, uses herdr's focused workspace.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch(
        &self,
        tree: &Tree,
        id: &str,
        stage: Option<&Stage>,
        workspace_id: Option<&str>,
        cwd_override: Option<&str>,
        resume: bool,
        operator_note: Option<&str>,
    ) -> RoadResult<i64> {
        let r = tree.find(id).ok_or_else(|| RoadError::NotFound(id.into()))?;
        if r.node.kind != crate::model::NodeKind::Task {
            return Err(RoadError::Dispatch("group nodes cannot be dispatched".into()));
        }
        if stage.is_some_and(|s| s.require_children_done) && r.node.has_open_task_children() {
            return Err(RoadError::Dispatch("node has unfinished task children".into()));
        }
        if self.store.lock().unwrap().open_run(id)?.is_some() {
            return Err(RoadError::Dispatch("node already has an open run".into()));
        }

        // Resolve execution location: own detail frontmatter → ancestor detail
        // → chain config → global defaults. A per-dispatch CLI --cwd still wins
        // (explicit operator override).
        let roadmap = self.cfg.path.clone();
        let resolved = crate::binding::resolve(tree, self.cfg, id, &|node_id| {
            crate::paths::detail_path(&roadmap, node_id)
        });
        let cwd = match cwd_override {
            Some(c) => PathBuf::from(c),
            None => resolved
                .cwd
                .clone()
                .ok_or_else(|| RoadError::Dispatch("no cwd resolved; bind one in the detail note/chain config or open the target workspace".into()))?,
        };
        if !cwd.is_dir() {
            return Err(RoadError::Dispatch(format!(
                "dispatch cwd does not exist: {} — bind a valid cwd in the detail note or chain config",
                cwd.display()
            )));
        }
        let harness_owned = stage
            .and_then(|s| s.harness.clone())
            .or_else(|| resolved.harness.clone())
            .unwrap_or_else(|| self.cfg.dispatch.harness.clone());
        let harness = harness_owned.as_str();
        let timeout_min = stage
            .and_then(|s| s.timeout_minutes)
            .or(resolved.timeout_minutes)
            .unwrap_or(self.cfg.dispatch.default_timeout_minutes);
        let timeout_ms = (timeout_min as i64) * 60_000;

        let store = self.store.lock().unwrap();
        let built = self.build_prompt(tree, id, stage, operator_note, &store)?;
        drop(store);

        // Persist the run (with prompt snapshots) before launching anything.
        let run_id = self.store.lock().unwrap().create_run(
            id,
            stage.map(|s| s.name.as_str()).unwrap_or("run"),
            harness,
            &cwd.to_string_lossy(),
            &serde_json::to_string(&self.cfg.dispatch.extra_agent_args).unwrap_or_default(),
            &built.prompt,
            built.system.as_deref(),
            None,
            workspace_id,
            Some(timeout_ms),
        )?;

        // Write the system-prompt snapshot file (harness --append-system-prompt-file).
        let sys_file = self.paths.run_prompt(run_id);
        if let Some(parent) = sys_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(sys) = &built.system {
            std::fs::write(&sys_file, sys)?;
        }

        // Everything after the run row exists can fail against herdr. Run that
        // launch in a closure so ANY failure (workspace resolve, split, or
        // agent_start — notably agent_name_taken) cancels the run instead of
        // leaking an open row that would wedge the node against future dispatch.
        let launch: RoadResult<(String, String, Option<String>)> = (|| {
            // Resolve workspace, highest precedence first:
            //   1. a workspace PINNED on the node/ancestor/chain binding
            //      (detail frontmatter `workspace:` or [[chains]] config) —
            //      binding wins over wherever the client happens to run;
            //   2. the dispatching client's own pane (HERDR_WORKSPACE_ID);
            //   3. an already-open workspace whose pane cwd matches this cwd;
            //   4. herdr's focused workspace.
            let ws = match resolved.workspace.clone().or_else(|| workspace_id.map(str::to_string)) {
                Some(w) => w,
                None => self
                    .workspace_for_cwd(&cwd)?
                    .or_else(|| self.herdr.focused_workspace().ok().flatten())
                    .ok_or_else(|| {
                        RoadError::Herdr("no herdr workspace is bound or focused; pin one in the detail note or open a target workspace".into())
                    })?,
            };

            // Reuse a live pane in this workspace whose terminal title holds the
            // label, else split a fresh one.
            let label = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
            let panes = self.herdr.panes(Some(&ws))?;

            // Reuse ONLY a pane we previously recorded for THIS node and that is
            // still alive. Matching by an exact stored pane_id avoids the
            // road-1 ⊂ road-10 substring collision; we never infer ownership from
            // a terminal title.
            let prior_pane = self.store.lock().unwrap().last_pane_id(id)?;
            let had_prior_pane = prior_pane.is_some();
            // A matched live pane that ALREADY hosts one of our agents is an idle
            // conversation: we continue it with another `agent prompt` and must
            // NOT `agent start` (herdr rejects that with agent_pane_busy). Only a
            // bare shell needs a fresh `agent start`.
            let matched = prior_pane.and_then(|pid| {
                panes
                    .iter()
                    .find(|p| p.pane_id == pid)
                    .map(|p| (p.pane_id.clone(), !p.agent.is_empty(), p.session_id().map(str::to_string)))
            });
            let (pane_id, reuse_agent_session) = match matched {
                // Alive pane with an attached agent → continue that session.
                Some((pid, true, sess)) => (pid, sess),
                // Alive pane but a bare shell → fall through to start below.
                Some((pid, false, _)) => (pid, None),
                None => {
                    // No live pane for this node: give the agent its OWN tab in
                    // the workspace (background) so dispatch never splits the
                    // caller's working layout. The tab label is the node label;
                    // repeat runs reuse the pane while that tab stays alive.
                    let mut envs = HashMap::new();
                    envs.insert("ROADBOARD_NODE_ID".into(), id.to_string());
                    envs.insert("ROADBOARD_RUN_ID".into(), run_id.to_string());
                    envs.insert("ROADBOARD_SOCKET".into(), self.paths.socket_string());
                    // Ensure the agent can invoke bare `roadboard ...`: prepend the
                    // directory holding the running binary to the pane's PATH.
                    if let Ok(exe) = std::env::current_exe()
                        && let Some(dir) = exe.parent()
                    {
                        let cur = std::env::var("PATH").unwrap_or_default();
                        let path = if cur.is_empty() {
                            dir.to_string_lossy().into_owned()
                        } else {
                            format!("{}:{}", dir.display(), cur)
                        };
                        envs.insert("PATH".into(), path);
                    }
                    let newpane = self.herdr.create_tab(&ws, Some(&cwd), &envs, &label, false)?;
                    (newpane, None)
                }
            };

            // Start the harness. Resume from the last PERSISTED conversation id
            // (captured on a prior run), so a closed pane continues the same
            // session; never borrow another node's pane/session.
            let mut agent_args = self.cfg.dispatch.extra_agent_args.clone();
            if built.system.is_some() {
                agent_args.push("--append-system-prompt-file".into());
                agent_args.push(sys_file.to_string_lossy().into_owned());
            }
            if resume
                && let Some(sid) = self.store.lock().unwrap().last_session_id(id)?
            {
                agent_args.push("--resume".into());
                agent_args.push(sid);
            }

            // Continue the existing idle agent conversation (no `agent start`);
            // record the session it already holds.
            if let Some(sess) = reuse_agent_session {
                return Ok((pane_id, label, Some(sess.to_string())));
            }

            // herdr rejects a duplicate agent NAME globally — even the prior run's
            // agent, once it has finished (status=Done), keeps owning the name. So a
            // node's FIRST run takes the plain label; every later run on a fresh
            // shell/pane gets a per-run unique name. The pane TAB title stays
            // node-based (`rename` above), so the UI is unaffected.
            let agent_name = if had_prior_pane {
                format!("{label}-{run_id}")
            } else {
                label.clone()
            };

            let session = self.herdr.agent_start(&agent_name, harness, &pane_id, &agent_args)?;
            Ok((pane_id, label, session))
        })();

        let (pane_id, label, session) = match launch {
            Ok(v) => v,
            Err(e) => {
                // Cancel the just-created run so the node is free to retry.
                let _ = self.store.lock().unwrap().finish_run(
                    run_id,
                    "cancelled",
                    Some("cancelled"),
                    Some(&format!("launch failed: {e}")),
                );
                return Err(e);
            }
        };
        self.store.lock().unwrap().attach_pane(run_id, &pane_id, &label, session.as_deref())?;

        // Submit and wait. A wait timeout does NOT kill the agent: mark the run
        // lost and leave the agent visible for a human to take over.
        let deadline = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
        match self.herdr.agent_prompt_wait(&pane_id, &built.prompt, deadline) {
            Ok(state) => {
                if state == "blocked" {
                    self.store.lock().unwrap().add_comment(
                        id, Some(run_id), "system",
                        "agent reported blocked without calling roadboard done",
                    )?;
                }
            }
            Err(e) => {
                self.store.lock().unwrap().add_comment(id, Some(run_id), "system", &format!("wait ended: {e}"))?;
                self.store.lock().unwrap().finish_run(
                    run_id, "lost", Some("timeout"), Some("wait timeout; agent left running"),
                )?;
            }
        }
        Ok(run_id)
    }

    /// Assemble the prompt that WOULD be sent, without creating a run or
    /// touching herdr. Backs the gate's `p` preview and `roadboard preview`.
    pub fn preview_prompt(
        &self,
        tree: &Tree,
        id: &str,
        stage: Option<&Stage>,
        note: Option<&str>,
    ) -> RoadResult<(String, Option<String>)> {
        let store = self.store.lock().unwrap();
        let built = self.build_prompt(tree, id, stage, note, &store)?;
        Ok((built.prompt, built.system))
    }

    /// Shared prompt assembly: the detail's `## Description` (read from disk),
    /// recent comments, an optional one-shot note, and stage context.
    fn build_prompt(
        &self,
        tree: &Tree,
        id: &str,
        stage: Option<&Stage>,
        operator_note: Option<&str>,
        store: &Store,
    ) -> RoadResult<prompt::BuiltPrompt> {
        // Only the detail note's `## Description` section reaches the agent;
        // read it straight from disk (fence-aware extraction in details).
        let detail_abs = crate::paths::detail_path(&self.cfg.path, id);
        let description = crate::details::read_description(&detail_abs);
        // Prior comments give a retry/later-stage run the accumulated context.
        let comments: Vec<(String, String)> = store
            .list_comments(id)
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.author, c.body))
            .collect();
        prompt::build(&prompt::PromptInputs {
            tree,
            id,
            description: description.as_deref(),
            operator_note,
            stage,
            comments: &comments,
        })
        .ok_or_else(|| RoadError::Dispatch("prompt build failed".into()))
    }

    /// Apply the outcome reported via `roadboard done`. Gate the mark transition
    /// through Obsidian, then close the run.
    pub fn complete(
        &self,
        id: &str,
        run_id: i64,
        ok: bool,
        summary: Option<&str>,
        require_children: bool,
    ) -> RoadResult<()> {
        let tree = crate::reconcile::load(&self.cfg.path)?.tree;
        let r = tree.find(id).ok_or_else(|| RoadError::NotFound(id.into()))?;
        if ok && require_children && r.node.has_open_task_children() {
            return Err(RoadError::Dispatch("cannot complete: unfinished children".into()));
        }
        // Success → review (?) — a human checks the final box. Failure → blocked (!).
        let mark = if ok { '?' } else { '!' };
        let cur = r.node.mark.as_ref().map(crate::model::Mark::as_char);
        self.gateway.apply(&[Edit::SetMark { anchor: id.into(), expected: cur, mark }])?;
        let (status, outcome) = if ok { ("done", "ok") } else { ("failed", "fail") };
        self.store.lock().unwrap().finish_run(run_id, status, Some(outcome), summary)?;
        Ok(())
    }

    /// Find an open workspace that already operates in `cwd`: prefer a pane
    /// whose cwd equals it exactly; otherwise the workspace of the pane whose
    /// cwd is the longest prefix (e.g. the repo root for a worktree target).
    /// Returns None when no open workspace matches.
    pub fn workspace_for_cwd(&self, cwd: &std::path::Path) -> RoadResult<Option<String>> {
        let panes = self.herdr.panes(None)?;
        // Exact match first.
        if let Some(p) = panes.iter().find(|p| std::path::Path::new(&p.cwd) == cwd) {
            return Ok(Some(p.workspace_id.clone()));
        }
        // Longest cwd-prefix match (dispatch cwd is inside that pane's tree).
        let mut best: Option<(usize, String)> = None;
        for p in &panes {
            let pc = std::path::Path::new(&p.cwd);
            if cwd.starts_with(pc) {
                let len = p.cwd.len();
                if best.as_ref().is_none_or(|(l, _)| len > *l) {
                    best = Some((len, p.workspace_id.clone()));
                }
            }
        }
        Ok(best.map(|(_, ws)| ws))
    }

    /// Distinct open workspaces with one representative cwd each, for the
    /// "pick a space to bind" prompt. Best-effort: returns [] when herdr is
    /// unavailable.
    pub fn open_workspaces(&self) -> Vec<OpenWorkspace> {
        let panes = match self.herdr.panes(None) {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<OpenWorkspace> = Vec::new();
        for p in panes {
            if p.cwd.is_empty() || out.iter().any(|w: &OpenWorkspace| w.workspace_id == p.workspace_id) {
                continue;
            }
            let label = p.terminal_title.clone();
            out.push(OpenWorkspace { workspace_id: p.workspace_id.clone(), cwd: p.cwd.clone(), focused: p.focused, label });
        }
        out.sort_by(|a, b| b.focused.cmp(&a.focused).then_with(|| a.workspace_id.cmp(&b.workspace_id)));
        out
    }
}

/// An open workspace offered as a bind target.
#[derive(Clone, Debug)]
pub struct OpenWorkspace {
    pub workspace_id: String,
    pub cwd: String,
    pub focused: bool,
    pub label: String,
}
