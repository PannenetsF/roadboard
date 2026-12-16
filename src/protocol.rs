//! NDJSON protocol over the unix socket. One JSON object per line.
//!
//! - Client → daemon: [`Request`], carries a client-chosen `id`.
//! - Daemon → client response: `{ "id": N, "ok": bool, "result"?: …,
//!   "error"?: {code, message} }`.
//! - Daemon → all clients event (one-way, no `id`):
//!   `{ "event": "tree_changed" | "run_update", … }`.
//!
//! Marks travel on the wire as their single bracket character (`" "`, `"/"`,
//! …) rather than an enum tag, keeping JSON trivial. Convert at the boundary
//! with [`crate::model::Mark::from_char`] / [`crate::model::Mark::as_char`].

use serde::{Deserialize, Serialize};

fn deserialize_string_or_null<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Bumped on any wire-incompatible change. External clients (e.g. the Obsidian
/// plugin) check this against their own number after `hello`.
pub const PROTOCOL_VERSION: u64 = 1;
pub const COORDINATOR_CAPABILITY: &str = "coordinator_sessions_v2";
pub const TARGETED_HANDOFF_CAPABILITY: &str = "targeted_handoff_v1";
pub const ATTACHMENTS_CAPABILITY: &str = "issue_attachments_v1";
pub const IMAGE_PASTE_CAPABILITY: &str = "native_image_paste_v1";
pub const WEB_SNAPSHOT_CAPABILITY: &str = "web_snapshot_v1";

/// Address a node either by stable id or by its current (chain, 0-based line).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NodeTarget {
    Id(String),
    Line { chain: String, line: usize },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Capability/version handshake. Safe to call before the daemon is ready;
    /// returns the server name, semver, and wire-protocol number.
    Hello {
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        client_version: Option<String>,
    },
    Ping,
    /// Return the full parsed tree + file metadata.
    GetTree,
    /// Aggregate board snapshot for web clients: meta, defaults, machines,
    /// projects, full tree, and per-node summaries in one RPC.
    GetBoardSnapshot,
    /// Aggregate detail/comments/runs/handoffs/binding bundle for a single node.
    GetNodeBundle {
        id: String,
        #[serde(default)]
        probe_binding: bool,
    },
    /// Set a node's bracket mark via the Obsidian gateway (CAS when `expected`).
    /// When `run_id` is present the request is AGENT-scoped: it may only touch
    /// the node bound to that open run and may only set review (`?`) / blocked
    /// (`!`). A human request (TUI/CLI with no run context) omits `run_id`.
    SetMark {
        target: NodeTarget,
        /// Desired bracket char.
        mark: String,
        /// Optional compare-and-set: current bracket char must equal this.
        expected: Option<String>,
        /// Agent run context (ROADBOARD_RUN_ID in the invoking CLI), if any.
        #[serde(default)]
        run_id: Option<i64>,
    },
    /// Create (if absent) and return the vault-relative detail-file path.
    OpenDetail {
        target: NodeTarget,
    },
    /// Read a node's detail note content (does not create it).
    GetDetail {
        id: String,
    },
    Attachments {
        id: String,
        add: Vec<std::path::PathBuf>,
        remove: Option<String>,
    },
    SaveDetail {
        target: NodeTarget,
        expected: String,
        body: String,
    },
    /// Resolve where/how a node would dispatch (cwd, harness, timeout) without
    /// launching anything — used for the pre-dispatch confirmation. When
    /// `machine` is set the resolution is evaluated AS-IF bound to that herdr
    /// machine (remote cwd check, remote open workspaces); it never writes.
    ResolveBinding {
        id: String,
        #[serde(default)]
        machine: Option<String>,
    },
    /// Bind a node's dispatch cwd by writing it into its detail frontmatter.
    /// With `machine`, cwd+machine are written in one edit and the cwd is
    /// validated on that remote machine when reachable (warn-and-persist when
    /// the machine is offline). Empty string or null clears the `cwd:` binding.
    BindCwd {
        id: String,
        #[serde(default, deserialize_with = "deserialize_string_or_null")]
        cwd: String,
        #[serde(default)]
        machine: Option<String>,
    },
    /// Bind a node to a remote herdr machine label (frontmatter `machine:`).
    /// Empty string or null clears the binding.
    BindMachine {
        id: String,
        #[serde(default, deserialize_with = "deserialize_string_or_null")]
        machine: String,
    },
    /// Active herdr-projects projects (for the coordinator-handoff picker).
    ListProjects {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// Bind a node to a herdr-projects slug (frontmatter `project:`); the node
    /// is then handed to a fresh coordinator in that project instead of
    /// spawning a road-rN agent. Empty string or null clears the binding.
    BindProject {
        id: String,
        #[serde(default, deserialize_with = "deserialize_string_or_null")]
        project: String,
    },
    /// Hand a node off to a herdr-projects coordinator: build the same prompt a
    /// dispatch would send, create a fresh coordinator via `open --new --tab`,
    /// send only to its new pane, and mark the node started. No run row.
    HandoffToCoordinator {
        id: String,
        /// Target project slug; None uses the node's resolved `project:` binding.
        project: Option<String>,
        /// One-shot operator note (inlined as `## Operator note`).
        #[serde(default)]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    /// List every delivered coordinator handoff for one node, newest first.
    ListCoordinatorHandoffs {
        id: String,
    },
    /// Focus the exact coordinator from a successful handoff for this node.
    /// Never launches a session or sends a task.
    FocusCoordinator {
        id: String,
        /// Select a specific historical delivery; None means the latest one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handoff_id: Option<i64>,
    },
    /// List saved herdr machines + reachability + cached remote base.
    RemoteStatus,
    /// Install the shim + agent skill on a remote machine now (lazy otherwise).
    RemoteProvision {
        machine: String,
    },
    /// Housekeep ended remote endpoints (spool/staged) for one machine.
    RemoteReap {
        machine: String,
    },
    /// Pin a node's herdr workspace (wins over the client's current space).
    BindWorkspace {
        id: String,
        workspace: String,
    },
    /// Create a new task (line + inline id + detail note). `as_child` inserts it
    /// as the first child of the target; otherwise as the next sibling right
    /// after the target's subtree. The target may be any node id.
    AddTask {
        target_id: String,
        text: String,
        as_child: bool,
    },
    AddUnder {
        chain: String,
        line: usize,
        expected: String,
        text: String,
    },
    AddAfter {
        chain: String,
        line: usize,
        expected: String,
        text: String,
    },
    /// Assign inline ids (+ detail notes) to every id-less task at once.
    EnsureAllIds,
    /// Create a new `## title` chain topic at the end of the roadmap,
    /// optionally with a first open task (id + detail note minted like
    /// AddTask). The TUI hides task-less chains, so the TUI always supplies a
    /// first task; the CLI allows a heading-only chain.
    AddChain {
        title: String,
        #[serde(default)]
        first_task: Option<String>,
    },
    /// Rename a node's visible text (inline id preserved).
    RenameTask {
        id: String,
        text: String,
    },
    /// Rename a topic heading or non-checkbox group, with stale-view protection.
    RenameTitle {
        chain: String,
        line: usize,
        expected: String,
        text: String,
    },
    /// Write the detail note's `## Description` section (the only detail
    /// content inlined into a run prompt).
    SetDescription {
        id: String,
        text: String,
    },
    /// Assemble (but do not send/persist) the exact run prompt for preview.
    PreviewPrompt {
        id: String,
        note: Option<String>,
        /// When true, build the coordinator-handoff prompt (no run protocol
        /// trailer) instead of the dispatched-agent prompt.
        #[serde(default)]
        coordinator: bool,
    },
    /// Soft (mark [-] cancelled, default) or hard (remove the subtree lines)
    /// delete of a node.
    DeleteTask {
        id: String,
        #[serde(default)]
        hard: bool,
    },
    /// Phase B: dispatch a node into a real herdr agent pane.
    Dispatch(DispatchReq),
    /// Append a comment (agent or user).
    Comment(CommentReq),
    /// Phase B: agent reports completion; daemon applies stage mark transition.
    Done(DoneReq),
    ListRuns {
        id: String,
    },
    ListComments {
        id: String,
    },
    /// Request daemon exit (used by `roadboard daemon stop`).
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DispatchReq {
    pub id: String,
    pub stage: Option<String>,
    pub harness: Option<String>,
    pub cwd: Option<String>,
    /// Reuse the stored conversation id when a pane is gone.
    #[serde(default)]
    pub resume: bool,
    /// Target herdr workspace, captured by the TUI/CLI client from ITS process
    /// env. The daemon must never read HERDR_WORKSPACE_ID from its own env.
    #[serde(default)]
    pub workspace: Option<String>,
    /// One-shot operator instructions for this run (inlined as
    /// `## Operator note`); persisted in the run snapshot, never the vault.
    #[serde(default)]
    pub note: Option<String>,
    /// Remote herdr machine label. When set the run dispatches over
    /// `herdr --machine <label>` against a remote cwd; the client's local
    /// HERDR_WORKSPACE_ID is then ignored. None = this machine (local).
    #[serde(default)]
    pub machine: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommentReq {
    /// Explicit node from a human CLI. Agents leave this None; the daemon then
    /// resolves it authoritatively from `run_id` against the DB.
    pub node_id: Option<String>,
    /// Present for an agent report; the daemon binds it to its run's node.
    pub run_id: Option<i64>,
    pub body: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Fail,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoneReq {
    pub run_id: Option<i64>,
    pub outcome: Outcome,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    pub id: Option<u64>,
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
}

/// Result payload of `GetTree`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TreeSnapshot {
    pub path: String,
    pub mtime_ms: i64,
    pub size: u64,
    pub tree: crate::model::Tree,
}

/// Run row as returned over the wire.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunDto {
    pub id: i64,
    pub node_id: String,
    pub stage: String,
    pub harness: String,
    pub status: String,
    pub outcome: Option<String>,
    pub pane_id: Option<String>,
    pub pane_label: Option<String>,
    pub result_summary: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// herdr machine label the run executed on; None = the local server.
    #[serde(default)]
    pub machine: Option<String>,
}

/// A delivered coordinator handoff, independent of the agent-run lifecycle.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorHandoffDto {
    pub id: i64,
    pub node_id: String,
    pub project: String,
    pub pane_id: String,
    pub machine: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommentDto {
    pub id: i64,
    pub node_id: String,
    pub run_id: Option<i64>,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

impl Frame {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Frame {
            id: Some(id),
            ok: true,
            result: Some(result),
            error: None,
            event: None,
        }
    }
    pub fn err(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        Frame {
            id: Some(id),
            ok: false,
            result: None,
            error: Some(WireError {
                code: code.into(),
                message: message.into(),
            }),
            event: None,
        }
    }
    pub fn event(name: &str) -> Self {
        Frame {
            id: None,
            ok: false,
            result: None,
            error: None,
            event: Some(name.to_string()),
        }
    }
    pub fn is_event(&self) -> bool {
        self.event.is_some()
    }
}
