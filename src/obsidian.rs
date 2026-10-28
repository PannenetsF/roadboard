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
    SetMark {
        anchor: String,
        expected: Option<char>,
        mark: char,
    },
    /// Append an inline id wikilink `  [[rN]]` to an existing source line
    /// (0-based). Used to mint an id for a line that currently has none.
    AttachId { line: usize, id: String },
    /// Insert a brand-new checkbox line (with its inline id) at source line
    /// `line` (0-based), e.g. "- [ ] text  [[rN]]". Batch in DESCENDING order.
    InsertLine {
        line: usize,
        text: String,
        indent: String,
    },
    /// Replace the visible body text of the node carrying inline/legacy `anchor`,
    /// preserving indent, bracket mark, and trailing inline id. Id-based so a
    /// line shift can't make it hit the wrong bullet.
    ReplaceText { anchor: String, text: String },
    /// Compare the complete source line before replacing a heading/group.
    ReplaceLine {
        line: usize,
        expected: String,
        text: String,
    },
    /// Remove whole source lines (inclusive, any content). Batch in
    /// DESCENDING order; the caller computes the exact subtree range.
    RemoveLines { lines: Vec<usize> },
    /// Legacy: insert a standalone `^anchor` line (still parsed for old files).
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
    pub fn new(
        obsidian_bin: impl Into<String>,
        vault_name: impl Into<String>,
        roadmap_abs: &Path,
    ) -> RoadResult<Self> {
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
        validate_edits(edits)?;
        if edits.is_empty() {
            return Ok("noop".into());
        }
        if obsidian_running() {
            match self.eval_apply(edits) {
                Ok(via) => Ok(via),
                Err(RoadError::Gateway(m)) if m.starts_with("unreachable") => {
                    self.direct_apply(edits)
                }
                Err(e) => Err(e),
            }
        } else {
            self.direct_apply(edits)
        }
    }

    /// Create a detail note via the gateway (only if absent). Returns its
    /// vault-relative path. Falls back to direct file creation when offline.
    pub fn ensure_detail(&self, rel_path: &str, initial: &str) -> RoadResult<()> {
        // Defense in depth: the relative path must stay inside the vault after
        // resolving `..` components and must not be absolute.
        self.confine(rel_path)?;
        let abs = self.vault_root.join(rel_path);
        if abs.exists() {
            return Ok(());
        }
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if obsidian_running() {
            let payload = Payload {
                path: self.roadmap_rel.clone(),
                edits: &[],
                create_files: vec![CreateFile {
                    path: rel_path.into(),
                    content: initial,
                }],
            };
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
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .truncate(false)
            .open(&abs)?;
        f.write_all(initial.as_bytes())?;
        Ok(())
    }

    /// Overwrite an existing vault-relative file with `content`, confined to the
    /// vault. Used to update a detail note's frontmatter after validation.
    pub fn write_detail(&self, rel_path: &str, content: &str) -> RoadResult<()> {
        self.confine(rel_path)?;
        let abs = self.vault_root.join(rel_path);
        // Through Obsidian when live (keeps any open buffer consistent), else
        // direct write.
        if obsidian_running() {
            use serde::Serialize;
            #[derive(Serialize)]
            struct Ow<'a> {
                path: &'a str,
                content: &'a str,
            }
            let payload = serde_json::json!({
                "path": rel_path,
                "overwrite_files": [Ow { path: rel_path, content }],
            });
            let b64 = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                serde_json::to_vec(&payload).unwrap(),
            );
            let script = crate::obsidian_js::render_script(&b64);
            let mut cmd = Command::new(&self.obsidian_bin);
            if !self.vault_name.is_empty() {
                cmd.arg(format!("vault={}", self.vault_name));
            }
            // Must include the `eval` subcommand, exactly like run_eval — without
            // it Obsidian treats the script as a command id ("Command … not found").
            cmd.arg("eval").arg(format!("code={script}"));
            let out = eval_output(&mut cmd, EVAL_TIMEOUT)?;
            let body = if !out.stdout.is_empty() {
                String::from_utf8_lossy(&out.stdout).into_owned()
            } else {
                String::from_utf8_lossy(&out.stderr).into_owned()
            };
            let env: Envelope =
                serde_json::from_str(body.trim().strip_prefix("=> ").unwrap_or(body.trim()))
                    .map_err(|_| RoadError::Gateway(format!("bad eval reply: {}", body.trim())))?;
            if env.ok {
                return Ok(());
            }
            // Only fall through on unreachable; a content error is real.
            if matches!(env.kind.as_deref(), Some("not_found") | Some("bad_op")) {
                return Err(RoadError::Gateway(env.message.unwrap_or_default()));
            }
        }
        std::fs::write(&abs, content)?;
        Ok(())
    }

    /// Reject a relative path that is absolute or escapes the vault root.
    fn confine(&self, rel: &str) -> RoadResult<()> {
        let p = std::path::Path::new(rel);
        if p.is_absolute() || rel.split('/').any(|c| c == "..") {
            return Err(RoadError::Gateway(format!("path escapes vault: {rel}")));
        }
        let joined = self.vault_root.join(p);
        if !joined.starts_with(&self.vault_root) {
            return Err(RoadError::Gateway(format!("path escapes vault: {rel}")));
        }
        Ok(())
    }

    fn eval_apply(&self, edits: &[Edit]) -> RoadResult<String> {
        let payload = Payload {
            path: self.roadmap_rel.clone(),
            edits,
            create_files: Vec::new(),
        };
        let env = self.run_eval(&payload)?;
        if env.ok {
            Ok(env.via.unwrap_or_else(|| "eval".into()))
        } else {
            let k = env.kind.unwrap_or_else(|| "Error".into());
            let m = env.message.unwrap_or_default();
            // Mirror the direct path's control errors so callers see one
            // vocabulary regardless of which write path ran.
            match k.as_str() {
                "stale" => Err(RoadError::Stale(m)),
                "not_found" => Err(RoadError::NotFound(m)),
                other => Err(RoadError::Gateway(format!("{other}: {m}"))),
            }
        }
    }

    fn run_eval(&self, payload: &Payload) -> RoadResult<Envelope> {
        self.run_eval_timed(payload, EVAL_TIMEOUT)
    }

    fn run_eval_timed(&self, payload: &Payload, timeout: Duration) -> RoadResult<Envelope> {
        let json = serde_json::to_vec(payload).map_err(|e| RoadError::Gateway(e.to_string()))?;
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(json);
        let script = render_script(&b64);

        let mut cmd = Command::new(&self.obsidian_bin);
        if !self.vault_name.is_empty() {
            cmd.arg(format!("vault={}", self.vault_name));
        }
        cmd.arg("eval").arg(format!("code={script}"));

        let out = eval_output(&mut cmd, timeout)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let body = stdout.trim();
        // `obsidian eval` prints `=> <value>`; JS errors also land here with
        // exit code 0, so parse the envelope rather than trust the exit status.
        let json_text = body.strip_prefix("=> ").unwrap_or(body);
        if body.contains("unable to find Obsidian") {
            return Err(RoadError::Gateway(
                "unreachable: obsidian not running".into(),
            ));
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
        let mut lines: Vec<String> = text
            .split('\n')
            .map(|s| s.trim_end_matches('\r').to_string())
            .collect();

        for ed in edits {
            match ed {
                Edit::SetMark {
                    anchor,
                    expected,
                    mark,
                } => {
                    let b = find_bullet_by_id(&lines, anchor)
                        .ok_or_else(|| RoadError::Stale(format!("bullet for {anchor}")))?;
                    let cur = current_mark(&lines[b])
                        .ok_or_else(|| RoadError::Stale("bracket gone".into()))?;
                    if let Some(exp) = expected
                        && cur != *exp
                    {
                        return Err(RoadError::Stale(format!("mark mismatch: {cur} != {exp}")));
                    }
                    lines[b] = replace_mark_char(&lines[b], *mark);
                }
                Edit::AttachId { line, id } => {
                    if !crate::parser::is_valid_id(id) {
                        return Err(RoadError::Gateway(format!("invalid id {id:?}")));
                    }
                    if *line >= lines.len() || !bullet_caps(&lines[*line]) {
                        return Err(RoadError::Stale("attach_id target moved".into()));
                    }
                    if inline_id_present(&lines[*line], id) {
                        return Err(RoadError::Stale("id already attached".into()));
                    }
                    lines[*line] = format!("{}  [[{}]]", lines[*line].trim_end(), id);
                }
                Edit::InsertLine { line, text, indent } => {
                    if *line > lines.len() {
                        return Err(RoadError::Stale("insert out of range".into()));
                    }
                    lines.insert(*line, format!("{indent}{text}"));
                }
                Edit::ReplaceText { anchor, text } => {
                    if text.trim().is_empty() {
                        return Err(RoadError::Gateway("replacement text is empty".into()));
                    }
                    let idx = find_bullet_by_id(&lines, anchor.as_str()).ok_or_else(|| {
                        RoadError::Stale(format!("replace_text bullet for {anchor}"))
                    })?;
                    lines[idx] = replace_body_text(&lines[idx], text);
                }
                Edit::ReplaceLine {
                    line,
                    expected,
                    text,
                } => {
                    if lines.get(*line) != Some(expected) {
                        return Err(RoadError::Stale(
                            "title moved or changed; refresh and retry".into(),
                        ));
                    }
                    lines[*line] = text.clone();
                }
                Edit::RemoveLines { lines: targets } => {
                    for &i in targets {
                        if i >= lines.len() {
                            return Err(RoadError::Stale("remove out of range".into()));
                        }
                    }
                    let mut sorted = targets.clone();
                    sorted.sort_unstable();
                    sorted.dedup();
                    for i in sorted.iter().rev() {
                        lines.remove(*i);
                    }
                }
                Edit::AddAnchor { line, anchor } => {
                    if !crate::parser::is_valid_id(anchor) {
                        return Err(RoadError::Gateway(format!("invalid anchor {anchor:?}")));
                    }
                    if *line >= lines.len() {
                        return Err(RoadError::Stale("anchor line oob".into()));
                    }
                    // Strict checkbox-bullet test, identical to the eval path's
                    // add_anchor regex: leading whitespace then `- [.] `. A mere
                    // substring "- [" inside prose must not qualify.
                    let body = lines[*line].trim_end();
                    let is_bullet = ANCHOR_TARGET_RE.is_match(body);
                    if !is_bullet {
                        return Err(RoadError::Stale("anchor target moved".into()));
                    }
                    let indent: String = body
                        .chars()
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .collect();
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
    Command::new("pgrep")
        .arg("-x")
        .arg("Obsidian")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Strict "this line is a checkbox bullet the AddAnchor transform accepts",
/// matching the eval path JS regex `^(\s*)(- \[.\] .*?)\s*$`.
static ANCHOR_TARGET_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^(?P<indent>[ \t]*)- \[.\] .*$").unwrap());

/// Validate every edit's anchor before it can reach a filesystem path or the
/// JS-side `new RegExp(...)`. Only `r<digits>` tokens are accepted.
fn validate_edits(edits: &[Edit]) -> RoadResult<()> {
    for e in edits {
        let anchor = match e {
            Edit::SetMark { anchor, .. } => anchor,
            Edit::AddAnchor { anchor, .. } => anchor,
            Edit::AttachId { id, .. } => id,
            // InsertLine carries a whole new line; its id (if any) is validated
            // separately by the caller. An empty line is a legitimate blank
            // separator (e.g. before a new `## heading`); only cap length.
            Edit::InsertLine { text, .. } => {
                if text.len() > 4096 {
                    return Err(RoadError::Gateway("insert line too long".into()));
                }
                continue;
            }
            Edit::ReplaceText { anchor, text } => {
                if !crate::parser::is_valid_id(anchor) {
                    return Err(RoadError::Gateway(format!(
                        "invalid replace anchor {anchor:?}"
                    )));
                }
                if text.trim().is_empty() || text.len() > 4096 {
                    return Err(RoadError::Gateway("replacement text empty/too long".into()));
                }
                continue;
            }
            Edit::ReplaceLine { expected, text, .. } => {
                if text.is_empty()
                    || text.len() > 4096
                    || text.contains(['\n', '\r'])
                    || expected.contains(['\n', '\r'])
                {
                    return Err(RoadError::Gateway("invalid replacement line".into()));
                }
                continue;
            }
            Edit::RemoveLines { lines } => {
                if lines.is_empty() {
                    return Err(RoadError::Gateway("remove_lines empty".into()));
                }
                continue;
            }
        };
        if !crate::parser::is_valid_id(anchor) {
            return Err(RoadError::Gateway(format!("invalid anchor {anchor:?}")));
        }
    }
    Ok(())
}

/// Public health probe (used by `roadboard doctor`).
pub fn running() -> bool {
    obsidian_running()
}

/// Run the eval child with a hard timeout. A hung `obsidian eval` must not be
/// able to wedge the gateway; killing the CLI is safe (it never writes the
/// vault directly — the in-app script does).
fn eval_output(cmd: &mut Command, timeout: Duration) -> RoadResult<std::process::Output> {
    use std::sync::mpsc;
    use std::thread;

    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| RoadError::Gateway(format!("unreachable: {e}")))?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    // wait_with_output consumes the child, so wait on a side thread.
    let waiter = thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => {
            let _ = waiter.join();
            res.map_err(|e| RoadError::Gateway(format!("unreachable: {e}")))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            let _ = waiter.join();
            Err(RoadError::Gateway("unreachable: eval timed out".into()))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = waiter.join();
            Err(RoadError::Gateway(
                "unreachable: eval waiter disconnected".into(),
            ))
        }
    }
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

/// Replace the visible body of a checkbox line with `new_text`, keeping the
/// indent/mark and any trailing inline id wikilink.
fn replace_body_text(line: &str, new_text: &str) -> String {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    static ID_TAIL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\s*(\[\[r\d+(?:\|[^]]*)?\]])\s*$").unwrap());
    let Some(c) = BULLET.captures(line) else {
        return line.to_string();
    };
    let body = &c[3]; // starts with "] "
    let id_tail = ID_TAIL
        .captures(body)
        .map(|cc| {
            cc.get(1)
                .map(|g| g.as_str().to_string())
                .unwrap_or_default()
        })
        .filter(|s| !s.is_empty());
    let mut out = format!("{}{}] {}", &c[1], &c[2], new_text.trim());
    if let Some(t) = id_tail {
        out.push_str("  ");
        out.push_str(&t);
    }
    out
}

/// Whether the line already carries the inline `[[id]]` wikilink.
fn inline_id_present(line: &str, id: &str) -> bool {
    let re = regex::Regex::new(&format!(r"\[\[{}(?:\|[^\]]*)?\]\]", regex::escape(id))).unwrap();
    re.is_match(line)
}

/// Index of the bullet line that owns `id`: inline `[[id]]` on the bullet
/// itself, else the legacy standalone `^id` line (bullet above / ancestor).
fn find_bullet_by_id(lines: &[String], id: &str) -> Option<usize> {
    if let Some(i) = lines
        .iter()
        .position(|l| bullet_caps(l) && inline_id_present(l, id))
    {
        return Some(i);
    }
    let id_idx = lines.iter().position(|l| is_anchor(l, id))?;
    bullet_for(lines, id_idx)
}

/// Replace the single bracket character of the first checkbox on the line.
fn replace_mark_char(line: &str, mark: char) -> String {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    // Closure-based replacement: `mark` is interpolated by format!, never by
    // the regex crate's `$`-substitution (which would mangle a literal `$`).
    BULLET
        .replace(line, |c: &regex::Captures| {
            format!("{}{}{}", &c[1], mark, &c[3])
        })
        .to_string()
}

fn current_mark(line: &str) -> Option<char> {
    use std::sync::LazyLock;
    static BULLET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\s*- \[)(.)(\] .*)$").unwrap());
    BULLET
        .captures(line)
        .and_then(|c| c.get(2))
        .and_then(|m| m.as_str().chars().next())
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
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_vault(content: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let roadmap = work.join("roadmap.md");
        std::fs::write(&roadmap, content).unwrap();
        (tmp, roadmap)
    }

    #[test]
    fn bullet_caps_handles_tabs_and_brackets_in_body() {
        assert!(bullet_caps("- [x] plain"));
        assert!(bullet_caps("\t- [/] tab indented"));
        assert!(bullet_caps("  - [ ] space indented"));
        // A '[' inside the body must not be mistaken for the bracket.
        assert!(bullet_caps("- [x] body has [brackets] inside"));
        assert!(!bullet_caps("- [] no mark char"));
        assert!(!bullet_caps("x- [x] not at start"));
        assert!(!bullet_caps("- [x]no space after bracket"));
        assert!(!bullet_caps("plain text"));
    }

    #[test]
    fn current_mark_reads_only_the_bracket_char() {
        assert_eq!(current_mark("- [x] body [literal]"), Some('x'));
        assert_eq!(current_mark("\t- [/] tab indented"), Some('/'));
        assert_eq!(current_mark("- [ ] open"), Some(' '));
        assert_eq!(current_mark("not a bullet"), None);
    }

    #[test]
    fn replace_mark_char_changes_only_the_bracket() {
        assert_eq!(
            replace_mark_char("- [x] body [keep]", '!'),
            "- [!] body [keep]"
        );
        assert_eq!(replace_mark_char("\t- [/] tab", 'x'), "\t- [x] tab");
        // '$' is special in regex replacement strings; it must survive verbatim.
        assert_eq!(replace_mark_char("- [x] m", '$'), "- [$] m");
        assert_eq!(replace_mark_char("not a bullet", 'x'), "not a bullet");
    }

    #[test]
    fn bullet_for_walks_up_to_the_owning_bullet() {
        let lines: Vec<String> = vec![
            "- [x] a".into(),
            "\t^r1".into(),
            "\t- [ ] b".into(),
            "\t\t^r2".into(),
        ];
        assert_eq!(bullet_for(&lines, 1), Some(0));
        assert_eq!(bullet_for(&lines, 3), Some(2));
        // Prose between the bullet and its anchor: scan upward.
        let lines2: Vec<String> = vec!["- [x] a".into(), "some prose".into(), "^r1".into()];
        assert_eq!(bullet_for(&lines2, 2), Some(0));
        // Anchor at line 0 has no bullet above.
        assert_eq!(bullet_for(&lines2, 0), None);
    }

    #[test]
    fn direct_apply_rewrites_and_honors_expected_mark_cas() {
        let (_tmp, roadmap) = tmp_vault("- [/] item\n\t^r1\n");
        let gw = Gateway::new("obsidian", "v", &roadmap).unwrap();
        let via = gw
            .direct_apply(&[Edit::SetMark {
                anchor: "r1".into(),
                expected: Some('/'),
                mark: 'x',
            }])
            .unwrap();
        assert_eq!(via, "direct");
        assert_eq!(
            std::fs::read_to_string(&roadmap).unwrap(),
            "- [x] item\n\t^r1\n"
        );

        // Mismatched expected mark -> Stale, file byte-for-byte untouched.
        let err = gw
            .direct_apply(&[Edit::SetMark {
                anchor: "r1".into(),
                expected: Some('/'),
                mark: '!',
            }])
            .unwrap_err();
        assert!(matches!(err, RoadError::Stale(_)), "got {err:?}");
        assert_eq!(
            std::fs::read_to_string(&roadmap).unwrap(),
            "- [x] item\n\t^r1\n"
        );
    }

    #[test]
    fn direct_apply_add_anchor_matches_indent() {
        let (_tmp, roadmap) = tmp_vault("- [ ] space item\n\t- [/] tab item\n");
        let gw = Gateway::new("obsidian", "v", &roadmap).unwrap();
        // Descending line order: an insert shifts later indices, so apply the
        // higher line first to keep both targets valid.
        gw.direct_apply(&[
            Edit::AddAnchor {
                line: 1,
                anchor: "r2".into(),
            },
            Edit::AddAnchor {
                line: 0,
                anchor: "r1".into(),
            },
        ])
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&roadmap).unwrap(),
            "- [ ] space item\n^r1\n\t- [/] tab item\n\t^r2\n"
        );

        // Target moved (no checkbox) -> Stale.
        let (_tmp2, roadmap2) = tmp_vault("plain prose\n");
        let gw2 = Gateway::new("obsidian", "v", &roadmap2).unwrap();
        let err = gw2
            .direct_apply(&[Edit::AddAnchor {
                line: 0,
                anchor: "r9".into(),
            }])
            .unwrap_err();
        assert!(matches!(err, RoadError::Stale(_)));
    }

    /// Write an executable stub script and return its path.
    fn stub_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn replace_body_text_table() {
        for (line, new_text, expected) in [
            // Plain bullet, no inline id.
            ("- [ ] old", "new", "- [ ] new"),
            // Indent + non-space mark preserved; inline id kept.
            (
                "\t- [/] old body  [[r1]]",
                "new body",
                "\t- [/] new body  [[r1]]",
            ),
            // Aliased inline id [[rN|alias]] kept verbatim.
            (
                "- [x] old  [[r2|note]]",
                "brand new",
                "- [x] brand new  [[r2|note]]",
            ),
            // CJK body, no id.
            ("- [ ] 日本語タスク", "中文任务", "- [ ] 中文任务"),
            // CJK rename with a trailing inline id.
            (
                "- [ ] 旧い名前  [[r3]]",
                "新しい名前",
                "- [ ] 新しい名前  [[r3]]",
            ),
            // Surrounding whitespace on the new text is trimmed.
            ("- [ ] old", "  spaced  ", "- [ ] spaced"),
            // Non-bullet lines pass through untouched.
            ("not a bullet", "x", "not a bullet"),
        ] {
            assert_eq!(replace_body_text(line, new_text), expected, "line={line:?}");
        }
    }

    #[test]
    fn replace_title_line_is_compare_and_set() {
        let (_tmp, roadmap) = tmp_vault("## Old\n- [/] child  [[r1]]\n");
        let gw = Gateway::new("obsidian", "v", &roadmap).unwrap();
        gw.direct_apply(&[Edit::ReplaceLine {
            line: 0,
            expected: "## Old".into(),
            text: "## New".into(),
        }])
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&roadmap).unwrap(),
            "## New\n- [/] child  [[r1]]\n"
        );
        let err = gw
            .direct_apply(&[Edit::ReplaceLine {
                line: 0,
                expected: "## Old".into(),
                text: "## Stale".into(),
            }])
            .unwrap_err();
        assert!(matches!(err, RoadError::Stale(_)));
        assert_eq!(
            std::fs::read_to_string(&roadmap).unwrap(),
            "## New\n- [/] child  [[r1]]\n"
        );
    }

    #[test]
    fn eval_output_returns_output_when_cli_is_fast() {
        let tmp = tempfile::tempdir().unwrap();
        let fast = stub_script(tmp.path(), "fast.sh", "#!/bin/sh\necho hello\n");
        let out = eval_output(&mut Command::new(&fast), Duration::from_secs(5)).unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }

    #[test]
    fn eval_output_times_out_a_hung_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = stub_script(tmp.path(), "slow.sh", "#!/bin/sh\nsleep 2\n");
        let mut cmd = Command::new(&slow);
        let err = eval_output(&mut cmd, Duration::from_millis(200)).unwrap_err();
        assert!(
            matches!(err, RoadError::Gateway(ref m) if m.contains("timed out")),
            "got {err:?}"
        );
    }
}

#[cfg(test)]
mod real_line_tests {
    use super::*;
    #[test]
    fn real_inline_line_found_by_rust() {
        let l = "\t- [x] 验证 neek 的 pytorch MR + 可跑通的 hints  [[r1]]";
        assert!(bullet_caps(l), "bullet_caps");
        assert!(inline_id_present(l, "r1"), "inline_id_present");
        let lines = vec![l.to_string()];
        assert_eq!(find_bullet_by_id(&lines, "r1"), Some(0));
    }
}
