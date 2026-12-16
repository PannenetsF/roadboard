//! Remote-machine support. All authority (vault, DB, mark transitions) stays
//! on the Mac daemon; the remote host only holds a POSIX sh reporting shim and
//! a per-node spool. This module owns:
//!   - the herdr machine catalog (`herdr machine list/status --json`),
//!   - roadboard's OWN ssh ControlMaster (never herdr's),
//!   - lazy provisioning of the shim/skill and system-prompt staging,
//!   - the spool drain + frame validation,
//!   - the daemon-global [`RemoteSupervisor`] thread (adoption + drain).
//!
//! FROZEN wire/FS contract: docs/REMOTE-CONTRACT.md.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::client::Client;
use crate::error::{RoadError, RoadResult};
use crate::herdr_cli::{HerdrCli, MachineRec};
use crate::paths::Paths;
use crate::protocol::{CommentReq, DoneReq, Outcome, Request};
use crate::store::Store;

/// POSIX single-quote a word for one re-parse by the remote login shell:
/// wrap in `'…'`, closing the quote around each embedded `'` as `'\''`.
/// Byte-exact regardless of spaces, newlines or metacharacters.
pub(crate) fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// Cached view of `herdr machine list --json` (30s TTL).
pub struct MachineCatalog {
    bin: String,
    cache: Mutex<Option<(Instant, Vec<MachineRec>)>>,
}

impl MachineCatalog {
    pub fn new(bin: String) -> Self {
        MachineCatalog {
            bin,
            cache: Mutex::new(None),
        }
    }

    pub fn bin(&self) -> &str {
        &self.bin
    }

    pub fn list(&self) -> RoadResult<Vec<MachineRec>> {
        if let Some((at, rows)) = self.cache.lock().unwrap().as_ref()
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(rows.clone());
        }
        let rows = HerdrCli::machine_list(&self.bin)?;
        *self.cache.lock().unwrap() = Some((Instant::now(), rows.clone()));
        Ok(rows)
    }

    /// Force a refresh (machine added/renamed since the TTL window).
    pub fn refresh(&self) -> RoadResult<Vec<MachineRec>> {
        *self.cache.lock().unwrap() = None;
        self.list()
    }

    /// Resolve by exact label, else by 32-hex profile id. Errors distinguish a
    /// missing label from a disabled machine.
    pub fn resolve(&self, selector: &str) -> RoadResult<MachineRec> {
        let rows = self.list()?;
        if let Some(m) = rows
            .iter()
            .find(|m| m.label == selector || m.id == selector)
        {
            if !m.enabled {
                return Err(RoadError::Other(format!(
                    "machine {selector:?} is disabled; enable it with `herdr machine enable {selector}`"
                )));
            }
            return Ok(m.clone());
        }
        let labels: Vec<String> = rows.iter().map(|m| m.label.clone()).collect();
        Err(RoadError::Other(format!(
            "no herdr machine {selector:?}; known: [{}] — bind a saved label (herdr machine list)",
            labels.join(", ")
        )))
    }
}

// ---------------------------------------------------------------------------
// Discovery records + frames
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RemoteBase {
    pub home: String,
    /// ${XDG_STATE_HOME:-$HOME/.local/state}/roadboard
    pub base: String,
    /// The remote interactive login PATH (sh -lc); roadboard prepends its bin.
    pub login_path: String,
}

#[derive(Clone, Debug)]
pub struct PreparedRun {
    pub rb: RemoteBase,
    /// Remote spool dir for the node.
    pub spool: String,
    /// Remote staged system-prompt path, if a system prompt exists.
    pub staged: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameVerb {
    Comment,
    Done,
}

/// One decoded, NOT-YET-AUTHORIZED spool frame. Token/node are checked by the
/// supervisor before any daemon arm sees it.
#[derive(Clone, Debug)]
pub struct RemoteFrame {
    pub run: i64,
    pub node: String,
    #[allow(dead_code)]
    pub seq: u64,
    pub nonce: String,
    pub verb: FrameVerb,
    pub body: Option<String>,
    pub outcome: Option<String>,
    pub summary: Option<String>,
    pub token: String,
}

/// One drained file (a leftover `*.drain-*` or the live file just renamed) and
/// the frames decoded from it. The drain file is deleted only after its frames
/// are processed, so a daemon crash leaves it for replay.
#[derive(Clone, Debug, Default)]
pub struct DrainBatch {
    pub file: String,
    pub frames: Vec<RemoteFrame>,
    /// Non-empty lines in this drain section that failed to decode (e.g. a
    /// frame torn by ENOSPC/SIGKILL mid-append). Their bytes are unrecoverable;
    /// the caller surfaces one visible comment instead of deleting silently.
    pub undecoded: usize,
}

/// The one v1 report transport. Kept as a trait so a future collector does
/// not ripple through dispatch/daemon (GRAFT G5).
pub trait ReportTransport: Send + Sync {
    /// Fetch all pending frames for one node spool, grouped per drain file.
    /// Leftover `*.drain-*` files from a crashed drain are replayed first.
    fn drain(&self, m: &MachineRec, spool: &str) -> RoadResult<Vec<DrainBatch>>;
    /// Delete drain files that have been fully processed.
    fn cleanup(&self, m: &MachineRec, spool: &str, files: &[String]) -> RoadResult<()>;
    /// Cheap liveness/connectivity probe.
    fn health(&self, m: &MachineRec) -> RoadResult<()>;
    /// Remove the node's spool dir and its per-node staged prompt subtree
    /// (post-reap).
    fn gc(&self, m: &MachineRec, spool: &str) -> RoadResult<()>;
}

// ---------------------------------------------------------------------------
// SSH bridge
// ---------------------------------------------------------------------------

pub struct SshBridge {
    control_dir: PathBuf,
}

/// Fixed ssh options. No -F (the user's ssh config supplies host/key); no
/// ForwardAgent; non-interactive (a lapsed key fails fast, never hangs).
const SSH_OPTS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "NumberOfPasswordPrompts=0",
    "-o",
    "ControlMaster=auto",
    "-o",
    "ControlPersist=600",
    "-o",
    "ConnectTimeout=8",
    "-o",
    "ConnectionAttempts=1",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Choose the ControlMaster socket path. The XDG control dir is used while
/// its EXPANDED path fits, otherwise the socket is anchored in `~/.ssh` (ssh
/// creates it with mode 700): the OpenSSH unix-socket path is hard-capped at
/// 104 bytes, and macOS's `$TMPDIR` alone is ~50 chars, so a long XDG dir made
/// EVERY ssh call die with "ControlPath too long" before a byte was sent. The
/// `cm-rb-` prefix namespaces our masters from the user's other connections.
/// `%C` expands to a 40-hex-char hash, so length is judged on that expansion.
fn control_path_for(control_dir: &Path, home: &str) -> String {
    let candidate = control_dir.join("cm-rb-%C");
    // OpenSSH's Unix-domain socket limit is 104 bytes, but it may append
    // implementation-specific suffix bytes while creating the master. Keep
    // a generous margin rather than accepting paths near the limit.
    if candidate.to_string_lossy().len().saturating_add(38) <= 72 {
        return candidate.to_string_lossy().into_owned();
    }
    PathBuf::from(home)
        .join(".ssh")
        .join("cm-rb-%C")
        .to_string_lossy()
        .into_owned()
}

impl SshBridge {
    pub fn projects_command(&self, m: &MachineRec, args: &[&str]) -> RoadResult<String> {
        let path = "$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH";
        let session = sh_quote(&m.session);
        let mut script = format!(
            "export PATH=\"{path}\"; unset HERDR_SOCKET_PATH; export HERDR_SESSION={session}; exec herdr-projects"
        );
        for arg in args {
            script.push(' ');
            script.push_str(&crate::remote::sh_quote(arg));
        }
        self.sh(m, &script, &[], None)
    }
}

pub(crate) fn hc_projects(bin: &str, machine: &str, project: Option<&str>) -> RoadResult<String> {
    let script = r#"
root="${HERDR_PROJECTS_ROOT:-$HOME/.herdr-projects}"
if [ -z "${HERDR_PROJECTS_ROOT:-}" ] && [ -f "$HOME/.config/herdr-projects/config.toml" ]; then
  cfg_root=$(sed -n 's/^[[:space:]]*root[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$HOME/.config/herdr-projects/config.toml" | head -n 1)
  if [ -n "$cfg_root" ]; then
    case "$cfg_root" in
      "~") root="$HOME" ;;
      "~/"*) root="$HOME/${cfg_root#\~/}" ;;
      *) root="$cfg_root" ;;
    esac
  fi
fi
[ -d "$root" ] || exit 0
for dir in "$root"/*; do
  [ -d "$dir" ] || continue
  [ -L "$dir" ] && continue
  slug=${dir##*/}
  [ -z "$1" ] || [ "$slug" = "$1" ] || continue
  case "$slug" in
    .*|_*|legacy|*.skeleton*) continue ;;
  esac
  [ -f "$dir/PROJECT.md" ] || continue
  summary=$(awk '
    NR == 1 && $0 == "+++" { in_fm = 1; next }
    in_fm && $0 == "+++" { exit }
    in_fm && /^[[:space:]]*archived[[:space:]]*=[[:space:]]*true/ { exit 1 }
    in_fm && /^[[:space:]]*name[[:space:]]*=/ {
      sub(/^[^"]*"/, ""); sub(/"[^"]*$/, ""); name = $0
    }
    in_fm && /^[[:space:]]*goal[[:space:]]*=/ {
      sub(/^[^"]*"/, ""); sub(/"[^"]*$/, ""); goal = $0
    }
    END {
      if (goal != "") printf "%s", goal
      else if (name != "") printf "%s", name
    }
  ' "$dir/PROJECT.md") || continue
  if [ -n "$1" ]; then
    cd "$dir" && pwd -P
    exit $?
  fi
  printf '%s\tactive\t%s\n' "$slug" "$(printf '%s' "$summary" | tr '\t\r\n' '   ')"
done
"#;
    let out = crate::herdr_cli::wait_output(
        HerdrCli::new(bin).hc_command().args([
            "exec",
            "--on",
            machine,
            "--timeout",
            "10",
            "--",
            "sh",
            "-c",
            script,
            "--",
            project.unwrap_or(""),
        ]),
        crate::herdr_cli::CALL_TIMEOUT,
    )?;
    if !out.status.success() {
        return Err(RoadError::Herdr(format!(
            "cannot read projects on {machine}: {}",
            out.stderr.trim()
        )));
    }
    Ok(out.stdout)
}

impl SshBridge {
    pub(crate) fn projects_directory(
        &self,
        machine: &MachineRec,
        slug: &str,
    ) -> RoadResult<(String, String)> {
        #[derive(serde::Deserialize)]
        struct ProjectsConfig {
            root: Option<String>,
        }

        let discovery = self.sh(
            machine,
            r#"
printf '%s\000%s\000%s\000' "$HOME" "${HERDR_PROJECTS_ROOT:-}" "$PWD"
if [ -z "${HERDR_PROJECTS_ROOT:-}" ] && [ -f "$HOME/.config/herdr-projects/config.toml" ]; then
    cat "$HOME/.config/herdr-projects/config.toml" || exit 1
fi
"#,
            &[],
            None,
        )?;
        let mut fields = discovery.splitn(4, '\0');
        let home = fields.next().unwrap_or("");
        let environment_root = fields.next().unwrap_or("");
        let working_directory = fields.next().unwrap_or("");
        let config = fields.next().ok_or_else(|| {
            RoadError::Other(
                "remote projects discovery returned incomplete root information".into(),
            )
        })?;
        if !Path::new(home).is_absolute() || !Path::new(working_directory).is_absolute() {
            return Err(RoadError::Other(
                "remote projects discovery returned invalid HOME/working directory".into(),
            ));
        }
        let configured_root = if environment_root.is_empty() {
            toml::from_str::<ProjectsConfig>(config)
                .map_err(|error| {
                    RoadError::Other(format!("invalid remote herdr-projects config: {error}"))
                })?
                .root
                .filter(|root| !root.is_empty())
        } else {
            Some(environment_root.to_string())
        };
        let root = match configured_root.as_deref() {
            None => Path::new(home).join(".herdr-projects"),
            Some("~") => PathBuf::from(home),
            Some(root) => match root.strip_prefix("~/") {
                Some(relative) => Path::new(home).join(relative),
                None => Path::new(working_directory).join(root),
            },
        };
        let canonical = self.sh(
            machine,
            r#"
root=$(cd "$1" && pwd -P) || exit 1
project_dir=$(cd "$1/$2" && pwd -P) || exit 1
printf '%s\000%s' "$root" "$project_dir"
"#,
            &[&root.to_string_lossy(), slug],
            None,
        )?;
        let (root, project_dir) = canonical.split_once('\0').ok_or_else(|| {
            RoadError::Other(
                "remote projects discovery returned no canonical project directory".into(),
            )
        })?;
        if !Path::new(root).is_absolute() || !Path::new(project_dir).is_absolute() {
            return Err(RoadError::Other(
                "remote projects discovery returned non-absolute directories".into(),
            ));
        }
        Ok((root.to_string(), project_dir.to_string()))
    }

    pub fn projects_panes(
        &self,
        m: &MachineRec,
        herdr: &HerdrCli,
    ) -> RoadResult<Vec<crate::herdr_cli::Pane>> {
        let hc = herdr.clone().with_machine(m.label.clone());
        hc.panes(None)
    }
    pub fn new(control_dir: PathBuf) -> Self {
        let wanted = {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            control_path_for(&control_dir, &home)
        };
        // Ensure whichever parent dir the socket will live in exists.
        if let Some(parent) = Path::new(&wanted).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        SshBridge { control_dir }
    }

    fn control_path(&self) -> String {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        control_path_for(&self.control_dir, &home)
    }

    fn ssh(&self, m: &MachineRec) -> Command {
        let mut c = Command::new("ssh");
        for o in SSH_OPTS {
            c.arg(o);
        }
        c.arg("-o")
            .arg(format!("ControlPath={}", self.control_path()));
        c.arg(&m.target);
        c
    }

    /// Run remote argv, returning (exit, stdout, stderr). Multiplexed calls are
    /// fast (~0.04s over the shared master).
    fn run_output(
        &self,
        m: &MachineRec,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> RoadResult<(i32, String, String)> {
        let mut cmd = self.ssh(m);
        cmd.args(args);
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| RoadError::Other(format!("ssh spawn: {e}")))?;
        if let Some(bytes) = stdin
            && let Some(mut inp) = child.stdin.take()
        {
            let _ = inp.write_all(bytes);
        }
        let output = child
            .wait_with_output()
            .map_err(|e| RoadError::Other(format!("ssh wait: {e}")))?;
        Ok((
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    /// `ssh target <cmd>` where `<cmd>` is ONE argument. OpenSSH joins the
    /// remote-command argv with UNQUOTED spaces and sshd re-parses the result
    /// with the login shell, so every word (script and positionals) is wrapped
    /// in POSIX single quotes and the whole command is sent as a single argv
    /// element. Sending `sh -c script -- args…` as separate elements mangles
    /// every multiline script on any real sshd (verified against a local
    /// throwaway sshd).
    fn sh(
        &self,
        m: &MachineRec,
        script: &str,
        positional: &[&str],
        stdin: Option<&[u8]>,
    ) -> RoadResult<String> {
        let mut words: Vec<&str> = vec!["sh", "-c", script, "--"];
        words.extend(positional);
        let quoted = words
            .iter()
            .map(|w| sh_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        let (code, out, err) = self.run_output(m, &[quoted.as_str()], stdin)?;
        if code != 0 {
            return Err(RoadError::Other(format!(
                "remote exited {code}: {}",
                err.trim()
            )));
        }
        Ok(out)
    }

    /// Discover HOME, the XDG-state roadboard base, and the login PATH.
    pub fn discover(&self, m: &MachineRec) -> RoadResult<RemoteBase> {
        let script = r#"
home=$HOME
base=${XDG_STATE_HOME:-$HOME/.local/state}
base=$base/roadboard
lp=$(sh -lc 'printf %s "$PATH"' 2>/dev/null)
printf '%s\n%s\n%s\n' "$home" "$base" "$lp"
"#;
        let out = self.sh(m, script, &[], None)?;
        let mut lines = out.lines();
        let home = lines.next().unwrap_or("").to_string();
        let base = lines.next().unwrap_or("").to_string();
        let login_path = lines.next().unwrap_or("").to_string();
        if home.is_empty() || base.is_empty() {
            return Err(RoadError::Other(
                "remote discovery returned empty HOME/base".into(),
            ));
        }
        Ok(RemoteBase {
            home,
            base,
            login_path,
        })
    }

    /// Install the shim + agent skill, verifying the shim via `__version`.
    pub fn provision(&self, m: &MachineRec, rb: &RemoteBase) -> RoadResult<()> {
        let id = crate::remote_shim::shim_id();
        let shim_dir = format!("{}/shim/{}", rb.base, id);
        let shim_path = format!("{shim_dir}/roadboard");
        let bytes = crate::remote_shim::shim_bytes();

        // Atomic temp->mv install of the shim, then a stable bin symlink.
        let script = r#"
set -e
base=$1; shim_dir=$2; shim_path=$3; id=$4
mkdir -p "$base/bin" "$shim_dir"
tmp="$shim_dir/.roadboard.$$"
cat > "$tmp"
chmod 755 "$tmp"
mv "$tmp" "$shim_path"
# Point the stable bin symlink at this version ATOMICALLY. `ln -sfn` races on
# concurrent first-dispatch provisioning (it unlinks+links, and when the target
# is a symlink-to-directory BSD errors "File exists"); build a fresh temp link
# in the same dir and atomically rename it over any prior link (rename(2)
# replaces a symlink regardless of what it points at).
linktmp="$base/bin/.roadboard-link.$$"
ln -s "../shim/$id/roadboard" "$linktmp"
mv -f "$linktmp" "$base/bin/roadboard"
"#;
        self.sh(
            m,
            script,
            &[&rb.base, &shim_dir, &shim_path, &id],
            Some(&bytes),
        )?;

        // Verify via a positional base path. NOTE: double quotes — single
        // quotes would freeze `$1` into a literal path (real provision bug).
        let ver = self.sh(m, "\"$1\"/bin/roadboard __version", &[&rb.base], None)?;
        if !ver.contains(&id) {
            return Err(RoadError::Other(format!("shim version mismatch: {ver:?}")));
        }

        // Skill: content-addressed staging dir, materialized into
        // ~/.claude/skills/roadboard/SKILL.md only when its hash sidecar drifts.
        let skill = crate::remote_shim::remote_skill_text().as_bytes();
        let sha = crate::remote_shim::sha16(skill);
        let skill_stage = format!("{}/skill/{sha}/SKILL.md", rb.base);
        let home_skill_dir = format!("{}/.claude/skills/roadboard", rb.home);
        let home_skill = format!("{home_skill_dir}/SKILL.md");
        let sidecar = format!("{home_skill_dir}/.roadboard-sha");
        let sscript = r#"
set -e
stage=$1; home_skill=$2; sidecar=$3; exp=$4
mkdir -p "$(dirname "$stage")" "$(dirname "$home_skill")"
tmp="$stage.tmp.$$"; cat > "$tmp"; mv "$tmp" "$stage"
cur=; [ -f "$sidecar" ] && cur=$(cat "$sidecar")
if [ "$cur" != "$exp" ]; then
  tmp2="$home_skill.tmp.$$"; cat "$stage" > "$tmp2"; mv "$tmp2" "$home_skill"
  printf '%s' "$exp" > "$sidecar"
fi
"#;
        self.sh(
            m,
            sscript,
            &[&skill_stage, &home_skill, &sidecar, &sha],
            Some(skill),
        )?;
        Ok(())
    }

    /// Create the node spool dir and stage the system prompt (if any).
    pub fn prepare_run(
        &self,
        m: &MachineRec,
        rb: &RemoteBase,
        node: &str,
        run_id: i64,
        token: &str,
        system_prompt: Option<&str>,
    ) -> RoadResult<PreparedRun> {
        let spool = format!("{}/spool/{}", rb.base, node);
        // Refresh run.env on EVERY dispatch: a reused pane carries the previous
        // run's id/token in its environment, and the v3 shim sources this file
        // first, so reports from a continued tab are bound to the new run.
        let env_script = r#"set -e
mkdir -p -- "$1"
umask 077
tmp="$1/run.env.tmp.$$"
printf "ROADBOARD_RUN_ID='%s'\nROADBOARD_NODE_ID='%s'\nROADBOARD_TOKEN='%s'\n" "$2" "$3" "$4" > "$tmp"
mv "$tmp" "$1/run.env"
"#;
        self.sh(
            m,
            env_script,
            &[&spool, &run_id.to_string(), node, token],
            None,
        )?;
        let staged = if let Some(sys) = system_prompt
            && !sys.is_empty()
        {
            // Per-NODE subdir: gc at reap time can remove the whole subtree
            // without knowing this run's staged filename.
            let path = format!("{}/staged/{node}/run-{run_id}.md", rb.base);
            let s = "set -e\nmkdir -p -- \"$(dirname \"$1\")\"\ntmp=\"$1.tmp.$$\"\ncat > \"$tmp\"\nmv \"$tmp\" \"$1\"";
            self.sh(m, s, &[&path], Some(sys.as_bytes()))?;
            Some(path)
        } else {
            None
        };
        Ok(PreparedRun {
            rb: rb.clone(),
            spool,
            staged,
        })
    }

    /// Re-stage a missing/empty system-prompt snapshot. Called immediately
    /// before agent launch: a concurrent reap `gc` in another thread can have
    /// removed the whole per-node staged subtree after this run's prepare_run
    /// (the spool dir self-heals via the shim's mkdir, the staged file does
    /// not). Writes only when the file is absent or empty; an intact file costs
    /// one `test` and is never rewritten.
    pub fn ensure_staged_file(
        &self,
        m: &MachineRec,
        path: &str,
        system_prompt: &str,
    ) -> RoadResult<()> {
        let s = r#"set -e
if [ ! -s "$1" ]; then
  mkdir -p -- "$(dirname "$1")"
  tmp="$1.tmp.$$"
  cat > "$tmp"
  mv "$tmp" "$1"
fi
"#;
        self.sh(m, s, &[path], Some(system_prompt.as_bytes()))
            .map(|_| ())
    }

    /// Remote cwd existence. Accepts absolute, `~`, `~/...`; rejects relative.
    /// Runs entirely on the remote host via a positional arg (no interpolation).
    pub fn cwd_exists(&self, m: &MachineRec, cwd: &str) -> RoadResult<bool> {
        let script = r#"
d=$1
case "$d" in
  '~') d=$HOME ;;
  '~/'*)
    # Strip the leading '~/' WITHOUT writing a literal ~ in the strip word —
    # POSIX shells tilde-expand an unquoted ~ even inside ${d#~/}, producing
    # $HOME/<unexpanded>. The case already guarantees those are the first two
    # bytes, so a 2-char strip is exact.
    tail=${d#??}
    d=$HOME/$tail
    ;;
  /*) ;;
  *) exit 3 ;;
esac
[ -d "$d" ]
"#;
        match self.sh(m, script, &[cwd], None) {
            Ok(_) => Ok(true),
            Err(e) => {
                if e.to_string().contains("exited 3") {
                    Err(RoadError::Other(format!(
                        "remote cwd must be absolute or ~/…, got {cwd:?}"
                    )))
                } else {
                    Ok(false)
                }
            }
        }
    }

    /// Fail-closed bring-up (GRAFT G4): shim reachable AND a trivial remote
    /// call succeeds. The base dir always exists after provisioning; the spool
    /// tree is created lazily by prepare_run, so it is NOT part of this probe.
    pub fn bringup_probe(&self, m: &MachineRec, rb: &RemoteBase) -> RoadResult<()> {
        self.sh(
            m,
            "\"$1\"/bin/roadboard __version >/dev/null",
            &[&rb.base],
            None,
        )?;
        // Plain `[` — portable across dash/bash/BSD sh (test(1) does not take
        // `--` portably).
        self.sh(m, "[ -d \"$1\" ]", &[&rb.base], None)?;
        Ok(())
    }

    /// Compare the cwd herdr actually used with the intended remote cwd. herdr
    /// silently falls back to $HOME for a bad `--cwd`, so dispatch guards on
    /// the returned pane cwd (GRAFT G4). `home` is the discovered remote HOME:
    /// a leading `~` resolves against THAT home exactly, so a same-named repo
    /// under a different home can never pass.
    pub fn cwd_guard(&self, home: &str, intended: &str, actual: &str) -> bool {
        let norm = |s: &str| s.trim_end_matches('/').to_string();
        let a = norm(actual);
        let i = norm(intended);
        if a == i {
            return true;
        }
        // A leading ~ was resolved remotely; require the exact home prefix.
        if i == "~" {
            return a == norm(home);
        }
        if let Some(rest) = i.strip_prefix("~/")
            && actual.starts_with('/')
        {
            return a == format!("{}/{}", norm(home), rest);
        }
        false
    }

    /// Tear down roadboard's master for a machine (after its endpoints reap).
    pub fn exit_master(&self, m: &MachineRec) {
        let mut cmd = self.ssh(m);
        let _ = cmd.arg("-O").arg("exit").output();
    }
}

/// Expand a remote-bound cwd's leading tilde against the DISCOVERED remote
/// HOME, for comparisons against herdr's absolute pane cwds (workspace
/// matching). The raw `~`/`~/x` value is still what gets sent on the wire and
/// stored; this is presentation-only.
pub fn expand_remote_tilde(cwd: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if cwd == "~" {
        home.to_string()
    } else if let Some(rest) = cwd.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        cwd.to_string()
    }
}

impl ReportTransport for SshBridge {
    fn health(&self, m: &MachineRec) -> RoadResult<()> {
        self.sh(m, "true", &[], None).map(|_| ())
    }

    fn gc(&self, m: &MachineRec, spool: &str) -> RoadResult<()> {
        // The staged dir is derived from the spool path ($base/spool/<node> →
        // $base/staged/<node>). Re-validate the derived node on the REMOTE side
        // (defense in depth: the spool string comes from the local DB) before
        // any `rm -rf`; an unexpected shape removes nothing. Node ids are
        // daemon-minted r\d+, so a valid derived path stays inside the base.
        // Without this, one system-prompt snapshot per run accumulated forever.
        self.sh(
            m,
            r#"base=$(dirname "$(dirname "$1")")
node=$(basename "$1")
case "$node" in r[0-9]*) ;; *) exit 0 ;; esac
case "$node" in *[!0-9r]*) exit 0 ;; esac
rm -rf -- "$1" "$base/staged/$node"
"#,
            &[spool],
            None,
        )?;
        Ok(())
    }

    fn cleanup(&self, m: &MachineRec, spool: &str, files: &[String]) -> RoadResult<()> {
        if files.is_empty() {
            return Ok(());
        }
        let script = String::from(
            "cd -- \"$1\" || exit 0\nshift\nfor f in \"$@\"; do rm -f -- \"$f\"; done\n",
        );
        let mut pos: Vec<&str> = vec![spool];
        for f in files {
            pos.push(f);
        }
        self.sh(m, &script, &pos, None)?;
        Ok(())
    }

    fn drain(&self, m: &MachineRec, spool: &str) -> RoadResult<Vec<DrainBatch>> {
        // 1) under the SAME mkdir lock the shim uses (never flock — its
        //    availability is PATH-dependent and the drain ssh and the pane
        //    PATH differ), write a manifest of leftover drains + mv live;
        //    2) release the lock; 3) cat the files OUTSIDE the lock. The cats
        //    are read-only over frozen (mv'd) files, so holding the lock during
        //    a multi-second cat of an outage-sized backlog would only burn the
        //    shim's ~2s Linux lock wait and lose agent reports at the source.
        //    The live file is NOT truncated: the shim recreates it with `>>`,
        //    and truncating here could zero a frame appended in the move
        //    window. Each drain file is announced with __DRAINFILE__ so the
        //    Mac can delete exactly the files it processed. Lock failure MUST
        //    propagate (rc 5) — the old `exit 0` masked a wedged spool.
        let script = r#"
spool=$1
[ -d "$spool" ] || exit 0
live="$spool/spool.ndjson"
manifest="$spool/.drainmanifest.$$"
acquire_lock() {
  lockd="$spool/lock.d"
  i=0
  until mkdir "$lockd" 2>/dev/null; do
    i=$((i+1))
    if [ "$i" -ge 40 ]; then
      # Stale recovery: a SIGKILL/power loss leaves lock.d behind. The
      # critical section is millisecond-scale, so a lock older than 30s whose
      # recorded owner pid is dead may be stolen. Same logic as the shim.
      opid=; ots=
      [ -f "$lockd/owner" ] && { opid=$(sed -n 1p "$lockd/owner" 2>/dev/null); ots=$(sed -n 2p "$lockd/owner" 2>/dev/null); }
      case "$opid" in ''|*[!0-9]*) opid= ;; esac
      case "$ots" in ''|*[!0-9]*) ots= ;; esac
      now=$(date +%s)
      if [ -n "$ots" ] && [ $((now-ots)) -ge 30 ] && { [ -z "$opid" ] || ! kill -0 "$opid" 2>/dev/null; }; then
        rm -rf "$lockd"; i=0; continue
      fi
      return 5
    fi
    sleep 0.05 2>/dev/null || sleep 1
  done
  printf '%s\n%s\n' "$$" "$(date +%s)" > "$lockd/owner"
  trap 'rm -rf "$lockd" 2>/dev/null' EXIT
  return 0
}
(
  acquire_lock || exit $?
  # Sweep manifests left by a SIGKILLed drain FIRST; our own manifest does not
  # exist yet (it is created below, INSIDE the lock), so this glob cannot delete
  # the file we are about to read.
  rm -f -- "$spool"/.drainmanifest.* 2>/dev/null
  : > "$manifest"
  for f in "$spool"/spool.ndjson.drain-*; do
    [ -e "$f" ] && printf '%s\n' "${f##*/}" >> "$manifest"
  done
  if [ -s "$live" ]; then
    d="$live.drain-$$-$(date +%s%N 2>/dev/null || date +%s)"
    mv "$live" "$d"
    printf '%s\n' "${d##*/}" >> "$manifest"
  fi
)
rc=$?
[ "$rc" -eq 0 ] || exit "$rc"
while IFS= read -r name; do
  # Only our drain names ever enter the manifest (glob + own rename); still
  # strip any path component defensively before the second use.
  case "$name" in *[!A-Za-z0-9._-]*) continue ;; esac
  printf '\n__DRAINFILE__%s\n' "$name"
  cat -- "$spool/$name"
done < "$manifest"
rm -f -- "$manifest"
exit 0
"#;
        let out = self.sh(m, script, &[spool], None)?;
        Ok(parse_drain(&out))
    }
}

/// Split drain output into per-file sections and decode frames. Malformed
/// lines are skipped (never fatal to the batch) but counted per section so the
/// caller can surface a torn/undecodable frame instead of deleting it
/// silently.
fn parse_drain(out: &str) -> Vec<DrainBatch> {
    let mut batches: Vec<DrainBatch> = Vec::new();
    for raw in out.lines() {
        let line = raw.trim();
        if let Some(name) = line.strip_prefix("__DRAINFILE__") {
            batches.push(DrainBatch {
                file: name.to_string(),
                frames: Vec::new(),
                undecoded: 0,
            });
        } else if line.is_empty() {
            continue;
        } else if let Some(batch) = batches.last_mut() {
            match decode_frame(line) {
                Some(f) => batch.frames.push(f),
                None => batch.undecoded += 1,
            }
        }
    }
    batches
}

fn decode_frame(line: &str) -> Option<RemoteFrame> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v["v"].as_i64()? != 1 {
        return None;
    }
    let run = v["run"].as_i64()?;
    let node = v["node"].as_str()?.to_string();
    let seq = v["seq"].as_u64().unwrap_or(0);
    let nonce = v["nonce"].as_str()?.to_string();
    let token = v["tok"].as_str()?.to_string();
    let b64dec = |k: &str| -> Option<String> {
        let s = v[k].as_str()?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
        String::from_utf8(bytes).ok()
    };
    let (verb, body, outcome, summary) = match v["verb"].as_str()? {
        // A comment MUST carry a decodable body_b64: the shim always emits one.
        // Missing/garbage base64 on an otherwise-authenticated frame is a
        // malformed frame, not an excuse to post a 0-length agent comment.
        "comment" => (FrameVerb::Comment, Some(b64dec("body_b64")?), None, None),
        "done" => (
            FrameVerb::Done,
            None,
            Some(v["outcome"].as_str().unwrap_or("fail").to_string()),
            b64dec("summary_b64"),
        ),
        _ => return None,
    };
    Some(RemoteFrame {
        run,
        node,
        seq,
        nonce,
        verb,
        body,
        outcome,
        summary,
        token,
    })
}

// ---------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------

/// Mint a 32-hex per-run report token (16 random bytes from /dev/urandom).
/// Remote runs only; no new crate.
pub fn new_token() -> RoadResult<String> {
    use std::io::Read;
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| RoadError::Other(format!("urandom: {e}")))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Test-only re-exports (the integration-test harness needs them; they expose
/// no state and wrap the real implementations verbatim).
#[doc(hidden)]
impl SshBridge {
    pub fn sh_pub(&self, m: &MachineRec, script: &str, positional: &[&str]) -> RoadResult<String> {
        self.sh(m, script, positional, None)
    }
}

#[doc(hidden)]
pub fn decode_frame_pub(line: &str) -> Option<RemoteFrame> {
    decode_frame(line)
}

#[doc(hidden)]
pub fn parse_drain_pub(out: &str) -> Vec<DrainBatch> {
    parse_drain(out)
}

const GRACE_MIN: i64 = 10;
const LATE_DONE_HOURS: i64 = 24;

/// Daemon-global drain/adoption thread. One per daemon process.
pub struct RemoteSupervisor;

impl RemoteSupervisor {
    pub fn spawn(paths: Arc<Paths>, store: Arc<Mutex<Store>>, herdr_bin: String) -> RoadResult<()> {
        std::thread::spawn(move || run_supervisor(paths, store, herdr_bin));
        Ok(())
    }
}

fn tick_ms() -> u64 {
    std::env::var("ROADBOARD_REMOTE_TICK_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000)
}

fn run_supervisor(paths: Arc<Paths>, store: Arc<Mutex<Store>>, herdr_bin: String) {
    let catalog = MachineCatalog::new(herdr_bin);
    let bridge = SshBridge::new(paths.ssh_dir());

    // Boot recovery: a hard daemon death between nonce commit and arm delivery
    // would otherwise blackhole those frames (GRAFT G4 replay). Clear
    // reservations for runs whose outcome is still undecided, THEN adopt so a
    // spooled done can save a pane-gone run.
    let _ = store.lock().unwrap().reset_unconfirmed_reports();
    adopt_open_runs(&catalog, &bridge, &store);

    // machine label -> consecutive failure count (exponential backoff 2→30s).
    let mut backoff: HashMap<String, u32> = HashMap::new();
    // run ids already given a bad-frame / discarded-frame system comment.
    let mut warned: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // nodes already warned about a torn/undecodable drain line (bytes are lost;
    // the warning must be visible but not spam every replay).
    let mut torn_warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    // last drain attempt per machine (for backoff timing).
    let mut last_try: HashMap<String, Instant> = HashMap::new();

    loop {
        std::thread::sleep(Duration::from_millis(tick_ms()));
        let endpoints = match store.lock().unwrap().active_endpoints() {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut by_machine: HashMap<String, Vec<crate::store::Endpoint>> = HashMap::new();
        for e in endpoints {
            by_machine.entry(e.machine.clone()).or_default().push(e);
        }
        for (label, eps) in by_machine {
            if let Some(fails) = backoff.get(&label) {
                let wait = 2u64.saturating_pow(*fails).min(30);
                if last_try
                    .get(&label)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(wait))
                {
                    continue;
                }
            }
            last_try.insert(label.clone(), Instant::now());

            let m = match catalog.resolve(&label) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if cached_or_discover(&store, &bridge, &m, &label).is_err() {
                let f = backoff.entry(label.clone()).or_insert(0);
                *f = (*f + 1).min(6);
                continue;
            }

            let mut machine_err = false;
            for ep in &eps {
                let batches = match bridge.drain(&m, &ep.spool_dir) {
                    Ok(b) => b,
                    Err(_) => {
                        machine_err = true;
                        break;
                    }
                };
                let mut done_files: Vec<String> = Vec::new();
                for b in batches {
                    // Torn lines are unrecoverable bytes (a frame split by
                    // ENOSPC/SIGKILL mid-append); surface them once, never
                    // silently delete with the file. They never block removing
                    // an otherwise-delivered file.
                    if b.undecoded > 0 && torn_warned.insert(ep.node_id.clone()) {
                        let _ = store.lock().unwrap().add_comment(
                            &ep.node_id,
                            None,
                            "system",
                            &format!(
                                "{} remote report line(s) could not be decoded and were discarded \
                                 (likely a torn append); later reports are unaffected",
                                b.undecoded
                            ),
                        );
                        crate::events::run_update();
                    }
                    // Retain the WHOLE file while any frame still needs
                    // delivery. Replays of already-Processed/Poison frames are
                    // absorbed by the nonce table and the one-comment guards.
                    // There is deliberately NO attempt cap: the only Poison
                    // class is a node deleted from the roadmap, and even that is
                    // dropped with a visible comment.
                    let mut retain = false;
                    for fr in &b.frames {
                        if matches!(
                            ingest_frame(&store, fr, &ep.machine, &mut warned),
                            Ingest::Retry
                        ) {
                            retain = true;
                        }
                    }
                    if !retain {
                        done_files.push(b.file.clone());
                    }
                }
                let _ = bridge.cleanup(&m, &ep.spool_dir, &done_files);

                // The destructive gc is guarded against a concurrent
                // re-dispatch only by mark_reaped_if_idle: the shim recreates a
                // spool dir it finds missing, so removing a fresh one is safe,
                // and the conditional mark keeps the new endpoint visible.
                if store
                    .lock()
                    .unwrap()
                    .endpoint_reapable(&ep.node_id, GRACE_MIN, LATE_DONE_HOURS)
                    .unwrap_or(false)
                    && bridge.gc(&m, &ep.spool_dir).is_ok()
                {
                    let _ = store
                        .lock()
                        .unwrap()
                        .mark_reaped_if_idle(&ep.machine, &ep.node_id);
                }
            }
            if machine_err {
                let f = backoff.entry(label.clone()).or_insert(0);
                *f = (*f + 1).min(6);
            } else {
                backoff.remove(&label);
            }
        }
    }
}

fn cached_or_discover(
    store: &Arc<Mutex<Store>>,
    bridge: &SshBridge,
    m: &MachineRec,
    label: &str,
) -> RoadResult<RemoteBase> {
    if let Some(c) = store
        .lock()
        .unwrap()
        .get_machine(label)?
        .filter(|c| !c.remote_base.as_deref().unwrap_or("").is_empty())
    {
        return Ok(RemoteBase {
            home: c.remote_home.unwrap_or_default(),
            base: c.remote_base.unwrap_or_default(),
            login_path: c.login_path.unwrap_or_default(),
        });
    }
    let rb = bridge.discover(m)?;
    store
        .lock()
        .unwrap()
        .cache_machine(&crate::store::MachineCacheRow {
            label: label.to_string(),
            profile_id: Some(m.id.clone()),
            target: Some(m.target.clone()),
            remote_home: Some(rb.home.clone()),
            remote_base: Some(rb.base.clone()),
            login_path: Some(rb.login_path.clone()),
        })?;
    Ok(rb)
}

enum Ingest {
    /// Frame was applied, deduped, or terminally rejected.
    Processed,
    /// Delivery failed transiently; the drain file must be retained and the
    /// frame replayed on a later tick (the nonce reservation is rolled back).
    /// Retries are unbounded: a gateway restart or a long-lived policy gate
    /// (unfinished children) can take far longer than any fixed attempt budget.
    Retry,
    /// The frame is permanently undeliverable — its node is gone from the
    /// roadmap. The drain file may be deleted; a visible system comment is
    /// posted straight to the ledger (the arm itself refuses it).
    Poison,
}

/// Validate one frame and send authorized frames through the EXISTING daemon
/// arms over a loopback socket (reconcile, Obsidian mark, event fan-out all
/// reused). Nonce dedup — not seq — is the authority.
///
/// Trust boundary: the frame arrives from a remote host, so it is pinned to
/// its OWN run row on the draining machine. It is NEVER allowed to act on the
/// node's newer run (the daemon arms otherwise rebind a stale run id to the
/// currently open run — fine for a reused local pane, a cross-run/cross-machine
/// spoof over a token that never expires here).
fn ingest_frame(
    store: &Arc<Mutex<Store>>,
    fr: &RemoteFrame,
    ep_machine: &str,
    warned: &mut std::collections::HashSet<i64>,
) -> Ingest {
    let row = match store.lock().unwrap().get_run(fr.run) {
        Ok(Some(r)) => r,
        _ => return Ingest::Processed, // unknown run: terminally drop
    };
    if row.report_token.as_deref() != Some(fr.token.as_str()) || row.node_id != fr.node {
        if warned.insert(fr.run) {
            let _ = store.lock().unwrap().add_comment(
                &row.node_id,
                Some(fr.run),
                "system",
                "rejected a remote report with a mismatched token/node (possible spoof; ignored)",
            );
            crate::events::run_update();
        }
        return Ingest::Processed;
    }
    // The run must belong to the machine whose spool carried the frame.
    if row.machine.as_deref() != Some(ep_machine) {
        if warned.insert(fr.run) {
            let _ = store.lock().unwrap().add_comment(
                &row.node_id,
                Some(fr.run),
                "system",
                "rejected a remote report arriving on a different machine than the run's \
                 (possible spoof; ignored)",
            );
            crate::events::run_update();
        }
        return Ingest::Processed;
    }

    // Pin to the frame's own run. If the named run is closed while a NEWER run
    // for the node is open, drop the frame: its token must not authorize the
    // new run (which may be on another machine). A closed run with NO open run
    // is forwarded — the daemon Done arm performs the 24h lost-run rescue and
    // the comment arm's "no open run" reply is a benign ack below.
    let current_open = match store.lock().unwrap().open_run(&row.node_id) {
        Ok(o) => o,
        Err(_) => return Ingest::Retry,
    };
    let named_run_is_open = current_open.as_ref().is_some_and(|r| r.id == fr.run);
    if !named_run_is_open && current_open.is_some() {
        // Old run, node already re-dispatched: terminal drop (one warning).
        if warned.insert(fr.run) {
            let _ = store.lock().unwrap().add_comment(
                &row.node_id,
                Some(fr.run),
                "system",
                "ignored a remote report for an older run after the node was re-dispatched",
            );
            crate::events::run_update();
        }
        return Ingest::Processed;
    }

    // Nonce idempotency (spool recreation / drain replay safe).
    match store.lock().unwrap().report_seen(fr.run, &fr.nonce) {
        // Already delivered (or a replay): skip.
        Ok(true) => return Ingest::Processed,
        // Fresh reservation: proceed.
        Ok(false) => {}
        // A reservation FAILURE must never read as "already seen" — that would
        // delete the drain file and blackhole a never-delivered frame.
        Err(_) => return Ingest::Retry,
    }

    let paths = Paths::default();
    let mut client = match Client::connect(&paths.socket()) {
        Ok(c) => c,
        Err(_) => {
            let _ = store.lock().unwrap().forget_report(fr.run, &fr.nonce);
            return Ingest::Retry;
        }
    };

    let call = match fr.verb {
        FrameVerb::Comment => client.call(&Request::Comment(CommentReq {
            node_id: None,
            run_id: Some(fr.run),
            body: fr.body.clone().unwrap_or_default(),
        })),
        FrameVerb::Done => {
            let ok = fr.outcome.as_deref() == Some("ok");
            client.call(&Request::Done(DoneReq {
                run_id: Some(fr.run),
                outcome: if ok { Outcome::Ok } else { Outcome::Fail },
                summary: fr.summary.clone(),
            }))
        }
    };

    if let Err(e) = call {
        let msg = e.to_string();
        // Benign ACK: the arm answered "no open run" for a run that has in fact
        // already ended (a replayed done/comment). Nothing to deliver; keep
        // the nonce and drop the drain file.
        let already_ended = store
            .lock()
            .unwrap()
            .is_run_terminal(fr.run)
            .unwrap_or(false);
        if msg.contains("no open run") && already_ended {
            return Ingest::Processed;
        }
        // Structural poison: the node is gone from the roadmap. Re-delivery
        // can never succeed, so the drain file is discarded — but visibly, with
        // one ledger comment (the arm itself refuses to write it). Everything
        // else (gateway restart/CAS, a held human mark, the unfinished-children
        // gate which may stay closed for hours, an IO hiccup) is RECOVERABLE:
        // roll back the nonce and retain the drain file for unbounded replay.
        // No attempt budget: a valid done must never be deleted because an
        // outage outlasted a retry counter.
        if msg.contains("is not in the roadmap") || msg.contains("node not found") {
            if warned.insert(fr.run) {
                let _ = store.lock().unwrap().add_comment(
                    &row.node_id,
                    Some(fr.run),
                    "system",
                    "a remote report named a node that is no longer in the roadmap; it was \
                     discarded (re-add the node or clear the run to stop the retry)",
                );
                crate::events::run_update();
            }
            return Ingest::Poison;
        }
        eprintln!("remote frame ingest failed (will retry): {msg}");
        let _ = store.lock().unwrap().forget_report(fr.run, &fr.nonce);
        return Ingest::Retry;
    }
    crate::events::run_update();
    Ingest::Processed
}

/// Drain a single endpoint ONCE, delivering its frames. Returns true while any
/// frame could not be delivered (the caller must not make a terminal decision
/// for the run — a valid done may land on the next replay).
fn drain_node_once(
    store: &Arc<Mutex<Store>>,
    bridge: &SshBridge,
    m: &MachineRec,
    label: &str,
    node: &str,
) -> bool {
    let Some(ep) = store
        .lock()
        .unwrap()
        .endpoint_for(label, node)
        .ok()
        .flatten()
    else {
        return false;
    };
    let Ok(batches) = bridge.drain(m, &ep.spool_dir) else {
        return true;
    };
    let mut warned = std::collections::HashSet::new();
    let mut needs_retry = false;
    let mut files = Vec::new();
    for b in batches {
        for fr in &b.frames {
            if matches!(ingest_frame(store, fr, label, &mut warned), Ingest::Retry) {
                needs_retry = true;
            }
        }
        // Retain the whole section while a frame is pending; nonce dedup makes
        // replaying the others harmless.
        if !needs_retry {
            files.push(b.file.clone());
        }
    }
    let _ = bridge.cleanup(m, &ep.spool_dir, &files);
    needs_retry
}

/// Boot adoption: classify open remote runs against live remote panes.
#[doc(hidden)]
pub fn adopt_open_runs_pub(herdr_bin: &str, store: Arc<Mutex<Store>>, bridge: &SshBridge) {
    adopt_open_runs(&MachineCatalog::new(herdr_bin.into()), bridge, &store);
}

fn adopt_open_runs(catalog: &MachineCatalog, bridge: &SshBridge, store: &Arc<Mutex<Store>>) {
    let runs = match store.lock().unwrap().open_remote_runs() {
        Ok(r) => r,
        Err(_) => return,
    };
    for r in runs {
        let Some(label) = r.machine.clone() else {
            continue;
        };
        let m = match catalog.resolve(&label) {
            Ok(m) => m,
            Err(_) => continue, // offline: leave open, the drain keeps waiting
        };
        if bridge.health(&m).is_err() {
            continue;
        }
        // A NULL pane id means the daemon died in the launch window (after the
        // run row, before attach_pane): there is nothing to adopt, and a remote
        // tab may or may not exist. Treat it like a confirmed-gone pane below.
        let cancel_pane = match &r.pane_id {
            None => true,
            Some(pid) => {
                let hc = HerdrCli::new(catalog.bin().to_string()).with_machine(m.label.clone());
                // Returns None when the pane LIST itself fails (a herdr/ssh
                // hiccup over the bridge): that is NOT evidence the pane is
                // gone. Only a clean list omitting the pid (Some(false)) may
                // lead to a cancel; an error leaves the run open.
                let pane_alive = |pid: &str| match hc.panes(None) {
                    Ok(ps) => Some(ps.iter().any(|p| p.pane_id == pid)),
                    Err(_) => None,
                };
                match pane_alive(pid) {
                    Some(true) => false,
                    None => continue,
                    Some(false) => {
                        // Confirm a second time after a brief delay to avoid a
                        // transient miss; an error on the confirming probe also
                        // keeps the run.
                        std::thread::sleep(Duration::from_millis(300));
                        pane_alive(pid) == Some(false)
                    }
                }
            }
        };
        if cancel_pane {
            // The pane is gone (or never recorded), but the agent may already
            // have spooled its done/comment just before dying. Drain THIS
            // node's spool ONCE before cancelling, so a late frame rescues the
            // run instead of being swallowed by the cancellation. If a frame
            // failed to deliver this boot, leave the run open: cancelling would
            // mislabel it and make the frame un-rescuable (a cancelled run is
            // not eligible for the lost-run late-done rescue).
            if drain_node_once(store, bridge, &m, &label, &r.node_id) {
                continue;
            }
            // Re-read: a drained done (incl. the lost-run rescue) closes it.
            let still_open = store
                .lock()
                .unwrap()
                .open_run_node(r.id)
                .ok()
                .flatten()
                .is_some();
            if still_open {
                let _ = store.lock().unwrap().finish_with_comment(
                    r.id,
                    &r.node_id,
                    "cancelled",
                    Some("cancelled"),
                    Some("daemon restart interrupted launch"),
                    "daemon restarted and the remote pane was gone; run cancelled",
                );
                crate::events::run_update();
            }
        }
        // live agent pane → adopted; the normal drain resolves it.
    }
}

#[cfg(test)]
mod control_path_tests {
    use super::control_path_for;
    use std::path::Path;

    #[test]
    fn short_xdg_dir_is_used() {
        let p = control_path_for(Path::new("/tmp/rb"), "/home/tiger");
        assert_eq!(p, "/tmp/rb/cm-rb-%C");
    }

    #[test]
    fn long_macos_tmpdir_falls_back_to_home_ssh() {
        // A realistic macOS $TMPDIR (~50 chars) + ssh dir expands well past the
        // 104-byte socket cap; the path must anchor under ~/.ssh instead.
        let long = "/var/folders/sl/0s71kmm130n24411gcs2tzbh0000gn/T/roadboard/ssh";
        let p = control_path_for(Path::new(long), "/Users/bytedance");
        assert_eq!(p, "/Users/bytedance/.ssh/cm-rb-%C");
        // And its expansion comfortably fits the cap.
        assert!(p.len() + 38 <= 104, "fallback must fit the 104-byte cap");
    }
}
