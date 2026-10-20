//! End-to-end test of the REMOTE report path against the REAL daemon:
//!
//!   shim appends a frame to the remote spool
//!     → daemon RemoteSupervisor drains over the fake ssh bridge
//!       → frame token/node validation + nonce dedup
//!         → loopback Comment/Done daemon arms
//!           → Obsidian gateway flips the mark in the vault file
//!
//! Plus G8 late-done: a run the daemon had marked `lost` is rescued when its
//! done frame drains within the 24h window.
//!
//! The remote host is a temp HOME on THIS Mac (fake ssh executes POSIX scripts
//! locally); no network, no real sshd, no real Obsidian. Env is process-global
//! and mutated here, so tests run serialized within the binary.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use roadboard::client::Client;
use roadboard::herdr_cli::MachineRec;
use roadboard::protocol::{NodeTarget, Request};
use roadboard::remote::{ReportTransport, SshBridge};

static ENV_MUTEX: Mutex<()> = Mutex::new(());

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_MUTEX.lock().unwrap_or_else(|p| p.into_inner())
}

const ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "ROADBOARD_REMOTE_TICK_MS",
    "STUB_MACHINE_LIST",
    "STUB_PANE_ALIVE",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        EnvGuard {
            saved: ENV_VARS.iter().map(|v| (*v, std::env::var_os(v))).collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            // SAFETY: restoring captured values while holding the env mutex.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

/// Fake ssh modelling real sshd: strip options + target, join the remote
/// command argv with spaces, re-parse via `sh -c` (production sends one
/// POSIX-single-quoted command string).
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

/// Stub herdr for the remote e2e: catalog is read from the file named in
/// `STUB_MACHINE_LIST`; status is a real reachable envelope; a forwarded
/// `--machine fakebox pane list` reports the seeded pane as alive (so boot
/// adoption keeps the open run) and an empty envelope otherwise.
const STUB_HERDR: &str = r#"#!/bin/bash
MACHINE=""
if [ "$1" = "--machine" ]; then MACHINE="$2"; shift 2; fi
if [ -z "$MACHINE" ] && [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  cat "$STUB_MACHINE_LIST"
  exit 0
fi
if [ -z "$MACHINE" ] && [ "$1" = "machine" ] && [ "$2" = "status" ]; then
  printf '%s\n' '[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","label":"fakebox","status":"reachable"}]'
  exit 0
fi
if [ "$MACHINE" = "fakebox" ] && [ "$1" = "pane" ]; then
  if [ "${STUB_PANE_ALIVE:-1}" = "1" ]; then
    printf '%s\n' '{"id":2,"result":{"panes":[{"pane_id":"rp1","workspace_id":"ws1","terminal_title":"road-1","cwd":"/repo","agent":"claude","agent_status":"idle","focused":true}]}}'
    exit 0
  fi
  printf '%s\n' '{"id":2,"result":{"panes":[]}}'
  exit 0
fi
if [ "$MACHINE" = "fakebox" ]; then
  printf '%s\n' '{"id":1,"result":{}}'
  exit 0
fi
echo '{"error":{"code":"unknown","message":"stub"}}'
exit 1
"#;

struct Scratch {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    socket: PathBuf,
    roadmap: PathBuf,
    remote_home: PathBuf,
    db: PathBuf,
}

fn setup() -> Scratch {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();

    // Vault.
    let work = root.join("vault").join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/roadmap.md"),
        work.join("roadmap.md"),
    )
    .unwrap();

    // Stub binaries: obsidian (offline gateway), herdr, ssh, pgrep.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_exec(
        &bin.join("obsidian"),
        r##"#!/usr/bin/env python3
import sys, json
if any(a.startswith("code=") for a in sys.argv[1:]):
    print("=> " + json.dumps({"ok": True, "via": "stub"}))
"##,
    );
    let machine_json = root.join("machines.json");
    std::fs::write(
        &machine_json,
        r#"[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","label":"fakebox","target":"fakebox","session":"default","enabled":true}]"#,
    )
    .unwrap();
    write_exec(&bin.join("herdr"), STUB_HERDR);
    write_exec(&bin.join("ssh"), FAKE_SSH);
    let stub_bin = root.join("stub-bin");
    std::fs::create_dir_all(&stub_bin).unwrap();
    write_exec(&stub_bin.join("pgrep"), "#!/bin/sh\nexit 1\n");

    // Remote host dirs.
    let remote_home = root.join("remote-home");
    std::fs::create_dir_all(remote_home.join("repo")).unwrap();
    let remote_state = remote_home.join(".local").join("state");
    std::fs::create_dir_all(&remote_state).unwrap();

    // Config + env.
    let cfg_dir = root.join("config").join("roadboard");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "vault_name = \"obsidian\"\npath = \"{}\"\nobsidian_bin = \"{}\"\nherdr_bin = \"{}\"\n",
            work.join("roadmap.md").display(),
            bin.join("obsidian").display(),
            bin.join("herdr").display(),
        ),
    )
    .unwrap();

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = stub_bin.clone().into_os_string();
    new_path.push(":");
    new_path.push(&bin);
    new_path.push(":");
    new_path.push(old_path);
    // SAFETY: serialized by ENV_MUTEX.
    unsafe {
        std::env::set_var("PATH", &new_path);
        std::env::set_var("HOME", &remote_home);
        std::env::set_var("XDG_DATA_HOME", root.join("data"));
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("XDG_STATE_HOME", &remote_state);
        std::env::set_var("ROADBOARD_REMOTE_TICK_MS", "20");
        std::env::set_var("STUB_MACHINE_LIST", &machine_json);
    }

    std::thread::spawn(|| {
        let _ = roadboard::daemon::run();
    });

    Scratch {
        socket: root.join("data").join("roadboard").join("roadboard.sock"),
        roadmap: work.join("roadmap.md"),
        remote_home,
        db: root.join("data").join("roadboard").join("roadboard.db"),
        root,
        _tmp: tmp,
    }
}

fn connect(socket: &Path) -> Client {
    for _ in 0..100 {
        if let Ok(c) = Client::connect(socket) {
            return c;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("daemon socket never appeared: {}", socket.display());
}

/// Poll `f` until it holds or time out.
fn wait_until<F: FnMut() -> bool>(mut f: F, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if f() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn fake_machine() -> MachineRec {
    MachineRec {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        label: "fakebox".into(),
        target: "fakebox".into(),
        session: "default".into(),
        enabled: true,
    }
}

/// The remote XDG-state roadboard base used by discovery (`$XDG_STATE_HOME/
/// roadboard`, with XDG_STATE_HOME redirected at the fake remote home).
fn remote_base(s: &Scratch) -> PathBuf {
    s.remote_home.join(".local").join("state").join("roadboard")
}

/// Seed an OPEN remote run for `node` directly in the ledger, plus its spool
/// endpoint; provision the real shim and return run details.
struct Seeded {
    run_id: i64,
    token: String,
    spool: PathBuf,
}

fn seed_open_remote_run(s: &Scratch, node: &str, run_id: i64) -> Seeded {
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap(); // register nodes (FK)
    let token = "0123456789abcdef0123456789abcdef".to_string();
    let base = remote_base(s);
    let spool = base.join("spool").join(node);
    let base_s = base.to_string_lossy().into_owned();
    let spool_s = spool.to_string_lossy().into_owned();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,pane_id,\
             timeout_deadline_ms,herdr_machine,report_token,remote_base) \
             VALUES(?1,?2,'claude','/repo','{}','p','rp1',NULL,'fakebox',?3,?4)",
            rusqlite::params![run_id, node, token, base_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox',?1,?2,0)",
            rusqlite::params![node, spool_s],
        )
        .unwrap();
    }
    std::fs::create_dir_all(&spool).unwrap();

    // Provision the real shim on the "remote" host through the bridge.
    let bridge = SshBridge::new(s.root.join("ctl"));
    let m = fake_machine();
    let rb = bridge.discover(&m).unwrap();
    bridge.provision(&m, &rb).unwrap();
    Seeded {
        run_id,
        token,
        spool,
    }
}

/// Invoke the provisioned shim "inside a remote pane" with the run's env. The
/// shim is a local executable on the remote host (never reached over ssh), so
/// run it directly; the test's HOME/XDG already point at the temp remote host.
fn run_shim(s: &Scratch, seeded: &Seeded, node: &str, args: &[&str]) {
    let shim = remote_base(s).join("bin").join("roadboard");
    let out = std::process::Command::new(shim)
        .args(args)
        .env("ROADBOARD_RUN_ID", seeded.run_id.to_string())
        .env("ROADBOARD_NODE_ID", node)
        .env("ROADBOARD_TOKEN", &seeded.token)
        .env("ROADBOARD_SPOOL", &seeded.spool)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "shim exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Append a raw frame straight into the live spool (used for frames the shim
/// CLI can't express, e.g. an attacker-controlled token).
fn append_raw_frame(spool: &Path, frame: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(spool.join("spool.ndjson"))
        .unwrap();
    writeln!(f, "{frame}").unwrap();
}

#[test]
fn remote_comment_and_done_drain_flip_the_vault_mark() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let seeded = seed_open_remote_run(&s, "r1", 101);

    // 1) A remote comment drains through to the ledger.
    run_shim(&s, &seeded, "r1", &["comment", "remote progress note"]);
    let mut client = connect(&s.socket);
    wait_until(
        || {
            client
                .call(&Request::ListComments { id: "r1".into() })
                .map(|v| v.as_array().is_some_and(|a| a.len() == 1))
                .unwrap_or(false)
        },
        "comment drain",
    );
    let comments = client
        .call(&Request::ListComments { id: "r1".into() })
        .unwrap();
    assert_eq!(comments[0]["body"], "remote progress note");
    assert_eq!(comments[0]["author"], "agent:101");

    // 2) done --outcome ok drains and flips r1 to review (?) — authority stays
    //    in the vault file, written through the Obsidian gateway.
    run_shim(
        &s,
        &seeded,
        "r1",
        &["done", "--outcome", "ok", "--summary", "shipped"],
    );
    wait_until(
        || {
            std::fs::read_to_string(&s.roadmap)
                .unwrap()
                .contains("- [?] task one")
        },
        "r1 -> review mark",
    );
    // The run is closed with outcome ok.
    wait_until(
        || {
            let conn = rusqlite::Connection::open(&s.db).unwrap();
            conn.query_row("SELECT status,outcome FROM runs WHERE id=101", [], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap(),
                    r.get::<_, Option<String>>(1).unwrap(),
                ))
            })
            .map(|(st, out)| st == "done" && out.as_deref() == Some("ok"))
            .unwrap_or(false)
        },
        "run 101 finished ok",
    );
}

#[test]
fn bare_done_outcome_ok_without_summary_is_not_decoded_as_fail() {
    // Regression: the shim dropped the entire JSON tail (incl. `"outcome"`)
    // when the body was empty, so the documented primary invocation
    // `roadboard done --outcome ok` (no --summary) produced an outcome-less
    // frame that the daemon decoded as FAIL. Caught only by real-machine
    // acceptance; the existing happy-path test always passed --summary.
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let seeded = seed_open_remote_run(&s, "r1", 102);

    // The spool frame itself must carry outcome:ok even with an empty summary.
    run_shim(&s, &seeded, "r1", &["done", "--outcome", "ok"]);
    let frame = std::fs::read_to_string(seeded.spool.join("spool.ndjson")).unwrap();
    let frame = frame.trim();
    assert!(
        frame.contains("\"outcome\":\"ok\""),
        "bare done/ok frame lost its outcome: {frame}"
    );

    wait_until(
        || {
            std::fs::read_to_string(&s.roadmap)
                .unwrap()
                .contains("- [?] task one")
        },
        "r1 -> review mark",
    );
    wait_until(
        || {
            let conn = rusqlite::Connection::open(&s.db).unwrap();
            conn.query_row("SELECT status,outcome FROM runs WHERE id=102", [], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap(),
                    r.get::<_, Option<String>>(1).unwrap(),
                ))
            })
            .map(|(st, out)| st == "done" && out.as_deref() == Some("ok"))
            .unwrap_or(false)
        },
        "run 102 finished ok (not fail)",
    );
}

#[test]
fn duplicate_nonce_is_deduped_and_forged_token_is_dropped() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let seeded = seed_open_remote_run(&s, "r1", 202);

    // One legitimate frame plus a forged frame (bad token) with its own nonce.
    let frame = r#"{"v":1,"run":202,"node":"r1","seq":1,"nonce":"ffffffffffffffff","ts":1,"verb":"comment","body_b64":"b25jZQ==","tok":"0123456789abcdef0123456789abcdef"}"#;
    append_raw_frame(&seeded.spool, frame);
    let forged = r#"{"v":1,"run":202,"node":"r1","seq":2,"nonce":"eeeeeeeeeeeeeeee","ts":2,"verb":"comment","body_b64":"ZmFrZQ==","tok":"00000000000000000000000000000000"}"#;
    append_raw_frame(&seeded.spool, forged);

    let mut client = connect(&s.socket);
    wait_until(
        || {
            client
                .call(&Request::ListComments { id: "r1".into() })
                .map(|v| {
                    let a = v.as_array().unwrap();
                    // exactly one agent comment + one system spoof warning
                    a.len() == 2
                        && a.iter()
                            .any(|c| c["body"] == "once" && c["author"] == "agent:202")
                        && a.iter().any(|c| {
                            c["author"] == "system"
                                && c["body"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains("mismatched token")
                        })
                })
                .unwrap_or(false)
        },
        "dedup + forged-token comments",
    );

    // A delayed duplicate of the legitimate nonce (leftover drain replay) adds
    // nothing: nonce — not seq — is the dedup authority.
    let leftover = seeded.spool.join("spool.ndjson.drain-replay-1");
    std::fs::write(&leftover, format!("{frame}\n")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let comments = client
        .call(&Request::ListComments { id: "r1".into() })
        .unwrap();
    assert_eq!(
        comments.as_array().unwrap().len(),
        2,
        "replayed nonce must not duplicate"
    );
}

#[test]
fn late_done_rescues_a_lost_run_within_the_window_g8() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();

    // r2 is a task the daemon had given up on: a terminal `lost` run that ended
    // recently (no open run, within 24h). Register an endpoint so the
    // supervisor drains its spool.
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();
    let base = remote_base(&s);
    let spool = base.join("spool").join("r2");
    std::fs::create_dir_all(&spool).unwrap();
    let base_s = base.to_string_lossy().into_owned();
    let spool_s = spool.to_string_lossy().into_owned();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,status,\
             started_at,ended_at,outcome,herdr_machine,report_token,remote_base) \
             VALUES(303,'r2','claude','/repo','{}','p','lost',\
             datetime('now','-2 hours'),datetime('now','-2 hours'),'timeout',\
             'fakebox','0123456789abcdef0123456789abcdef',?1)",
            rusqlite::params![base_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox','r2',?1,0)",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }
    let bridge = SshBridge::new(s.root.join("ctl"));
    let m = fake_machine();
    bridge.provision(&m, &bridge.discover(&m).unwrap()).unwrap();
    let seeded = Seeded {
        run_id: 303,
        token: "0123456789abcdef0123456789abcdef".into(),
        spool: spool.clone(),
    };
    run_shim(
        &s,
        &seeded,
        "r2",
        &[
            "done",
            "--outcome",
            "ok",
            "--summary",
            "finished after reconnect",
        ],
    );

    // The late done is accepted: mark flips to review and a system note records
    // the rescue.
    wait_until(
        || {
            std::fs::read_to_string(&s.roadmap)
                .unwrap()
                .contains("- [?] ready task")
        },
        "r2 late-done -> review mark",
    );
    let comments = client
        .call(&Request::ListComments { id: "r2".into() })
        .unwrap();
    assert!(
        comments.as_array().unwrap().iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("late done received")),
        "expected late-rescue system comment: {comments}"
    );
}

#[test]
fn old_run_token_cannot_act_on_the_nodes_newer_open_run() {
    // Security regression (#2/#5): a frame carrying a valid token for an older,
    // closed run must be dropped once the node has a NEWER open run — never
    // retargeted onto it by the daemon's stale-run fallback (which would flip
    // the new run's mark / spoof an agent comment, possibly cross-machine).
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();

    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();
    let base = remote_base(&s);
    let spool = base.join("spool").join("r1");
    std::fs::create_dir_all(&spool).unwrap();
    let base_s = base.to_string_lossy().into_owned();
    let spool_s = spool.to_string_lossy().into_owned();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        // Run 401 ended `failed` with token T1.
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,status,\
             started_at,ended_at,outcome,herdr_machine,report_token,remote_base) \
             VALUES(401,'r1','claude','/repo','{}','p','failed',\
             datetime('now','-1 hour'),datetime('now','-1 hour'),'fail',\
             'fakebox','11111111111111111111111111111111',?1)",
            rusqlite::params![base_s],
        )
        .unwrap();
        // Run 402 is the node's CURRENTLY OPEN run with a different token.
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,pane_id,\
             herdr_machine,report_token,remote_base) \
             VALUES(402,'r1','claude','/repo','{}','p','rp1',\
             'fakebox','22222222222222222222222222222222',?1)",
            rusqlite::params![base_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox','r1',?1,0)",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }
    let bridge = SshBridge::new(s.root.join("ctl"));
    let m = fake_machine();
    bridge.provision(&m, &bridge.discover(&m).unwrap()).unwrap();

    // A stale agent on the old run reports a comment AND a successful done,
    // both valid under token T1.
    let old = Seeded {
        run_id: 401,
        token: "11111111111111111111111111111111".into(),
        spool: spool.clone(),
    };
    run_shim(&s, &old, "r1", &["comment", "spoof from the old run"]);
    run_shim(
        &s,
        &old,
        "r1",
        &["done", "--outcome", "ok", "--summary", "hijack"],
    );

    // Give the supervisor time to drain.
    std::thread::sleep(std::time::Duration::from_millis(600));

    // The vault mark must NOT have flipped to review, and run 402 stays open
    // with no agent-authored comment from run 401.
    let roadmap = std::fs::read_to_string(&s.roadmap).unwrap();
    assert!(
        roadmap.contains("- [ ] task one"),
        "new run must not be completed by the old token:\n{roadmap}"
    );
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let (status, ended): (String, Option<String>) = conn
        .query_row("SELECT status,ended_at FROM runs WHERE id=402", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "running", "newer run must stay running");
    assert!(ended.is_none(), "newer run must not be ended");
    let agent_comments: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM comments WHERE node_id='r1' AND author LIKE 'agent:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(agent_comments, 0, "no agent comment from the stale run");
}

#[test]
fn frame_for_a_node_deleted_from_the_roadmap_is_discarded_but_visible() {
    // Structural poison: the node exists in the ledger (FK) but was deleted
    // from the vault, so the Comment arm returns NotFound. Redelivery can never
    // succeed — the drain file is discarded, but ONLY with a VISIBLE system
    // comment, and the run is never silently closed. (Recoverable failures have
    // no attempt budget at all: see recoverable_failure_keeps_replaying….)
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();

    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();
    // Register r3 in the ledger directly (FK) WITHOUT it being in the vault.
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO nodes(id,kind,chain,ord,indent,mark,text) VALUES('r3','task','C',9,'',' ','x')",
            [],
        )
        .unwrap();
    }
    let seeded = seed_open_remote_run(&s, "r3", 606);
    run_shim(&s, &seeded, "r3", &["comment", "cannot be delivered"]);

    wait_until(
        || {
            let conn = rusqlite::Connection::open(&s.db).unwrap();
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM comments WHERE node_id='r3' AND author='system'
                     AND body LIKE '%no longer in the roadmap%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            n == 1
        },
        "poison discard system comment",
    );

    // The frame was never applied as the requested agent comment…
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let agent_comments: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM comments WHERE node_id='r3' AND author LIKE 'agent:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(agent_comments, 0);
    // …its only-copy drain file is removed (poison never becomes a retry
    // storm; run.env/seq legitimately remain)…
    let spool = s.remote_home.join(".local/state/roadboard/spool/r3");
    wait_until(
        || {
            std::fs::read_dir(&spool)
                .map(|d| {
                    d.flatten().all(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        n == "run.env" || n == "seq" || n == "lock.d"
                    })
                })
                .unwrap_or(true)
        },
        "poison drain file removed",
    );
    // …and the run is still open (a failed report never decides its outcome).
    let open: Option<String> = conn
        .query_row("SELECT ended_at FROM runs WHERE id=606", [], |r| r.get(0))
        .unwrap();
    assert!(open.is_none(), "run must remain open after poison discard");
}

/// R1/R2/R3 regression: a RECOVERABLE arm failure (here a held gateway mark
/// CAS — a human is editing roadmap.md, or Obsidian is briefly unhealthy)
/// previously had an attempt budget of SIX ticks (~12s at the default cadence),
/// after which the drain file — including the authoritative done — was
/// permanently deleted and the node wedged open. Recovery must now replay for
/// an unbounded number of ticks and land the moment the outage ends, even if a
/// single drain batch accumulates MANY frames (the counter used to increment
/// once per FRAME, so one backlogged batch self-quarantined in a single tick).
#[test]
fn recoverable_failure_keeps_replaying_until_it_lands_no_attempt_budget() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let seeded = seed_open_remote_run(&s, "r1", 607);

    // Simulate a transient vault OUTAGE (Obsidian shut / storage unreadable):
    // make roadmap.md unreadable AND unwritable. Every arm fails with an IO
    // error — a classic RECOVERABLE failure, not a structural rejection.
    // Backlog NINE reports (8 comments + the done) into one drain batch; under
    // the old per-frame counter six of these exceeded the budget on the very
    // first tick.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&s.roadmap, std::fs::Permissions::from_mode(0o000)).unwrap();
    for i in 0..8 {
        run_shim(
            &s,
            &seeded,
            "r1",
            &["comment", &format!("backlog note {i}")],
        );
    }
    run_shim(&s, &seeded, "r1", &["done", "--outcome", "ok"]);

    // Wait long past any six-tick budget (tick is 20ms → budget was ~120ms;
    // hold the outage ~3s).
    std::thread::sleep(std::time::Duration::from_millis(3000));
    assert!(
        std::fs::read_to_string(&s.roadmap).is_err(),
        "outage still in force"
    );
    // The drain file MUST still exist (unbounded retention), holding the done.
    let spool_dir = seeded.spool.clone();
    let drain_count = || {
        std::fs::read_dir(&spool_dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with("spool.ndjson.drain-")
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    wait_until(
        || drain_count() >= 1,
        "the backlog rotated into a drain file",
    );
    assert!(
        drain_count() >= 1,
        "the recoverable drain file must be retained past the old 6-try budget"
    );

    // End the outage. The retained replay must now land everything: the done
    // flips mark → review via the direct file path.
    std::fs::set_permissions(&s.roadmap, std::fs::Permissions::from_mode(0o644)).unwrap();
    wait_until(
        || {
            std::fs::read_to_string(&s.roadmap)
                .unwrap_or_default()
                .contains("- [?] task one")
        },
        "retained done lands after the outage ends",
    );
    wait_until(
        || {
            let conn = rusqlite::Connection::open(&s.db).unwrap();
            conn.query_row(
                "SELECT ended_at IS NOT NULL FROM runs WHERE id=607",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                == 1
        },
        "run 607 closes after replay",
    );
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM comments WHERE run_id=607 AND author LIKE 'agent:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 8, "all backlogged comments replay exactly");
    // Cleanup runs in the same tick AFTER the frames are ingested (another ssh
    // round-trip), so the run may close a few ms before its drain files are
    // removed. Wait instead of racing the rm.
    wait_until(
        || drain_count() == 0,
        "the retained drain file is cleaned up after successful delivery",
    );
}

/// Reap vs. re-dispatch TOCTU regression. The reap decision (no open run,
/// ended past grace) and the destructive remote `gc` are separated by a network
/// round-trip. If the node is re-dispatched in that window, the endpoint must
/// stay active even though the (already-in-flight) gc removes the spool dir:
/// the shim recreates it via mkdir -p and the supervisor must still drain the
/// new run's frames. An unconditional reaped=1 used to blackhole them forever.
#[test]
fn reaping_raced_by_a_redispatch_does_not_blackhole_the_new_run() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();

    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();
    let base = remote_base(&s);
    let spool = base.join("spool").join("r1");
    let spool_s = spool.to_string_lossy().into_owned();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        // An old run, ended past the 10-min reap grace.
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,status,\
             started_at,ended_at,outcome,herdr_machine,report_token,remote_base) \
             VALUES(401,'r1','claude','/repo','{}','p','cancelled',\
             datetime('now','-30 minutes'),datetime('now','-11 minutes'),'cancelled',\
             'fakebox','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',?1)",
            rusqlite::params![base.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox','r1',?1,0)",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }
    std::fs::create_dir_all(&spool).unwrap();
    let bridge = SshBridge::new(s.root.join("ctl"));
    let m = fake_machine();
    bridge.provision(&m, &bridge.discover(&m).unwrap()).unwrap();

    // --- The re-dispatch lands while an old-state gc is already in flight. ---
    let token = "fedcba9876543210fedcba9876543210".to_string();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,pane_id,\
             timeout_deadline_ms,herdr_machine,report_token,remote_base) \
             VALUES(402,'r1','claude','/repo','{}','p','rp1',NULL,'fakebox',?1,?2)",
            rusqlite::params![token, base.to_string_lossy().as_ref()],
        )
        .unwrap();
        // endpoint_upsert on the new dispatch (also un-reaps a reaped row).
        conn.execute(
            "UPDATE remote_endpoints SET reaped=0, spool_dir=?1 WHERE machine='fakebox' AND node_id='r1'",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }

    // The old gc round-trip completes NOW and deletes the spool the new run had
    // just (re)created.
    bridge.gc(&m, &spool_s).unwrap();
    assert!(!spool.exists(), "gc should have removed the spool dir");

    // The post-gc mark must refuse: the node has an open run.
    {
        let store = roadboard::store::Store::open(&s.db).unwrap();
        let marked = store.mark_reaped_if_idle("fakebox", "r1").unwrap();
        assert!(
            !marked,
            "conditional reaping must not fire with an open run"
        );
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        let reaped: i64 = conn
            .query_row(
                "SELECT reaped FROM remote_endpoints WHERE machine='fakebox' AND node_id='r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reaped, 0, "endpoint must stay active for the open run");
    }

    // The agent reports AFTER the gc. The shim recreates the spool; the live
    // supervisor drains it and flips the mark — proving no blackhole.
    let seeded = Seeded {
        run_id: 402,
        token,
        spool: spool.clone(),
    };
    run_shim(
        &s,
        &seeded,
        "r1",
        &[
            "done",
            "--outcome",
            "ok",
            "--summary",
            "ran despite reap race",
        ],
    );
    wait_until(
        || {
            std::fs::read_to_string(&s.roadmap)
                .unwrap()
                .contains("- [?] task one")
        },
        "r1 done/ok after gc-vs-redispatch race -> review mark",
    );
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let (status, outcome): (String, Option<String>) = conn
        .query_row("SELECT status,outcome FROM runs WHERE id=402", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((status.as_str(), outcome.as_deref()), ("done", Some("ok")));
}

/// Regression for a non-reentrant self-deadlock in the RemoteProvision handler:
/// the `match app.store.lock()…get_machine()` scrutinee's temporary guard lived
/// until the END of the match, so the cache-miss arm's second `store.lock()`
/// (inside discover+cache_machine) deadlocked the handler thread WHILE it would
/// have wedged the store for the drain supervisor too. The client then hit its
/// 30s read timeout and every later request returned EAGAIN. A FRESH machine
/// (no cached base) must provision promptly, twice, and the daemon must stay
/// responsive afterwards.
#[test]
fn fresh_machine_provision_does_not_deadlock_and_daemon_stays_live() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let mut client = connect(&s.socket);

    // First call: cache miss → ssh discover + cache_machine + provision.
    let start = std::time::Instant::now();
    let v = client
        .call(&Request::RemoteProvision {
            machine: "fakebox".into(),
        })
        .expect("first RemoteProvision must succeed (was a self-deadlock)");
    assert!(
        start.elapsed().as_secs() < 10,
        "provision hung: {:?}",
        start.elapsed()
    );
    assert_eq!(v["machine"], "fakebox");
    assert!(
        v["shim"].as_str().unwrap_or("").starts_with("v3-"),
        "expected shim id, got {v}"
    );

    // Second call: cached base branch; must also be prompt.
    let start = std::time::Instant::now();
    client
        .call(&Request::RemoteProvision {
            machine: "fakebox".into(),
        })
        .expect("cached RemoteProvision must succeed");
    assert!(start.elapsed().as_secs() < 10, "cached provision hung");

    // The shim really landed on the (fake) remote host and answers __version.
    let shim = remote_base(&s).join("bin").join("roadboard");
    assert!(shim.exists(), "shim not installed at {}", shim.display());

    // Daemon must still serve other requests (the deadlock froze the store).
    let start = std::time::Instant::now();
    client
        .call(&Request::GetTree)
        .expect("daemon must stay responsive");
    assert!(
        start.elapsed().as_secs() < 5,
        "GetTree blocked after provision"
    );
}

/// D6 regression: a late done from an older `lost` run must NOT overwrite the
/// verdict of a NEWER run that already settled. The 24h rescue exists only for
/// the node's LATEST lost run; once a subsequent run has taken the mark, the
/// stale agent (its tab kept running) reporting `done/ok` is acknowledged and
/// dropped — it can never turn a newer fail into a review, nor rescue the old
/// run.
#[test]
fn late_done_from_older_lost_run_cannot_override_a_newer_settled_run() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();

    let base = remote_base(&s);
    let spool = base.join("spool").join("r1");
    std::fs::create_dir_all(&spool).unwrap();
    let base_s = base.to_string_lossy();
    let spool_s = spool.to_string_lossy();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        // Older run 303: lost 2h ago (token T1).
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,status,\
             started_at,ended_at,outcome,herdr_machine,report_token,remote_base) \
             VALUES(303,'r1','claude','/repo','{}','p','lost',\
             datetime('now','-3 hours'),datetime('now','-2 hours'),'timeout',\
             'fakebox','11111111111111111111111111111111',?1)",
            rusqlite::params![base_s],
        )
        .unwrap();
        // Newer run 304 already FAILED (its verdict owns the mark).
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,status,\
             started_at,ended_at,outcome,herdr_machine,report_token,remote_base) \
             VALUES(304,'r1','claude','/repo','{}','p','failed',\
             datetime('now','-2 hours'),datetime('now','-1 hours'),'fail',\
             'fakebox','22222222222222222222222222222222',?1)",
            rusqlite::params![base_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox','r1',?1,0)",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }
    // The stale agent left running on run 303 reports done/ok.
    let frame = r#"{"v":1,"run":303,"node":"r1","seq":1,"nonce":"aaaaaaaaaaaaaaaa","ts":1,"verb":"done","outcome":"ok","summary_b64":"","tok":"11111111111111111111111111111111"}"#;
    append_raw_frame(&spool, frame);

    // The frame is drained (live spool consumed) but must neither flip the mark
    // nor rescue the old run nor post a late-rescue note.
    wait_until(
        || !spool.join("spool.ndjson").exists(),
        "stale done frame drained",
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    let roadmap = std::fs::read_to_string(&s.roadmap).unwrap();
    assert!(
        !roadmap.contains("[?]") && !roadmap.contains("[!]"),
        "stale done from older run 303 overrode newer run 304's verdict:\n{roadmap}"
    );
    let comments = client
        .call(&Request::ListComments { id: "r1".into() })
        .unwrap();
    assert!(
        comments.as_array().unwrap().is_empty(),
        "no rescue/comment should be posted: {comments}"
    );
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let (st, oc): (String, Option<String>) = conn
        .query_row("SELECT status,outcome FROM runs WHERE id=303", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (st.as_str(), oc.as_deref()),
        ("lost", Some("timeout")),
        "older lost run must not be rescued over a newer settled run"
    );
}

/// D7 regression: a failure of the REMOTE staging step AFTER the run row is
/// created must CANCEL the run, not leak an open row that wedges the node
/// ("already has an open run"). We force `prepare_run` to fail by placing a
/// plain FILE where it `mkdir -p`s the node spool; the dispatch thread must end
/// the run cancelled and leave the node dispatchable again.
#[test]
fn remote_stage_failure_after_create_run_cancels_instead_of_wedging() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();

    let base = remote_base(&s);
    std::fs::create_dir_all(&base).unwrap();
    // A regular FILE at <base>/spool makes `mkdir -p <base>/spool/r1` fail
    // (ENOTDIR) inside prepare_run.
    std::fs::write(base.join("spool"), b"block").unwrap();
    let remote_cwd = s.remote_home.join("repo");

    let resp = client
        .call(&Request::Dispatch(roadboard::protocol::DispatchReq {
            id: "r1".into(),
            stage: None,
            harness: None,
            cwd: Some(remote_cwd.to_string_lossy().into_owned()),
            resume: false,
            workspace: None,
            note: None,
            machine: Some("fakebox".into()),
        }))
        .unwrap();
    assert_eq!(resp["spawned"], true);

    // Wait for the run to APPEAR and then be cancelled. (A bare "no open run"
    // predicate is true from the start — before the async dispatch creates the
    // row — and would return before the code under test even runs.)
    wait_until(
        || {
            let conn = rusqlite::Connection::open(&s.db).unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM runs
                 WHERE node_id='r1' AND ended_at IS NOT NULL AND status='cancelled'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                == 1
        },
        "the staging-failed run is created and then cancelled",
    );
    // The spool-blocking file and any partial remote tree are cleaned up.
    assert!(
        !base.join("spool").join("r1").exists(),
        "gc on launch failure should remove the partial node spool"
    );
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let (status, outcome): (String, Option<String>) = conn
        .query_row(
            "SELECT status,outcome FROM runs WHERE node_id='r1' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), outcome.as_deref()),
        ("cancelled", Some("cancelled")),
        "the staged-then-failed run must be recorded cancelled, not lost/open"
    );
}

/// Boot adoption regression: an open remote run with a NULL pane id (daemon
/// SIGKILLed between create_run and attach_pane) used to be skipped forever,
/// wedging the node. It is now drained once then cancelled like a
/// confirmed-gone pane.
#[test]
fn adoption_cancels_an_open_remote_run_with_no_pane_id() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();

    let base = remote_base(&s);
    let spool = base.join("spool").join("r1");
    let spool_s = spool.to_string_lossy().into_owned();
    let base_s = base.to_string_lossy().into_owned();
    std::fs::create_dir_all(&spool).unwrap();
    let bridge = SshBridge::new(s.root.join("ctl"));
    let m = fake_machine();
    bridge.provision(&m, &bridge.discover(&m).unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,pane_id,\
             timeout_deadline_ms,herdr_machine,report_token,remote_base) \
             VALUES(701,'r1','claude','/repo','{}','p',NULL,NULL,'fakebox',?1,?2)",
            rusqlite::params!["0123456789abcdef0123456789abcdef", base_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped) VALUES('fakebox','r1',?1,0)",
            rusqlite::params![spool_s],
        )
        .unwrap();
    }

    let store = roadboard::store::Store::open(&roadboard::paths::Paths::default().db()).unwrap();
    let store = std::sync::Arc::new(std::sync::Mutex::new(store));
    roadboard::remote::adopt_open_runs_pub(
        &s.root.join("bin/herdr").to_string_lossy(),
        store.clone(),
        &bridge,
    );

    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let (status, outcome): (String, Option<String>) = conn
        .query_row("SELECT status,outcome FROM runs WHERE id=701", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (status.as_str(), outcome.as_deref()),
        ("cancelled", Some("cancelled")),
        "a NULL-pane open run must be cancelled at boot, not left wedged"
    );
}

/// Boot adoption regression: when a confirmed-gone pane's one pre-cancel drain
/// contains a frame that fails a RECOVERABLE delivery (vault briefly
/// unwritable), adoption must NOT cancel the run that boot — a `cancelled` run
/// is ineligible for the lost-run late-done rescue, so cancelling would lose
/// the verdict. The frame is left spooled and retried.
#[test]
fn adoption_does_not_cancel_while_a_drained_frame_still_needs_delivery() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    connect(&s.socket).call(&Request::GetTree).unwrap();

    // Empty pane list on the remote → the seeded pane is confirmed gone.
    unsafe { std::env::set_var("STUB_PANE_ALIVE", "0") };
    let seeded = seed_open_remote_run(&s, "r1", 702);

    // Hold the vault in a transient, recoverable outage, then spool a done.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&s.roadmap, std::fs::Permissions::from_mode(0o000)).unwrap();
    run_shim(&s, &seeded, "r1", &["done", "--outcome", "ok"]);

    let bridge = SshBridge::new(s.root.join("ctl"));
    let store = roadboard::store::Store::open(&roadboard::paths::Paths::default().db()).unwrap();
    let store = std::sync::Arc::new(std::sync::Mutex::new(store));
    roadboard::remote::adopt_open_runs_pub(
        &s.root.join("bin/herdr").to_string_lossy(),
        store.clone(),
        &bridge,
    );

    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let ended: Option<String> = conn
        .query_row("SELECT ended_at FROM runs WHERE id=702", [], |r| r.get(0))
        .unwrap();
    assert!(
        ended.is_none(),
        "run must stay OPEN when its done frame could not be delivered this boot"
    );
    let kept = std::fs::read_dir(&seeded.spool)
        .map(|d| {
            d.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n == "spool.ndjson" || n.starts_with("spool.ndjson.drain-")
            })
        })
        .unwrap_or(false);
    assert!(
        kept,
        "the undelivered done must remain in the spool for replay"
    );

    std::fs::set_permissions(&s.roadmap, std::fs::Permissions::from_mode(0o644)).unwrap();
    unsafe { std::env::remove_var("STUB_PANE_ALIVE") };
}

/// D4 regression for the explicit SetMark arm: an agent (run-scoped) SetMark
/// may not resurrect a human-finalized node (`x`/`-`).
#[test]
fn agent_setmark_cannot_overwrite_a_human_finalized_mark() {
    let _g = lock_env();
    let _env = EnvGuard::new();
    let s = setup();
    let mut client = connect(&s.socket);
    client.call(&Request::GetTree).unwrap();

    // Human marks r1 done on disk.
    let text = std::fs::read_to_string(&s.roadmap).unwrap();
    std::fs::write(
        &s.roadmap,
        text.replacen("- [ ] task one", "- [x] task one", 1),
    )
    .unwrap();
    client.call(&Request::GetTree).unwrap(); // reconcile registry

    let run_id;
    {
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot,\
             timeout_deadline_ms) VALUES(801,'r1','claude','/repo','{}','p',NULL)",
            [],
        )
        .unwrap();
        run_id = 801i64;
    }

    let v = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r1".into()),
            mark: "?".into(),
            expected: None,
            run_id: Some(run_id),
        })
        .expect("a human-final mark returns an informational ack, not an error");
    assert_eq!(v["left"], "human-final");
    let after = std::fs::read_to_string(&s.roadmap).unwrap();
    assert!(after.contains("- [x] task one"), "human x mark preserved");
    assert!(
        !after.contains("- [?]"),
        "agent must not set review over a human x"
    );
}
