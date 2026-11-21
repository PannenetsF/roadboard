//! Dispatch orchestration tests.
//!
//! Validation branches (group node, require_children_done, open run) run with a
//! temp Store/Config and never touch herdr. The orchestration tests drive a
//! STUB herdr binary: the stub parses argv, logs every arg (base64, one per
//! line, `---` separator) to `$STUB_LOG`, and emits the exact JSON envelopes
//! roadboard expects. Stub tests are serialized under a mutex because PATH and
//! the STUB_* switches are process-global. No real herdr/pgrep/Obsidian is
//! ever invoked; the Gateway is built with a stub obsidian binary.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use roadboard::config::{Config, DispatchConfig, Stage, Trigger};
use roadboard::dispatch::Dispatcher;
use roadboard::error::RoadError;
use roadboard::herdr_cli::HerdrCli;
use roadboard::obsidian::Gateway;
use roadboard::paths::Paths;
use roadboard::remote::{MachineCatalog, SshBridge};
use roadboard::store::Store;

/// Serializes tests that touch process-global state (PATH, STUB_* env).
static ENV_MUTEX: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Env guard: restores modified env vars on drop (even on panic).
// ---------------------------------------------------------------------------

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn new() -> Self {
        EnvGuard { saved: Vec::new() }
    }
    fn set(&mut self, key: &'static str, val: &str) {
        self.saved.push((key, std::env::var(key).ok()));
        // SAFETY: single-threaded use within ENV_MUTEX; restored on drop.
        unsafe { std::env::set_var(key, val) };
    }
    fn prepend_path(&mut self, dir: &Path) {
        let old = std::env::var("PATH").unwrap_or_default();
        let new = format!("{}:{}", dir.display(), old);
        self.set("PATH", &new);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // Reverse so repeated sets of the same key unwind correctly.
        for (k, v) in self.saved.drain(..).rev() {
            // SAFETY: restoring previously captured values.
            unsafe {
                match v {
                    Some(s) => std::env::set_var(k, s),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stub binaries (generated inline, written into the temp bin dir).
// ---------------------------------------------------------------------------

const STUB_OBSIDIAN: &str = "#!/bin/bash\n\
printf '%s\\n' '{\"ok\":false,\"kind\":\"Error\",\"message\":\"stub obsidian: never the real app\"}'\n";

/// Stub herdr. Env switches:
///   STUB_LOG          argv log file (base64 arg per line, `---` separator)
///   STUB_PANE_TITLE   pane list returns one pane with this title (reuse path)
///   STUB_PROMPT_STATE agent prompt result carries this state (default idle)
///   STUB_PROMPT_ERROR agent prompt returns an error envelope
///   STUB_START_ERROR  agent start returns agent_name_taken
///
/// REMOTE mode (exercised by the remote-dispatch tests):
///   STUB_STATE_DIR         per-test state dir; enables persisted tabs +
///                          machine verbs (without it, legacy in-memory mode)
///   STUB_MACHINE_OFFLINE   `machine status` reports unreachable
///   STUB_FORCE_CWD         created tabs report this cwd (G4 guard failure)
const STUB_HERDR: &str = r#"#!/bin/bash
if [ -n "${STUB_LOG:-}" ]; then
  for a in "$@"; do
    # base64 wraps at 76 chars on macOS; strip its newlines, add exactly one.
    printf '%s' "$a" | base64 | tr -d '\n' >> "$STUB_LOG"
    printf '\n' >> "$STUB_LOG"
  done
  printf '%s\n' "---" >> "$STUB_LOG"
fi

# Global --machine <label> prefix (remote forwarding).
MACHINE=""
if [ "$1" = "--machine" ]; then
  MACHINE="$2"; shift 2
fi

cmd="$1"
sub="$2"

# ---- unprefixed machine management (never forwarded) ----
if [ -z "$MACHINE" ] && [ "$cmd" = "machine" ]; then
  if [ "$sub" = "list" ]; then
    if [ -n "${STUB_STATE_DIR:-}" ] && [ -f "$STUB_STATE_DIR/machine-list.json" ]; then
      cat "$STUB_STATE_DIR/machine-list.json"
    else
      printf '%s\n' '[]'
    fi
    exit 0
  elif [ "$sub" = "status" ]; then
    label="$3"
    if [ -n "${STUB_MACHINE_OFFLINE:-}" ]; then st="unreachable"; else st="reachable"; fi
    printf '[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","label":"%s","status":"%s"}]\n' "$label" "$st"
    exit 0
  fi
fi

# ---- persisted tab state (remote mode) ----
pane_dir=""
[ -n "${STUB_STATE_DIR:-}" ] && pane_dir="$STUB_STATE_DIR/panes"
persisted_panes_json() {
  # Emit JSON pane objects for every persisted tab on ws1.
  [ -n "$pane_dir" ] || return 0
  for f in "$pane_dir"/*; do
    [ -e "$f" ] || continue
    id=$(basename "$f")
    cwd=$(sed -n '1p' "$f"); label=$(sed -n '2p' "$f")
    agent=$(sed -n '3p' "$f"); status=$(sed -n '4p' "$f")
    sid=""
    [ -n "$agent" ] && sid='"agent_session":{"value":"22222222-3333-4444-5555-666666666666"},'
    printf ',{"pane_id":"%s","workspace_id":"ws1","terminal_title":"%s","cwd":"%s","agent":"%s","agent_status":"%s",%s"focused":false}' \
      "$id" "$label" "$cwd" "$agent" "$status" "$sid"
  done
}

case "$cmd" in
  workspace)
    if [ "$sub" = "list" ]; then
      printf '%s\n' '{"id":1,"result":{"workspaces":[{"workspace_id":"ws1","label":"Main","focused":true}]}}'
    fi
    ;;
  pane)
    case "$sub" in
      list)
        # Optional: hide all persisted (agent) panes from the Nth `pane list`
        # call on (STUB_HIDE_FROM_POLL), modelling the agent tab being closed
        # after launch while the machine stays reachable. The launch-phase list
        # calls (reuse lookup, cwd guard) happen before that count.
        hide=0
        if [ -n "$pane_dir" ] && [ -n "${STUB_HIDE_FROM_POLL:-}" ]; then
          c=0
          [ -f "$STUB_STATE_DIR/pollcount" ] && c=$(cat "$STUB_STATE_DIR/pollcount")
          c=$((c+1)); printf '%s' "$c" > "$STUB_STATE_DIR/pollcount"
          [ "$c" -ge "$STUB_HIDE_FROM_POLL" ] && hide=1
        fi
        if [ -n "$pane_dir" ] && [ "$hide" -eq 0 ]; then
          printf '{"id":2,"result":{"panes":[{"pane_id":"p1","workspace_id":"ws1","terminal_title":"shell","cwd":"/tmp","agent":"","agent_status":"","focused":true}%s]}}\n' "$(persisted_panes_json)"
        elif [ -z "$pane_dir" ] && [ -n "${STUB_PANE_TITLE:-}" ]; then
          agent="${STUB_PANE_AGENT:-}"; status="${STUB_PANE_STATUS:-}"
          sid=""; [ -n "$agent" ] && sid='"agent_session":{"value":"22222222-3333-4444-5555-666666666666"},'
          printf '{"id":2,"result":{"panes":[{"pane_id":"p9","workspace_id":"ws1","terminal_title":"%s","cwd":"%s","agent":"%s","agent_status":"%s",%s"focused":true}]}}\n' "$STUB_PANE_TITLE" "${STUB_PANE_CWD:-/tmp}" "$agent" "$status" "$sid"
        else
          printf '%s\n' '{"id":2,"result":{"panes":[{"pane_id":"p1","workspace_id":"ws1","terminal_title":"shell","cwd":"/tmp","agent":"","agent_status":"","focused":true}]}}'
        fi
        ;;
      split)
        printf '%s\n' '{"id":3,"result":{"pane":{"pane_id":"p2"}}}'
        ;;
      rename)
        printf '%s\n' '{"id":4,"result":{}}'
        ;;
      close)
        # $3 = pane id; remove the persisted tab.
        [ -n "$pane_dir" ] && rm -f "$pane_dir/$3"
        printf '%s\n' '{"id":7,"result":{}}'
        ;;
    esac
    ;;
  tab)
    case "$sub" in
      create)
        # STUB_GC_STAGED: model a reap gc landing AFTER prepare_run staged the
        # system prompt but BEFORE the harness reads it (tab create is the first
        # remote herdr call after prepare_run, ahead of the cwd-guard list and
        # agent start). The spool self-heals via the shim's mkdir; the staged
        # subtree relies on ensure_staged_file.
        if [ -n "${STUB_GC_STAGED:-}" ]; then
          root="${XDG_STATE_HOME:-$HOME/.local/state}/roadboard"
          rm -rf -- "$root/staged"
        fi
        if [ -n "$pane_dir" ]; then
          mkdir -p "$pane_dir"
          cwd=""; label="road-x"
          while [ $# -gt 0 ]; do
            case "$1" in
              --cwd) cwd="$2"; shift 2 ;;
              --label) label="$2"; shift 2 ;;
              *) shift ;;
            esac
          done
          [ -n "${STUB_FORCE_CWD:-}" ] && cwd="$STUB_FORCE_CWD"
          n=$(ls "$pane_dir" 2>/dev/null | wc -l | tr -d ' ')
          id="rp$((n+1))"
          # Four lines: cwd, label, agent (blank), status (blank). All four
          # MUST exist: BSD sed's "4s/.../" does not append a missing line.
          printf '%s\n%s\n\n\n' "$cwd" "$label" > "$pane_dir/$id"
          printf '{"id":3,"result":{"root_pane":{"pane_id":"%s"},"type":"tab_created"}}\n' "$id"
        else
          printf '%s\n' '{"id":3,"result":{"root_pane":{"pane_id":"p2"},"type":"tab_created"}}'
        fi
        ;;
    esac
    ;;
  agent)
    case "$sub" in
      start)
        if [ -z "${STUB_START_ERROR:-}" ]; then
          if [ -n "$pane_dir" ]; then
            # $4 = name ... --pane <id> --kind <k>: find the pane id.
            pid=""; prev=""
            for a in "$@"; do
              [ "$prev" = "--pane" ] && pid="$a"
              prev="$a"
            done
            kind=""; prev=""
            for a in "$@"; do
              [ "$prev" = "--kind" ] && kind="$a"
              prev="$a"
            done
            if [ -n "$pid" ] && [ -f "$pane_dir/$pid" ]; then
              sed -i '' "3s/.*/$kind/" "$pane_dir/$pid" 2>/dev/null || true
              # Instantly settled stub agent.
              sed -i '' "4s/.*/idle/" "$pane_dir/$pid" 2>/dev/null || true
            fi
          fi
          printf '%s\n' '{"id":5,"result":{"agent":{"agent_session":{"value":"11111111-2222-3333-4444-555555555555"}}}}'
        else
          printf '%s\n' '{"id":5,"error":{"code":"agent_name_taken","message":"agent name road-1 is already used; status=Done"}}'
        fi
        ;;
      prompt)
        if [ -n "${STUB_PROMPT_ERROR:-}" ]; then
          printf '%s\n' '{"id":6,"error":{"code":"timeout","message":"wait timed out"}}'
        else
          state="${STUB_PROMPT_STATE:-idle}"
          printf '{"id":6,"result":{"state":"%s"}}\n' "$state"
        fi
        ;;
    esac
    ;;
esac
"#;

/// A fake `ssh` that models REAL sshd: options and the target are stripped,
/// the remote argv is joined with spaces and re-parsed by a fresh `sh -c`
/// (production sends one POSIX-single-quoted command string). The remote
/// POSIX-sh scripts run for real against a temp "remote HOME", so
/// provisioning, cwd checks and spool drain are genuinely exercised.
const FAKE_SSH: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    -O) shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
target=$1; shift
[ -n "$target" ] || exit 64
cmd=""
for w in "$@"; do
  if [ -z "$cmd" ]; then cmd=$w; else cmd="$cmd $w"; fi
done
exec sh -c "$cmd"
"#;

fn write_exec(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

// ---------------------------------------------------------------------------
// Test environment.
// ---------------------------------------------------------------------------

struct Env {
    _tmp: tempfile::TempDir,
    cfg: Config,
    paths: Paths,
    store: Mutex<Store>,
    gateway: Gateway,
    roadmap: PathBuf,
    bin_dir: PathBuf,
}

/// Build a hermetic environment: temp vault of shape `<tmp>/vault/work/roadmap.md`
/// seeded from tests/fixtures/roadmap.md, temp data/config dirs, a Store with
/// the node registry populated, and an offline Gateway pointed at a stub
/// obsidian binary.
fn setup() -> Env {
    let tmp = tempfile::tempdir().unwrap();

    // Vault of the documented shape.
    let work = tmp.path().join("vault").join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("dispatch_roadmap.md");
    std::fs::copy(&fixture, &roadmap).unwrap();

    // Stub binaries.
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_exec(&bin_dir.join("herdr"), STUB_HERDR);
    write_exec(&bin_dir.join("obsidian"), STUB_OBSIDIAN);
    write_exec(&bin_dir.join("pgrep"), "#!/bin/sh\nexit 1\n");

    // Runtime paths under the tempdir.
    let paths = Paths {
        data_dir: tmp.path().join("data"),
        config_dir: tmp.path().join("config"),
    };
    paths.ensure().unwrap();

    // Store + node registry.
    let store = Store::open(&paths.db()).unwrap();
    let tree = roadboard::parser::parse(&std::fs::read_to_string(&roadmap).unwrap());
    store.reconcile_tree(&tree).unwrap();
    // Give r1 a detail path. (The frozen Store::detail_path errors on a NULL
    // column instead of returning None — see frozen_change_requests — so the
    // orchestration tests need a non-NULL value. This also exercises the
    // prompt's detail-pointer section.)
    store
        .set_detail_path("r1", "work/roadmap-details/r1.md")
        .unwrap();

    // Config: dispatch defaults under the tempdir; herdr resolved via PATH.
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let cfg = Config {
        path: roadmap.clone(),
        herdr_bin: "herdr".into(),
        obsidian_bin: bin_dir.join("obsidian").to_string_lossy().into_owned(),
        dispatch: DispatchConfig {
            cwd,
            default_timeout_minutes: 1,
            ..Default::default()
        },
        ..Default::default()
    };

    // Offline gateway: stub obsidian binary, never the real app.
    let gateway = Gateway::new(&cfg.obsidian_bin, "vault", &roadmap).unwrap();

    Env {
        _tmp: tmp,
        cfg,
        paths,
        store: Mutex::new(store),
        gateway,
        roadmap,
        bin_dir,
    }
}

fn tree_of(env: &Env) -> roadboard::model::Tree {
    roadboard::parser::parse(&std::fs::read_to_string(&env.roadmap).unwrap())
}

#[test]
fn coordinator_handoff_creates_new_pane_before_mark_and_never_prompts_old() {
    let _lock = ENV_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
    let mut guard = EnvGuard::new();
    let env = setup();
    guard.prepend_path(&env.bin_dir);
    let root = env._tmp.path().join("projects");
    std::fs::create_dir_all(root.join("alpha")).unwrap();
    let hp = env.bin_dir.join("hp");
    let opened = env._tmp.path().join("opened");
    write_exec(
        &hp,
        &format!(
            r#"#!/bin/sh
[ "$3 $4 $5 $6" = 'open alpha --new --tab' ] || exit 1
touch '{}'
echo 'opened `alpha` in workspace ws (pane new)'
"#,
            opened.display()
        ),
    );
    let log = env._tmp.path().join("handoff.log");
    let herdr_bin = env.bin_dir.join("handoff-herdr");
    write_exec(
        &herdr_bin,
        &format!(
            r#"#!/bin/sh
if [ "$1 $2" = 'pane list' ]; then
  if [ -f '{opened}' ]; then
    printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"new","workspace_id":"ws","cwd":"{cwd}","agent":"claude","agent_status":"idle","agent_session":{{"value":"new-session"}}}}]}}}}'
  else printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"old","workspace_id":"ws","agent":"claude","agent_status":"working","agent_session":{{"value":"old-session"}}}}]}}}}'; fi
elif [ "$1 $2 $3" = 'agent prompt new' ]; then
  printf '%s\n' "$4" > '{log}'
  printf '%s\n' '{{"result":{{}}}}'
else exit 1; fi
"#,
            opened = opened.display(),
            cwd = root.join("alpha").display(),
            log = log.display()
        ),
    );
    guard.set("HERDR_PROJECTS_ROOT", root.to_str().unwrap());
    guard.set("HERDR_PROJECTS_BIN", hp.to_str().unwrap());
    let herdr = HerdrCli::new(herdr_bin.to_string_lossy());
    let tree = tree_of(&env);
    assert_eq!(
        dispatcher(&env, &herdr)
            .handoff_to_coordinator(&tree, "r1", "alpha", Some("one-shot note"), None)
            .unwrap(),
        "new"
    );
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("one-shot note")
    );
    assert_eq!(
        tree_of(&env).find("r1").unwrap().node.mark,
        Some(roadboard::model::Mark::Started)
    );
    let comments = env.store.lock().unwrap().list_comments("r1").unwrap();
    assert!(
        comments
            .iter()
            .any(|c| c.body.contains("new") && c.body.contains("alpha"))
    );

    let handoff = env
        .store
        .lock()
        .unwrap()
        .latest_coordinator_handoff("r1")
        .unwrap()
        .unwrap();
    assert_eq!(handoff.project, "alpha");
    assert_eq!(handoff.pane_id, "new");
    assert_eq!(handoff.session_id.as_deref(), Some("new-session"));
    assert!(handoff.machine.is_none());
    assert!(
        env.store
            .lock()
            .unwrap()
            .list_runs("r1")
            .unwrap()
            .is_empty()
    );

    // Delivery still has a durable jump target when the mark CAS subsequently fails.
    std::fs::remove_file(&opened).unwrap();
    let before_cas = std::fs::read_to_string(&env.roadmap).unwrap();
    let error = dispatcher(&env, &herdr)
        .handoff_to_coordinator(&tree, "r1", "alpha", None, None)
        .unwrap_err();
    assert!(error.to_string().contains("link saved"), "{error}");
    assert_eq!(std::fs::read_to_string(&env.roadmap).unwrap(), before_cas);
    let after_cas = env
        .store
        .lock()
        .unwrap()
        .latest_coordinator_handoff("r1")
        .unwrap()
        .unwrap();
    assert!(after_cas.id > handoff.id);
    let comments = env.store.lock().unwrap().list_comments("r1").unwrap();

    // A failed fresh launch must leave the task and its audit log untouched.
    write_exec(&hp, "#!/bin/sh\nexit 1\n");
    let before = std::fs::read_to_string(&env.roadmap).unwrap();
    assert!(
        dispatcher(&env, &herdr)
            .handoff_to_coordinator(&tree_of(&env), "r1", "alpha", None, None)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&env.roadmap).unwrap(), before);
    assert_eq!(
        env.store
            .lock()
            .unwrap()
            .latest_coordinator_handoff("r1")
            .unwrap()
            .unwrap()
            .id,
        after_cas.id
    );
    assert_eq!(
        env.store.lock().unwrap().list_comments("r1").unwrap().len(),
        comments.len()
    );
}

fn dispatcher<'e>(env: &'e Env, herdr: &'e HerdrCli) -> Dispatcher<'e> {
    Dispatcher {
        cfg: &env.cfg,
        paths: &env.paths,
        herdr,
        gateway: &env.gateway,
        store: &env.store,
        catalog: None,
        ssh: None,
    }
}

/// Parse the stub's argv log into per-invocation arg vectors.
fn read_invocations(log: &Path) -> Vec<Vec<String>> {
    use base64::Engine;
    let text = std::fs::read_to_string(log).unwrap();
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for line in text.lines() {
        if line == "---" {
            out.push(std::mem::take(&mut cur));
        } else {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(line.trim())
                .unwrap();
            cur.push(String::from_utf8(decoded).unwrap());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn stage_manual(name: &str) -> Stage {
    Stage {
        name: name.into(),
        trigger: Trigger::Manual,
        system_prompt_file: None,
        require_children_done: false,
        on_success: "?".into(),
        on_fail: "!".into(),
        harness: None,
        timeout_minutes: None,
    }
}

// ---------------------------------------------------------------------------
// Validation branches — no herdr involved.
// ---------------------------------------------------------------------------

#[test]
fn rejects_unknown_node() {
    let env = setup();
    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let err = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r999", None, None, None, false, None, None)
        .unwrap_err();
    assert!(matches!(err, RoadError::NotFound(_)), "{err}");
}

#[test]
fn rejects_group_node() {
    let env = setup();
    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let err = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r2", None, None, None, false, None, None)
        .unwrap_err();
    assert!(
        matches!(err, RoadError::Dispatch(ref m) if m.contains("group")),
        "{err}"
    );
}

#[test]
fn rejects_open_children_when_required() {
    let env = setup();
    let mut stage = stage_manual("impl");
    stage.require_children_done = true;
    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let err = dispatcher(&env, &herdr)
        .dispatch(
            &tree_of(&env),
            "r1",
            Some(&stage),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err, RoadError::Dispatch(ref m) if m.contains("unfinished")),
        "{err}"
    );
}

#[test]
fn rejects_when_open_run_exists() {
    let env = setup();
    // Seed an open run directly (FK satisfied: r1 is registered).
    env.store
        .lock()
        .unwrap()
        .create_run(
            "r1",
            "run",
            "claude",
            "/tmp",
            "[]",
            "snapshot",
            None,
            None,
            None,
            Some(60_000),
            None,
            None,
            None,
        )
        .unwrap();
    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let err = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap_err();
    assert!(
        matches!(err, RoadError::Dispatch(ref m) if m.contains("already has an open run")),
        "{err}"
    );
}

// ---------------------------------------------------------------------------
// Full orchestration against the stub herdr (serialized: process-global state).
// ---------------------------------------------------------------------------

#[test]
fn happy_path_dispatches_with_stub_herdr() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();

    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());

    // Stage with a real system-prompt file.
    let sys_file_src = env._tmp.path().join("stage-sys.md");
    std::fs::write(&sys_file_src, "STAGE SYSTEM PROMPT").unwrap();
    let mut stage = stage_manual("impl");
    stage.system_prompt_file = Some(sys_file_src);

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(
            &tree_of(&env),
            "r1",
            Some(&stage),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
    assert!(run_id > 0);

    let inv = read_invocations(&log);
    // cwd-match pane list (global), workspace list, scoped pane list, tab
    // create (independent tab), agent start, prompt.
    assert_eq!(inv.len(), 6, "unexpected argv: {inv:?}");

    // 1. global pane list to match a workspace by the resolved cwd.
    assert_eq!(inv[0], vec!["pane", "list"]);

    // 2. workspace list (resolving the focused workspace).
    assert_eq!(inv[1], vec!["workspace", "list"]);

    // 3. pane list scoped to the resolved workspace.
    assert_eq!(inv[2], vec!["pane", "list", "--workspace", "ws1"]);

    // 4. an INDEPENDENT tab: workspace + label + cwd + ROADBOARD_* env, created
    //    in the background. (env pair order is from a HashMap → membership only.)
    let tab = &inv[3];
    assert_eq!(tab[0], "tab");
    assert_eq!(tab[1], "create");
    assert_eq!(tab[2], "--workspace");
    assert_eq!(tab[3], "ws1");
    assert!(
        tab.windows(2).any(|w| w == ["--label", "road-1"]),
        "{tab:?}"
    );
    let cwd_idx = tab.iter().position(|a| a == "--cwd").unwrap();
    assert_eq!(tab[cwd_idx + 1], env.cfg.dispatch.cwd.to_string_lossy());
    let envs: Vec<&str> = tab
        .iter()
        .filter(|a| a.starts_with("ROADBOARD_"))
        .map(String::as_str)
        .collect();
    assert!(envs.contains(&"ROADBOARD_NODE_ID=r1"), "{envs:?}");
    assert!(
        envs.iter().any(|e| e.starts_with("ROADBOARD_RUN_ID=")),
        "{envs:?}"
    );
    assert!(
        envs.iter().any(|e| e.starts_with("ROADBOARD_SOCKET=")),
        "{envs:?}"
    );
    assert_eq!(tab.last().map(String::as_str), Some("--no-focus"));
    // The caller's working tab is never split or renamed.
    assert!(
        !inv.iter()
            .any(|a| a.first().map(String::as_str) == Some("pane")
                && a.get(1).map(String::as_str) == Some("split"))
    );
    assert!(
        !inv.iter()
            .any(|a| a.first().map(String::as_str) == Some("pane")
                && a.get(1).map(String::as_str) == Some("rename"))
    );

    // 5. agent start with the system-prompt snapshot file.
    let start = &inv[4];
    assert_eq!(start[0], "agent");
    assert_eq!(start[1], "start");
    assert_eq!(start[2], "road-1");
    assert!(start.contains(&"--kind".to_string()));
    assert!(start.contains(&"claude".to_string()));
    let asp = start
        .iter()
        .position(|a| a == "--append-system-prompt-file")
        .unwrap();
    let sys_snapshot = PathBuf::from(&start[asp + 1]);
    assert!(
        sys_snapshot.to_string_lossy().contains("prompts/run-"),
        "{sys_snapshot:?}"
    );
    let sys_text = std::fs::read_to_string(&sys_snapshot).unwrap();
    assert!(sys_text.starts_with("STAGE SYSTEM PROMPT"));
    assert!(
        sys_text.contains("## roadboard protocol"),
        "system snapshot carries the protocol trailer"
    );

    // 6. agent prompt with the fully assembled text.
    let prompt_call = &inv[5];
    assert_eq!(prompt_call[0], "agent");
    assert_eq!(prompt_call[1], "prompt");
    assert_eq!(prompt_call[2], "p2");
    let text = &prompt_call[3];
    assert!(text.starts_with("Work chain: Chain A > parent group"));
    assert!(text.contains("Task: do the thing (r1)"));
    // No detail file on disk → no ## Description and no file-path pointer.
    assert!(!text.contains("## Description"));
    assert!(!text.contains("First read the task detail note"));
    assert!(!text.contains("roadmap-details/"));
    assert!(text.contains("Unfinished sub-tasks (treat as an acceptance checklist):"));
    assert!(text.contains("- [ ] open child"));
    assert!(!text.contains("done child"));
    assert!(!text.contains("cancelled child"));
    assert!(text.contains("Stage: impl"));
    // Closeout reminder sits at the end of the user prompt; the full protocol
    // trailer is in the system snapshot file.
    assert!(text.contains("(When the task goal is met"));
    assert!(
        std::fs::read_to_string(&sys_snapshot)
            .unwrap()
            .contains("## roadboard protocol")
    );
    assert!(prompt_call.contains(&"--wait".to_string()));
    assert!(prompt_call.contains(&"--timeout".to_string()));

    // Run row: prompt snapshot persisted, pane attached, session captured.
    let row = env.store.lock().unwrap().open_run("r1").unwrap().unwrap();
    assert_eq!(row.id, run_id);
    assert_eq!(row.pane_id.as_deref(), Some("p2"));
    assert_eq!(row.pane_label.as_deref(), Some("road-1"));
    assert_eq!(
        row.session_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(row.prompt_snapshot, *text);
    assert_eq!(row.status, "running");
}

#[test]
fn reuses_existing_road_pane() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();

    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    // pane list reports a live pane p9. It is reused ONLY because a prior run
    // for r1 recorded pane_id=p9 — a title match alone must never qualify
    // (that was the road-1/road-10 collision).
    env_guard.set("STUB_PANE_TITLE", "road-1");
    // The historical pane still lives in the node's BOUND cwd (not drifted), so
    // reuse is valid under the bare-shell cwd guard.
    env_guard.set("STUB_PANE_CWD", &env.cfg.dispatch.cwd.to_string_lossy());
    {
        // Closed historical run that captured pane p9 for r1.
        env.store
            .lock()
            .unwrap()
            .create_run(
                "r1",
                "run",
                "claude",
                "/tmp",
                "{}",
                "old prompt",
                None,
                None,
                Some("ws1"),
                Some(60_000),
                None,
                None,
                None,
            )
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .attach_pane(1, "p9", "road-1", None)
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .finish_run(1, "done", Some("ok"), None)
            .unwrap();
    }

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let inv = read_invocations(&log);
    // p9 lives in the BOUND cwd, so the global cwd-match pane list resolves the
    // workspace directly (no separate workspace list): global list, scoped list,
    // start, prompt — no tab create/split/rename.
    assert_eq!(inv.len(), 4, "{inv:?}");
    assert_eq!(inv[0], vec!["pane", "list"]);
    assert_eq!(inv[1][0..2], ["pane", "list"]);
    assert_eq!(inv[2][0..3], ["agent", "start", "road-1-2"]);
    let pane_idx = inv[2].iter().position(|a| a == "--pane").unwrap();
    assert_eq!(inv[2][pane_idx + 1], "p9");
    assert_eq!(inv[3][0..3], ["agent", "prompt", "p9"]);

    let row = env.store.lock().unwrap().open_run("r1").unwrap().unwrap();
    assert_eq!(row.id, run_id);
    assert_eq!(row.pane_id.as_deref(), Some("p9"));
}

#[test]
fn continues_idle_agent_pane_without_restarting_agent() {
    // Regression for real herdr `agent_pane_busy: ... not an available shell`:
    // a live reused pane that already hosts our idle agent is continued with
    // another `agent prompt` — we must NOT call `agent start` on it.
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    env_guard.set("STUB_PANE_TITLE", "road-1");
    // The historical pane still lives in the node's BOUND cwd (not drifted), so
    // reuse is valid under the bare-shell cwd guard.
    env_guard.set("STUB_PANE_CWD", &env.cfg.dispatch.cwd.to_string_lossy());
    env_guard.set("STUB_PANE_AGENT", "claude");
    env_guard.set("STUB_PANE_STATUS", "idle");
    {
        env.store
            .lock()
            .unwrap()
            .create_run(
                "r1",
                "run",
                "claude",
                "/tmp",
                "{}",
                "old",
                None,
                None,
                Some("ws1"),
                Some(60_000),
                None,
                None,
                None,
            )
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .attach_pane(1, "p9", "road-1", None)
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .finish_run(1, "done", Some("ok"), None)
            .unwrap();
    }

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let inv = read_invocations(&log);
    let starts = inv
        .iter()
        .filter(|a| {
            a.first().map(String::as_str) == Some("agent")
                && a.get(1).map(String::as_str) == Some("start")
        })
        .count();
    assert_eq!(
        starts, 0,
        "must not restart an agent already on the pane: {inv:?}"
    );
    let prompt = inv
        .iter()
        .find(|a| {
            a.first().map(String::as_str) == Some("agent")
                && a.get(1).map(String::as_str) == Some("prompt")
        })
        .expect("must send a prompt to the idle pane");
    assert_eq!(prompt[2], "p9");

    // New run attaches to the same pane and captures the pane's live session.
    let row = env.store.lock().unwrap().open_run("r1").unwrap().unwrap();
    assert_eq!(row.id, run_id);
    assert_eq!(row.pane_id.as_deref(), Some("p9"));
    assert_eq!(
        row.session_id.as_deref(),
        Some("22222222-3333-4444-5555-666666666666")
    );
}

#[test]
fn drifted_bare_shell_pane_is_not_reused_fresh_tab_opens_in_bound_cwd() {
    // A previously-used pane that survives as a BARE shell may have been left
    // in another directory (the agent's last command, or a human `cd`). Starting
    // a fresh agent there would silently run in the wrong cwd. Reuse must be
    // abandoned and a new tab opened in the bound cwd instead.
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv-drift.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    env_guard.set("STUB_PANE_TITLE", "road-1");
    // p9 is a bare shell (no STUB_PANE_AGENT) that drifted to /tmp.
    env_guard.set("STUB_PANE_CWD", "/tmp");
    {
        env.store
            .lock()
            .unwrap()
            .create_run(
                "r1",
                "run",
                "claude",
                "/tmp",
                "{}",
                "old prompt",
                None,
                None,
                Some("ws1"),
                Some(60_000),
                None,
                None,
                None,
            )
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .attach_pane(1, "p9", "road-1", None)
            .unwrap();
        env.store
            .lock()
            .unwrap()
            .finish_run(1, "done", Some("ok"), None)
            .unwrap();
    }

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let inv = read_invocations(&log);
    assert!(
        inv.iter().any(|a| a[0..2] == ["tab", "create"]),
        "a drifted pane must be replaced by a fresh tab: {inv:?}"
    );
    // The new agent starts on the freshly created p2, never on drifted p9.
    let start = inv
        .iter()
        .find(|a| a[0..2] == ["agent", "start"])
        .expect("agent start expected");
    let pane_idx = start.iter().position(|a| a == "--pane").unwrap();
    assert_eq!(
        start[pane_idx + 1],
        "p2",
        "agent must start in the new tab: {start:?}"
    );
    assert!(
        !inv.iter()
            .any(|a| a.len() > 3 && a[0..2] == ["agent", "start"] && a.contains(&"p9".to_string())),
        "must not start an agent in the drifted pane: {inv:?}"
    );
    let row = env.store.lock().unwrap().open_run("r1").unwrap().unwrap();
    assert_eq!(row.id, run_id);
    assert_eq!(row.pane_id.as_deref(), Some("p2"));
}

#[test]
fn does_not_reuse_other_nodes_pane_by_title() {
    // Regression: dispatching r1 must not adopt a pane merely titled road-10.
    // With no stored pane for r1 it splits a fresh pane even if the live list
    // contains a road-1* titled pane.
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv2.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    // A live pane whose title would have substring-collided under the old rule.
    env_guard.set("STUB_PANE_TITLE", "road-10");

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let inv = read_invocations(&log);
    // No stored pane for r1 → it gets its own tab (p9/road-10 is never adopted
    // by title); a pane split of the caller's tab must not happen.
    assert!(
        inv.iter().any(|a| a[0..2] == ["tab", "create"]),
        "expected a tab create: {inv:?}"
    );
    assert!(
        !inv.iter().any(|a| a[0..2] == ["pane", "split"]),
        "must not split the working tab: {inv:?}"
    );
}

#[test]
fn blocked_state_records_system_comment() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();

    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    env_guard.set("STUB_PROMPT_STATE", "blocked");

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let comments = env.store.lock().unwrap().list_comments("r1").unwrap();
    assert!(
        comments
            .iter()
            .any(|c| c.author == "system" && c.body.contains("blocked")),
        "{comments:?}"
    );
    // The run stays open for a human to take over.
    let row = env.store.lock().unwrap().open_run("r1").unwrap().unwrap();
    assert_eq!(row.id, run_id);
}

#[test]
fn wait_error_marks_run_lost() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();

    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    env_guard.set("STUB_PROMPT_ERROR", "1");

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let run_id = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .unwrap();

    let runs = env.store.lock().unwrap().list_runs("r1").unwrap();
    let row = runs.iter().find(|r| r.id == run_id).unwrap();
    assert_eq!(row.status, "lost");
    assert_eq!(row.outcome.as_deref(), Some("timeout"));
    let comments = env.store.lock().unwrap().list_comments("r1").unwrap();
    assert!(
        comments
            .iter()
            .any(|c| c.author == "system" && c.body.contains("wait ended")),
        "{comments:?}"
    );
}

#[test]
fn agent_start_failure_cancels_run_instead_of_leaking_open_run() {
    // Regression: agent_name_taken (or any launch error) used to leave a row
    // open, which wedged the node against every future dispatch. The run must
    // be cancelled and the node left retryable.
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    env_guard.set("STUB_START_ERROR", "1");

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let err = dispatcher(&env, &herdr)
        .dispatch(&tree_of(&env), "r1", None, None, None, false, None, None)
        .expect_err("agent_start error must propagate");
    assert!(err.to_string().contains("agent_name_taken"), "{err}");

    // No open run remains — the node can be dispatched again immediately.
    assert!(env.store.lock().unwrap().open_run("r1").unwrap().is_none());
    // The row is retained as an audit trail, marked cancelled.
    let runs = env.store.lock().unwrap().list_runs("r1").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "cancelled");
    assert_eq!(runs[0].outcome.as_deref(), Some("cancelled"));
}

#[test]
fn inlines_description_section_and_operator_note_without_file_path() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());

    // A real detail note next to the roadmap; only its ## Description is sent.
    let detail_dir = env.roadmap.parent().unwrap().join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(
        detail_dir.join("r1.md"),
        "---\nid: r1\n---\n# r1\n\n## Notes\nsecret other section\n\n## Description\nDo the first thing.\nThen verify it.\n\n## Followups\nmust not appear\n",
    )
    .unwrap();

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    dispatcher(&env, &herdr)
        .dispatch(
            &tree_of(&env),
            "r1",
            None,
            None,
            None,
            false,
            Some("only touch src/foo.rs"),
            None,
        )
        .unwrap();

    let inv = read_invocations(&log);
    let prompt_call = inv
        .iter()
        .find(|a| {
            a.first().map(String::as_str) == Some("agent")
                && a.get(1).map(String::as_str) == Some("prompt")
        })
        .unwrap();
    let text = &prompt_call[3];

    // The description section body is inlined verbatim under its heading.
    assert!(
        text.contains("## Description\nDo the first thing.\nThen verify it."),
        "{text}"
    );
    // Other sections never leave the file.
    assert!(!text.contains("secret other section"), "{text}");
    assert!(!text.contains("must not appear"), "{text}");
    // The file pointer is gone — no path leaks.
    assert!(!text.contains("First read the task detail note"), "{text}");
    assert!(!text.contains("roadmap-details/"), "{text}");
    // Operator note is present, placed after Stage/checklist context.
    assert!(
        text.contains("## Operator note\nonly touch src/foo.rs"),
        "{text}"
    );
    // Note still precedes the closeout reminder.
    let i_note = text.find("## Operator note").unwrap();
    let i_close = text.find("(When the task goal is met").unwrap();
    assert!(i_note < i_close);
}

#[test]
fn preview_builds_prompt_without_creating_a_run_or_touching_herdr() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    let detail_dir = env.roadmap.parent().unwrap().join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(detail_dir.join("r1.md"), "## Description\npreview body\n").unwrap();

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    let (prompt, _sys) = dispatcher(&env, &herdr)
        .preview_prompt(&tree_of(&env), "r1", None, Some("scoped note"))
        .unwrap();
    assert!(prompt.contains("## Description\npreview body"));
    assert!(prompt.contains("## Operator note\nscoped note"));
    // No run persisted and no herdr invocation (the stub log is never created).
    assert!(
        env.store
            .lock()
            .unwrap()
            .list_runs("r1")
            .unwrap()
            .is_empty()
    );
    assert!(
        !log.exists(),
        "herdr must not be called (stub log {log:?} absent)"
    );
}

#[test]
fn bound_workspace_beats_the_clients_current_workspace() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut env_guard = EnvGuard::new();
    let env = setup();
    env_guard.prepend_path(&env.bin_dir);
    let log = env._tmp.path().join("herdr-argv.log");
    env_guard.set("STUB_LOG", &log.to_string_lossy());
    // The note pins ws1 even though the caller reports being in wsZZ.
    let detail_dir = env.roadmap.parent().unwrap().join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(
        detail_dir.join("r1.md"),
        "---\nid: r1\nworkspace: ws1\n---\n",
    )
    .unwrap();

    let herdr = HerdrCli {
        bin: "herdr".into(),
        socket: None,
        machine: None,
    };
    dispatcher(&env, &herdr)
        .dispatch(
            &tree_of(&env),
            "r1",
            None,
            Some("wsZZ"),
            None,
            false,
            None,
            None,
        )
        .unwrap();

    let inv = read_invocations(&log);
    assert!(
        inv.iter()
            .any(|a| a == &vec!["pane", "list", "--workspace", "ws1"]),
        "{inv:?}"
    );
    assert!(
        !inv.iter().any(|a| a.iter().any(|x| x == "wsZZ")),
        "client ws must be ignored: {inv:?}"
    );
}

// ---------------------------------------------------------------------------
// Remote dispatch (stub herdr machine verbs + fake ssh executing remote
// scripts locally against a temp "remote HOME"). Serialized via ENV_MUTEX.
// ---------------------------------------------------------------------------

struct RemoteEnv {
    env: Env,
    state_dir: PathBuf,
    remote_home: PathBuf,
    remote_repo: PathBuf,
}

fn setup_remote() -> RemoteEnv {
    let env = setup();
    // Fake ssh on PATH (the stub herdr stays first via prepend_path in the
    // caller; ssh resolution does not care about ordering).
    write_exec(&env.bin_dir.join("ssh"), FAKE_SSH);
    let state_dir = env._tmp.path().join("mstate");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("machine-list.json"),
        r#"[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","label":"fakebox","target":"fakebox","session":"default","enabled":true}]"#,
    )
    .unwrap();
    let remote_home = env._tmp.path().join("remote-home");
    let remote_repo = remote_home.join("repo");
    std::fs::create_dir_all(&remote_repo).unwrap();
    RemoteEnv {
        env,
        state_dir,
        remote_home,
        remote_repo,
    }
}

/// Bind r1 to the remote machine + remote repo via its detail frontmatter.
fn bind_r1_remote(re: &RemoteEnv) {
    let detail_dir = re.env.roadmap.parent().unwrap().join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(
        detail_dir.join("r1.md"),
        format!(
            "---\nid: r1\nmachine: fakebox\ncwd: {}\n---\n",
            re.remote_repo.to_string_lossy()
        ),
    )
    .unwrap();
}

fn remote_dispatcher<'e>(
    env: &'e Env,
    herdr: &'e HerdrCli,
    catalog: &'e MachineCatalog,
    ssh: &'e SshBridge,
) -> Dispatcher<'e> {
    Dispatcher {
        cfg: &env.cfg,
        paths: &env.paths,
        herdr,
        gateway: &env.gateway,
        store: &env.store,
        catalog: Some(catalog),
        ssh: Some(ssh),
    }
}

#[test]
fn remote_dispatch_happy_path_provisions_stages_and_marks_run() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    let log = re.env._tmp.path().join("herdr-argv.log");
    g.set("STUB_LOG", &log.to_string_lossy());
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    g.set("ROADBOARD_REMOTE_POLL_MS", "5");
    bind_r1_remote(&re);

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let run_id = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect("remote dispatch");
    assert!(run_id > 0);

    // Run row is machine-scoped with a token + remote base.
    let row = re
        .env
        .store
        .lock()
        .unwrap()
        .get_run(run_id)
        .unwrap()
        .expect("run row");
    assert_eq!(row.machine.as_deref(), Some("fakebox"));
    assert_eq!(row.report_token.as_deref().map(str::len), Some(32));
    assert!(row.remote_base.is_some());
    // Pane identity is scoped to the REMOTE server (stub ids rpN).
    assert_eq!(
        re.env
            .store
            .lock()
            .unwrap()
            .last_pane_id("r1", Some("fakebox"))
            .unwrap()
            .as_deref(),
        Some("rp1")
    );
    // A local pane lookup must NOT find the remote pane id (per-server ids).
    assert_eq!(
        re.env
            .store
            .lock()
            .unwrap()
            .last_pane_id("r1", None)
            .unwrap(),
        None
    );
    // The stub agent settles idle: the run stays OPEN (the agent later reports
    // done through the spool, not via a local socket).
    assert!(
        re.env
            .store
            .lock()
            .unwrap()
            .open_run("r1")
            .unwrap()
            .is_some()
    );

    // Shim provisioned on the "remote" host, spool + staged system prompt exist.
    let base = re.remote_home.join(".local/state/roadboard");
    assert!(base.join("bin/roadboard").exists(), "shim bin missing");
    assert!(base.join("spool/r1").is_dir(), "node spool missing");

    // Forwarded verbs ride the global --machine prefix; prompt is NEVER --wait.
    let inv = read_invocations(&log);
    assert!(
        inv.iter()
            .any(|a| a.iter().take(2).eq(["--machine", "fakebox"])),
        "expected a --machine fakebox-prefixed call: {inv:?}"
    );
    assert!(
        !inv.iter().any(|a| a.iter().any(|x| x == "--wait")),
        "remote prompt must not block with --wait: {inv:?}"
    );
    // create_tab (after the prefix) carried the spool/token env, never a socket.
    let tab = inv
        .iter()
        .find(|a| {
            a.iter()
                .zip(a.iter().skip(1))
                .any(|(x, y)| x == "tab" && y == "create")
        })
        .expect("tab create invocation");
    assert!(
        tab.iter().any(|e| e.starts_with("ROADBOARD_SPOOL=")),
        "{tab:?}"
    );
    assert!(
        tab.iter().any(|e| e.starts_with("ROADBOARD_TOKEN=")),
        "{tab:?}"
    );
    assert!(
        !tab.iter().any(|e| e.starts_with("ROADBOARD_SOCKET=")),
        "no local socket on remote: {tab:?}"
    );
}

/// A reap `gc` landing after prepare_run removes the per-node staged subtree;
/// ensure_staged_file must re-stage the system-prompt snapshot immediately
/// before the harness reads `--append-system-prompt-file`. The spool dir
/// self-heals through the shim; this file has no such fallback.
#[test]
fn remote_dispatch_restages_the_prompt_snapshot_when_a_gc_removed_it() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    let log = re.env._tmp.path().join("herdr-argv.log");
    g.set("STUB_LOG", &log.to_string_lossy());
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    g.set("ROADBOARD_REMOTE_POLL_MS", "5");
    // Delete the staged subtree on the first post-prepare remote herdr call.
    g.set("STUB_GC_STAGED", "1");
    bind_r1_remote(&re);

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect("remote dispatch survives the gc hole and re-stages");

    // The exact path handed to the harness must exist on "the remote host" and
    // carry the real system prompt, not a dangling gc'd path.
    let inv = read_invocations(&log);
    let start = inv
        .iter()
        .find(|a| {
            a.iter()
                .zip(a.iter().skip(1))
                .any(|(x, y)| x == "agent" && y == "start")
        })
        .expect("agent start invocation");
    let asp = start
        .iter()
        .position(|a| a == "--append-system-prompt-file")
        .expect("harness must still be pointed at a staged snapshot");
    let staged = PathBuf::from(&start[asp + 1]);
    let text = std::fs::read_to_string(&staged)
        .expect("ensure_staged_file must have restored the gc'd snapshot");
    assert!(text.contains("## roadboard protocol"), "{text:?}");
}

#[test]
fn remote_dispatch_rejects_unreachable_machine_before_creating_run() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    g.set("STUB_MACHINE_OFFLINE", "1");
    bind_r1_remote(&re);

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let err = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect_err("offline machine must fail");
    assert!(err.to_string().contains("unreachable"), "{err}");
    // Fail-closed: nothing provisioned, no run, no endpoint.
    assert!(
        !re.remote_home
            .join(".local/state/roadboard/bin/roadboard")
            .exists()
    );
    assert!(
        re.env
            .store
            .lock()
            .unwrap()
            .open_remote_runs()
            .unwrap()
            .is_empty()
    );
    assert!(
        re.env
            .store
            .lock()
            .unwrap()
            .active_endpoints()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn remote_dispatch_unknown_machine_is_rejected() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let err = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(
        &tree_of(&re.env),
        "r1",
        None,
        None,
        None,
        false,
        None,
        Some("ghost"),
    )
    .expect_err("unknown machine must fail");
    assert!(err.to_string().contains("no herdr machine"), "{err}");
}

#[test]
fn remote_dispatch_cwd_guard_closes_tab_and_cancels_run() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    g.set("STUB_FORCE_CWD", "/root");
    g.set("ROADBOARD_REMOTE_POLL_MS", "5");
    bind_r1_remote(&re);

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let err = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect_err("cwd-guard failure surfaces an error (the run is cancelled in-band)");
    assert!(err.to_string().contains("cwd guard"), "{err}");
    // The run created for the failed launch was cancelled, not left open.
    let run = re
        .env
        .store
        .lock()
        .unwrap()
        .list_runs("r1")
        .unwrap()
        .into_iter()
        .next()
        .expect("a cancelled run row exists");
    assert_eq!(run.status, "cancelled", "guard failure must cancel the run");
    // The rogue tab was closed via pane close.
    let panes = re.state_dir.join("panes");
    assert!(
        !panes.join("rp1").exists(),
        "tab must be closed after guard failure"
    );
}

#[test]
fn remote_dispatch_missing_remote_cwd_fails_after_provision() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    // Bind to a remote path that does NOT exist on the remote host.
    let detail_dir = re.env.roadmap.parent().unwrap().join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(
        detail_dir.join("r1.md"),
        format!(
            "---\nid: r1\nmachine: fakebox\ncwd: {}/nope\n---\n",
            re.remote_home.to_string_lossy()
        ),
    )
    .unwrap();

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let err = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect_err("missing remote cwd must fail");
    assert!(
        err.to_string().contains("remote cwd does not exist"),
        "{err}"
    );
    // Provisioning happened (shim present) but no run/endpoint was created.
    assert!(
        re.remote_home
            .join(".local/state/roadboard/bin/roadboard")
            .exists()
    );
    assert!(
        re.env
            .store
            .lock()
            .unwrap()
            .open_remote_runs()
            .unwrap()
            .is_empty()
    );
    assert!(
        re.env
            .store
            .lock()
            .unwrap()
            .active_endpoints()
            .unwrap()
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Human-final mark protection (D4) and remote pane-gone settle semantics (R2).
// ---------------------------------------------------------------------------

/// A human's final verdict (`x`/done, `-`/cancelled) is authoritative: an
/// agent's late `done` must close the run for lifecycle/reap purposes but must
/// NOT rewrite the roadmap mark and resurrect a finalized/soft-deleted node.
#[test]
fn agent_done_closes_run_but_leaves_a_human_finalized_mark_untouched() {
    for final_mark in ['x', '-'] {
        let env = setup();
        let herdr = HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        };
        // Put r1 into the human-final state on disk and reconcile the registry.
        let text = std::fs::read_to_string(&env.roadmap).unwrap();
        let text = text.replacen(
            "- [ ] do the thing",
            &format!("- [{final_mark}] do the thing"),
            1,
        );
        std::fs::write(&env.roadmap, text).unwrap();
        let tree = tree_of(&env);
        env.store.lock().unwrap().reconcile_tree(&tree).unwrap();
        let run_id = env
            .store
            .lock()
            .unwrap()
            .create_run(
                "r1",
                "run",
                "claude",
                "/tmp",
                "[]",
                "snap",
                None,
                None,
                None,
                Some(60_000),
                None,
                None,
                None,
            )
            .unwrap();

        let outcome = dispatcher(&env, &herdr)
            .complete("r1", run_id, true, Some("late"), false)
            .expect("complete must succeed even on a human-final mark");
        assert_eq!(
            outcome,
            roadboard::dispatch::CompleteOutcome::LeftHumanFinal,
            "mark {final_mark}: expected LeftHumanFinal"
        );
        // The roadmap mark is untouched: no review/blocked marker introduced.
        let after = std::fs::read_to_string(&env.roadmap).unwrap();
        assert!(
            after.contains(&format!("- [{final_mark}] do the thing")),
            "human mark {final_mark} preserved"
        );
        assert!(!after.contains("- [?]"), "must not flip to review");
        assert!(!after.contains("- [!]"), "must not flip to blocked");
        // The run itself IS closed (done/ok), so lifecycle/reap can proceed.
        assert!(
            !env.store.lock().unwrap().run_is_open(run_id).unwrap(),
            "run must be closed"
        );
    }
}

/// R2 regression: when the remote pane cleanly disappears from reachable pane
/// lists (the tab was closed), the settle loop must mark the run `lost` (a
/// spooled done can still rescue it within 24h), not keep it open forever
/// waiting for a machine that is in fact perfectly reachable.
#[test]
fn remote_run_is_marked_lost_when_its_pane_vanishes_but_machine_stays_up() {
    let _m = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut g = EnvGuard::new();
    let re = setup_remote();
    g.prepend_path(&re.env.bin_dir);
    let log = re.env._tmp.path().join("herdr-argv.log");
    g.set("STUB_LOG", &log.to_string_lossy());
    g.set("STUB_STATE_DIR", &re.state_dir.to_string_lossy());
    g.set("HOME", &re.remote_home.to_string_lossy());
    g.set(
        "XDG_STATE_HOME",
        &re.remote_home
            .join(".local")
            .join("state")
            .to_string_lossy(),
    );
    g.set("ROADBOARD_REMOTE_POLL_MS", "5");
    // Launch performs two pane-list calls (reuse lookup + cwd guard); hide the
    // agent's persisted pane from the third call onward — i.e. during settle.
    g.set("STUB_HIDE_FROM_POLL", "3");
    bind_r1_remote(&re);

    let catalog = MachineCatalog::new("herdr".into());
    let ssh = SshBridge::new(re.env._tmp.path().join("ctl"));
    let run_id = remote_dispatcher(
        &re.env,
        &HerdrCli {
            bin: "herdr".into(),
            socket: None,
            machine: None,
        },
        &catalog,
        &ssh,
    )
    .dispatch(&tree_of(&re.env), "r1", None, None, None, false, None, None)
    .expect("remote dispatch");

    // Two consecutive clean misses → the run is marked lost with a note.
    let wait = std::time::Instant::now();
    loop {
        let open = re.env.store.lock().unwrap().run_is_open(run_id).unwrap();
        if !open {
            break;
        }
        assert!(wait.elapsed().as_secs() < 10, "pane-gone run never closed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let row = re
        .env
        .store
        .lock()
        .unwrap()
        .get_run(run_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.status, "lost",
        "a vanished pane on a reachable machine must become lost, not stay open"
    );
    let outcome: Option<String> = {
        let db = re.env.paths.db();
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row(
            "SELECT outcome FROM runs WHERE id=?1",
            rusqlite::params![run_id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(outcome.as_deref(), Some("timeout"));
}
