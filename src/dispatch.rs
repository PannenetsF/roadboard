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
    pub fn dispatch(
        &self,
        tree: &Tree,
        id: &str,
        stage: Option<&Stage>,
        workspace_id: Option<&str>,
        resume: bool,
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

        let harness = stage.and_then(|s| s.harness.as_deref()).unwrap_or(&self.cfg.dispatch.harness);
        let cwd = std::env::var("ROADBOARD_CWD").ok().map(PathBuf::from).unwrap_or_else(|| self.cfg.dispatch.cwd.clone());
        let timeout_min = stage.and_then(|s| s.timeout_minutes).unwrap_or(self.cfg.dispatch.default_timeout_minutes);
        let timeout_ms = (timeout_min as i64) * 60_000;

        let detail_rel = self.store.lock().unwrap().detail_path(id)?;
        let built = prompt::build(&prompt::PromptInputs { tree, id, detail_rel: detail_rel.as_deref(), stage })
            .ok_or_else(|| RoadError::Dispatch("prompt build failed".into()))?;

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

        // Resolve workspace.
        let ws = match workspace_id.map(str::to_string) {
            Some(w) => w,
            None => self.herdr.focused_workspace()?.ok_or_else(|| {
                RoadError::Herdr("no focused herdr workspace; open one or pass --workspace".into())
            })?,
        };

        // Reuse a live pane in this workspace whose terminal title holds the
        // label, else split a fresh one.
        let label = format!("{PANE_PREFIX}{}", id.trim_start_matches('r'));
        let panes = self.herdr.panes(Some(&ws))?;
        let existing = panes.iter().find(|p| p.terminal_title.contains(&label)).map(|p| p.pane_id.clone());
        let pane_id = match existing {
            Some(p) => p,
            None => {
                let anchor = panes
                    .first()
                    .map(|p| p.pane_id.clone())
                    .ok_or_else(|| RoadError::Herdr("workspace has no anchor pane".into()))?;
                let mut envs = HashMap::new();
                envs.insert("ROADBOARD_NODE_ID".into(), id.to_string());
                envs.insert("ROADBOARD_RUN_ID".into(), run_id.to_string());
                envs.insert("ROADBOARD_SOCKET".into(), self.paths.socket_string());
                let newpane = self.herdr.split(&anchor, "right", Some(&cwd), &envs, false)?;
                let _ = self.herdr.rename_pane(&newpane, &label);
                newpane
            }
        };

        // Start the harness. Resume only from a stored prior conversation id.
        let mut agent_args = self.cfg.dispatch.extra_agent_args.clone();
        if built.system.is_some() {
            agent_args.push("--append-system-prompt-file".into());
            agent_args.push(sys_file.to_string_lossy().into_owned());
        }
        if resume {
            if let Some(sid) = self.most_recent_session(id)? {
                agent_args.push("--resume".into());
                agent_args.push(sid);
            }
        }

        let session = self.herdr.agent_start(&label, harness, &pane_id, &agent_args)?;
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

    /// Most recent non-empty session id across a node's runs, for --resume.
    fn most_recent_session(&self, id: &str) -> RoadResult<Option<String>> {
        // pane list may still carry the live session; otherwise scans are not
        // persisted on finished rows — fall back to None (fresh conversation).
        let ws = None;
        for p in self.herdr.panes(ws)? {
            if p.terminal_title.contains(&format!("{PANE_PREFIX}{}", id.trim_start_matches('r'))) {
                if let Some(s) = p.session_id() {
                    return Ok(Some(s.to_string()));
                }
            }
        }
        Ok(None)
    }
}
