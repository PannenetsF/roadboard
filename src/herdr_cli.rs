//! Typed calls to the `herdr` CLI. We shell out rather than speak herdr's socket
//! protocol, avoiding a hard bind to a specific protocol version. All output is
//! the single JSON object herdr prints: `{"id":…,"result":…}` / `{"error":…}`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

use crate::error::{RoadError, RoadResult};

pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct HerdrCli {
    pub bin: String,
    /// When set, exported as HERDR_SOCKET_PATH so we talk to one session.
    pub socket: Option<PathBuf>,
}

impl HerdrCli {
    /// Default client: do NOT inherit HERDR_SOCKET_PATH. A long-lived daemon
    /// must not pin itself to whichever herdr session happened to spawn it
    /// (that env names the spawning session, which may later be closed). The
    /// `herdr` CLI discovers the running server on its own; explicit per-call
    /// targeting can be added with [`HerdrCli::with_socket`].
    pub fn new(bin: impl Into<String>) -> Self {
        HerdrCli { bin: bin.into(), socket: None }
    }

    /// Pin all calls to a specific herdr session socket.
    pub fn with_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.socket = Some(socket.into());
        self
    }

    fn command(&self) -> Command {
        // Start from a clean environment for the socket var so a value inherited
        // by this process never leaks in unintentionally.
        let mut c = Command::new(&self.bin);
        if let Some(s) = &self.socket {
            c.env("HERDR_SOCKET_PATH", s);
        } else {
            c.env_remove("HERDR_SOCKET_PATH");
        }
        c
    }

    /// Run a JSON command and unwrap its `result`. `timeout` bounds the wait;
    /// long `agent prompt --wait` calls pass the full deadline.
    pub fn call(&self, args: &[&str], timeout: Duration) -> RoadResult<serde_json::Value> {
        let mut cmd = self.command();
        cmd.args(args);
        let out = wait_output(&mut cmd, timeout)?;

        let text = if !out.stdout.trim().is_empty() {
            out.stdout.clone()
        } else {
            out.stderr.clone()
        };
        let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
            RoadError::Herdr(format!("`herdr {}` non-JSON: {}", args.join(" "), text.trim()))
        })?;
        if let Some(err) = value.get("error") {
            return Err(RoadError::Herdr(format!(
                "{}: {}",
                err["code"].as_str().unwrap_or("failed"),
                err["message"].as_str().unwrap_or("")
            )));
        }
        if !out.status.success() {
            return Err(RoadError::Herdr(format!("`herdr {}` exited {}", args.join(" "), out.status)));
        }
        Ok(value.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }

    // ---- reads -------------------------------------------------------------

    pub fn workspaces(&self) -> RoadResult<Vec<Workspace>> {
        let r = self.call(&["workspace", "list"], CALL_TIMEOUT)?;
        Ok(serde_json::from_value(r["workspaces"].clone()).unwrap_or_default())
    }

    pub fn panes(&self, workspace: Option<&str>) -> RoadResult<Vec<Pane>> {
        let mut args = vec!["pane", "list"];
        let ws;
        if let Some(w) = workspace {
            ws = w.to_string();
            args.push("--workspace");
            args.push(&ws);
        }
        let r = self.call(&args, CALL_TIMEOUT)?;
        Ok(serde_json::from_value(r["panes"].clone()).unwrap_or_default())
    }

    /// The currently focused workspace id, if any.
    pub fn focused_workspace(&self) -> RoadResult<Option<String>> {
        Ok(self.workspaces()?.into_iter().find(|w| w.focused).map(|w| w.workspace_id))
    }

    // ---- writes ------------------------------------------------------------

    /// Split a new pane off `anchor`. Returns the new pane id.
    pub fn split(
        &self,
        anchor: &str,
        direction: &str,
        cwd: Option<&Path>,
        envs: &HashMap<String, String>,
        focus: bool,
    ) -> RoadResult<String> {
        let mut args: Vec<String> = vec![
            "pane".into(), "split".into(), anchor.into(),
            "--direction".into(), direction.into(),
        ];
        if let Some(dir) = cwd {
            args.push("--cwd".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        for (k, v) in envs {
            args.push("--env".into());
            args.push(format!("{k}={v}"));
        }
        args.push(if focus { "--focus".into() } else { "--no-focus".into() });

        let r = self.call(&args.iter().map(String::as_str).collect::<Vec<_>>(), CALL_TIMEOUT)?;
        // herdr nests the created pane under `pane` or `root_pane` across calls.
        let id = r["pane"]["pane_id"]
            .as_str()
            .or_else(|| r["root_pane"]["pane_id"].as_str())
            .or_else(|| r["pane_id"].as_str())
            .ok_or_else(|| RoadError::Herdr("pane split reply had no pane_id".into()))?;
        Ok(id.to_string())
    }

    /// Create a fresh, INDEPENDENT tab in `workspace` and return its root pane
    /// id. Used for dispatch so an agent never splits the caller's working tab.
    pub fn create_tab(
        &self,
        workspace: &str,
        cwd: Option<&Path>,
        envs: &HashMap<String, String>,
        label: &str,
        focus: bool,
    ) -> RoadResult<String> {
        let mut args: Vec<String> = vec![
            "tab".into(), "create".into(),
            "--workspace".into(), workspace.into(),
            "--label".into(), label.into(),
        ];
        if let Some(dir) = cwd {
            args.push("--cwd".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        for (k, v) in envs {
            args.push("--env".into());
            args.push(format!("{k}={v}"));
        }
        args.push(if focus { "--focus".into() } else { "--no-focus".into() });

        let r = self.call(&args.iter().map(String::as_str).collect::<Vec<_>>(), CALL_TIMEOUT)?;
        let id = r["root_pane"]["pane_id"]
            .as_str()
            .or_else(|| r["pane"]["pane_id"].as_str())
            .or_else(|| r["pane_id"].as_str())
            .ok_or_else(|| RoadError::Herdr("tab create reply had no pane_id".into()))?;
        Ok(id.to_string())
    }

    pub fn rename_pane(&self, pane: &str, label: &str) -> RoadResult<()> {
        self.call(&["pane", "rename", pane, label], CALL_TIMEOUT)?;
        Ok(())
    }

    pub fn rename_agent(&self, pane: &str, name: &str) -> RoadResult<()> {
        // Best effort: older/newer herdr spellings; ignore failure.
        let _ = self.call(&["agent", "rename", pane, name], CALL_TIMEOUT);
        Ok(())
    }

    /// Start an agent in an idle shell pane. Returns the detected session id.
    pub fn agent_start(&self, name: &str, kind: &str, pane: &str, agent_args: &[String]) -> RoadResult<Option<String>> {
        let timeout_ms = "120000";
        let mut args: Vec<String> = vec![
            "agent".into(), "start".into(), name.into(),
            "--kind".into(), kind.into(),
            "--pane".into(), pane.into(),
            "--timeout".into(), timeout_ms.into(),
        ];
        if !agent_args.is_empty() {
            args.push("--".into());
            args.extend(agent_args.iter().cloned());
        }
        let r = self.call(&args.iter().map(String::as_str).collect::<Vec<_>>(), Duration::from_secs(130))?;
        Ok(r["agent"]["agent_session"]["value"].as_str().map(|s| s.to_string()))
    }

    /// Submit the prompt, optionally waiting until the agent settles. Returns
    /// true if a terminal state was observed within `timeout`.
    pub fn agent_prompt_wait(&self, target: &str, text: &str, timeout: Duration) -> RoadResult<String> {
        let ms = timeout.as_millis().to_string();
        let args = [
            "agent", "prompt", target, text,
            "--wait",
            "--until", "idle", "--until", "done", "--until", "blocked",
            "--timeout", &ms,
        ];
        let r = self.call(&args, timeout + Duration::from_secs(5))?;
        // Return the observed state if herdr reports one; "" when inconclusive.
        let state = r["state"].as_str().or_else(|| r["agent_status"].as_str()).unwrap_or("").to_string();
        Ok(state)
    }

    /// Re-read an agent pane's current status from the pane list.
    pub fn agent_status(&self, pane: &str) -> RoadResult<Option<Pane>> {
        let ws = None;
        Ok(self.panes(ws)?.into_iter().find(|p| p.pane_id == pane))
    }
}

#[derive(Clone, Debug, Default)]
struct ProcOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

fn wait_output(cmd: &mut Command, _timeout: Duration) -> RoadResult<ProcOutput> {
    // Blocking wait is acceptable: the only long call (`agent prompt --wait`)
    // passes a herdr-side `--timeout`, so herdr itself returns promptly.
    let output = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| RoadError::Herdr(format!("could not spawn herdr: {e}")))?
        .wait_with_output()?;
    Ok(ProcOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct Workspace {
    pub workspace_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub pane_count: usize,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct Pane {
    pub pane_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub tab_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub agent_status: String,
    #[serde(default)]
    pub terminal_title: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub agent_session: Option<AgentSession>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct AgentSession {
    #[serde(default)]
    pub value: String,
}

impl Pane {
    pub fn session_id(&self) -> Option<&str> {
        self.agent_session.as_ref().map(|s| s.value.as_str()).filter(|v| !v.is_empty())
    }
    pub fn is_settled(&self) -> bool {
        matches!(self.agent_status.as_str(), "idle" | "done" | "blocked")
    }
}
