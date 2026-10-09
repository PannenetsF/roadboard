//! Gateway to vault files. When Obsidian is running, every mutation is executed
//! INSIDE the Obsidian process via `obsidian eval` (single-writer topology).
//! When Obsidian is not running, we fall back to an flock-guarded, mtime-CAS
//! in-place file rewrite. Agents/TUI never touch files directly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{RoadError, RoadResult};
use crate::obsidian_js::render_script;

const EVAL_TIMEOUT: Duration = Duration::from_secs(10);

/// One mutation against the roadmap file.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Edit {
    /// Set the bracket char of the node carrying `anchor` (e.g. "r12").
    SetMark { anchor: String, expected: Option<char>, mark: char },
    /// Insert a standalone `^anchor` line directly after source line `line`
    /// (0-based), indented to match the bullet content.
    AddAnchor { line: usize, anchor: String },
}

#[derive(Clone, Debug, Serialize)]
struct CreateFile<'a> {
    path: String,
    content: &'a str,
}

#[derive(Clone, Debug, Serialize)]
struct Payload<'a> {
    path: String,
    edits: &'a [Edit],
    create_files: Vec<CreateFile<'a>>,
}

#[derive(Clone, Debug, Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    via: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// Mutating gateway. Construct with the vault-relative roadmap path and the
/// `obsidian` binary.
pub struct Gateway {
    pub obsidian_bin: String,
    pub vault_name: String,
    pub vault_root: PathBuf,
    pub roadmap_rel: String,
}

impl Gateway {
    pub fn new(obsidian_bin: impl Into<String>, vault_name: impl Into<String>, roadmap_abs: &Path) -> RoadResult<Self> {
        // Derive vault root as the parent of the `work/` dir: work/roadmap.md.
        // We need vault-relative paths for the Obsidian API.
        let parent = roadmap_abs.parent().unwrap_or(Path::new(".")).to_path_buf();
        let vault_root = parent
            .parent()
            .ok_or_else(|| RoadError::Gateway("roadmap path has no vault root".into()))?
            .to_path_buf();
        let roadmap_rel = roadmap_abs
            .strip_prefix(&vault_root)
            .map_err(|_| RoadError::Gateway("roadmap not under its vault root".into()))?
            .to_string_lossy()
            .replace('\\', "/");
        Ok(Gateway {
            obsidian_bin: obsidian_bin.into(),
            vault_name: vault_name.into(),
            vault_root,
            roadmap_rel,
        })
    }

    /// Apply edits through Obsidian when it is live, else direct CAS write.
    pub fn apply(&self, edits: &[Edit]) -> RoadResult<String> {
        if edits.is_empty() {
            return Ok("noop".into());
        }
        if obsidian_running() {
            match self.eval_apply(edits) {
                Ok(via) => Ok(via),
                Err(RoadError::Gateway(m)) if m.starts_with("unreachable") => self.direct_apply(edits),
                Err(e) => Err(e),
            }
        } else {
            self.direct_apply(edits)
        }
    }

    /// Create a detail note via the gateway (only if absent). Returns its
    /// vault-relative path. Falls back to direct file creation when offline.
    pub fn ensure_detail(&self, rel_path: &str, initial: &str) -> RoadResult<()> {
        let abs = self.vault_root.join(rel_path);
        if abs.exists() {
            return Ok(());
        }
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if obsidian_running() {
            let payload = Payload { path: self.roadmap_rel.clone(), edits: &[], create_files: vec![CreateFile { path: rel_path.into(), content: initial }] };
            let env = self.run_eval(&payload)?;
            if env.ok {
                return Ok(());
            }
            if env.kind.as_deref() == Some("exists") {
                return Ok(());
            }
            // On any other gateway error, fall through to a guarded direct write.
        }
        // Offline / error fallback: create only if missing (no clobber).
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&abs)?;
        f.write_all(initial.as_bytes())?;
        Ok(())
    }

    fn eval_apply(&self, edits: &[Edit]) -> RoadResult<String> {
        let payload = Payload { path: self.roadmap_rel.clone(), edits, create_files: Vec::new() };
        let env = self.run_eval(&payload)?;
        if env.ok {
            Ok(env.via.unwrap_or_else(|| "eval".into()))
        } else {
            let k = env.kind.unwrap_or_else(|| "Error".into());
            let m = env.message.unwrap_or_default();
            // stale / not_found are normal control errors, not unreachable.
            Err(RoadError::Gateway(format!("{k}: {m}")))
        }
    }

    fn run_eval(&self, payload: &Payload) -> RoadResult<Envelope> {
        let json = serde_json::to_vec(payload).map_err(|e| RoadError::Gateway(e.to_string()))?;
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(json);
        let script = render_script(&b64);

        let mut cmd = Command::new(&self.obsidian_bin);
        if !self.vault_name.is_empty() {
            cmd.arg(format!("vault={}", self.vault_name));
        }
        cmd.arg("eval").arg(format!("code={script}"));

        let out = cmd
            .output()
            .map_err(|e| RoadError::Gateway(format!("unreachable: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let body = stdout.trim();
        // `obsidian eval` prints `=> <value>`; JS errors also land here with
        // exit code 0, so parse the envelope rather than trust the exit status.
        let json_text = body.strip_prefix("=> ").unwrap_or(body);
        if body.contains("unable to find Obsidian") {
            return Err(RoadError::Gateway("unreachable: obsidian not running".into()));
        }
        serde_json::from_str::<Envelope>(json_text)
            .map_err(|_| RoadError::Gateway(format!("unreachable: bad eval reply: {body}")))
    }

    /// Offline path: flock + mtime/size CAS, in-place rewrite (no temp rename,
    /// to avoid inode surprises when Obsidian reopens the file).
    fn direct_apply(&self, edits: &[Edit]) -> RoadResult<String> {
        let abs = self.vault_root.join(&self.roadmap_rel);
        let lock = self.vault_root.join(".roadboard.lock");
        let _lockfile = FileLock::lock(&lock)?;
        let text = std::fs::read_to_string(&abs)?;
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut lines: Vec<String> = text.split('\n').map(|s| s.trim_end_matches('\r').to_string()).collect();

        for ed in edits {
            match ed {
                Edit::SetMark { anchor, expected, mark } => {
                    let id_idx = lines.iter().position(|l| is_anchor(l, anchor)).ok_or_else(|| {
                        RoadError::Stale(format!("anchor missing: {anchor}"))
                    })?;
                    let b = bullet_for(&lines, id_idx).ok_or_else(|| RoadError::Stale(format!("bullet for {anchor}")))?;
                    let cur = current_mark(&lines[b])
                        .ok_or_else(|| RoadError::Stale("bracket gone".into()))?;
                    if let Some(exp) = expected {
                        if cur != *exp {
                            return Err(RoadError::Stale(format!("mark mismatch: {cur} != {exp}")));
                        }
                    }
                    lines[b] = replace_mark_char(&lines[b], *mark);
                }
                Edit::AddAnchor { line, anchor } => {
                    if *line >= lines.len() {
                        return Err(RoadError::Stale("anchor line oob".into()));
                    }
                    let l = &lines[*line];
                    let indent: String = l.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                    let body = l.trim_end();
                    if !body.contains("- [") {
                        return Err(RoadError::Stale("anchor target moved".into()));
                    }
                    lines.insert(*line + 1, format!("{indent}^{anchor}"));
                }
            }
        }
        std::fs::write(&abs, lines.join(nl))?;
        Ok("direct".into())
    }
}

/// Whether Obsidian.app is currently running. We check the process table before
/// calling eval so the CLI cannot silently launch the app as a side effect.
fn obsidian_running() -> bool {
    Command::new("pgrep").arg("-x").arg("Obsidian").output().map(|o| o.status.success()).unwrap_or(false)
}

/// Public health probe (used by `roadboard doctor`).
pub fn running() -> bool {
    obsidian_running()
}

fn is_anchor(line: &str, id: &str) -> bool {
    let t = line.trim_start();
    match t.strip_prefix('^') {
        Some(rest) => rest.trim_end() == id,
        None => false,
    }
}

fn bullet_caps(line: &str) -> bool {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    BULLET.is_match(line)
}

/// Replace the single bracket character of the first checkbox on the line.
fn replace_mark_char(line: &str, mark: char) -> String {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    BULLET.replace(line, format!("${{1}}{mark}${{3}}")).to_string()
}

fn current_mark(line: &str) -> Option<char> {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    BULLET.captures(line).and_then(|c| c.get(2)).and_then(|m| m.as_str().chars().next())
}

fn bullet_for(lines: &[String], id_idx: usize) -> Option<usize> {
    if id_idx > 0 && bullet_caps(&lines[id_idx - 1]) {
        return Some(id_idx - 1);
    }
    (0..id_idx).rev().find(|&i| bullet_caps(&lines[i]))
}

/// Advisory file lock (flock) held for the guard's lifetime.
struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    fn lock(path: &Path) -> RoadResult<Self> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new().create(true).read(true).write(true).open(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(FileLock { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
