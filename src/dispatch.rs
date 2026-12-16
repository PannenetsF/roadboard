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
use crate::remote::{MachineCatalog, ReportTransport, SshBridge};
use crate::store::Store;

const PANE_PREFIX: &str = "road-";

/// Result of applying an agent's reported outcome to a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompleteOutcome {
    /// The roadmap mark was flipped to review/blocked.
    MarkSet,
    /// The node was already finalized by a human (`x`/`-`); the run row was
    /// closed but the mark was deliberately left untouched.
    LeftHumanFinal,
}

pub struct Dispatcher<'a> {
    pub cfg: &'a Config,
    pub paths: &'a Paths,
    pub herdr: &'a HerdrCli,
    pub gateway: &'a Gateway,
    pub store: &'a Mutex<Store>,
    /// Present only when the daemon was wired for remote machines.
    pub catalog: Option<&'a MachineCatalog>,
    pub ssh: Option<&'a SshBridge>,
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
        machine_override: Option<&str>,
    ) -> RoadResult<i64> {
        let r = tree
            .find(id)
            .ok_or_else(|| RoadError::NotFound(id.into()))?;
        if r.node.kind != crate::model::NodeKind::Task {
            return Err(RoadError::Dispatch(
                "group nodes cannot be dispatched".into(),
            ));
        }
        if stage.is_some_and(|s| s.require_children_done) && r.node.has_open_task_children() {
            return Err(RoadError::Dispatch(
                "node has unfinished task children".into(),
            ));
        }
        if self.store.lock().unwrap().open_run(id)?.is_some() {
            return Err(RoadError::Dispatch("node already has an open run".into()));
        }

        // Resolve execution location: own detail frontmatter → ancestor detail
        // → chain config → global defaults. Per-dispatch CLI overrides (same
        // precedence tier) still win.
        let roadmap = self.cfg.path.clone();
        let resolved = crate::binding::resolve(tree, self.cfg, id, &|node_id| {
            crate::paths::detail_path(&roadmap, node_id)
        });
        let machine = machine_override
            .map(str::to_string)
            .or(resolved.machine.clone());
        let cwd = match cwd_override {
            Some(c) => PathBuf::from(c),
            None => resolved
                .cwd
                .clone()
                .ok_or_else(|| RoadError::Dispatch("no cwd resolved; bind one in the detail note/chain config or open the target workspace".into()))?,
        };
        // Local runs validate against THIS Mac's filesystem. Remote cwds are
        // validated on the remote host over ssh later (herdr itself does NOT
        // validate --cwd and silently falls back to $HOME).
        if machine.is_none() && !cwd.is_dir() {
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
        let timeout_ms = (timeout_min as i64).saturating_mul(60_000);

        let store = self.store.lock().unwrap();
        let built = self.build_prompt(tree, id, stage, operator_note, &store)?;
        drop(store);

        if let Some(label) = &machine {
            return self.dispatch_remote(
                id,
                label,
                harness,
                timeout_ms,
                &cwd,
                &built,
                resolved.workspace.as_deref(),
                resume,
            );
        }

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
            None,
            None,
            None,
        )?;

        // Write the system-prompt snapshot file (harness --append-system-prompt-file).
        // This is a fallible local write AFTER the run row exists; a disk/perm
        // error here must cancel the run, not leave the node wedged with an open
        // run that can never be retried.
        let sys_file = self.paths.run_prompt(run_id);
        if let Err(e) = (|| -> RoadResult<()> {
            if let Some(parent) = sys_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if let Some(sys) = &built.system {
                std::fs::write(&sys_file, sys)?;
            }
            Ok(())
        })() {
            let _ = self.store.lock().unwrap().finish_run(
                run_id,
                "cancelled",
                Some("cancelled"),
                Some(&format!("launch failed: {e}")),
            );
            return Err(e);
        }

        // Everything after the run row exists can fail against herdr. Run that
        // launch in a closure so ANY failure (workspace resolve, split, or
        // agent_start — notably agent_name_taken) cancels the run instead of
        // leaking an open row that would wedge the node against future dispatch.
        let launch: RoadResult<(String, String, Option<String>)> = (|| {
            if self.herdr.is_hc() {
                let label = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
                let prior_pane = self.store.lock().unwrap().last_pane_id(id, None)?;
                if let Some(pid) = prior_pane
                    && let Ok(info) = self.herdr.hc_get(&pid)
                    && info["state"].as_str() == Some("live")
                    && !crate::herdr_cli::hc_agent_name(&info).is_empty()
                {
                    return Ok((pid, label, None));
                }

                let mut envs = HashMap::new();
                envs.insert("ROADBOARD_NODE_ID".into(), id.to_string());
                envs.insert("ROADBOARD_RUN_ID".into(), run_id.to_string());
                envs.insert("ROADBOARD_SOCKET".into(), self.paths.socket_string());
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

                let mut agent_args = self.cfg.dispatch.extra_agent_args.clone();
                if built.system.is_some() {
                    agent_args.push("--append-system-prompt-file".into());
                    agent_args.push(sys_file.to_string_lossy().into_owned());
                }
                if resume
                    && let Some(sid) = self.store.lock().unwrap().last_session_id(id, None)?
                    && !sid.starts_with("hc:")
                {
                    agent_args.push("--resume".into());
                    agent_args.push(sid);
                }

                let cwd_str = cwd.to_string_lossy().into_owned();
                let tab_id = crate::herdr_cli::hc_new_tab_id();
                let space_id = self.herdr.hc_find_space_for_cwd(&cwd_str, true);
                let mut labels: Vec<(&str, &str)> = vec![
                    ("hp_role", "roadboard"),
                    ("roadboard.node", id),
                    ("herdr.tab", &tab_id),
                ];
                if let Some(sp) = space_id.as_deref() {
                    labels.push(("herdr.space", sp));
                }

                let pane_id = self.herdr.hc_spawn_agent(
                    &cwd_str,
                    harness,
                    &agent_args,
                    &envs,
                    &labels,
                    None,
                )?;
                let ready_timeout = std::time::Duration::from_secs(
                    std::env::var("ROADBOARD_HC_READY_TIMEOUT_SECS")
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|&s| s > 0)
                        .unwrap_or(30),
                );
                self.herdr.hc_wait_ready(&pane_id, ready_timeout)?;
                return Ok((pane_id, label, None));
            }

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
            let prior_pane = self.store.lock().unwrap().last_pane_id(id, None)?;
            let had_prior_pane = prior_pane.is_some();
            // A matched live pane that ALREADY hosts one of our agents is an idle
            // conversation: we continue it with another `agent prompt` and must
            // NOT `agent start` (herdr rejects that with agent_pane_busy). Only a
            // bare shell needs a fresh `agent start`.
            let matched = prior_pane.and_then(|pid| {
                panes.iter().find(|p| p.pane_id == pid).map(|p| {
                    (
                        p.pane_id.clone(),
                        !p.agent.is_empty(),
                        p.session_id().map(str::to_string),
                        p.cwd.clone(),
                    )
                })
            });
            // cwd guard on bare-shell REUSE: a live tab whose agent exited may
            // have been left (by the agent's last command, or a human) in a
            // different directory. Starting a FRESH agent there silently runs in
            // the wrong cwd — the same class herdr's --cwd fallback causes on
            // fresh tabs. In that case abandon reuse and open a fresh tab in the
            // bound cwd. An attached AGENT conversation is left alone: it
            // continues its own session (whose cwd is part of that node's
            // conversation state), and pane ownership is already pinned per node.
            let matched = match matched {
                // bare shell that drifted out of the bound cwd → fresh tab
                Some((_, false, _, pcwd))
                    if !local_cwd_matches(&cwd, std::path::Path::new(&pcwd)) =>
                {
                    None
                }
                Some((pid, has_agent, sess, _)) => Some((pid, has_agent, sess)),
                None => None,
            };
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
                    let newpane = self
                        .herdr
                        .create_tab(&ws, Some(&cwd), &envs, &label, false)?;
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
            if resume && let Some(sid) = self.store.lock().unwrap().last_session_id(id, None)? {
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

            let session = self
                .herdr
                .agent_start(&agent_name, harness, &pane_id, &agent_args)?;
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
        if let Err(e) =
            self.store
                .lock()
                .unwrap()
                .attach_pane(run_id, &pane_id, &label, session.as_deref())
        {
            // Agent already launching in a live pane; cancel the row so the node
            // can retry, recording the orphaned tab instead of wedging open.
            self.cancel_orphaned_agent_run(run_id, id, &label, &pane_id, &e.to_string());
            return Err(e);
        }

        // Submit and wait. A wait timeout does NOT kill the agent: mark the run
        // lost and leave the agent visible for a human to take over.
        let deadline = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
        match self
            .herdr
            .agent_prompt_wait(&pane_id, &built.prompt, deadline)
        {
            Ok(state) => {
                if state == "blocked" {
                    // Annotation only; never let its insert failure abort.
                    let _ = self.store.lock().unwrap().add_comment(
                        id,
                        Some(run_id),
                        "system",
                        "agent reported blocked without calling roadboard done",
                    );
                }
            }
            Err(e) => {
                // Best-effort annotation; it must not prevent the run from being
                // marked lost (which would wedge the node open).
                let _ = self.store.lock().unwrap().add_comment(
                    id,
                    Some(run_id),
                    "system",
                    &format!("wait ended: {e}"),
                );
                let _ = self.store.lock().unwrap().finish_run_if_open(
                    run_id,
                    "lost",
                    Some("timeout"),
                    Some("wait timeout; agent left running"),
                );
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

    /// Start a fresh project coordinator in its own tab and deliver the task.
    /// No roadboard run is created: the human owns the later state transition.
    pub fn handoff_to_coordinator(
        &self,
        tree: &Tree,
        id: &str,
        project: &str,
        operator_note: Option<&str>,
        machine: Option<&str>,
    ) -> RoadResult<String> {
        self.handoff_with_files(tree, id, project, operator_note, machine, &[])
    }

    pub(crate) fn handoff_with_files(
        &self,
        tree: &Tree,
        id: &str,
        project: &str,
        operator_note: Option<&str>,
        machine: Option<&str>,
        keys: &[String],
    ) -> RoadResult<String> {
        let r = tree
            .find(id)
            .ok_or_else(|| RoadError::NotFound(id.into()))?;
        if r.node.kind != crate::model::NodeKind::Task {
            return Err(RoadError::Dispatch(
                "group nodes cannot be dispatched".into(),
            ));
        }
        if !crate::projects::valid_slug(project) {
            return Err(RoadError::Dispatch(format!(
                "invalid project slug {project:?}"
            )));
        }
        // The new-session launch and prompt must succeed before any vault mutation.
        let description =
            crate::details::read_description(&crate::paths::detail_path(&self.cfg.path, id));
        let comments: Vec<(String, String)> = {
            let store = self.store.lock().unwrap();
            store
                .list_comments(id)
                .unwrap_or_default()
                .into_iter()
                .map(|c| (c.author, c.body))
                .collect()
        };
        let prompt = crate::prompt::build_coordinator(&crate::prompt::PromptInputs {
            tree,
            id,
            description: description.as_deref(),
            operator_note,
            stage: None,
            comments: &comments,
        })
        .ok_or_else(|| RoadError::Dispatch("prompt build failed".into()))?;
        let files =
            crate::attachments::Library::new(self.paths, &self.cfg.path).selected(id, keys)?;
        let target = if files.is_empty() {
            crate::projects::coordinator_new(
                project,
                &prompt,
                machine,
                self.herdr,
                self.catalog,
                self.ssh,
            )?
        } else if self.herdr.is_hc() {
            crate::projects::coordinator_new_hc(
                project,
                &prompt,
                machine,
                self.herdr,
                self.catalog,
                Some((id, &files)),
            )?
        } else {
            return Err(RoadError::Dispatch("Attachments require Herdr 2".into()));
        };

        let pane = target.pane_id.clone();
        self.store.lock().unwrap()
            .record_coordinator_handoff(id, project, &target)
            .map_err(|e| RoadError::Other(format!(
                "task delivered to coordinator {project} in pane {pane}, but saving its link failed: {e}; do not resend"
            )))?;
        crate::events::run_update();
        // The link and audit comment survive even if the mark CAS fails.
        // Never resurrect a human final verdict.
        if !matches!(
            r.node.mark,
            Some(crate::model::Mark::Done) | Some(crate::model::Mark::Cancelled)
        ) {
            let cur = r.node.mark.as_ref().map(crate::model::Mark::as_char);
            self.gateway.apply(&[Edit::SetMark {
                anchor: id.into(),
                expected: cur,
                mark: '/',
            }]).map_err(|e| RoadError::Other(format!(
                "task delivered to coordinator {project} in pane {pane} and link saved, but marking started failed: {e}; do not resend"
            )))?;
        }
        Ok(pane)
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
    ) -> RoadResult<CompleteOutcome> {
        let tree = crate::reconcile::load(&self.cfg.path)?.tree;
        let r = tree
            .find(id)
            .ok_or_else(|| RoadError::NotFound(id.into()))?;
        if ok && require_children && r.node.has_open_task_children() {
            return Err(RoadError::Dispatch(
                "cannot complete: unfinished children".into(),
            ));
        }
        let (status, outcome) = if ok {
            ("done", "ok")
        } else {
            ("failed", "fail")
        };
        // A human's final verdict (`x`/done or `-`/cancelled) is authoritative:
        // an agent's late done must never resurrect a finalized or soft-deleted
        // node. Close the run for lifecycle/reap purposes but skip the edit.
        let human_final = matches!(
            r.node.mark,
            Some(crate::model::Mark::Done) | Some(crate::model::Mark::Cancelled)
        );
        if !human_final {
            // Success → review (?) — a human checks the final box. Failure → blocked (!).
            let mark = if ok { '?' } else { '!' };
            let cur = r.node.mark.as_ref().map(crate::model::Mark::as_char);
            self.gateway.apply(&[Edit::SetMark {
                anchor: id.into(),
                expected: cur,
                mark,
            }])?;
        }
        self.store
            .lock()
            .unwrap()
            .finish_run(run_id, status, Some(outcome), summary)?;
        Ok(if human_final {
            CompleteOutcome::LeftHumanFinal
        } else {
            CompleteOutcome::MarkSet
        })
    }

    /// Find an open workspace that already operates in `cwd`: prefer a pane
    /// whose cwd equals it exactly; otherwise the workspace of the pane whose
    /// cwd is the longest prefix (e.g. the repo root for a worktree target).
    /// Returns None when no open workspace matches.
    pub fn workspace_for_cwd(&self, cwd: &std::path::Path) -> RoadResult<Option<String>> {
        workspace_for_cwd_on(self.herdr, cwd)
    }

    /// Distinct open workspaces with one representative cwd each, for the
    /// "pick a space to bind" prompt. Best-effort: returns [] when herdr is
    /// unavailable.
    pub fn open_workspaces(&self) -> Vec<OpenWorkspace> {
        open_workspaces_on(self.herdr)
    }
}

// ---- herdr-scoped workspace helpers (work for local AND remote clients) ----

/// Compare a pane's reported cwd with the dispatch-bound LOCAL cwd. Prefers
/// canonicalized paths (a tab created at `/tmp/x` may report `/private/tmp/x`),
/// falling back to a raw path comparison when either path cannot canonicalize.
fn local_cwd_matches(bound: &std::path::Path, actual: &std::path::Path) -> bool {
    match (bound.canonicalize(), actual.canonicalize()) {
        (Ok(b), Ok(a)) => b == a,
        _ => bound == actual,
    }
}

fn workspace_for_cwd_on(hc: &HerdrCli, cwd: &std::path::Path) -> RoadResult<Option<String>> {
    let panes = hc.panes(None)?;
    if let Some(p) = panes.iter().find(|p| std::path::Path::new(&p.cwd) == cwd) {
        return Ok(Some(p.workspace_id.clone()));
    }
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

pub(crate) fn open_workspaces_on(hc: &HerdrCli) -> Vec<OpenWorkspace> {
    let panes = match hc.panes(None) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<OpenWorkspace> = Vec::new();
    for p in panes {
        if p.cwd.is_empty()
            || out
                .iter()
                .any(|w: &OpenWorkspace| w.workspace_id == p.workspace_id)
        {
            continue;
        }
        out.push(OpenWorkspace {
            workspace_id: p.workspace_id.clone(),
            cwd: p.cwd.clone(),
            focused: p.focused,
            label: p.terminal_title.clone(),
        });
    }
    out.sort_by(|a, b| {
        b.focused
            .cmp(&a.focused)
            .then_with(|| a.workspace_id.cmp(&b.workspace_id))
    });
    out
}

/// Remote cwd matching is string-based (the path does not exist on this Mac):
/// exact, else longest-prefix over the REMOTE panes' cwds. The bound cwd may
/// be `~`/`~/x`; herdr reports absolute pane cwds, so expand the tilde against
/// the discovered remote HOME before comparing (the raw value is still what
/// gets sent on the wire).
pub(crate) fn remote_workspace_for_cwd(
    hc: &HerdrCli,
    cwd: &str,
    remote_home: Option<&str>,
) -> RoadResult<Option<String>> {
    let cwd_raw = cwd.trim_end_matches('/');
    let expanded = remote_home
        .map(|h| crate::remote::expand_remote_tilde(cwd_raw, h))
        .unwrap_or_else(|| cwd_raw.to_string());
    let cwd = expanded.trim_end_matches('/');
    let panes = hc.panes(None)?;
    if let Some(p) = panes.iter().find(|p| p.cwd.trim_end_matches('/') == cwd) {
        return Ok(Some(p.workspace_id.clone()));
    }
    let mut best: Option<(usize, String)> = None;
    for p in &panes {
        let pc = p.cwd.trim_end_matches('/');
        if cwd.starts_with(&format!("{pc}/")) || cwd == pc {
            let len = pc.len();
            if best.as_ref().is_none_or(|(l, _)| len > *l) {
                best = Some((len, p.workspace_id.clone()));
            }
        }
    }
    Ok(best.map(|(_, ws)| ws))
}

impl<'a> Dispatcher<'a> {
    /// The agent is already starting in a live tab we can't safely kill; cancel
    /// the run so the node isn't wedged open and record the orphaned tab for a
    /// human to close. Best-effort: never hides the original launch error.
    fn cancel_orphaned_agent_run(
        &self,
        run_id: i64,
        node_id: &str,
        tab_label: &str,
        pane_id: &str,
        why: &str,
    ) {
        let _ = self.store.lock().unwrap().finish_with_comment(
            run_id,
            node_id,
            "cancelled",
            Some("cancelled"),
            Some(&format!("attach failed: {why}")),
            &format!(
                "run cancelled after attach_pane failed; agent tab {tab_label} ({pane_id}) left running"
            ),
        );
    }

    /// Remote dispatch path. Mirrors the local flow but targets a remote herdr
    /// server, validates the cwd over ssh, stages the system prompt remotely,
    /// and injects the spool/token env (no local socket). Everything after the
    /// run row is created runs inside a cancel-on-failure closure, matching the
    /// local contract.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_remote(
        &self,
        id: &str,
        label: &str,
        harness: &str,
        timeout_ms: i64,
        cwd: &std::path::Path,
        built: &prompt::BuiltPrompt,
        pinned_workspace: Option<&str>,
        resume: bool,
    ) -> RoadResult<i64> {
        let (catalog, ssh) = match (self.catalog, self.ssh) {
            (Some(c), Some(s)) => (c, s),
            _ => {
                return Err(RoadError::Dispatch(
                    "remote support is not wired in this daemon".into(),
                ));
            }
        };
        // Hard-resolve the machine BEFORE creating a run row.
        let m = catalog.resolve(label)?;
        if !HerdrCli::machine_status(&self.cfg.herdr_bin, &m.label).unwrap_or(false) {
            let reconnect = if crate::herdr_cli::is_hc_bin(&self.cfg.herdr_bin) {
                format!("hc machine reconnect {}", m.label)
            } else {
                format!("herdr machine reconnect {}", m.label)
            };
            return Err(RoadError::Herdr(format!(
                "machine {} unreachable; reconnect with `{reconnect}`",
                m.label
            )));
        }
        let rb = ssh.discover(&m)?;
        // Cache discovery for the supervisor.
        let _ = self
            .store
            .lock()
            .unwrap()
            .cache_machine(&crate::store::MachineCacheRow {
                label: m.label.clone(),
                profile_id: Some(m.id.clone()),
                target: Some(m.target.clone()),
                remote_home: Some(rb.home.clone()),
                remote_base: Some(rb.base.clone()),
                login_path: Some(rb.login_path.clone()),
            });
        // Provision the shim+skill and validate the REMOTE cwd before any run.
        ssh.provision(&m, &rb)?;

        let cwd_str = cwd.to_string_lossy();
        if !ssh.cwd_exists(&m, &cwd_str)? {
            return Err(RoadError::Dispatch(format!(
                "remote cwd does not exist on {}: {cwd_str}",
                m.label
            )));
        }

        let token = crate::remote::new_token()?;
        let run_id = self.store.lock().unwrap().create_run(
            id,
            "run",
            harness,
            &cwd_str,
            &serde_json::to_string(&self.cfg.dispatch.extra_agent_args).unwrap_or_default(),
            &built.prompt,
            built.system.as_deref(),
            None,
            None,
            Some(timeout_ms),
            Some(&m.label),
            Some(&token),
            Some(&rb.base),
        )?;

        // Stage the system prompt on the REMOTE host (the harness reads a
        // remote path; the Mac snapshot file is unusable there). Both staging
        // and the endpoint registration run INSIDE the cancel closure below:
        // either can fail (an ssh drop / sqlite error) after the run row
        // exists, and a bare `?` here would leave the node wedged with "already
        // has an open run" and no way to retry.
        let hc = self.herdr.clone().with_machine(m.label.clone());

        // The pane id once launch has resolved one — even a later step failing
        // means a live tab may exist (an agent_start CLI timeout can fire while
        // the agent actually started), so the cancel arm must name it.
        let mut launched_pane: Option<String> = None;
        let launch: RoadResult<(String, String, Option<String>)> = (|| {
            let prepared = ssh.prepare_run(&m, &rb, id, run_id, &token, built.system.as_deref())?;
            self.store
                .lock()
                .unwrap()
                .endpoint_upsert(&m.label, id, &prepared.spool)?;

            // Fail-closed bring-up (G4): shim + a no-op remote call succeed.
            ssh.bringup_probe(&m, &rb)?;

            if hc.is_hc() {
                let label2 = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
                let prior_pane = self
                    .store
                    .lock()
                    .unwrap()
                    .last_pane_id(id, Some(&m.label))?;
                if let Some(pid) = prior_pane
                    && let Ok(info) = hc.hc_get(&pid)
                    && info["state"].as_str() == Some("live")
                    && !crate::herdr_cli::hc_agent_name(&info).is_empty()
                {
                    launched_pane = Some(pid.clone());
                    return Ok((pid, label2, None));
                }

                let mut envs = HashMap::new();
                envs.insert("ROADBOARD_NODE_ID".into(), id.to_string());
                envs.insert("ROADBOARD_RUN_ID".into(), run_id.to_string());
                envs.insert("ROADBOARD_TOKEN".into(), token.clone());
                envs.insert("ROADBOARD_SPOOL".into(), prepared.spool.clone());
                let path = format!("{}/bin:{}", rb.base, rb.login_path);
                envs.insert("PATH".into(), path);

                let mut agent_args = self.cfg.dispatch.extra_agent_args.clone();
                if let Some(staged) = &prepared.staged {
                    if let Some(sys) = built.system.as_deref()
                        && ssh.ensure_staged_file(&m, staged, sys).is_err()
                    {
                        return Err(RoadError::Herdr(
                            "system prompt snapshot missing on the remote host and could not be staged"
                                .into(),
                        ));
                    }
                    agent_args.push("--append-system-prompt-file".into());
                    agent_args.push(staged.clone());
                }
                if resume
                    && let Some(sid) = self
                        .store
                        .lock()
                        .unwrap()
                        .last_session_id(id, Some(&m.label))?
                    && !sid.starts_with("hc:")
                {
                    agent_args.push("--resume".into());
                    agent_args.push(sid);
                }

                let tab_id = crate::herdr_cli::hc_new_tab_id();
                let space_id = hc.hc_find_space_for_cwd(&cwd_str, true);
                let mut labels: Vec<(&str, &str)> = vec![
                    ("hp_role", "roadboard"),
                    ("roadboard.node", id),
                    ("herdr.tab", &tab_id),
                ];
                if let Some(sp) = space_id.as_deref() {
                    labels.push(("herdr.space", sp));
                }

                let newpane = hc.hc_spawn_agent(
                    &cwd_str,
                    harness,
                    &agent_args,
                    &envs,
                    &labels,
                    None,
                )?;
                launched_pane = Some(newpane.clone());

                let ready_timeout = std::time::Duration::from_secs(
                    std::env::var("ROADBOARD_HC_READY_TIMEOUT_SECS")
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|&s| s > 0)
                        .unwrap_or(30),
                );
                let info = hc.hc_wait_ready(&newpane, ready_timeout)?;
                let actual = info["cwd"].as_str().unwrap_or("");
                if !ssh.cwd_guard(&rb.home, &cwd_str, actual) {
                    let _ = hc.close_pane(&newpane);
                    return Err(RoadError::Herdr(format!(
                        "remote tab landed in {actual:?}, not {cwd_str:?} (cwd guard); tab closed"
                    )));
                }
                return Ok((newpane, label2, None));
            }

            // Workspace resolution against the REMOTE server. The client's
            // HERDR_WORKSPACE_ID is deliberately ignored (it is a LOCAL id).
            let ws = match pinned_workspace {
                Some(w) => {
                    let known: Vec<String> = hc
                        .workspaces()?
                        .into_iter()
                        .map(|w| w.workspace_id)
                        .collect();
                    if !known.iter().any(|x| x == w) {
                        return Err(RoadError::Herdr(format!(
                            "pinned workspace {w:?} not open on {}; open: {}",
                            m.label,
                            known.join(", ")
                        )));
                    }
                    w.to_string()
                }
                None => remote_workspace_for_cwd(&hc, &cwd_str, Some(&rb.home))?
                    .or_else(|| hc.focused_workspace().ok().flatten())
                    .ok_or_else(|| {
                        RoadError::Herdr(format!(
                            "no open workspace on {} matches {cwd_str}",
                            m.label
                        ))
                    })?,
            };

            let label2 = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
            let prior_pane = self
                .store
                .lock()
                .unwrap()
                .last_pane_id(id, Some(&m.label))?;
            let had_prior_pane = prior_pane.is_some();
            let matched = prior_pane.and_then(|pid| {
                hc.panes(Some(&ws))
                    .ok()?
                    .into_iter()
                    .find(|p| p.pane_id == pid)
                    .map(|p| {
                        (
                            p.pane_id.clone(),
                            !p.agent.is_empty(),
                            p.session_id().map(str::to_string),
                            p.cwd.clone(),
                        )
                    })
            });
            // Same bare-shell reuse guard as the local path; compare against the
            // REMOTE home (the bound cwd may be ~/… and herdr reports absolute).
            // An attached agent conversation continues regardless (its cwd is
            // part of that node's session; ownership is pinned per node/machine).
            let matched = match matched {
                // bare shell that drifted out of the bound cwd → fresh tab
                Some((_, false, _, pcwd)) if !ssh.cwd_guard(&rb.home, &cwd_str, &pcwd) => None,
                Some((pid, has_agent, sess, _)) => Some((pid, has_agent, sess)),
                None => None,
            };
            let (pane_id, reuse_agent_session) = match matched {
                Some((pid, true, sess)) => (pid, sess),
                Some((pid, false, _)) => (pid, None),
                None => {
                    let mut envs = HashMap::new();
                    envs.insert("ROADBOARD_NODE_ID".into(), id.to_string());
                    envs.insert("ROADBOARD_RUN_ID".into(), run_id.to_string());
                    envs.insert("ROADBOARD_TOKEN".into(), token.clone());
                    envs.insert("ROADBOARD_SPOOL".into(), prepared.spool.clone());
                    // Prepend the remote roadboard bin to the DISCOVERED login
                    // PATH (never a fixed list — G3 preserves nix-profile).
                    let path = format!("{}/bin:{}", rb.base, rb.login_path);
                    envs.insert("PATH".into(), path);
                    let newpane = hc.create_tab(
                        &ws,
                        Some(std::path::Path::new(&cwd_str[..])),
                        &envs,
                        &label2,
                        false,
                    )?;

                    // G4: herdr silently falls back to $HOME for a bad cwd.
                    // Confirm the new pane really landed in the intended dir.
                    let actual = hc
                        .panes(Some(&ws))?
                        .into_iter()
                        .find(|p| p.pane_id == newpane)
                        .map(|p| p.cwd)
                        .unwrap_or_default();
                    if !ssh.cwd_guard(&rb.home, &cwd_str, &actual) {
                        let _ = hc.close_pane(&newpane);
                        return Err(RoadError::Herdr(format!(
                            "remote tab landed in {actual:?}, not {cwd_str:?} (cwd guard); tab closed"
                        )));
                    }
                    (newpane, None)
                }
            };
            launched_pane = Some(pane_id.clone());

            let mut agent_args = self.cfg.dispatch.extra_agent_args.clone();
            if let Some(staged) = &prepared.staged {
                // A concurrent reap gc in another thread can have removed the
                // staged subtree after prepare_run (the spool self-heals, this
                // file does not); restore it immediately before the harness
                // reads it. No-op (one remote `test`) when intact.
                if let Some(sys) = built.system.as_deref()
                    && ssh.ensure_staged_file(&m, staged, sys).is_err()
                {
                    return Err(RoadError::Herdr(
                        "system prompt snapshot missing on the remote host and could not be staged"
                            .into(),
                    ));
                }
                agent_args.push("--append-system-prompt-file".into());
                agent_args.push(staged.clone());
            }
            if resume
                && let Some(sid) = self
                    .store
                    .lock()
                    .unwrap()
                    .last_session_id(id, Some(&m.label))?
            {
                agent_args.push("--resume".into());
                agent_args.push(sid);
            }
            if let Some(sess) = reuse_agent_session {
                return Ok((pane_id, label2, Some(sess)));
            }
            let agent_name = if had_prior_pane {
                format!("{label2}-{run_id}")
            } else {
                label2.clone()
            };
            let session = hc.agent_start(&agent_name, harness, &pane_id, &agent_args)?;
            Ok((pane_id, label2, session))
        })();

        let (pane_id, pane_label, session) = match launch {
            Ok(v) => v,
            Err(e) => {
                // Remote cleanup BEFORE cancelling the row: the one-open-run
                // index then blocks any re-dispatch until this gc has completed,
                // closing the window in which a new run's freshly staged prompt
                // could be removed. The shim recreates the spool dir itself.
                let _ = ssh.gc(&m, &format!("{}/spool/{}", rb.base, id));
                let detail = format!("launch failed: {e}");
                match &launched_pane {
                    // A tab was opened before the failure (and not proven
                    // closed): the agent may actually be running in it
                    // (agent_start can time out remotely after the agent came
                    // up). Cancel the row but leave a human an exact pointer.
                    Some(p) => {
                        let label = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
                        self.cancel_orphaned_agent_run(run_id, id, &label, p, &detail);
                    }
                    None => {
                        let _ = self.store.lock().unwrap().finish_run(
                            run_id,
                            "cancelled",
                            Some("cancelled"),
                            Some(&detail),
                        );
                    }
                }
                return Err(e);
            }
        };
        if let Err(e) = self.store.lock().unwrap().attach_pane(
            run_id,
            &pane_id,
            &pane_label,
            session.as_deref(),
        ) {
            // The agent is already starting in a live tab we can't safely kill;
            // cancel the row (rather than wedge it open) and record where the
            // orphaned agent is so a human can close the tab.
            self.cancel_orphaned_agent_run(run_id, id, &pane_label, &pane_id, &e.to_string());
            return Err(e);
        }

        // Submit WITHOUT --wait and poll the remote pane status. A long blocking
        // wait over the ssh bridge can be torn down on idle and falsely mark a
        // healthy agent lost.
        if let Err(e) = hc.agent_prompt_nowait(&pane_id, &built.prompt) {
            // The prompt never reached the agent, but its tab is live. Finish the
            // row best-effort even if the annotation insert fails, so the node is
            // never left wedged open.
            let _ = self.store.lock().unwrap().add_comment(
                id,
                Some(run_id),
                "system",
                &format!("agent prompt failed: {e}; agent/tab left for inspection"),
            );
            let _ = self.store.lock().unwrap().finish_run_if_open(
                run_id,
                "lost",
                Some("timeout"),
                Some("prompt submission failed"),
            );
            return Ok(run_id);
        }

        let deadline = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
        let started = std::time::Instant::now();
        // First poll 5s after submission, then every 10s. Tests override with
        // ROADBOARD_REMOTE_POLL_MS so the settle loop doesn't burn real seconds.
        let mut interval = remote_poll_interval(5_000);
        // Distinguish a CLEAN pane list that omits our pane (the tab/agent is
        // gone) from a failed probe (the machine itself may be unreachable):
        // only the latter justifies leaving the run open for reconnect.
        let mut clean_misses = 0u32;
        loop {
            std::thread::sleep(interval);
            interval = remote_poll_interval(10_000);
            // The drain supervisor runs in another thread and can close this run at
            // any time (a spooled done, incl. the 24h late-done rescue). Once the
            // run is ended it is no longer this loop's to mark/comment: bail
            // before any state-blind deadline action (GRAFT G8 race).
            let run_open = |this: &Self| {
                this.store
                    .lock()
                    .unwrap()
                    .run_is_open(run_id)
                    .unwrap_or(true)
            };
            if !run_open(self) {
                return Ok(run_id);
            }
            let probe = hc
                .panes(None)
                .map(|ps| ps.into_iter().find(|p| p.pane_id == pane_id));
            let mut deadline_lost = false;
            match probe {
                Ok(Some(p)) => {
                    clean_misses = 0;
                    match p.agent_status.as_str() {
                        "idle" | "done" => return Ok(run_id),
                        "blocked" => {
                            // Annotation only: a DB hiccup must not abort the
                            // settle loop and lose the blocked observation. Skip
                            // it if a concurrent drain already closed the run.
                            if run_open(self) {
                                let _ = self.store.lock().unwrap().add_comment(
                                    id,
                                    Some(run_id),
                                    "system",
                                    "agent reported blocked without calling roadboard done",
                                );
                            }
                            return Ok(run_id);
                        }
                        _ => {
                            deadline_lost = started.elapsed() >= deadline;
                        }
                    }
                }
                Ok(None) => {
                    // A clean pane list with no such pane: the tab is closed.
                    // Confirm across a second poll (like boot adoption), then
                    // mark lost — its spooled done can still rescue within the
                    // 24h late-done window, and reap can proceed afterwards.
                    clean_misses += 1;
                    if clean_misses >= 2 {
                        let _ = self.store.lock().unwrap().add_comment(
                            id,
                            Some(run_id),
                            "system",
                            "the remote agent pane disappeared (the machine stayed reachable); \
                             run marked lost — a spooled done can still reconcile it",
                        );
                        self.store.lock().unwrap().finish_run_if_open(
                            run_id,
                            "lost",
                            Some("timeout"),
                            Some("agent pane disappeared"),
                        )?;
                        return Ok(run_id);
                    }
                }
                Err(_) => {
                    // The pane LIST failed: not evidence the pane is gone (a
                    // herdr/ssh hiccup over the bridge). Never mark lost on this
                    // alone; keep the run open so reports drain on reconnect.
                    clean_misses = 0;
                    if started.elapsed() >= deadline {
                        let _ = self.store.lock().unwrap().add_comment(
                            id,
                            Some(run_id),
                            "system",
                            "contact with the remote machine was lost near the deadline; \
                             run stays open and agent reports will still be ingested on reconnect",
                        );
                        return Ok(run_id);
                    }
                }
            }
            // Deadline with a live, non-idle agent: mark lost, leave the pane.
            if deadline_lost
                && self.store.lock().unwrap().finish_run_if_open(
                    run_id,
                    "lost",
                    Some("timeout"),
                    Some("wait timeout; agent left running"),
                )?
            {
                return Ok(run_id);
            }
        }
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

/// Poll cadence for the remote agent-settle loop. Defaults to 5s for the first
/// poll and 10s subsequently; `ROADBOARD_REMOTE_POLL_MS` shrinks BOTH for tests.
fn remote_poll_interval(default_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(
        std::env::var("ROADBOARD_REMOTE_POLL_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_ms),
    )
}
