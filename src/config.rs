//! User configuration (`~/.config/roadboard/config.toml`) and pipeline stages.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::paths::{default_cwd, default_vault_path};

/// Top-level config file.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Obsidian vault name for the `obsidian vault=<n> eval` arg. Empty = omit.
    pub vault_name: String,
    /// Absolute path to work/roadmap.md.
    pub path: PathBuf,
    /// `obsidian` binary (PATH-resolved at call time if not absolute).
    pub obsidian_bin: String,
    /// `herdr` binary.
    pub herdr_bin: String,
    pub dispatch: DispatchConfig,
    /// Named pipeline stages. Empty in phase A/B (manual dispatch only).
    #[serde(default)]
    pub stages: Vec<Stage>,
    /// Chain-level execution defaults, keyed by the exact `## chain` title.
    /// A node inherits the first matching chain unless overridden by its own
    /// detail-note frontmatter or an ancestor's.
    #[serde(default)]
    pub chains: Vec<ChainBinding>,
    /// Loopback WebSocket bridge for web front-ends.
    #[serde(default)]
    pub web: WebConfig,
}

/// Loopback WebSocket server configuration (`[web]` in config.toml).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
    pub bind: String,
    pub allowed_origins: Vec<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            enabled: true,
            bind: "127.0.0.1:7319".into(),
            allowed_origins: vec![
                "https://herdr-mldev.byted.org".into(),
                "http://127.0.0.1:7317".into(),
                "http://localhost:7317".into(),
                "http://localhost:5173".into(),
                "http://127.0.0.1:5173".into(),
            ],
        }
    }
}

/// Execution defaults for every task under one `## chain` heading.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ChainBinding {
    /// Must equal the chain title verbatim.
    pub name: String,
    /// Working directory for dispatched panes under this chain.
    pub cwd: Option<PathBuf>,
    /// Harness override (e.g. "claude"); falls back to dispatch.harness.
    pub harness: Option<String>,
    pub timeout_minutes: Option<u64>,
    /// Pinned herdr workspace id for tasks under this chain; beats the
    /// workspace the TUI/client happens to run in.
    pub workspace: Option<String>,
    /// Remote herdr machine label for the whole chain. A node bound (directly
    /// or by inheritance) to a machine runs over `herdr --machine <label>`;
    /// its `cwd` is interpreted on that remote host. None = local.
    #[serde(default)]
    pub machine: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            vault_name: String::new(),
            path: default_vault_path(),
            obsidian_bin: "obsidian".into(),
            herdr_bin: "herdr".into(),
            dispatch: DispatchConfig::default(),
            stages: Vec::new(),
            chains: Vec::new(),
            web: WebConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct DispatchConfig {
    /// Default harness kind (`claude`, `pi`, ...).
    pub harness: String,
    /// Default cwd for spawned panes.
    pub cwd: PathBuf,
    pub default_timeout_minutes: u64,
    /// Extra args appended to `herdr agent start -- ...` for the harness.
    pub extra_agent_args: Vec<String>,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        DispatchConfig {
            harness: "claude".into(),
            cwd: default_cwd(),
            default_timeout_minutes: 30,
            extra_agent_args: Vec::new(),
        }
    }
}

/// One pipeline stage. `manual` stages are human approval gates; `auto` stages
/// run when a node enters them (only via TUI/CLI action, never file watch).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub name: String,
    #[serde(default = "default_trigger")]
    pub trigger: Trigger,
    pub system_prompt_file: Option<PathBuf>,
    #[serde(default)]
    pub require_children_done: bool,
    /// Mark to set on success, e.g. "x". Default "?".
    #[serde(default = "default_on_success")]
    pub on_success: String,
    /// Mark to set on semantic failure, e.g. "!". Default "!".
    #[serde(default = "default_on_fail")]
    pub on_fail: String,
    /// Override harness for this stage; falls back to dispatch.harness.
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub timeout_minutes: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Manual,
    Auto,
}

fn default_trigger() -> Trigger {
    Trigger::Manual
}
fn default_on_success() -> String {
    "?".into()
}
fn default_on_fail() -> String {
    "!".into()
}

impl Config {
    /// Load from `file`, falling back to defaults when absent. Parse errors are
    /// surfaced (a broken config should never silently become defaults).
    pub fn load(file: &std::path::Path) -> crate::error::RoadResult<Config> {
        let mut cfg = match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str::<Config>(&text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        // Highest-priority roadmap override for one-off/other-vault use.
        if let Ok(override_path) = std::env::var("ROADBOARD_PATH")
            && !override_path.is_empty()
        {
            cfg.path = PathBuf::from(override_path);
        }
        Ok(cfg)
    }

    pub fn stage(&self, name: &str) -> Option<&Stage> {
        self.stages.iter().find(|s| s.name == name)
    }

    /// Chain execution binding whose `name` exactly matches the heading.
    pub fn chain(&self, title: &str) -> Option<&ChainBinding> {
        self.chains.iter().find(|c| c.name == title)
    }
}
