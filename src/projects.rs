//! Bridge to the herdr-projects plugin CLI (`hp` / `herdr-projects`).
//!
//! Roadboard can hand a node off to an already-running herdr-projects
//! **coordinator** instead of spawning its own `road-rN` agent. The bridge is
//! CLI-only by design (mirrors `HerdrCli`):
//! - `herdr-projects --root <root> list`           — pick the target project
//! - `herdr-projects coordinator prompt <slug> --text-file -` — deliver the
//!   assembled task text to that project's registered coordinator pane
//!
//! The binary is discovered the same way the nix-hm popup launchers discover
//! it: `$HERDR_PROJECTS_BIN`, then `~/.local/bin/herdr-projects`, then the
//! cargo build the herdr server leaves under the plugin dirs (the pinned
//! fork ships no release assets, so on a fresh machine this exists before the
//! `~/.local/bin` link does), then PATH.
//! The projects root is `$HERDR_PROJECTS_ROOT` or `~/.herdr-projects`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
        let Some(pat) = pattern.to_str() else { continue };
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
        let Some(at) = rest.find(chunk) else { return false };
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

/// Deliver `text` to the registered coordinator of project `slug` (non-zero
/// exit — notably "no coordinator running" — surfaces as an error). The text
/// travels over stdin (`--text-file -`), never as an argv interpolation.
pub fn coordinator_prompt(slug: &str, text: &str) -> RoadResult<()> {
    if !valid_slug(slug) {
        return Err(RoadError::Other(format!("invalid project slug {slug:?}")));
    }
    let Some(b) = bin() else {
        return Err(RoadError::Other(
            "herdr-projects binary not found (set HERDR_PROJECTS_BIN or install it to ~/.local/bin)"
                .into(),
        ));
    };
    let mut child = Command::new(&b)
        .arg("--root")
        .arg(root())
        .arg("coordinator")
        .arg("prompt")
        .arg(slug)
        .arg("--text-file")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        return Err(RoadError::Other(format!(
            "coordinator prompt to {slug} failed: {msg}"
        )));
    }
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

    #[test]
    fn list_and_prompt_go_through_the_stub() {
        with_stub_env(true, |dir| {
            let items = list().unwrap();
            assert_eq!(
                items.iter().map(|i| i.slug.as_str()).collect::<Vec<_>>(),
                ["alpha", "beta"]
            );

            coordinator_prompt("alpha", "hello coordinator").unwrap();

            let argv = std::fs::read_to_string(dir.path().join("log")).unwrap();
            assert!(
                argv.contains("coordinator prompt alpha --text-file -"),
                "{argv}"
            );
            let stdin = std::fs::read_to_string(dir.path().join("log.in")).unwrap();
            assert!(stdin.contains("hello coordinator"));
        });
    }

    #[test]
    fn prompt_failure_is_an_error() {
        with_stub_env(false, |_| {
            assert!(coordinator_prompt("alpha", "x").is_err());
            assert!(coordinator_prompt("bad_slug", "x").is_err());
        });
    }

    #[test]
    fn segment_glob_matching() {
        assert!(glob_seg_matches("herdr-projects", "herdr-projects"));
        assert!(glob_seg_matches("herdr-projects-*", "herdr-projects-b1278ffb803c"));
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
            cfg.path().join("plugins/github/herdr-portal-x/target/release"),
        )
        .unwrap();
        std::fs::write(
            cfg.path().join("plugins/github/herdr-portal-x/target/release/herdr-projects"),
            b"x",
        )
        .unwrap();
        assert_eq!(newest_build(cfg.path()).unwrap(), new_bin);
    }
}
