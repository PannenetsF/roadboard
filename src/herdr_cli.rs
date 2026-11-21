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
    /// When set, every API call is prefixed `--machine <label>` and is served
    /// by that REMOTE herdr server over ssh. Management verbs (machine
    /// list/status) are NEVER prefixed. A machine-scoped client always scrubs
    /// HERDR_SOCKET_PATH (a local session pin can never target a remote box).
    pub machine: Option<String>,
}

impl HerdrCli {
    /// Default client: do NOT inherit HERDR_SOCKET_PATH. A long-lived daemon
    /// must not pin itself to whichever herdr session happened to spawn it
    /// (that env names the spawning session, which may later be closed). The
    /// `herdr` CLI discovers the running server on its own; explicit per-call
    /// targeting can be added with [`HerdrCli::with_socket`].
    pub fn new(bin: impl Into<String>) -> Self {
        HerdrCli {
            bin: bin.into(),
            socket: None,
            machine: None,
        }
    }

    /// Pin all calls to a specific herdr session socket.
    pub fn with_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.socket = Some(socket.into());
        self
    }

    /// Target a REMOTE herdr machine (all forwarded API verbs ride
    /// `herdr --machine <label> …`). Clone the daemon-wide client per dispatch.
    pub fn with_machine(mut self, label: impl Into<String>) -> Self {
        self.machine = Some(label.into());
        self.socket = None;
        self
    }

    fn command(&self) -> Command {
        // Start from a clean environment for the socket var so a value inherited
        // by this process never leaks in unintentionally.
        let mut c = Command::new(&self.bin);
        // The `--machine` selector is GLOBAL and must precede the subcommand.
        if let Some(m) = &self.machine {
            c.arg("--machine").arg(m);
            c.env_remove("HERDR_SOCKET_PATH");
        } else if let Some(s) = &self.socket {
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
            RoadError::Herdr(format!(
                "`herdr {}` non-JSON: {}",
                args.join(" "),
                text.trim()
            ))
        })?;
        if let Some(err) = value.get("error") {
            return Err(RoadError::Herdr(format!(
                "{}: {}",
                err["code"].as_str().unwrap_or("failed"),
                err["message"].as_str().unwrap_or("")
            )));
        }
        if !out.status.success() {
            return Err(RoadError::Herdr(format!(
                "`herdr {}` exited {}",
                args.join(" "),
                out.status
            )));
        }
        Ok(value
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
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
        let snapshot = self.call(&args, CALL_TIMEOUT)?;
        let panes = snapshot
            .get("panes")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                RoadError::Herdr(
                    "invalid `herdr pane list` snapshot: expected result.panes to be an array"
                        .into(),
                )
            })?;
        if let Some(index) = panes.iter().position(|pane| !pane.is_object()) {
            return Err(RoadError::Herdr(format!(
                "invalid `herdr pane list` snapshot: pane at index {index} is not an object"
            )));
        }
        serde_json::from_value(serde_json::Value::Array(panes.clone())).map_err(|error| {
            RoadError::Herdr(format!("invalid `herdr pane list` snapshot: {error}"))
        })
    }

    /// The currently focused workspace id, if any.
    pub fn focused_workspace(&self) -> RoadResult<Option<String>> {
        Ok(self
            .workspaces()?
            .into_iter()
            .find(|w| w.focused)
            .map(|w| w.workspace_id))
    }

    // ---- remote machine management (never --machine prefixed) --------------

    /// `herdr machine list --json`: the saved SSH machine catalog. This is a
    /// LOCAL management verb; it must never ride a `--machine` prefix.
    pub fn machine_list(bin: &str) -> RoadResult<Vec<MachineRec>> {
        let out = wait_output(
            Command::new(bin)
                .env_remove("HERDR_SOCKET_PATH")
                .args(["machine", "list", "--json"]),
            CALL_TIMEOUT,
        )?;
        let text = if !out.stdout.trim().is_empty() {
            out.stdout
        } else {
            out.stderr
        };
        let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
            RoadError::Herdr(format!(
                "`herdr machine list --json` non-JSON: {}",
                text.trim()
            ))
        })?;
        if let Some(err) = value.get("error") {
            return Err(RoadError::Herdr(format!(
                "{}: {}",
                err["code"].as_str().unwrap_or("failed"),
                err["message"].as_str().unwrap_or("")
            )));
        }
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    /// `herdr machine status <label> --json` → reachable? (unprefixed).
    pub fn machine_status(bin: &str, label: &str) -> RoadResult<bool> {
        let out = wait_output(
            Command::new(bin)
                .env_remove("HERDR_SOCKET_PATH")
                .args(["machine", "status", label, "--json"]),
            CALL_TIMEOUT,
        )?;
        let text = if !out.stdout.trim().is_empty() {
            out.stdout
        } else {
            out.stderr
        };
        let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
            RoadError::Herdr(format!("`herdr machine status` non-JSON: {}", text.trim()))
        })?;
        Ok(value
            .as_array()
            .and_then(|a| a.iter().find(|m| m["label"].as_str() == Some(label)))
            .and_then(|m| m["status"].as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("reachable")))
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
            "pane".into(),
            "split".into(),
            anchor.into(),
            "--direction".into(),
            direction.into(),
        ];
        if let Some(dir) = cwd {
            args.push("--cwd".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        for (k, v) in envs {
            args.push("--env".into());
            args.push(format!("{k}={v}"));
        }
        args.push(if focus {
            "--focus".into()
        } else {
            "--no-focus".into()
        });

        let r = self.call(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            CALL_TIMEOUT,
        )?;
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
            "tab".into(),
            "create".into(),
            "--workspace".into(),
            workspace.into(),
            "--label".into(),
            label.into(),
        ];
        if let Some(dir) = cwd {
            args.push("--cwd".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        for (k, v) in envs {
            args.push("--env".into());
            args.push(format!("{k}={v}"));
        }
        args.push(if focus {
            "--focus".into()
        } else {
            "--no-focus".into()
        });

        let r = self.call(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            CALL_TIMEOUT,
        )?;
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

    /// Close a pane by id (closing a tab's root pane closes the tab). Used to
    /// roll back a remote dispatch when herdr silently fell back to $HOME for
    /// a bad `--cwd`.
    pub fn close_pane(&self, pane: &str) -> RoadResult<()> {
        self.call(&["pane", "close", pane], CALL_TIMEOUT)?;
        Ok(())
    }

    pub fn rename_agent(&self, pane: &str, name: &str) -> RoadResult<()> {
        // Best effort: older/newer herdr spellings; ignore failure.
        let _ = self.call(&["agent", "rename", pane, name], CALL_TIMEOUT);
        Ok(())
    }

    /// Start an agent in an idle shell pane. Returns the detected session id.
    pub fn agent_start(
        &self,
        name: &str,
        kind: &str,
        pane: &str,
        agent_args: &[String],
    ) -> RoadResult<Option<String>> {
        let timeout_ms = "120000";
        let mut args: Vec<String> = vec![
            "agent".into(),
            "start".into(),
            name.into(),
            "--kind".into(),
            kind.into(),
            "--pane".into(),
            pane.into(),
            "--timeout".into(),
            timeout_ms.into(),
        ];
        if !agent_args.is_empty() {
            args.push("--".into());
            args.extend(agent_args.iter().cloned());
        }
        let r = self.call(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            Duration::from_secs(130),
        )?;
        Ok(r["agent"]["agent_session"]["value"]
            .as_str()
            .map(|s| s.to_string()))
    }

    /// Submit the prompt, optionally waiting until the agent settles. Returns
    /// true if a terminal state was observed within `timeout`.
    pub fn agent_prompt_wait(
        &self,
        target: &str,
        text: &str,
        timeout: Duration,
    ) -> RoadResult<String> {
        let ms = timeout.as_millis().to_string();
        let args = [
            "agent",
            "prompt",
            target,
            text,
            "--wait",
            "--until",
            "idle",
            "--until",
            "done",
            "--until",
            "blocked",
            "--timeout",
            &ms,
        ];
        let r = self.call(&args, timeout + Duration::from_secs(5))?;
        // Return the observed state if herdr reports one; "" when inconclusive.
        let state = r["state"]
            .as_str()
            .or_else(|| r["agent_status"].as_str())
            .unwrap_or("")
            .to_string();
        Ok(state)
    }

    /// Submit the prompt WITHOUT --wait (returns once submitted). Remote
    /// dispatch uses this and polls `pane list`, because a long blocking wait
    /// over the non-interactive SSH bridge can be torn down on idle and turn a
    /// healthy agent into a spurious 'lost' run.
    pub fn agent_prompt_nowait(&self, target: &str, text: &str) -> RoadResult<()> {
        let args = ["agent", "prompt", target, text];
        self.call(&args, CALL_TIMEOUT)?;
        Ok(())
    }

    /// Re-read an agent pane's current status from the pane list.
    pub fn agent_status(&self, pane: &str) -> RoadResult<Option<Pane>> {
        let ws = None;
        Ok(self.panes(ws)?.into_iter().find(|p| p.pane_id == pane))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProcOutput {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn wait_output(cmd: &mut Command, timeout: Duration) -> RoadResult<ProcOutput> {
    // Hard timeout: a stalled herdr CLI (e.g. `pane list` over a wedged ssh
    // ControlMaster) must not hang the remote settle loop past its deadline.
    // Killing the CLI is safe — it only reads; it never mutates state itself.
    use std::sync::mpsc;
    use std::thread;

    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| RoadError::Herdr(format!("could not spawn herdr: {e}")))?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel::<std::io::Result<std::process::Output>>();
    let waiter = thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = match rx.recv_timeout(timeout) {
        Ok(res) => {
            let _ = waiter.join();
            res.map_err(|e| RoadError::Herdr(format!("herdr wait failed: {e}")))?
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Kill the whole process group-ish (the CLI is the only child here);
            // SIGKILL then reap the waiter so no zombie leaks.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = waiter.join();
            return Err(RoadError::Herdr(format!(
                "herdr call timed out after {}s",
                timeout.as_secs()
            )));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = waiter.join();
            return Err(RoadError::Herdr("herdr waiter disconnected".into()));
        }
    };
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

/// One saved SSH machine (`herdr machine list --json` row).
#[derive(Clone, Debug, Deserialize, Default, PartialEq, Eq)]
pub struct MachineRec {
    pub id: String,
    pub label: String,
    /// OpenSSH target/alias used for roadboard's own ssh calls.
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub enabled: bool,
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
        self.agent_session
            .as_ref()
            .map(|s| s.value.as_str())
            .filter(|v| !v.is_empty())
    }
    pub fn is_settled(&self) -> bool {
        matches!(self.agent_status.as_str(), "idle" | "done" | "blocked")
    }
}
