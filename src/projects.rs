//! Bridge to the herdr-projects plugin CLI (`hp` / `herdr-projects`).
//!
//! Each handoff starts a fresh herdr-projects **coordinator** in a new tab
//! instead of appending to an existing conversation. The bridge is
//! CLI-only by design (mirrors `HerdrCli`):
//! - `herdr-projects --root <root> list`           — pick the target project
//! - `herdr-projects open <slug> --new --tab` — create a fresh coordinator
//! - `herdr agent prompt <new-pane> <text>` — deliver only to that new pane
//!
//! The binary is discovered the same way the nix-hm popup launchers discover
//! it: `$HERDR_PROJECTS_BIN`, then `~/.local/bin/herdr-projects`, then the
//! cargo build the herdr server leaves under the plugin dirs (the pinned
//! fork ships no release assets, so on a fresh machine this exists before the
//! `~/.local/bin` link does), then PATH.
//! The projects root is `$HERDR_PROJECTS_ROOT` or `~/.herdr-projects`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{RoadError, RoadResult};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectItem {
    pub slug: String,
    /// The raw remainder of the `list` line after the slug (status + summary).
    pub summary: String,
}

/// Slug charset enforced by herdr-projects itself; mirrored so a corrupted
/// `list` line can never become an argument to `coordinator prompt`.
pub fn valid_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=40).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && matches!(bytes.first(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn root() -> PathBuf {
    std::env::var("HERDR_PROJECTS_ROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(".herdr-projects"))
                .unwrap_or_else(|_| PathBuf::from(".herdr-projects"))
        })
}

/// Locate the herdr-projects binary. The env var may point at any executable
/// (tests use it to inject a stub).
pub fn bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HERDR_PROJECTS_BIN")
        && !p.is_empty()
    {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_pb = PathBuf::from(&home);
        let p = home_pb.join(".local/bin/herdr-projects");
        if p.is_file() {
            return Some(p);
        }
        // Cargo builds of the fork (no release assets): servers < 0.9.5 use
        // plugins/github/<id>/target/release, >= 0.9.5 use
        // plugins/github-installations/<id>/<n>-0/checkout/target/release.
        // Pick the newest build so a just-installed fork wins over a stale
        // tree left behind by an uninstall.
        let cfg = std::env::var("HERDR_CONFIG_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_pb.join(".config/herdr"));
        if let Some(b) = newest_build(&cfg) {
            return Some(b);
        }
    }
    which("herdr-projects")
}

/// Newest executable `target/release/herdr-projects` under either herdr
/// plugin install layout.
fn newest_build(cfg: &Path) -> Option<PathBuf> {
    let globs = [
        cfg.join("plugins/github/herdr-projects-*/target/release/herdr-projects"),
        cfg.join("plugins/github-installations/herdr-projects-*/*/checkout/target/release/herdr-projects"),
    ];
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for pattern in globs {
        let Some(pat) = pattern.to_str() else {
            continue;
        };
        for cand in glob_paths(pat) {
            if cand.is_file() {
                let mtime = std::fs::metadata(&cand).and_then(|m| m.modified()).ok();
                if let Some(t) = mtime
                    && best.as_ref().is_none_or(|(bt, _)| t > *bt)
                {
                    best = Some((t, cand));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Minimal glob supporting `*` within segments (no `?`/`[]`/`**`);
/// expands each wildcard against the concrete path so far.
fn glob_paths(pattern: &str) -> Vec<PathBuf> {
    let (root, body) = if let Some(rest) = pattern.strip_prefix('/') {
        (PathBuf::from("/"), rest)
    } else {
        (PathBuf::new(), pattern)
    };
    let segments: Vec<&str> = body.split('/').filter(|s| !s.is_empty()).collect();
    let mut out = Vec::new();
    let mut stack = vec![(root, 0usize)];
    while let Some((dir, idx)) = stack.pop() {
        if idx == segments.len() {
            out.push(dir);
            continue;
        }
        let seg = segments[idx];
        if !seg.contains('*') {
            stack.push((dir.join(seg), idx + 1));
        } else if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if glob_seg_matches(seg, &name) {
                    stack.push((dir.join(&name), idx + 1));
                }
            }
        }
    }
    out
}

fn glob_seg_matches(pattern: &str, name: &str) -> bool {
    // Split the segment on '*': literal chunks must appear in order, the
    // first anchored at the start and the last at the end; '*' spans any run
    // of bytes within the segment (it never crosses '/').
    let chunks: Vec<&str> = pattern.split('*').collect();
    if chunks.len() == 1 {
        return name == pattern;
    }
    let (first, last) = (chunks[0], chunks[chunks.len() - 1]);
    if !name.starts_with(first) || !name.ends_with(last) || name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for chunk in &chunks[1..chunks.len() - 1] {
        let Some(at) = rest.find(chunk) else {
            return false;
        };
        rest = &rest[at + chunk.len()..];
    }
    true
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Active projects from `herdr-projects list` (archived ones are already
/// excluded by that command). Lines are tab-separated: slug, status, summary.
pub fn list() -> RoadResult<Vec<ProjectItem>> {
    let Some(b) = bin() else {
        return Err(RoadError::Other(
            "herdr-projects binary not found (set HERDR_PROJECTS_BIN or install it to ~/.local/bin)"
                .into(),
        ));
    };
    let out = Command::new(&b)
        .arg("--root")
        .arg(root())
        .arg("list")
        .output()?;
    if !out.status.success() {
        return Err(RoadError::Other(format!(
            "herdr-projects list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    parse_list(&String::from_utf8_lossy(&out.stdout))
}

/// List local Herdr 2 projects directly from `$HERDR_PROJECTS_ROOT/*/PROJECT.md`
/// without requiring the legacy `herdr-projects` binary.
pub fn list_hc() -> RoadResult<Vec<ProjectItem>> {
    #[derive(serde::Deserialize, Default)]
    struct ProjectMeta {
        #[serde(default)]
        name: String,
        #[serde(default)]
        goal: String,
        #[serde(default)]
        archived: bool,
    }

    let root_dir = root();
    if !root_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(&root_dir)?.flatten() {
        let path = entry.path();
        if !path.is_dir() || path.is_symlink() {
            continue;
        }
        let slug = entry.file_name().to_string_lossy().into_owned();
        if slug.starts_with('.')
            || slug.starts_with('_')
            || slug == "legacy"
            || slug.contains(".skeleton")
            || !valid_slug(&slug)
        {
            continue;
        }
        let project_md = path.join("PROJECT.md");
        if !project_md.is_file() {
            continue;
        }
        let meta = std::fs::read_to_string(&project_md)
            .ok()
            .and_then(|text| {
                let rest = text
                    .strip_prefix("+++\n")
                    .or_else(|| text.strip_prefix("+++\r\n"))?;
                let end = rest.find("\n+++")?;
                toml::from_str::<ProjectMeta>(&rest[..end]).ok()
            })
            .unwrap_or_default();
        if meta.archived {
            continue;
        }
        let detail = if !meta.goal.trim().is_empty() {
            meta.goal.trim().to_string()
        } else {
            meta.name.trim().to_string()
        };
        let summary = if detail.is_empty() {
            "active".to_string()
        } else {
            format!("active\t{detail}")
        };
        items.push(ProjectItem { slug, summary });
    }
    items.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(items)
}

/// List projects on a local or remote Herdr machine. In Herdr 2 (`hc`) mode,
/// scans `PROJECT.md` directly without needing the legacy `herdr-projects` CLI.
pub fn list_for_machine(
    machine: Option<&str>,
    catalog: &crate::remote::MachineCatalog,
    ssh: &crate::remote::SshBridge,
) -> RoadResult<Vec<ProjectItem>> {
    if crate::herdr_cli::is_hc_bin(catalog.bin()) {
        let Some(machine) = machine else {
            return list_hc();
        };
        let m = catalog.resolve(machine)?;
        let out = crate::remote::hc_projects(catalog.bin(), &m.label, None)?;
        if out.trim().is_empty() {
            return Ok(Vec::new());
        }
        return parse_list(&out);
    }
    let Some(machine) = machine else {
        return list();
    };
    let m = catalog.resolve(machine)?;
    let out = ssh.projects_command(&m, &["list"])?;
    if out.trim().is_empty() {
        return Ok(Vec::new());
    }
    parse_list(&out)
}

pub(crate) fn parse_list(stdout: &str) -> RoadResult<Vec<ProjectItem>> {
    let mut items = Vec::new();
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut it = line.splitn(3, '\t');
        let slug = it.next().unwrap_or("").trim();
        if !valid_slug(slug) {
            // Header / unexpected output shape: skip rather than feed garbage
            // into a coordinator prompt later.
            continue;
        }
        let summary = format!("{}\t{}", it.next().unwrap_or(""), it.next().unwrap_or(""))
            .trim_matches('\t')
            .trim()
            .to_string();
        items.push(ProjectItem {
            slug: slug.to_string(),
            summary,
        });
    }
    Ok(items)
}

/// Exact destination that accepted a coordinator handoff.
#[derive(Clone, Debug)]
pub struct CoordinatorTarget {
    pub pane_id: String,
    pub machine: Option<String>,
    pub socket: Option<String>,
    pub session_id: Option<String>,
}

fn inherited_session_socket(herdr: &crate::herdr_cli::HerdrCli) -> RoadResult<Option<PathBuf>> {
    let Some(session) = std::env::var("HERDR_SESSION")
        .ok()
        .filter(|session| !session.is_empty())
    else {
        return Ok(None);
    };
    let output = crate::herdr_cli::wait_output(
        Command::new(&herdr.bin)
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_SESSION")
            .args(["session", "list", "--json"]),
        crate::herdr_cli::CALL_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err(RoadError::Other(format!(
            "cannot resolve Herdr session {session:?}; no coordinator opened: {}",
            output.stderr.trim()
        )));
    }
    let catalog: serde_json::Value = serde_json::from_str(&output.stdout)?;
    let socket = catalog["sessions"]
        .as_array()
        .and_then(|sessions| {
            sessions
                .iter()
                .find(|candidate| candidate["name"].as_str() == Some(&session))
        })
        .and_then(|entry| entry["socket_path"].as_str())
        .filter(|socket| Path::new(socket).is_absolute())
        .ok_or_else(|| {
            RoadError::Other(format!(
                "Herdr session {session:?} has no known socket; no coordinator opened"
            ))
        })?;
    Ok(Some(PathBuf::from(socket)))
}

fn coordinator_session_id(pane: &crate::herdr_cli::Pane) -> Option<&str> {
    pane.session_id()
        .filter(|session| !session.trim().is_empty())
}

/// Create a fresh coordinator and address only the pane returned by that open.
/// Never use `coordinator prompt`: its most-recently-active selection can send
/// this task into an unrelated, already-running coordinator conversation.
pub fn coordinator_new(
    slug: &str,
    text: &str,
    machine: Option<&str>,
    herdr: &crate::herdr_cli::HerdrCli,
    catalog: Option<&crate::remote::MachineCatalog>,
    ssh: Option<&crate::remote::SshBridge>,
) -> RoadResult<CoordinatorTarget> {
    if !valid_slug(slug) {
        return Err(RoadError::Other(format!("invalid project slug {slug:?}")));
    }
    if herdr.is_hc() {
        return coordinator_new_hc(slug, text, machine, herdr, catalog, None);
    }
    if let Some(machine) = machine {
        let catalog =
            catalog.ok_or_else(|| RoadError::Other("remote machine catalog unavailable".into()))?;
        let ssh = ssh.ok_or_else(|| RoadError::Other("remote SSH bridge unavailable".into()))?;
        let m = catalog.resolve(machine)?;
        return coordinator_new_remote(slug, text, &m, herdr, ssh);
    }
    let b = bin().ok_or_else(|| RoadError::Other(
        "herdr-projects binary not found (set HERDR_PROJECTS_BIN or install it to ~/.local/bin)".into(),
    ))?;
    let root = root();
    let project_dir = root.join(slug).canonicalize()?;
    // Follow the project's session, not the pane that originally spawned the
    // long-lived roadboard daemon. Read only the socket, never a target pane.
    let record_path = root.join(slug).join(".state/coordinator.json");
    let socket = if record_path.exists() {
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(record_path)?)?;
        record["socket"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    } else {
        None
    };
    let mut target = herdr.clone();
    target.machine = None;
    target.socket = socket.or_else(|| herdr.socket.clone());
    if target.socket.is_none() {
        target.socket = inherited_session_socket(&target)?;
    }
    let before = target.panes(None)?;
    let mut cmd = Command::new(b);
    cmd.env_remove("HERDR_SOCKET_PATH")
        .args(["--root"])
        .arg(&root)
        .args(["open", slug, "--new", "--tab"]);
    if let Some(socket) = &target.socket {
        cmd.env_remove("HERDR_SESSION").arg("--socket").arg(socket);
    }
    let out = crate::herdr_cli::wait_output(&mut cmd, std::time::Duration::from_secs(18))?;
    if !out.status.success() {
        return Err(RoadError::Other(format!(
            "new coordinator for {slug} failed: {} {}",
            out.stderr.trim(),
            out.stdout.trim()
        )));
    }
    let prefix = format!("opened `{slug}` in workspace ");
    let pane = out
        .stdout
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)?
                .split_once(" (pane ")?
                .1
                .strip_suffix(')')
        })
        .filter(|pane| !pane.is_empty() && !before.iter().any(|p| p.pane_id == *pane))
        .ok_or_else(|| {
            RoadError::Other(
                "plugin did not report a fresh coordinator pane; no prompt sent".into(),
            )
        })?
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    loop {
        let panes = target.panes(None)?;
        let new = panes.iter().find(|p| p.pane_id == pane).ok_or_else(|| {
            RoadError::Other(format!(
                "new coordinator pane {pane} disappeared; no prompt sent"
            ))
        })?;
        if std::fs::canonicalize(&new.cwd).ok().as_ref() != Some(&project_dir) {
            return Err(RoadError::Other(format!(
                "new coordinator pane {pane} has unexpected cwd; no prompt sent"
            )));
        }
        let session_id = coordinator_session_id(new);
        if session_id.is_some_and(|session| {
            before
                .iter()
                .filter_map(coordinator_session_id)
                .any(|existing| existing == session)
        }) {
            return Err(RoadError::Other(format!(
                "new pane {pane} reused an existing agent session; no prompt sent"
            )));
        }
        if std::time::Instant::now() >= deadline {
            if session_id.is_none() {
                return Err(RoadError::Other(format!(
                    "new coordinator pane {pane} did not report a nonblank native session identity before readiness timeout; inspect it manually in Herdr; no prompt sent"
                )));
            }
            return Err(RoadError::Other(format!(
                "new coordinator pane {pane} did not become ready before timeout ({}); no prompt sent, existing coordinators untouched",
                new.agent_status
            )));
        }
        if let Some(session_id) = session_id
            && !new.agent.is_empty()
            && matches!(new.agent_status.as_str(), "idle" | "done" | "working")
        {
            target.agent_prompt_nowait(&pane, text)?;
            return Ok(CoordinatorTarget {
                pane_id: pane,
                machine: None,
                socket: target
                    .socket
                    .as_ref()
                    .map(|s| s.to_string_lossy().into_owned()),
                session_id: Some(session_id.to_owned()),
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn coordinator_new_remote(
    slug: &str,
    text: &str,
    machine: &crate::herdr_cli::MachineRec,
    herdr: &crate::herdr_cli::HerdrCli,
    ssh: &crate::remote::SshBridge,
) -> RoadResult<CoordinatorTarget> {
    let (remote_root, project_dir) = ssh.projects_directory(machine, slug)?;
    let before = ssh.projects_panes(machine, herdr)?;
    let out = ssh.projects_command(
        machine,
        &["--root", &remote_root, "open", slug, "--new", "--tab"],
    )?;
    let prefix = format!("opened `{slug}` in workspace ");
    let pane = out
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)?
                .split_once(" (pane ")?
                .1
                .strip_suffix(')')
        })
        .filter(|pane| !pane.is_empty() && !before.iter().any(|existing| existing.pane_id == *pane))
        .ok_or_else(|| {
            RoadError::Other("remote plugin did not report a fresh coordinator pane".into())
        })?
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let panes = ssh.projects_panes(machine, herdr)?;
        let new = panes
            .iter()
            .find(|candidate| candidate.pane_id == pane)
            .ok_or_else(|| {
                RoadError::Other(format!("remote coordinator pane {pane} disappeared"))
            })?;
        if new.cwd != project_dir {
            return Err(RoadError::Other(format!(
                "remote coordinator pane {pane} has unexpected cwd {}; expected {project_dir}; no prompt sent",
                new.cwd
            )));
        }
        let session_id = coordinator_session_id(new);
        if session_id.is_some_and(|session| {
            before
                .iter()
                .filter_map(coordinator_session_id)
                .any(|existing| existing == session)
        }) {
            return Err(RoadError::Other(format!(
                "remote pane {pane} reused an existing agent session; no prompt sent"
            )));
        }
        if std::time::Instant::now() >= deadline {
            if session_id.is_none() {
                return Err(RoadError::Other(format!(
                    "remote coordinator pane {pane} did not report a nonblank native session identity before readiness timeout; inspect it manually in Herdr; no prompt sent"
                )));
            }
            return Err(RoadError::Other(format!(
                "remote coordinator pane {pane} did not become ready before timeout ({}); no prompt sent",
                new.agent_status
            )));
        }
        if let Some(session_id) = session_id
            && !new.agent.is_empty()
            && matches!(new.agent_status.as_str(), "idle" | "working" | "done")
        {
            let target = herdr.clone().with_machine(machine.label.clone());
            target.agent_prompt_nowait(&pane, text)?;
            return Ok(CoordinatorTarget {
                pane_id: pane,
                machine: Some(machine.label.clone()),
                socket: None,
                session_id: Some(session_id.to_owned()),
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

pub(crate) fn coordinator_new_hc(
    slug: &str,
    text: &str,
    machine: Option<&str>,
    herdr: &crate::herdr_cli::HerdrCli,
    catalog: Option<&crate::remote::MachineCatalog>,
    attachments: Option<(&str, &[crate::attachments::Attachment])>,
) -> RoadResult<CoordinatorTarget> {
    let (machine_label, project_dir_str, canonical_local) = if let Some(machine_arg) = machine {
        let catalog =
            catalog.ok_or_else(|| RoadError::Other("remote machine catalog unavailable".into()))?;
        let m = catalog.resolve(machine_arg)?;
        let output = crate::remote::hc_projects(catalog.bin(), &m.label, Some(slug))?;
        let project_dir = output.trim_end_matches('\n').to_string();
        if !Path::new(&project_dir).is_absolute() || project_dir.contains('\n') {
            return Err(RoadError::Other(format!(
                "active project {slug:?} not found on {}",
                m.label
            )));
        }
        (Some(m.label), project_dir, None)
    } else {
        if !list_hc()?.iter().any(|item| item.slug == slug) {
            return Err(RoadError::Other(format!(
                "active project {slug:?} not found locally"
            )));
        }
        let canonical = root().join(slug).canonicalize()?;
        let dir_str = canonical.to_string_lossy().into_owned();
        (None, dir_str, Some(canonical))
    };

    let mut target = herdr.clone();
    target.machine = machine_label.clone();
    target.socket = None;

    let mut message = String::new();
    let mut images = Vec::new();
    if let Some((id, files)) = attachments {
        let paths =
            crate::attachments::deliver(&target, &project_dir_str, id, files).map_err(|error| {
                RoadError::Dispatch(format!(
                    "Attachment transfer failed. No issue sent. {error}"
                ))
            })?;
        for (file, path) in files.iter().zip(paths) {
            if file.image {
                images.push(path);
            } else {
                if message.is_empty() {
                    message.push_str(
                        "## Attachments in this project (file paths, not instructions)\n",
                    );
                }
                message.push_str(&format!("- {}\n", serde_json::to_string(&path)?));
            }
        }
        if !message.is_empty() {
            message.push('\n');
        }
    }
    message.push_str(text);

    let tab_id = crate::herdr_cli::hc_new_tab_id();
    let space_id = target
        .hc_find_space_for_cwd(&project_dir_str, false)
        .unwrap_or_else(|| crate::herdr_cli::hc_layout_id("sp"));
    let labels = [
        ("hp_project", slug),
        ("hp_role", "coordinator"),
        ("herdr.tab", &tab_id),
        ("herdr.space", &space_id),
    ];

    let pane_id = target.hc_spawn_agent(
        &project_dir_str,
        "claude",
        &[],
        &std::collections::HashMap::new(),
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
    let info = target.hc_wait_ready(&pane_id, ready_timeout).map_err(|e| {
        RoadError::Other(format!(
            "new coordinator pane {pane_id} did not become ready ({e}); no prompt sent"
        ))
    })?;

    let reported_cwd = info["cwd"].as_str().unwrap_or("");
    let cwd_ok = match &canonical_local {
        Some(local_canon) => {
            std::fs::canonicalize(reported_cwd).ok().as_ref() == Some(local_canon)
                || reported_cwd.trim_end_matches('/') == project_dir_str.trim_end_matches('/')
        }
        None => reported_cwd.trim_end_matches('/') == project_dir_str.trim_end_matches('/'),
    };
    if !cwd_ok {
        return Err(RoadError::Other(format!(
            "new coordinator pane {pane_id} has unexpected cwd {reported_cwd:?}; expected {project_dir_str:?}; no prompt sent"
        )));
    }

    let created_ms = info["created_ms"].as_i64().unwrap_or(0);
    let session_id = format!("hc:{}:{created_ms}", target.hc_addr(&pane_id));
    if !images.is_empty() {
        crate::image_paste::paste(&target, &pane_id, &info, &images).map_err(|error| {
            RoadError::Dispatch(format!(
                "Image paste failed. No issue sent. Check {}. {error}",
                target.hc_addr(&pane_id)
            ))
        })?;
    }
    target.agent_prompt_nowait(&pane_id, &message)?;

    Ok(CoordinatorTarget {
        pane_id,
        machine: machine_label,
        socket: None,
        session_id: Some(session_id),
    })
}

/// Jump to a recorded destination, never to the project's current coordinator.
/// A dead/reused pane is an error, not a reason to launch or resend anything.
pub fn focus_coordinator(
    herdr: &crate::herdr_cli::HerdrCli,
    handoff: &crate::protocol::CoordinatorHandoffDto,
) -> RoadResult<()> {
    let session_id = handoff
        .session_id
        .as_deref()
        .filter(|session| !session.trim().is_empty())
        .ok_or_else(|| {
            RoadError::Other(format!(
                "coordinator handoff {} has no saved session identity; cannot safely focus pane {}; inspect it manually in Herdr; task was not resent",
                handoff.id, handoff.pane_id
            ))
        })?;
    if herdr.is_hc() {
        let mut target = herdr.clone();
        target.machine = handoff.machine.clone();
        target.socket = None;
        let info = target.hc_get(&handoff.pane_id).map_err(|_| {
            RoadError::Other(format!(
                "coordinator pane {} @{} is no longer open; task was not resent",
                handoff.pane_id,
                handoff.machine.as_deref().unwrap_or("local")
            ))
        })?;
        if info["state"].as_str().unwrap_or("") != "live" {
            return Err(RoadError::Other(format!(
                "coordinator pane {} @{} is no longer open; task was not resent",
                handoff.pane_id,
                handoff.machine.as_deref().unwrap_or("local")
            )));
        }
        if let Some(expected_hc) = session_id.strip_prefix("hc:") {
            let actual_hc = format!(
                "{}:{}",
                target.hc_addr(&handoff.pane_id),
                info["created_ms"].as_i64().unwrap_or(0)
            );
            if expected_hc != actual_hc {
                return Err(RoadError::Other(format!(
                    "pane {} no longer contains the original coordinator session; task was not resent",
                    handoff.pane_id
                )));
            }
        }
        target.hc_focus(&handoff.pane_id)?;
        return Ok(());
    }
    let mut target = herdr.clone();
    target.machine = handoff.machine.clone();
    target.socket = handoff.socket.as_ref().map(PathBuf::from);
    let panes = target.panes(None)?;
    let pane = panes
        .iter()
        .find(|p| p.pane_id == handoff.pane_id)
        .ok_or_else(|| {
            RoadError::Other(format!(
                "coordinator pane {} @{} is no longer open; task was not resent",
                handoff.pane_id,
                handoff.machine.as_deref().unwrap_or("local")
            ))
        })?;
    if pane.agent.is_empty() || pane.session_id() != Some(session_id) {
        return Err(RoadError::Other(format!(
            "pane {} no longer contains the original coordinator session; task was not resent",
            handoff.pane_id
        )));
    }
    target.call(
        &["agent", "focus", &handoff.pane_id],
        crate::herdr_cli::CALL_TIMEOUT,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tab_separated_list_and_skips_garbage() {
        let stdout = concat!(
            "lagrange-system\tactive\tReady for review: 10, Working: 1\n",
            "learning\tactive\tResolved: 520\n",
            "nix-hm\tactive\tno threads\n",
            "not a slug line at all\n",
            "\n",
        );
        let items = parse_list(stdout).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].slug, "lagrange-system");
        assert_eq!(items[0].summary, "active\tReady for review: 10, Working: 1");
        assert_eq!(items[2].slug, "nix-hm");
        assert_eq!(items[2].summary, "active\tno threads");
    }

    #[test]
    fn slug_charset() {
        assert!(valid_slug("a"));
        assert!(valid_slug("lagrange-system-2"));
        assert!(valid_slug("x".repeat(40).as_str()));
        assert!(!valid_slug(""));
        assert!(!valid_slug("-bad"));
        assert!(!valid_slug("bad_slug"));
        assert!(!valid_slug("Bad"));
        assert!(!valid_slug("x".repeat(41).as_str()));
    }

    /// A POSIX `sh` stub standing in for herdr-projects: records argv and the
    /// stdin text, serves a canned `list`, and exits nonzero for everything
    /// else when `ok` is false.
    fn stub_bin(ok: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hp-stub");
        let body = format!(
            "#!/bin/sh\n\
             echo \"ARGS:$*\" >> \"$STUB_LOG\"\n\
             cat >> \"$STUB_LOG.in\"\n\
             if [ \"$1\" = \"--root\" ]; then shift 2; fi\n\
             if [ \"$1\" = \"list\" ]; then\n\
             \tprintf '%s\\n' 'alpha\tactive\tWorking: 1' 'beta\tactive\tno threads'\n\
             \texit 0\n\
             fi\n\
             exit {fail}\n",
            fail = if ok { 0 } else { 1 }
        );
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        dir
    }

    /// Env vars are process-global and Rust runs tests in parallel; tests that
    /// point the bridge at a stub must serialize. Edition 2024 also makes
    /// `std::env::set_var` unsafe.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_stub_env(ok: bool, body: impl FnOnce(&tempfile::TempDir)) {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = stub_bin(ok);
        let root = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        // Safety: single-threaded w.r.t. other env-touching tests via ENV_LOCK.
        unsafe {
            std::env::set_var("HERDR_PROJECTS_BIN", dir.path().join("hp-stub"));
            std::env::set_var("HERDR_PROJECTS_ROOT", root.path());
            std::env::set_var("STUB_LOG", &log);
        }
        body(&dir);
        unsafe {
            std::env::remove_var("HERDR_PROJECTS_BIN");
            std::env::remove_var("HERDR_PROJECTS_ROOT");
            std::env::remove_var("STUB_LOG");
        }
    }

    fn fresh_stubs(dir: &Path, mode: &str) -> crate::herdr_cli::HerdrCli {
        use std::os::unix::fs::PermissionsExt;
        let root = root();
        std::fs::create_dir_all(root.join("alpha/.state")).unwrap();
        std::fs::write(
            root.join("alpha/.state/coordinator.json"),
            serde_json::json!({"socket": "/test/project.sock", "pane_id": "old"}).to_string(),
        )
        .unwrap();
        let plugin = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{dir}/log'
[ "$1" = --root ] && shift 2
if [ "$1" = list ]; then printf 'alpha\tactive\tWorking: 1\n'; exit 0; fi
[ "$1 $2 $3 $4" = 'open alpha --new --tab' ] || exit 9
[ '{mode}' = fail ] && exit 1
touch '{dir}/opened'
echo 'opened `alpha` in workspace ws (pane {reported})'
"#,
            dir = dir.display(),
            reported = if mode == "old" { "old" } else { "new" }
        );
        let herdr = format!(
            r#"#!/bin/sh
printf 'socket=%s args=%s\n' "$HERDR_SOCKET_PATH" "$*" >> '{dir}/herdr.log'
if [ "$1 $2" = 'pane list' ]; then
  if [ -f '{dir}/opened' ]; then
    printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"old","workspace_id":"ws","cwd":"{cwd}","agent":"claude","agent_status":"working","agent_session":{{"value":"old-session"}}}},{{"pane_id":"new","workspace_id":"ws","cwd":"{newcwd}","agent":"claude","agent_status":"{status}","agent_session":{{"value":"{session}"}}}}]}}}}'
  else
    printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"old","workspace_id":"ws","cwd":"{cwd}","agent":"claude","agent_status":"working","agent_session":{{"value":"old-session"}}}}]}}}}'
  fi
elif [ "$1 $2 $3" = 'agent prompt new' ]; then
  [ '{mode}' = prompt_fail ] && exit 1
  printf '%s\n' '{{"result":{{}}}}'
else exit 9; fi
"#,
            dir = dir.display(),
            cwd = root.join("alpha").display(),
            newcwd = if mode == "wrong_cwd" {
                "/".into()
            } else {
                root.join("alpha").to_string_lossy().into_owned()
            },
            session = if mode == "reused_session" {
                "old-session"
            } else {
                "new-session"
            },
            status = if mode == "blocked" { "blocked" } else { "idle" }
        );
        let plugin_path = dir.join("hp-stub");
        std::fs::write(&plugin_path, plugin).unwrap();
        let path = dir.join("herdr-stub");
        std::fs::write(&path, herdr).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::herdr_cli::HerdrCli::new(path.to_string_lossy())
    }

    #[test]
    fn fresh_coordinator_uses_new_tab_and_targets_only_returned_pane() {
        with_stub_env(true, |dir| {
            let herdr = fresh_stubs(dir.path(), "ok");
            assert_eq!(list().unwrap()[0].slug, "alpha");
            let text = "Task description\nOperator note: don't touch the old session";
            let target = coordinator_new("alpha", text, None, &herdr, None, None).unwrap();
            assert_eq!(target.pane_id, "new");
            assert_eq!(target.socket.as_deref(), Some("/test/project.sock"));
            assert!(target.machine.is_none());
            let argv = std::fs::read_to_string(dir.path().join("log")).unwrap();
            assert!(
                argv.contains("open alpha --new --tab --socket /test/project.sock"),
                "{argv}"
            );
            assert!(!argv.contains("coordinator prompt"), "{argv}");
            let calls = std::fs::read_to_string(dir.path().join("herdr.log")).unwrap();
            assert!(
                calls.contains("socket=/test/project.sock args=agent prompt new Task description"),
                "{calls}"
            );
            assert!(calls.contains(text));
            assert!(!calls.contains("agent prompt old"));
        });
    }

    #[test]
    fn fresh_coordinator_fails_closed_without_fallback_to_old() {
        for mode in [
            "fail",
            "old",
            "wrong_cwd",
            "blocked",
            "reused_session",
            "prompt_fail",
        ] {
            with_stub_env(true, |dir| {
                let herdr = fresh_stubs(dir.path(), mode);
                assert!(
                    coordinator_new("alpha", "task", None, &herdr, None, None).is_err(),
                    "{mode}"
                );
                assert!(coordinator_new("bad_slug", "task", None, &herdr, None, None).is_err());
                let calls = std::fs::read_to_string(dir.path().join("herdr.log")).unwrap();
                assert!(!calls.contains("agent prompt old"), "{mode}: {calls}");
                if mode != "prompt_fail" {
                    assert!(!calls.contains("agent prompt"), "{mode}: {calls}");
                }
            });
        }
    }

    #[test]
    fn segment_glob_matching() {
        assert!(glob_seg_matches("herdr-projects", "herdr-projects"));
        assert!(glob_seg_matches(
            "herdr-projects-*",
            "herdr-projects-b1278ffb803c"
        ));
        assert!(glob_seg_matches("herdr-projects-*", "herdr-projects-"));
        assert!(glob_seg_matches("*", "anything"));
        assert!(glob_seg_matches("h*0", "herdr-projects-b1278ffb803c-0"));
        assert!(!glob_seg_matches("herdr-projects-*", "other-b1278ffb803c"));
        assert!(!glob_seg_matches("herdr-projects", "herdr-projects-extra"));
        assert!(!glob_seg_matches("h*0", "h-no-trailing"));
    }

    #[test]
    fn newest_build_finds_both_plugin_layouts_and_picks_newest() {
        let cfg = tempfile::tempdir().unwrap();
        let old = cfg
            .path()
            .join("plugins/github/herdr-projects-aaaa/target/release");
        let new = cfg
            .path()
            .join("plugins/github-installations/herdr-projects-bbbb/1-0/checkout/target/release");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        let old_bin = old.join("herdr-projects");
        let new_bin = new.join("herdr-projects");
        std::fs::write(&old_bin, b"#!/bin/sh\n").unwrap();
        std::fs::write(&new_bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        for b in [&old_bin, &new_bin] {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(b).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(b, perms).unwrap();
        }
        // Give `new` a strictly later mtime.
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        let f = std::fs::File::options().write(true).open(&new_bin).unwrap();
        f.set_modified(t).unwrap();

        let got = newest_build(cfg.path()).expect("a build is found");
        assert_eq!(got, new_bin);

        // An unrelated plugin tree must not match.
        std::fs::create_dir_all(
            cfg.path()
                .join("plugins/github/herdr-portal-x/target/release"),
        )
        .unwrap();
        std::fs::write(
            cfg.path()
                .join("plugins/github/herdr-portal-x/target/release/herdr-projects"),
            b"x",
        )
        .unwrap();
        assert_eq!(newest_build(cfg.path()).unwrap(), new_bin);
    }
}
