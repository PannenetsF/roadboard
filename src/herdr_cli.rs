//! Typed calls to the `herdr` CLI. We shell out rather than speak herdr's socket
//! protocol, avoiding a hard bind to a specific protocol version. All output is
//! the single JSON object herdr prints: `{"id":…,"result":…}` / `{"error":…}`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::error::{RoadError, RoadResult};

pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

static HC_TAB_SEQ: AtomicU64 = AtomicU64::new(1);

/// True when `bin` points to the Herdr 2 (`hc` / `herdr-core`) CLI rather than
/// legacy Herdr 1 (`herdr`). Recognizes `hc`, `herdr-core`, and `hc-*` (stubs).
pub fn is_hc_bin(bin: &str) -> bool {
    let name = Path::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    name == "hc" || name == "herdr-core" || name.starts_with("hc-")
}

/// Resolve a bare `hc` binary name against PATH, falling back to
/// `~/.local/bin/<bin>` when launched from a minimal LaunchAgent/systemd PATH.
pub fn resolve_bin(bin: &str) -> String {
    if bin.contains('/') || !is_hc_bin(bin) {
        return bin.to_string();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(bin);
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let cand = PathBuf::from(home).join(".local/bin").join(bin);
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
    }
    bin.to_string()
}

pub(crate) fn find_herdr_app() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HERDR_APP_BIN")
        && !p.is_empty()
    {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_pb = PathBuf::from(&home);
        for rel in [
            ".local/bin/herdr-app",
            "Applications/HerdrApp.app/Contents/MacOS/Herdr",
        ] {
            let cand = home_pb.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join("herdr-app");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let system_app = PathBuf::from("/Applications/HerdrApp.app/Contents/MacOS/Herdr");
    if system_app.is_file() {
        return Some(system_app);
    }
    None
}

pub(crate) fn is_bare_shell(name: &str) -> bool {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .trim_start_matches('-');
    matches!(
        base.to_ascii_lowercase().as_str(),
        "" | "sh" | "bash" | "zsh" | "fish" | "dash" | "ash" | "ksh" | "csh" | "tcsh" | "nu" | "nushell"
    )
}

pub(crate) fn hc_status_state(value: &serde_json::Value) -> String {
    let raw = match value.get("status") {
        Some(serde_json::Value::String(s)) => s.as_str(),
        Some(serde_json::Value::Object(map)) => {
            map.get("state").and_then(|s| s.as_str()).unwrap_or("")
        }
        _ => "",
    };
    match raw {
        "needs_input" | "waiting" => "blocked".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn hc_agent_name(value: &serde_json::Value) -> String {
    if let Some(app) = value
        .get("status")
        .and_then(|s| s.get("app"))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
    {
        return app.to_string();
    }
    let agent = value
        .get("agent")
        .and_then(|s| s.as_str())
        .or_else(|| {
            value
                .get("foreground")
                .and_then(|f| f.get("name"))
                .and_then(|s| s.as_str())
        })
        .unwrap_or("");
    if !hc_status_state(value).is_empty() {
        if agent.is_empty() {
            return "agent".to_string();
        }
        return agent.to_string();
    }
    if is_bare_shell(agent) {
        String::new()
    } else {
        agent.to_string()
    }
}

fn hc_space_from_where(where_str: &str) -> String {
    where_str
        .split(" / ")
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string()
}

pub fn hc_new_tab_id() -> String {
    hc_layout_id("tb")
}

pub(crate) fn hc_layout_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = HC_TAB_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    format!("{prefix}{:016x}{:08x}", nanos ^ (pid << 17), seq as u32)
}

fn hc_cwd_matches(candidate: &str, target: &str) -> bool {
    let c = candidate.trim_end_matches('/');
    let t = target.trim_end_matches('/');
    if c.is_empty() || t.is_empty() {
        return false;
    }
    c == t
        || c.starts_with(&format!("{t}/"))
        || t.starts_with(&format!("{c}/"))
}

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

    /// True when this client talks to Herdr 2 (`hc` / `herdr-core`).
    pub fn is_hc(&self) -> bool {
        is_hc_bin(&self.bin)
    }

    /// Full `hc` terminal address (`<machine>/<id>` when scoped to a remote
    /// machine, or `<id>` locally).
    pub fn hc_addr(&self, pane: &str) -> String {
        if pane.contains('/') {
            pane.to_string()
        } else if let Some(m) = &self.machine {
            format!("{m}/{pane}")
        } else {
            pane.to_string()
        }
    }

    /// Strip `<machine>/` prefix from an `hc` address so stored `pane_id` is
    /// always machine-local (matching Ovis Web's snapshot `pane_id`).
    pub fn hc_local_id(&self, addr: &str) -> String {
        if let Some(m) = &self.machine
            && let Some(rest) = addr.strip_prefix(&format!("{m}/"))
        {
            return rest.to_string();
        }
        addr.to_string()
    }

    pub(crate) fn hc_command(&self) -> Command {
        let mut c = Command::new(resolve_bin(&self.bin));
        c.env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_WORKSPACE_ID")
            .env_remove("HC_TERMINAL_ID");
        c
    }

    /// Run an `hc ... --json` command and return its parsed JSON object.
    pub fn hc_call(&self, args: &[&str], timeout: Duration) -> RoadResult<serde_json::Value> {
        let mut cmd = self.hc_command();
        cmd.args(args);
        let out = wait_output(&mut cmd, timeout)?;
        let text = if !out.stdout.trim().is_empty() {
            out.stdout.clone()
        } else {
            out.stderr.clone()
        };
        let trimmed = text.trim();
        let value: serde_json::Value = if trimmed.is_empty() && out.status.success() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(trimmed).map_err(|_| {
                RoadError::Herdr(format!("`hc {}` non-JSON: {trimmed}", args.join(" ")))
            })?
        };
        if let Some(err) = value.get("error") {
            let kind = err["kind"]
                .as_str()
                .or_else(|| err["code"].as_str())
                .unwrap_or("failed");
            let msg = err["message"].as_str().unwrap_or("");
            return Err(RoadError::Herdr(format!("{kind}: {msg}")));
        }
        if !out.status.success() {
            return Err(RoadError::Herdr(format!(
                "`hc {}` exited {}: {trimmed}",
                args.join(" "),
                out.status
            )));
        }
        Ok(value)
    }

    /// `hc get <addr> --json` for a single terminal.
    pub fn hc_get(&self, pane: &str) -> RoadResult<serde_json::Value> {
        let addr = self.hc_addr(pane);
        self.hc_call(&["get", &addr, "--json"], CALL_TIMEOUT)
    }

    /// Find an existing `herdr.space` label on this machine matching `cwd`
    /// (so `herdr-app` auto-adopts the new terminal right into that Space).
    pub fn hc_find_space_for_cwd(&self, cwd: &str, fallback_any: bool) -> Option<String> {
        let snapshot = self.hc_call(&["ls", "--json"], CALL_TIMEOUT).ok()?;
        let terms = snapshot.get("terminals")?.as_array()?;
        let mut matching = Vec::new();
        let mut others = Vec::new();
        for t in terms {
            if t["state"].as_str().unwrap_or("live") != "live" {
                continue;
            }
            let Some(addr) = t["address"].as_str() else {
                continue;
            };
            let matches_machine = match &self.machine {
                Some(m) => addr.starts_with(&format!("{m}/")),
                None => !addr.contains('/'),
            };
            if !matches_machine {
                continue;
            }
            let t_cwd = t["cwd"].as_str().unwrap_or("");
            if hc_cwd_matches(t_cwd, cwd) && (fallback_any || t_cwd.starts_with(cwd)) {
                matching.push(addr.to_string());
            } else {
                others.push(addr.to_string());
            }
        }
        for addr in matching.iter().take(6) {
            if let Ok(info) = self.hc_call(&["get", addr, "--json"], CALL_TIMEOUT)
                && let Some(sp) = info["labels"]["herdr.space"]
                    .as_str()
                    .filter(|s| !s.is_empty())
            {
                return Some(sp.to_string());
            }
        }
        if fallback_any {
            for addr in others.iter().take(6) {
                if let Ok(info) = self.hc_call(&["get", addr, "--json"], CALL_TIMEOUT)
                    && let Some(sp) = info["labels"]["herdr.space"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                {
                    return Some(sp.to_string());
                }
            }
        }
        None
    }

    /// Spawn a kept Herdr 2 terminal running `harness` inside the target user's
    /// login shell (falling back to an interactive shell after exit), with
    /// scrubbed Claude child-session vars and explicit `envs` / `labels`.
    /// Returns the machine-local terminal id (e.g. `t24`).
    pub fn hc_spawn_agent(
        &self,
        cwd: &str,
        harness: &str,
        agent_args: &[String],
        envs: &HashMap<String, String>,
        labels: &[(&str, &str)],
        name: Option<&str>,
    ) -> RoadResult<String> {
        let mut args: Vec<String> = vec![
            "run".into(),
            "--bg".into(),
            "--keep".into(),
            "--no-parent".into(),
            "--no-notify".into(),
            "--outlive-parent".into(),
            "--json".into(),
            "--cwd".into(),
            cwd.into(),
        ];
        if let Some(m) = &self.machine {
            args.push("--on".into());
            args.push(m.clone());
        }
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            args.push("--name".into());
            args.push(n.to_string());
        }
        for (k, v) in labels {
            args.push("--label".into());
            args.push(format!("{k}={v}"));
        }
        args.push("--".into());
        args.push("sh".into());
        args.push("-c".into());
        args.push(
            r#"exec "${SHELL:-/bin/sh}" -lic '"$@"; exec "$0" -li' "${SHELL:-/bin/sh}" "$@""#
                .into(),
        );
        args.push("_".into());
        args.push("env".into());
        for unset in [
            "CLAUDECODE",
            "CLAUDE_CODE_SSE_PORT",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_CHILD_SESSION",
        ] {
            args.push("-u".into());
            args.push(unset.into());
        }
        let mut sorted_envs: Vec<(&String, &String)> = envs.iter().collect();
        sorted_envs.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in sorted_envs {
            args.push(format!("{k}={v}"));
        }
        args.push(harness.into());
        args.extend(agent_args.iter().cloned());

        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let reply = self.hc_call(&arg_refs, Duration::from_secs(30))?;
        let addr = reply["address"]
            .as_str()
            .or_else(|| reply["terminal"].as_str())
            .ok_or_else(|| RoadError::Herdr("`hc run` reply had no address".into()))?;
        let local_id = self.hc_local_id(addr);
        if local_id.is_empty() || local_id.contains('/') || self.hc_addr(&local_id) != addr {
            return Err(RoadError::Herdr(format!(
                "unexpected terminal address {addr:?} for this machine; no prompt sent"
            )));
        }
        Ok(local_id)
    }

    /// Wait until a freshly spawned `hc` agent terminal reports a ready OSC
    /// status (`idle`, `done`, or `working`), failing closed if it exits or
    /// times out before reporting readiness.
    pub fn hc_wait_ready(&self, pane: &str, timeout: Duration) -> RoadResult<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        let poll = Duration::from_millis(
            std::env::var("ROADBOARD_HC_POLL_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&ms| ms > 0)
                .unwrap_or(200),
        );
        loop {
            let info = self.hc_get(pane)?;
            let state = info["state"].as_str().unwrap_or("live");
            if state != "live" {
                return Err(RoadError::Herdr(format!(
                    "terminal {} exited ({state}) before becoming ready",
                    self.hc_addr(pane)
                )));
            }
            let status = hc_status_state(&info);
            if matches!(status.as_str(), "idle" | "done" | "working") {
                return Ok(info);
            }
            if Instant::now() >= deadline {
                return Err(RoadError::Herdr(format!(
                    "terminal {} did not report ready before timeout ({})",
                    self.hc_addr(pane),
                    if status.is_empty() {
                        "no status"
                    } else {
                        status.as_str()
                    }
                )));
            }
            std::thread::sleep(poll);
        }
    }

    /// Focus an `hc` terminal in `herdr-app`, keeping/promoting it into a tab
    /// first if it isn't mounted yet.
    pub fn hc_focus(&self, pane: &str) -> RoadResult<()> {
        let addr = self.hc_addr(pane);
        let app = find_herdr_app().ok_or_else(|| {
            RoadError::Herdr(
                "herdr-app binary not found (set HERDR_APP_BIN or link ~/.local/bin/herdr-app)"
                    .into(),
            )
        })?;
        let out = wait_output(
            Command::new(&app).args(["do", "pane.focus", "--terminal", &addr]),
            CALL_TIMEOUT,
        )?;
        if out.status.success() {
            return Ok(());
        }
        let _ = wait_output(
            Command::new(&app).args(["do", "terminal.keep", "--terminal", &addr, "--place", "tab"]),
            CALL_TIMEOUT,
        );
        let retry = wait_output(
            Command::new(&app).args(["do", "pane.focus", "--terminal", &addr]),
            CALL_TIMEOUT,
        )?;
        if retry.status.success() {
            return Ok(());
        }
        Err(RoadError::Herdr(format!(
            "herdr-app could not focus terminal {addr}: {} {}",
            retry.stderr.trim(),
            retry.stdout.trim()
        )))
    }

    // ---- reads -------------------------------------------------------------

    pub fn workspaces(&self) -> RoadResult<Vec<Workspace>> {
        if self.is_hc() {
            let panes = self.panes(None)?;
            let mut counts: Vec<(String, usize)> = Vec::new();
            for p in panes {
                if let Some(entry) = counts.iter_mut().find(|(id, _)| *id == p.workspace_id) {
                    entry.1 += 1;
                } else {
                    counts.push((p.workspace_id, 1));
                }
            }
            if counts.is_empty() {
                return Ok(vec![Workspace {
                    workspace_id: "default".into(),
                    label: "default".into(),
                    focused: true,
                    pane_count: 0,
                }]);
            }
            return Ok(counts
                .into_iter()
                .enumerate()
                .map(|(idx, (id, pane_count))| Workspace {
                    label: id.clone(),
                    workspace_id: id,
                    focused: idx == 0,
                    pane_count,
                })
                .collect());
        }
        let r = self.call(&["workspace", "list"], CALL_TIMEOUT)?;
        Ok(serde_json::from_value(r["workspaces"].clone()).unwrap_or_default())
    }

    pub fn panes(&self, workspace: Option<&str>) -> RoadResult<Vec<Pane>> {
        if self.is_hc() {
            let snapshot = self.hc_call(&["ls", "--json"], CALL_TIMEOUT)?;
            let terms = snapshot
                .get("terminals")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    RoadError::Herdr(
                        "invalid `hc ls --json` snapshot: expected terminals array".into(),
                    )
                })?;
            let mut out = Vec::new();
            for t in terms {
                if t["state"].as_str().unwrap_or("live") != "live" {
                    continue;
                }
                let Some(addr) = t["address"].as_str() else {
                    continue;
                };
                let local_id = match &self.machine {
                    Some(m) => {
                        let Some(rest) = addr.strip_prefix(&format!("{m}/")) else {
                            continue;
                        };
                        rest.to_string()
                    }
                    None => {
                        if addr.contains('/') {
                            continue;
                        }
                        addr.to_string()
                    }
                };
                let where_str = t["where"].as_str().unwrap_or("");
                let ws_id = hc_space_from_where(where_str);
                if let Some(want_ws) = workspace
                    && want_ws != "default"
                    && ws_id != want_ws
                {
                    continue;
                }
                out.push(Pane {
                    pane_id: local_id,
                    workspace_id: ws_id,
                    tab_id: String::new(),
                    cwd: t["cwd"].as_str().unwrap_or("").to_string(),
                    agent: hc_agent_name(t),
                    agent_status: hc_status_state(t),
                    terminal_title: if !where_str.is_empty() {
                        where_str.to_string()
                    } else {
                        t["title"].as_str().unwrap_or("").to_string()
                    },
                    focused: false,
                    agent_session: None,
                });
            }
            return Ok(out);
        }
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

    /// `herdr machine list --json` / `hc machine ls --json`: the saved SSH
    /// machine catalog. Local management verb; never `--machine` prefixed.
    pub fn machine_list(bin: &str) -> RoadResult<Vec<MachineRec>> {
        if is_hc_bin(bin) {
            let out = wait_output(
                Command::new(resolve_bin(bin))
                    .env_remove("HERDR_SOCKET_PATH")
                    .args(["machine", "ls", "--json"]),
                CALL_TIMEOUT,
            )?;
            let text = if !out.stdout.trim().is_empty() {
                out.stdout
            } else {
                out.stderr
            };
            let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
                RoadError::Herdr(format!("`hc machine ls --json` non-JSON: {}", text.trim()))
            })?;
            if let Some(err) = value.get("error") {
                return Err(RoadError::Herdr(format!(
                    "{}: {}",
                    err["kind"].as_str().unwrap_or("failed"),
                    err["message"].as_str().unwrap_or("")
                )));
            }
            let arr = value["machines"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            return Ok(arr
                .into_iter()
                .filter_map(|m| {
                    let name = m["name"].as_str()?.to_string();
                    let id = m["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&name)
                        .to_string();
                    let target = m["target"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&name)
                        .to_string();
                    let session = m["session"].as_str().unwrap_or("").to_string();
                    Some(MachineRec {
                        id,
                        label: name,
                        target,
                        session,
                        enabled: true,
                    })
                })
                .collect());
        }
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

    /// `herdr machine status <label> --json` / `hc machine ls --json` → reachable?
    pub fn machine_status(bin: &str, label: &str) -> RoadResult<bool> {
        if is_hc_bin(bin) {
            let out = wait_output(
                Command::new(resolve_bin(bin))
                    .env_remove("HERDR_SOCKET_PATH")
                    .args(["machine", "ls", "--json"]),
                CALL_TIMEOUT,
            )?;
            let text = if !out.stdout.trim().is_empty() {
                out.stdout
            } else {
                out.stderr
            };
            let value: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
                RoadError::Herdr(format!("`hc machine ls --json` non-JSON: {}", text.trim()))
            })?;
            return Ok(value["machines"]
                .as_array()
                .and_then(|a| a.iter().find(|m| m["name"].as_str() == Some(label)))
                .and_then(|m| m["state"].as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("connected")));
        }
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
        if self.is_hc() {
            let addr = self.hc_addr(pane);
            let _ = self.hc_call(&["kill", "--json", &addr], CALL_TIMEOUT);
            let _ = self.hc_call(&["rm", "--json", &addr], CALL_TIMEOUT);
            return Ok(());
        }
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
    /// the observed terminal status when reported.
    pub fn agent_prompt_wait(
        &self,
        target: &str,
        text: &str,
        timeout: Duration,
    ) -> RoadResult<String> {
        if self.is_hc() {
            let addr = self.hc_addr(target);
            let secs = timeout.as_secs().max(1).to_string();
            let r = self.hc_call(
                &["send", "--wait", "--timeout", &secs, "--json", &addr, text],
                timeout + Duration::from_secs(10),
            )?;
            let state = hc_status_state(&r);
            if !state.is_empty() {
                return Ok(state);
            }
            let fallback = r["reason"]
                .as_str()
                .or_else(|| r["state"].as_str())
                .unwrap_or("")
                .to_string();
            return Ok(fallback);
        }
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
        if self.is_hc() {
            let addr = self.hc_addr(target);
            self.hc_call(&["send", "--json", &addr, text], CALL_TIMEOUT)?;
            return Ok(());
        }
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
