//! Filesystem layout under XDG dirs. All machine-readable roadboard state lives
//! OUTSIDE the Obsidian vault (never synced by Nutstore).

use std::path::{Path, PathBuf};

/// All runtime paths for a single machine.
#[derive(Clone, Debug)]
pub struct Paths {
    /// `~/.local/share/roadboard`
    pub data_dir: PathBuf,
    /// `~/.config/roadboard`
    pub config_dir: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("roadboard");
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("roadboard");
        Paths {
            data_dir,
            config_dir,
        }
    }
}

impl Paths {
    pub fn db(&self) -> PathBuf {
        self.data_dir.join("roadboard.db")
    }
    pub fn lock(&self) -> PathBuf {
        self.data_dir.join("roadboard.db.lock")
    }
    pub fn socket(&self) -> PathBuf {
        self.data_dir.join("roadboard.sock")
    }
    /// Socket a CLIENT should dial: the `ROADBOARD_SOCKET` injected into a
    /// dispatched agent's environment wins, so `roadboard comment/done` inside a
    /// pane reaches the exact daemon/run even when XDG points elsewhere. The
    /// daemon itself always binds [`socket`](Self::socket).
    pub fn client_socket(&self) -> PathBuf {
        std::env::var_os("ROADBOARD_SOCKET")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.socket())
    }
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn prompts_dir(&self) -> PathBuf {
        self.config_dir.join("prompts")
    }
    /// Per-run system-prompt snapshot, kept outside the vault.
    pub fn run_prompt(&self, run_id: i64) -> PathBuf {
        self.data_dir
            .join("prompts")
            .join(format!("run-{run_id}.md"))
    }
    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
    /// 0700 dir holding roadboard's OWN ssh ControlMaster sockets (deliberately
    /// separate from herdr's private `/tmp/hssh-*` master).
    pub fn ssh_dir(&self) -> PathBuf {
        self.data_dir.join("ssh")
    }
    /// Bearer token for authenticating loopback WebSocket clients (0600).
    pub fn web_token(&self) -> PathBuf {
        self.data_dir.join("web.token")
    }

    /// Create the data/config/prompt/log dirs (idempotent).
    pub fn ensure(&self) -> std::io::Result<()> {
        for d in [
            &self.data_dir,
            &self.config_dir,
            &self.data_dir.join("prompts"),
            &self.ssh_dir(),
            &self.log_dir(),
        ] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }

    /// The socket path is reasonably short on all platforms; returns it as a
    /// string for the UnixListener bind.
    pub fn socket_string(&self) -> String {
        self.socket().to_string_lossy().into_owned()
    }
}

/// Default vault config path used when config.toml omits `path`.
pub fn default_vault_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Documents")
        .join("obsidian")
        .join("work")
        .join("roadmap.md")
}

/// Default working directory for dispatched agents (work code lives outside the
/// vault).
pub fn default_cwd() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Documents").join("workspace")
}

/// Directory that holds all per-task detail notes: a sibling `roadmap-details/`
/// next to the roadmap file (`work/roadmap.md` → `work/roadmap-details/`).
/// This is the single source of truth; it is derived, never separately
/// configured, so moving the roadmap moves its details with it.
pub fn details_dir(roadmap: &Path) -> PathBuf {
    roadmap
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("roadmap-details")
}

/// Details-file path inside the vault for a node id, given the roadmap path.
/// The caller MUST validate `id` with [`crate::parser::is_valid_id`]; this
/// function asserts that so an unvalidated id can never build a traversal path.
pub fn detail_path(roadmap: &Path, id: &str) -> PathBuf {
    debug_assert!(
        crate::parser::is_valid_id(id),
        "detail_path called with unvalidated id {id:?}"
    );
    details_dir(roadmap).join(format!("{id}.md"))
}
