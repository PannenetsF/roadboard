//! Bridge to the herdr-projects 1.2.x plugin CLI.
//!
//! Roadboard can hand a node off to a project **coordinator** instead of
//! spawning its own `road-rN` agent. In the 1.2 board model the unit is a
//! registered git repo (`data/repos.json`, a `{name: path}` object) and a
//! project coordinator is reached through the CLI verb
//! `coordinator tell --project <repo> <text>` — the message queues and the
//! plugin's pump starts the coordinator when it is not running. An unknown
//! repo makes the CLI exit nonzero, which is exactly the fail-closed gate the
//! handoff wants.
//!
//! Binary discovery mirrors the nix-hm popup launchers
//! (`config/herdr/herdr-popup-lib.sh`): `$HERDR_PROJECTS_BIN`, the data-dir
//! launcher shim, `~/.local/bin`, the plugin checkout's release asset
//! (promoted dir, then the github-installations staging dir), and PATH. The
//! data home is `$HERDR_PROJECTS_HOME` or `~/.herdr-projects`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{RoadError, RoadResult};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectItem {
    /// Repo name as registered in `data/repos.json` (the `--project` value).
    pub slug: String,
    /// The repo's primary checkout path.
    pub summary: String,
}

/// Repo-name charset mirrored from upstream's name sanitization
/// (`store/repos.rs::repo_of`): ASCII alphanumerics plus `_ . + -`, at most 28
/// chars. A corrupted repos.json entry must never reach the CLI argv.
pub fn valid_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=28).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

/// The herdr-projects data home (`~/.herdr-projects`; 1.2 keeps everything
/// under `<home>/data`).
pub fn home() -> PathBuf {
    std::env::var("HERDR_PROJECTS_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(".herdr-projects"))
                .unwrap_or_else(|_| PathBuf::from(".herdr-projects"))
        })
}

/// Kept as an alias of [`home`] so older call sites/JSON fields keep their
/// shape; the 0.2-era `HERDR_PROJECTS_ROOT` is gone in 1.2.
pub fn root() -> PathBuf {
    home()
}

fn herdr_cfg() -> PathBuf {
    std::env::var("HERDR_CONFIG_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(".config/herdr"))
                .unwrap_or_else(|_| PathBuf::from(".config/herdr"))
        })
}

fn os_arch_asset() -> Option<(&'static str, &'static str)> {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        return None;
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        return None;
    };
    Some((os, arch))
}

/// Locate the herdr-projects binary in the same precedence the nix-hm popup
/// launchers use (see module docs). The env var may point at any executable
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
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(home_dir) = std::env::var("HOME") {
        let home_dir = PathBuf::from(home_dir);
        candidates.push(home().join("data/bin/herdr-projects"));
        candidates.push(home_dir.join(".local/bin/herdr-projects"));
    }
    if let Some((os, arch)) = os_arch_asset() {
        let asset = format!("herdr-projects-{os}-{arch}");
        let cfg = herdr_cfg();
        // Promoted plugin checkout.
        if let Ok(glob) = std::fs::read_dir(cfg.join("plugins/github")) {
            for d in glob.flatten() {
                if d.file_name()
                    .to_string_lossy()
                    .starts_with("herdr-projects-")
                {
                    candidates.push(d.path().join("bin").join(&asset));
                }
            }
        }
        // Staging checkouts from `herdr plugin install` (newest mtime wins;
        // exists before the board has ever opened).
        let stage = cfg.join("plugins/github-installations");
        if let Ok(stages) = std::fs::read_dir(&stage) {
            let mut staged: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            for d in stages.flatten() {
                if !d
                    .file_name()
                    .to_string_lossy()
                    .starts_with("herdr-projects")
                {
                    continue;
                }
                if let Ok(checks) = std::fs::read_dir(d.path()) {
                    for c in checks.flatten() {
                        let cand = c.path().join("checkout/bin").join(&asset);
                        if cand.is_file()
                            && let Ok(meta) = std::fs::metadata(&cand)
                            && let Ok(mtime) = meta.modified()
                        {
                            staged.push((mtime, cand));
                        }
                    }
                }
            }
            staged.sort_by_key(|(mtime, _)| *mtime);
            candidates.extend(staged.into_iter().rev().map(|(_, p)| p));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return Some(cand);
        }
    }
    which("herdr-projects")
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

/// Registered project repos from `data/repos.json` (a flat `{name: path}`
/// JSON object), sorted by name. A missing/empty registry is normal right
/// after the 1.2 migration — the picker then offers nothing and tells the
/// human to register a repo first — and yields an empty list, not an error.
pub fn list() -> RoadResult<Vec<ProjectItem>> {
    list_from(&home().join("data/repos.json"))
}

pub(crate) fn list_from(file: &Path) -> RoadResult<Vec<ProjectItem>> {
    let raw = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(raw.trim())
        .map_err(|e| RoadError::Other(format!("invalid repos.json: {e}")))?;
    let mut items = Vec::new();
    for (name, v) in map {
        if !valid_slug(&name) {
            continue;
        }
        let path = v.as_str().unwrap_or("").trim().to_string();
        items.push(ProjectItem {
            slug: name,
            summary: path,
        });
    }
    items.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(items)
}

/// Deliver `text` to the project coordinator of `repo` via
/// `coordinator tell --project <repo> <text>`. The CLI fails nonzero when the
/// repo is not registered on this machine or herdr is unreachable, and the
/// pump then starts the coordinator when it was stopped. The prompt stays
/// fail-closed: callers must only flip the roadmap mark after this returns.
pub fn coordinator_tell(repo: &str, text: &str) -> RoadResult<()> {
    if !valid_slug(repo) {
        return Err(RoadError::Other(format!("invalid project repo {repo:?}")));
    }
    if text.trim().is_empty() {
        return Err(RoadError::Other("coordinator message is empty".into()));
    }
    let Some(b) = bin() else {
        return Err(RoadError::Other(
            "herdr-projects binary not found (open the projects board once, or set HERDR_PROJECTS_BIN)"
                .into(),
        ));
    };
    let out = Command::new(&b)
        .arg("coordinator")
        .arg("tell")
        .arg("--project")
        .arg(repo)
        .arg(text)
        .env("HERDR_PROJECTS_HOME", home())
        .output()?;
    if !out.status.success() {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        return Err(RoadError::Other(format!(
            "coordinator tell to {repo} failed: {msg}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_repos_json_and_sorts_skipping_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("repos.json");
        std::fs::write(
            &file,
            r#"{"nix-hm": "/Users/x/.config/nix-hm",
                "Bad Name!": "/tmp/x",
                "lagrange": "/Users/x/Documents/lagrange"}"#,
        )
        .unwrap();
        let items = list_from(&file).unwrap();
        assert_eq!(
            items.iter().map(|i| i.slug.as_str()).collect::<Vec<_>>(),
            ["lagrange", "nix-hm"]
        );
        assert_eq!(items[1].summary, "/Users/x/.config/nix-hm");
    }

    #[test]
    fn missing_repos_json_is_empty_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let items = list_from(&dir.path().join("nope.json")).unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn repo_name_charset() {
        assert!(valid_slug("a"));
        assert!(valid_slug("lagrange-system-2"));
        assert!(valid_slug("dot.nix+hm_1"));
        assert!(valid_slug("x".repeat(28).as_str()));
        assert!(!valid_slug(""));
        assert!(!valid_slug("bad name"));
        assert!(!valid_slug("bad/slash"));
        assert!(!valid_slug("x".repeat(29).as_str()));
    }

    /// A POSIX `sh` stub standing in for herdr-projects: records argv and
    /// exits nonzero for anything but a `tell`.
    fn stub_bin(ok: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hp-stub");
        let body = format!(
            "#!/bin/sh\n\
             : > \"$STUB_LOG\"\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\" >> \"$STUB_LOG\"; done\n\
             [ \"$1\" = coordinator ] || exit 7\n\
             [ \"$2\" = tell ] || exit 7\n\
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
        let data_home = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        // Safety: serialized via ENV_LOCK.
        unsafe {
            std::env::set_var("HERDR_PROJECTS_BIN", dir.path().join("hp-stub"));
            std::env::set_var("HERDR_PROJECTS_HOME", data_home.path());
            std::env::set_var("STUB_LOG", &log);
        }
        body(&dir);
        unsafe {
            std::env::remove_var("HERDR_PROJECTS_BIN");
            std::env::remove_var("HERDR_PROJECTS_HOME");
            std::env::remove_var("STUB_LOG");
        }
    }

    #[test]
    fn tell_goes_through_the_stub_as_a_single_positional() {
        with_stub_env(true, |dir| {
            coordinator_tell("alpha", "hello coordinator, please help").unwrap();
            let argv = std::fs::read_to_string(dir.path().join("log")).unwrap();
            assert_eq!(
                argv,
                "coordinator\ntell\n--project\nalpha\nhello coordinator, please help\n"
            );
        });
    }

    #[test]
    fn tell_failure_and_bad_input_are_errors() {
        with_stub_env(false, |_| {
            assert!(coordinator_tell("alpha", "x").is_err());
            assert!(coordinator_tell("bad name", "x").is_err());
            assert!(coordinator_tell("alpha", "  ").is_err());
        });
    }
}
