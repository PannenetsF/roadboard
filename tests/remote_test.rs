//! Hermetic tests for the remote-machine transport.
//!
//! No network, no real sshd: a FAKE `ssh` binary on PATH executes the remote
//! scripts locally (ssh options stripped, target ignored), so provisioning,
//! spool drain/cleanup/gc and cwd checks all run for real against a temp
//! "remote" HOME on this Mac. The embedded POSIX sh shim is exercised through
//! the SAME drain shell code the daemon ships (macOS has no flock, so the
//! mkdir-lock fallback — GRAFT G2 — is the path under test here).
//!
//! Every test mutates process-global env (HOME, XDG_STATE_HOME, PATH); the file
//! mutex serializes them. Integration test binaries are separate processes, so
//! this mutex only needs to cover tests in THIS file.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use roadboard::herdr_cli::MachineRec;
use roadboard::remote::{
    DrainBatch, FrameVerb, MachineCatalog, RemoteBase, ReportTransport, SshBridge,
};
use roadboard::remote_shim;

static ENV_MUTEX: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    ENV_MUTEX.lock().unwrap_or_else(|p| p.into_inner())
}

struct Env {
    _tmp: tempfile::TempDir,
    remote_home: PathBuf,
    bridge: SshBridge,
    machine: MachineRec,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

/// A fake `ssh` that models REAL sshd semantics: it strips OpenSSH options and
/// the target, joins the remaining remote-command argv with spaces, and runs
/// that string through a login shell (`sh -c`). The production client sends
/// exactly ONE argv element (every word POSIX single-quoted), so this re-parse
/// is what verifies the quoting layer — a naive `exec "$@"` would hide a
/// mangled multiline script that every real sshd rejects.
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
# Join remote argv exactly as sshd does, then hand to a fresh sh -c.
cmd=""
for w in "$@"; do
  if [ -z "$cmd" ]; then cmd=$w; else cmd="$cmd $w"; fi
done
exec sh -c "$cmd"
"#;

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

/// Set up temp HOME/XDG, fake ssh on PATH, a bridge and a machine record.
fn setup() -> Env {
    let saved = [
        "PATH",
        "HOME",
        "XDG_STATE_HOME",
        "STUB_MACHINE_LIST",
        "STUB_MACHINE_STATUS",
    ]
    .iter()
    .map(|k| (*k, std::env::var_os(k)))
    .collect();
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_exec(&bin.join("ssh"), FAKE_SSH);

    let remote_home = tmp.path().join("remote-home");
    std::fs::create_dir_all(&remote_home).unwrap();
    // A "remote repo" dir for cwd checks.
    std::fs::create_dir_all(remote_home.join("repo")).unwrap();

    let old_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: serialized by ENV_MUTEX within this process.
    unsafe {
        std::env::set_var("PATH", format!("{}:{old_path}", bin.display()));
        std::env::set_var("HOME", &remote_home);
        std::env::set_var("XDG_STATE_HOME", remote_home.join(".local").join("state"));
    }

    let bridge = SshBridge::new(tmp.path().join("ctl"));
    let machine = MachineRec {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        label: "fakebox".into(),
        target: "fakebox".into(),
        session: "default".into(),
        enabled: true,
    };
    Env {
        _tmp: tmp,
        remote_home,
        bridge,
        machine,
        saved,
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // SAFETY: serialized by ENV_MUTEX.
        for (k, v) in &self.saved {
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn base_of(home: &Path) -> String {
    home.join(".local")
        .join("state")
        .join("roadboard")
        .to_string_lossy()
        .into_owned()
}

// ---------------------------------------------------------------------------
// Discovery / provisioning
// ---------------------------------------------------------------------------

#[test]
fn discover_finds_home_base_and_login_path() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).expect("discover");
    assert_eq!(rb.home, e.remote_home.to_string_lossy());
    assert_eq!(rb.base, base_of(&e.remote_home));
    assert!(!rb.login_path.is_empty(), "login PATH must be captured");
}

#[test]
fn provision_installs_shim_and_skill_and_is_idempotent() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    e.bridge.provision(&e.machine, &rb).expect("provision");
    e.bridge
        .provision(&e.machine, &rb)
        .expect("provision again");

    let shim = e.remote_home.join(".local/state/roadboard/bin/roadboard");
    assert!(shim.exists(), "stable shim symlink missing");
    // __version over the bridge (positional base, no interpolation).
    let ver = e
        .bridge
        .sh_pub(&e.machine, "\"$1\"/bin/roadboard __version", &[&rb.base])
        .expect("__version");
    assert!(ver.contains(&remote_shim::shim_id()), "got: {ver}");
    // Skill materialized into the remote HOME with its hash sidecar.
    assert!(
        e.remote_home
            .join(".claude/skills/roadboard/SKILL.md")
            .exists()
    );
    assert!(
        e.remote_home
            .join(".claude/skills/roadboard/.roadboard-sha")
            .exists()
    );
    e.bridge
        .bringup_probe(&e.machine, &rb)
        .expect("bringup probe");
}

// ---------------------------------------------------------------------------
// cwd checks
// ---------------------------------------------------------------------------

#[test]
fn cwd_exists_accepts_absolute_home_and_rejects_relative() {
    let _g = lock();
    let e = setup();
    let repo = format!("{}/repo", e.remote_home.display());
    assert!(
        e.bridge.cwd_exists(&e.machine, &repo).unwrap(),
        "absolute dir"
    );
    assert!(e.bridge.cwd_exists(&e.machine, "~").unwrap(), "~");
    assert!(e.bridge.cwd_exists(&e.machine, "~/repo").unwrap(), "~/repo");
    assert!(
        !e.bridge.cwd_exists(&e.machine, "~/nope").unwrap(),
        "missing ~ dir"
    );
    let err = e
        .bridge
        .cwd_exists(&e.machine, "relative/path")
        .unwrap_err();
    assert!(err.to_string().contains("must be absolute"), "got: {err}");
}

#[test]
fn cwd_guard_truth_table() {
    let _g = lock();
    let e = setup();
    let home = e.remote_home.to_string_lossy().into_owned();
    assert!(e.bridge.cwd_guard(&home, "/srv/repo", "/srv/repo/"));
    assert!(e.bridge.cwd_guard(&home, "~/repo", &format!("{home}/repo")));
    // A plain `~` cwd must match exactly the discovered home (regression: it
    // used to fall through every branch and cancel a correctly-created tab).
    assert!(e.bridge.cwd_guard(&home, "~", &home));
    assert!(e.bridge.cwd_guard(&home, "~", &format!("{home}/")));
    assert!(!e.bridge.cwd_guard(&home, "~", "/srv"));
    // Same-named repo under a DIFFERENT home must not pass.
    assert!(
        !e.bridge
            .cwd_guard(&home, "~/repo", "/usr/home/someone/repo")
    );
    assert!(!e.bridge.cwd_guard(&home, "/srv/repo", "/root"));
}

// ---------------------------------------------------------------------------
// Full spool round-trip: shim writes -> drain -> cleanup
// ---------------------------------------------------------------------------

#[test]
fn shim_frames_drain_and_cleanup_roundtrip() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    e.bridge.provision(&e.machine, &rb).unwrap();

    let node = "r42";
    let prepared = e
        .bridge
        .prepare_run(
            &e.machine,
            &rb,
            node,
            7,
            "0123456789abcdef0123456789abcdef",
            Some("STAGED SYSTEM"),
        )
        .expect("prepare_run");
    assert_eq!(prepared.spool, format!("{}/spool/r42", rb.base));
    assert!(prepared.staged.is_some());

    // Drive the provisioned shim "inside the remote pane": execute the shim
    // directly with the exact env dispatch injects. A real remote pane does
    // NOT reach the shim over ssh — it is a local executable on that host.
    let run_shim = |args: &[&str]| {
        let out = std::process::Command::new(format!("{}/bin/roadboard", rb.base))
            .args(args)
            .env("ROADBOARD_RUN_ID", "7")
            .env("ROADBOARD_NODE_ID", node)
            .env("ROADBOARD_TOKEN", "0123456789abcdef0123456789abcdef")
            .env("ROADBOARD_SPOOL", &prepared.spool)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "shim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_shim(&["comment", "hello from remote"]);
    run_shim(&["done", "--outcome", "ok", "--summary", "finished"]);

    let batches = e.bridge.drain(&e.machine, &prepared.spool).expect("drain");
    assert_eq!(batches.len(), 1, "one live drain file");
    let frames = &batches[0].frames;
    assert_eq!(frames.len(), 2, "both frames decoded");
    assert_eq!(frames[0].verb, FrameVerb::Comment);
    assert_eq!(frames[0].body.as_deref(), Some("hello from remote"));
    assert_eq!(frames[0].run, 7);
    assert_eq!(frames[0].node, node);
    assert_eq!(frames[0].token, "0123456789abcdef0123456789abcdef");
    assert_eq!(frames[1].verb, FrameVerb::Done);
    assert_eq!(frames[1].outcome.as_deref(), Some("ok"));
    assert_eq!(frames[1].summary.as_deref(), Some("finished"));
    // Nonces are random hex, never duplicated.
    assert_ne!(frames[0].nonce, frames[1].nonce);
    assert_eq!(frames[0].nonce.len(), 16);

    // At-least-once semantics: the just-renamed drain file is a "leftover" on
    // the NEXT drain until cleanup acks it, so a second drain REPLAYS the same
    // batch (nonce dedup in the store makes replay harmless). Cleanup then
    // removes exactly that file, and a third drain is empty.
    let again = e.bridge.drain(&e.machine, &prepared.spool).unwrap();
    assert_eq!(again.len(), 1, "drain replays the unacked leftover");
    assert_eq!(again[0].file, batches[0].file);
    e.bridge
        .cleanup(&e.machine, &prepared.spool, &[batches[0].file.clone()])
        .expect("cleanup");
    let spool_dir: PathBuf = prepared.spool.clone().into();
    assert!(
        !spool_dir.join(&batches[0].file).exists(),
        "drain file removed"
    );
    // The drain does NOT truncate/recreate an empty live file (that truncation
    // could zero a frame appended in the move window). The live file is absent
    // until the shim's next `>>` append recreates it; the next drain is empty.
    assert!(
        !spool_dir.join("spool.ndjson").exists(),
        "no empty live file is left behind after a full drain"
    );
    assert!(
        e.bridge
            .drain(&e.machine, &prepared.spool)
            .unwrap()
            .is_empty()
    );

    // A subsequent report recreates the live file and drains cleanly.
    run_shim(&["comment", "third frame after drain"]);
    let later = e.bridge.drain(&e.machine, &prepared.spool).unwrap();
    assert_eq!(later.len(), 1, "recreated live file drains");
    assert_eq!(later[0].frames.len(), 1);
    assert_eq!(
        later[0].frames[0].body.as_deref(),
        Some("third frame after drain")
    );
    e.bridge
        .cleanup(&e.machine, &prepared.spool, &[later[0].file.clone()])
        .expect("cleanup later");

    // gc removes the node spool entirely.
    e.bridge.gc(&e.machine, &prepared.spool).unwrap();
    assert!(!spool_dir.exists());
}

/// R1 regression: when a node is re-dispatched into a REUSED remote pane, that
/// pane still carries the FIRST run's ROADBOARD_RUN_ID/TOKEN in its environment
/// (and an attached agent process inherits them permanently). prepare_run
/// rewrites `$spool/run.env` on every dispatch and the v3 shim sources it
/// BEFORE validating identity, so reports from the continued pane are bound to
/// the NEW run even though its env says otherwise.
#[test]
fn shim_in_a_reused_pane_takes_identity_from_run_env_not_stale_env() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    e.bridge.provision(&e.machine, &rb).unwrap();

    let node = "r60";
    let t1 = "0123456789abcdef0123456789abcdef";
    let t2 = "fedcba9876543210fedcba9876543210";
    // First dispatch: run 7 / token t1.
    e.bridge
        .prepare_run(&e.machine, &rb, node, 7, t1, None)
        .unwrap();
    // Re-dispatch into the SAME node spool: run 8 / token t2. run.env is
    // rewritten in place.
    let prepared = e
        .bridge
        .prepare_run(&e.machine, &rb, node, 8, t2, None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&prepared.spool).join("run.env")).unwrap(),
        "ROADBOARD_RUN_ID='8'\nROADBOARD_NODE_ID='r60'\nROADBOARD_TOKEN='fedcba9876543210fedcba9876543210'\n"
    );

    // The reused pane's environment still says run 7 / t1.
    let out = std::process::Command::new(format!("{}/bin/roadboard", rb.base))
        .args(["done", "--outcome", "ok"])
        .env("ROADBOARD_RUN_ID", "7")
        .env("ROADBOARD_NODE_ID", node)
        .env("ROADBOARD_TOKEN", t1)
        .env("ROADBOARD_SPOOL", &prepared.spool)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "shim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let batches = e.bridge.drain(&e.machine, &prepared.spool).unwrap();
    let frame = &batches[0].frames[0];
    assert_eq!(
        frame.run, 8,
        "frame must name the NEW run, not the stale env"
    );
    assert_eq!(frame.node, node);
    assert_eq!(frame.token, t2, "frame must carry the NEW run's token");
}

/// R5 regression: a reap gc can remove a node's staged subtree in the window
/// between prepare_run and agent launch (when a re-dispatch races). The launch
/// path restores the snapshot via ensure_staged_file so the harness never
/// starts without its system prompt.
#[test]
fn ensure_staged_file_restores_a_gcd_snapshot_and_skips_an_intact_one() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    let prepared = e
        .bridge
        .prepare_run(
            &e.machine,
            &rb,
            "r61",
            11,
            "0123456789abcdef0123456789abcdef",
            Some("SYS PROMPT v1"),
        )
        .unwrap();
    let staged = std::path::Path::new(prepared.staged.as_ref().unwrap());
    assert_eq!(std::fs::read_to_string(staged).unwrap(), "SYS PROMPT v1");

    // Intact file: no rewrite (and no error).
    e.bridge
        .ensure_staged_file(
            &e.machine,
            prepared.staged.as_ref().unwrap(),
            "SYS PROMPT v1",
        )
        .unwrap();
    assert_eq!(std::fs::read_to_string(staged).unwrap(), "SYS PROMPT v1");

    // Simulate a racing reap gc, then restore.
    e.bridge.gc(&e.machine, &prepared.spool).unwrap();
    assert!(!staged.exists(), "gc removes the staged subtree");
    // prepare_run also rewrites run.env/spool; restore JUST the snapshot the
    // way launch does.
    e.bridge
        .ensure_staged_file(
            &e.machine,
            prepared.staged.as_ref().unwrap(),
            "SYS PROMPT v1",
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(staged).unwrap(),
        "SYS PROMPT v1",
        "launch restores the gc'd system prompt"
    );
}

/// The gc script must refuse to act on a spool whose basename is not a
/// daemon-minted node id (defense in depth against path escape).
#[test]
fn gc_refuses_an_unexpected_node_basename() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    // A bogus "spool" outside the normal tree, whose sibling staged dir must
    // NOT be touched and which gc leaves alone entirely.
    let bogus_dir = std::path::PathBuf::from(&rb.base)
        .join("spool")
        .join("..evil");
    let sibling = std::path::PathBuf::from(&rb.base)
        .join("staged")
        .join("..evil");
    std::fs::create_dir_all(&bogus_dir).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("keep"), b"x").unwrap();
    e.bridge
        .gc(&e.machine, &bogus_dir.to_string_lossy())
        .unwrap();
    assert!(bogus_dir.exists(), "gc must not remove an unvalidated path");
    assert!(
        sibling.join("keep").exists(),
        "gc must not touch the derived staged path for an invalid node"
    );
}

#[test]
fn shim_rejects_bad_env_and_oversized_payload() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    e.bridge.provision(&e.machine, &rb).unwrap();
    let prepared = e
        .bridge
        .prepare_run(
            &e.machine,
            &rb,
            "r43",
            8,
            "0123456789abcdef0123456789abcdef",
            None,
        )
        .unwrap();

    let run = |args: &[&str], env: &[(&str, &str)]| -> i32 {
        let mut cmd = std::process::Command::new(format!("{}/bin/roadboard", rb.base));
        cmd.args(args).env("ROADBOARD_SPOOL", &prepared.spool);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.status().unwrap().code().unwrap()
    };
    // These cases exercise the raw env guards, so remove the run.env that
    // prepare_run writes (in a real pane it authoritatively overrides stale
    // pane env; the guards cover a spool without it / a direct invocation).
    std::fs::remove_file(std::path::Path::new(&prepared.spool).join("run.env")).unwrap();
    let good = [
        ("ROADBOARD_RUN_ID", "8"),
        ("ROADBOARD_NODE_ID", "r43"),
        ("ROADBOARD_TOKEN", "0123456789abcdef0123456789abcdef"),
    ];

    // Bad run id, bad node id, bad token — each exits non-zero BEFORE append.
    let mut bad = good;
    bad[0].1 = "eight";
    assert_ne!(run(&["comment", "x"], &bad), 0);
    let mut bad = good;
    bad[1].1 = "../etc";
    assert_ne!(run(&["comment", "x"], &bad), 0);
    let mut bad = good;
    bad[2].1 = "deadbeef";
    assert_ne!(run(&["comment", "x"], &bad), 0);
    // done without a valid outcome is rejected by arg parsing.
    assert_ne!(run(&["done", "--outcome", "maybe"], &good), 0);

    // Oversize payload is refused (32KiB + 1 byte).
    let huge = "z".repeat(remote_shim::MAX_PAYLOAD + 1);
    assert_ne!(run(&["comment", &huge], &good), 0);

    // Nothing was appended to the spool by any rejected invocation.
    let batches = e.bridge.drain(&e.machine, &prepared.spool).unwrap();
    assert!(batches.is_empty(), "rejected calls must leave no frames");
}

#[test]
fn shim_stdin_preserves_body_with_or_without_newline_and_enforces_cap() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    e.bridge.provision(&e.machine, &rb).unwrap();
    let prepared = e
        .bridge
        .prepare_run(
            &e.machine,
            &rb,
            "r44",
            9,
            "0123456789abcdef0123456789abcdef",
            None,
        )
        .unwrap();
    let shim = format!("{}/bin/roadboard", rb.base);
    let good_env = [
        ("ROADBOARD_RUN_ID", "9"),
        ("ROADBOARD_NODE_ID", "r44"),
        ("ROADBOARD_TOKEN", "0123456789abcdef0123456789abcdef"),
        ("ROADBOARD_SPOOL", prepared.spool.as_str()),
    ];

    // Feed stdin directly to the shim (as `agent | roadboard comment` would).
    let feed = |input: &[u8]| {
        std::process::Command::new(&shim)
            .args(["comment"])
            .envs(good_env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map(|mut c| {
                use std::io::Write;
                c.stdin.take().unwrap().write_all(input).unwrap();
                c.wait_with_output().unwrap()
            })
            .unwrap()
    };

    // Final line WITHOUT a trailing newline must be preserved verbatim.
    let out = feed(b"build failed at step 3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Multi-line stdin must preserve every line.
    let out = feed(b"line one\nline two");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 32KiB+1 with NO trailing newline must STILL trip the cap (the wiped-body
    // bypass used to let it through as an empty comment).
    let huge = vec![b'z'; remote_shim::MAX_PAYLOAD + 1];
    let out = feed(&huge);
    assert!(
        !out.status.success(),
        "oversize no-newline must be rejected"
    );

    let batches = e.bridge.drain(&e.machine, &prepared.spool).unwrap();
    let frames: Vec<_> = batches.into_iter().flat_map(|b| b.frames).collect();
    assert_eq!(frames.len(), 2, "only the two valid comments were appended");
    assert_eq!(frames[0].body.as_deref(), Some("build failed at step 3"));
    assert_eq!(frames[1].body.as_deref(), Some("line one\nline two"));
}

#[test]
fn stale_mkdir_lock_is_stolen_but_a_live_lock_blocks_the_drain() {
    let _g = lock();
    let e = setup();
    let rb = e.bridge.discover(&e.machine).unwrap();
    let spool_s = format!("{}/spool/r45", rb.base);
    let spool: PathBuf = spool_s.clone().into();
    std::fs::create_dir_all(&spool).unwrap();

    // Stale lock: owner pid dead, timestamp 60s old → drain steals it.
    std::fs::create_dir_all(spool.join("lock.d")).unwrap();
    std::fs::write(
        spool.join("lock.d").join("owner"),
        format!(
            "{}\n{}\n",
            999999,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 60
        ),
    )
    .unwrap();
    std::fs::write(
        spool.join("spool.ndjson"),
        r#"{"v":1,"run":1,"node":"r45","seq":1,"nonce":"aaaaaaaaaaaaaaaa","ts":1,"verb":"comment","body_b64":"eA==","tok":"0123456789abcdef0123456789abcdef"}"#
            .as_bytes(),
    )
    .unwrap();
    let drained = e.bridge.drain(&e.machine, &spool_s).unwrap();
    assert_eq!(drained.len(), 1, "stale lock was stolen and spool drained");
    assert_eq!(drained[0].frames.len(), 1);
    e.bridge
        .cleanup(&e.machine, &spool_s, &[drained[0].file.clone()])
        .unwrap();

    // Live lock: owner pid alive (this shell), fresh timestamp → drain fails.
    std::fs::create_dir_all(spool.join("lock.d")).unwrap();
    std::fs::write(
        spool.join("lock.d").join("owner"),
        format!(
            "{}\n{}\n",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        ),
    )
    .unwrap();
    std::fs::write(
        spool.join("spool.ndjson"),
        r#"{"v":1,"run":1,"node":"r45","seq":2,"nonce":"bbbbbbbbbbbbbbbb","ts":2,"verb":"comment","body_b64":"eA==","tok":"0123456789abcdef0123456789abcdef"}"#
            .as_bytes(),
    )
    .unwrap();
    assert!(
        e.bridge.drain(&e.machine, &spool_s).is_err(),
        "a held live lock must surface as a drain failure, not an empty success"
    );
    std::fs::remove_dir_all(spool.join("lock.d")).unwrap();
}

#[test]
fn expand_remote_tilde_matches_herdr_absolute_pane_cwds() {
    use roadboard::remote::expand_remote_tilde;
    assert_eq!(expand_remote_tilde("~", "/home/tiger"), "/home/tiger");
    assert_eq!(
        expand_remote_tilde("~/repo", "/home/tiger"),
        "/home/tiger/repo"
    );
    assert_eq!(expand_remote_tilde("/srv/x", "/home/tiger"), "/srv/x");
    assert_eq!(expand_remote_tilde("~/", "/home/tiger/"), "/home/tiger/");
}

// ---------------------------------------------------------------------------
// Leftover-drain replay (crash between drain and cleanup)
// ---------------------------------------------------------------------------

#[test]
fn leftover_drain_file_is_replayed_once() {
    let _g = lock();
    let e = setup();
    let rb = RemoteBase {
        home: e.remote_home.to_string_lossy().into_owned(),
        base: base_of(&e.remote_home),
        login_path: "/usr/bin".into(),
    };
    std::fs::create_dir_all(format!("{}/spool/r50", rb.base)).unwrap();
    let spool: PathBuf = format!("{}/spool/r50", rb.base).into();
    let frame = r#"{"v":1,"run":9,"node":"r50","seq":1,"nonce":"aaaaaaaaaaaaaaaa","ts":1,"verb":"comment","body_b64":"eA==","tok":"0123456789abcdef0123456789abcdef"}"#;
    // Simulate a crash: a drain file left behind and NO live file.
    std::fs::write(spool.join("spool.ndjson.drain-555-1"), frame).unwrap();

    let first = e
        .bridge
        .drain(&e.machine, &spool.to_string_lossy())
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].file, "spool.ndjson.drain-555-1");
    assert_eq!(first[0].frames.len(), 1);

    // A second drain replays the leftover again (at-least-once until cleanup);
    // nonce dedup in the store is what makes that safe.
    let second = e
        .bridge
        .drain(&e.machine, &spool.to_string_lossy())
        .unwrap();
    assert_eq!(second.len(), 1, "leftover must replay until cleaned up");
    e.bridge
        .cleanup(
            &e.machine,
            &spool.to_string_lossy(),
            &["spool.ndjson.drain-555-1".into()],
        )
        .unwrap();
    assert!(
        e.bridge
            .drain(&e.machine, &spool.to_string_lossy())
            .unwrap()
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Frame decoding robustness
// ---------------------------------------------------------------------------

#[test]
fn parse_drain_skips_garbage_and_decodes_both_verbs() {
    let out = concat!(
        "\n__DRAINFILE__spool.ndjson.drain-1-1\n",
        "not json at all\n",
        "{\"v\":9}\n",
        "{}\n",
        "{\"v\":1,\"run\":1,\"node\":\"r1\",\"seq\":1,\"nonce\":\"1111111111111111\",\"ts\":1,\"verb\":\"comment\",\"body_b64\":\"aGk=\",\"tok\":\"t\"}\n",
        "__DRAINFILE__spool.ndjson.drain-2-1\n",
        "{\"v\":1,\"run\":1,\"node\":\"r1\",\"seq\":2,\"nonce\":\"2222222222222222\",\"ts\":2,\"verb\":\"done\",\"outcome\":\"fail\",\"summary_b64\":\"bm8=\",\"tok\":\"t\"}\n",
    );
    let batches = roadboard::remote::parse_drain_pub(out);
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].frames.len(), 1, "garbage lines skipped");
    assert_eq!(
        batches[0].undecoded, 3,
        "undecodable lines are counted so the supervisor can surface them"
    );
    assert_eq!(batches[0].frames[0].body.as_deref(), Some("hi"));
    assert_eq!(batches[1].frames.len(), 1);
    assert_eq!(batches[1].undecoded, 0);
    assert_eq!(batches[1].frames[0].verb, FrameVerb::Done);
    assert_eq!(batches[1].frames[0].outcome.as_deref(), Some("fail"));
    assert_eq!(batches[1].frames[0].summary.as_deref(), Some("no"));
}

#[test]
fn token_mint_is_32_hex_and_unique() {
    let a = roadboard::remote::new_token().unwrap();
    let b = roadboard::remote::new_token().unwrap();
    assert_eq!(a.len(), 32);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// Stub herdr implementing ONLY the unprefixed machine management verbs.
const STUB_HERDR_MACHINES: &str = r#"#!/bin/sh
# argv: machine list --json | machine status <label> --json
if [ "$1" = "--machine" ]; then
  # A forwarded verb in these catalog tests means misrouting — fail loudly.
  echo '{"error":{"code":"misrouted","message":"management verb must not be prefixed"}}'
  exit 1
fi
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  cat "$STUB_MACHINE_LIST"
elif [ "$1" = "machine" ] && [ "$2" = "status" ]; then
  cat "$STUB_MACHINE_STATUS"
else
  echo '{"error":{"code":"unknown","message":"stub"}}'
  exit 1
fi
"#;

fn write_stub_herdr(dir: &Path, list_json: &str, status_json: &str) -> PathBuf {
    let p = dir.join("herdr");
    write_exec(&p, STUB_HERDR_MACHINES);
    // SAFETY: env-mutex serialized.
    unsafe {
        std::env::set_var("STUB_MACHINE_LIST", dir.join("list.json"));
        std::env::set_var("STUB_MACHINE_STATUS", dir.join("status.json"));
    }
    std::fs::write(dir.join("list.json"), list_json).unwrap();
    std::fs::write(dir.join("status.json"), status_json).unwrap();
    p
}

#[test]
fn catalog_resolves_label_id_rejects_disabled_and_unknown() {
    let _g = lock();
    let saved: Vec<(&str, Option<std::ffi::OsString>)> =
        ["PATH", "STUB_MACHINE_LIST", "STUB_MACHINE_STATUS"]
            .iter()
            .map(|k| (*k, std::env::var_os(k)))
            .collect();
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // fake ssh must stay on PATH too (bridge calls, if any, stay hermetic).
    write_exec(&bin.join("ssh"), FAKE_SSH);
    let list = r#"[
      {"id":"11111111111111111111111111111111","label":"ec2-a","target":"ec2-a","session":"default","enabled":true},
      {"id":"22222222222222222222222222222222","label":"ec2-b","target":"ec2-b","session":"default","enabled":false}
    ]"#;
    let status = r#"[{"label":"ec2-a","status":"reachable"}]"#;
    let herdr = write_stub_herdr(&bin, list, status);
    let old_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: serialized.
    unsafe { std::env::set_var("PATH", format!("{}:{old_path}", bin.display())) };

    let cat = MachineCatalog::new(herdr.to_string_lossy().into_owned());
    let m = cat.resolve("ec2-a").expect("label resolves");
    assert_eq!(m.target, "ec2-a");
    let by_id = cat
        .resolve("11111111111111111111111111111111")
        .expect("id resolves");
    assert_eq!(by_id.label, "ec2-a");
    assert!(
        cat.resolve("ec2-b")
            .unwrap_err()
            .to_string()
            .contains("disabled")
    );
    assert!(
        cat.resolve("nope")
            .unwrap_err()
            .to_string()
            .contains("no herdr machine")
    );
    assert!(
        roadboard::herdr_cli::HerdrCli::machine_status(&herdr.to_string_lossy(), "ec2-a").unwrap()
    );
    assert!(
        !roadboard::herdr_cli::HerdrCli::machine_status(&herdr.to_string_lossy(), "ec2-b").unwrap()
    );

    // SAFETY: restore env (explicit; this test doesn't use the Env guard).
    for (k, v) in &saved {
        unsafe {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
fn drain_batch_default_is_empty() {
    let b = DrainBatch::default();
    assert!(b.frames.is_empty());
}

#[test]
fn decode_comment_requires_a_decodable_body() {
    use roadboard::remote::decode_frame_pub;
    let head = r#"{"v":1,"run":7,"node":"r3","seq":1,"nonce":"0123456789abcdef","tok":"fedcba9876543210fedcba9876543210""#;
    // Valid base64 ("hi") decodes and carries the body.
    let ok = decode_frame_pub(&format!(r#"{head},"verb":"comment","body_b64":"aGk="}}"#))
        .expect("valid comment frame");
    assert_eq!(ok.verb, FrameVerb::Comment);
    assert_eq!(ok.body.as_deref(), Some("hi"));
    // Missing body_b64 → malformed frame, NOT a 0-length agent comment.
    assert!(
        decode_frame_pub(&format!(r#"{head},"verb":"comment"}}"#)).is_none(),
        "comment without body_b64 must be rejected"
    );
    // Garbage base64 → malformed frame.
    assert!(
        decode_frame_pub(&format!(
            r#"{head},"verb":"comment","body_b64":"!!!notb64"}}"#
        ))
        .is_none(),
        "comment with undecodable body_b64 must be rejected"
    );
    // A done frame does not require a body/summary.
    let done = decode_frame_pub(&format!(r#"{head},"verb":"done","outcome":"ok"}}"#))
        .expect("done frame without summary is valid");
    assert_eq!(done.verb, FrameVerb::Done);
    assert_eq!(done.outcome.as_deref(), Some("ok"));
}

#[test]
fn concurrent_first_provision_never_races_on_the_bin_symlink() {
    let _g = lock();
    let e = std::sync::Arc::new(setup());
    let rb = e.bridge.discover(&e.machine).unwrap();

    // Fan-out dispatch can provision the same unprovisioned machine from many
    // concurrent daemons/threads. Every provision must succeed (the old
    // `ln -sfn` raced with "File exists" on a symlink-to-directory).
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for _ in 0..12 {
            let e = e.clone();
            let rb = rb.clone();
            handles.push(s.spawn(move || e.bridge.provision(&e.machine, &rb)));
        }
        for h in handles {
            h.join()
                .unwrap()
                .expect("concurrent provision must succeed");
        }
    });

    let link = e.remote_home.join(".local/state/roadboard/bin/roadboard");
    let meta = std::fs::symlink_metadata(&link).expect("stable bin link present");
    assert!(
        meta.file_type().is_symlink(),
        "bin/roadboard must be a symlink"
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::PathBuf::from(format!("../shim/{}/roadboard", remote_shim::shim_id())),
        "link must point at the current shim version"
    );
    let ver = e
        .bridge
        .sh_pub(&e.machine, "\"$1\"/bin/roadboard __version", &[&rb.base])
        .expect("__version after concurrent provision");
    assert!(ver.contains(&remote_shim::shim_id()));
    // No temp links left behind by a lost racer.
    for ent in std::fs::read_dir(e.remote_home.join(".local/state/roadboard/bin")).unwrap() {
        let name = ent.unwrap().file_name();
        assert!(
            !name.to_string_lossy().starts_with(".roadboard-link."),
            "leftover temp link: {name:?}"
        );
    }
}
