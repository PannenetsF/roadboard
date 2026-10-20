//! LIVE end-to-end test against a REAL, ISOLATED remote herdr session.
//! Skipped unless `ROADBOARD_LIVE_E2E` names a saved herdr machine whose
//! server is a throwaway session you do NOT mind a test tab landing in, e.g.
//!
//! ```sh
//! ROADBOARD_LIVE_E2E=rbe2e cargo test --test live_e2e -- --nocapture
//! ```
//!
//! Unlike live_ssh.rs (ssh half only), this drives the whole product path:
//! a local roadboard DAEMON drains a real remote machine over real ssh, the
//! DISPATCHER creates a remote tab through `herdr --machine <m>`, runs a
//! DETERMINISTIC agent (the isolated session's PATH resolves `claude` to a
//! no-LLM stand-in that calls the real reporting shim), and the spooled
//! comment/done are drained back to flip the local (temp) roadmap mark and
//! close the run. The user's real roadmap, herdr config and default session
//! are never touched: the herdr machine catalog is reached through a symlink,
//! roadboard state lives in a fresh temp XDG, and the remote agent runs in a
//! unique scratch dir that a Drop guard removes.

use std::path::{Path, PathBuf};

use roadboard::client::Client;
use roadboard::herdr_cli::MachineRec;
use roadboard::protocol::{DispatchReq, Request};
use roadboard::remote::SshBridge;
use roadboard::store::Store;

static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ENV_VARS: &[&str] = &[
    "PATH",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "ROADBOARD_REMOTE_TICK_MS",
    "ROADBOARD_REMOTE_POLL_MS",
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
            // SAFETY: serialized by ENV_MUTEX.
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
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    let mut p = std::fs::metadata(path).unwrap().permissions();
    p.set_mode(0o755);
    std::fs::set_permissions(path, p).unwrap();
}

/// Removes the remote scratch dir no matter how the test ends.
struct RemoteDir(String, String);
impl Drop for RemoteDir {
    fn drop(&mut self) {
        let _ = std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", &self.0])
            .arg(format!("rm -rf -- {}", self.1))
            .status();
    }
}

/// Tears the throwaway session back down after the test (stop the unit and
/// drop its session dir, clearing stale panes/agents for the next run). Also
/// removes the deterministic `claude` shimmed into the roadboard remote bin.
struct RemoteSession(String, String, String);
impl Drop for RemoteSession {
    fn drop(&mut self) {
        let _ = std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", &self.0])
            .arg(format!(
                "cp -f ~/.config/herdr/sessions/{s}/*.log /tmp/rb-{s}.log 2>/dev/null; \
                 systemctl --user stop herdr-{s} 2>/dev/null; \
                 rm -rf -- ~/.config/herdr/sessions/{s}; \
                 rm -f -- {fake}",
                s = self.1,
                fake = self.2
            ))
            .status();
    }
}

/// The deterministic no-LLM stand-in claude, rendered by the isolated server's
/// PATH. It prints the idle glyph herdr readiness waits on, reads the submitted
/// prompt, reports through the REAL roadboard shim, then exits as a finished
/// agent. Base64 transport avoids nested-quoting through ssh.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
base=${ROADBOARD_SPOOL%/spool/*}
[ -n "$base" ] || exit 3
hb=${HERDR_BIN_PATH:-herdr}
log() { echo "$(date +%s.%N) $*" >> /tmp/fc-e2e.log; }
log "start args=[$*] pane=$HERDR_PANE_ID"
"$hb" pane report-agent "$HERDR_PANE_ID" --source 1 --agent claude --state idle \
  --agent-session-id "rbe2e-fake-session" >>/tmp/fc-e2e.log 2>&1
log "idle-reported rc=$?"
printf "\342\235\257\n"
IFS= read -r _prompt
log "prompt-received"
"$hb" pane report-agent "$HERDR_PANE_ID" --source 1 --agent claude --state working >>/tmp/fc-e2e.log 2>&1 || true
echo "rbe2e deterministic agent working in $(pwd)"
"$base/bin/roadboard" comment "live e2e: agent booted in $(pwd) on $(uname -n)"
"$base/bin/roadboard" done --outcome ok --summary "live e2e deterministic ok"
log "reported done"
"$hb" pane report-agent "$HERDR_PANE_ID" --source 1 --agent claude --state idle >>/tmp/fc-e2e.log 2>&1 || true
printf "\342\235\257\n"
exit 0
"#;

/// (Re)create the throwaway session server fresh: a clean session dir (no stale
/// `road-1` agents from an earlier run) and a systemd-managed server so
/// `detached_server_daemon` is advertised. The deterministic `claude` is NOT
/// put on the server PATH: the dispatcher launches agents in a pane whose PATH
/// is `<roadboard-base>/bin:<login PATH>`, so it has to be installed there by
/// [`install_fake_claude`].
fn bootstrap_session(target: &str, session: &str) {
    let setup = format!(
        "set -e\n\
         rm -f /tmp/fc-e2e.log\n\
         systemctl --user stop herdr-{session} 2>/dev/null || true\n\
         rm -rf -- ~/.config/herdr/sessions/{session}\n\
         systemd-run --user --unit=herdr-{session} \
\
           /home/tiger/.local/bin/herdr --session {session} server\n"
    );
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", target])
        .arg(&setup)
        .output()
        .expect("bootstrap isolated session over ssh");
    assert!(
        out.status.success(),
        "session bootstrap failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let st = std::process::Command::new("herdr")
            .args(["machine", "status", session, "--json"])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&st.stdout).contains("\"reachable\"") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session never reachable"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// Discover the roadboard remote base on the target and install the
/// deterministic harness as `<base>/bin/claude` — the first PATH entry the
/// dispatcher gives the agent pane, ahead of the real `/usr/bin/claude`. The
/// bridge has already provisioned `<base>/bin/roadboard`; we only add `claude`.
/// Returns the installed path so the guard can remove it (the base is shared
/// with the user's real default session, so it must not linger).
fn install_fake_claude(target: &str, session: &str) -> String {
    let bridge = SshBridge::new(std::env::temp_dir().join(format!("rb-live-e2e-{session}")));
    let m = MachineRec {
        id: "live-e2e-mock".into(),
        label: session.into(),
        target: target.into(),
        session: "default".into(),
        enabled: true,
    };
    let rb = bridge.discover(&m).expect("discover remote roadboard base");
    bridge.provision(&m, &rb).expect("provision shim + bin dir");
    let fake = format!("{}/bin/claude", rb.base);
    let b64 = base64_encode(FAKE_CLAUDE.as_bytes());
    let setup = format!(
        "set -e\n\
         printf '%s' '{b64}' | base64 -d > '{fake}'\n\
         chmod 755 '{fake}'\n"
    );
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", target])
        .arg(&setup)
        .output()
        .expect("install deterministic claude over ssh");
    assert!(
        out.status.success(),
        "fake claude install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    fake
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = ((c[0] as u32) << 16)
            | ((c.get(1).copied().unwrap_or(0) as u32) << 8)
            | c.get(2).copied().unwrap_or(0) as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn wait_until<F: FnMut() -> bool>(mut f: F, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if f() {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn real_remote_dispatch_report_close_loop() {
    let machine = match std::env::var("ROADBOARD_LIVE_E2E") {
        Ok(m) if !m.is_empty() => m,
        _ => {
            eprintln!("skip: set ROADBOARD_LIVE_E2E=<isolated saved machine>");
            return;
        }
    };
    let _g = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::new();

    // The machine label is the throwaway SESSION name; resolve its ssh target.
    let ssh_target = ssh_target_of(&machine);
    // Provision a FRESH isolated server (clean session dir + deterministic
    // harness) and tear it back down when the test ends. This also waits for
    // the machine to become reachable.
    bootstrap_session(&ssh_target, &machine);
    let fake_claude = install_fake_claude(&ssh_target, &machine);
    let _session_guard = RemoteSession(ssh_target.clone(), machine.clone(), fake_claude);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();

    // pgrep stub (exit 1): keep the gateway thinking Obsidian is NOT live so
    // edits take the direct-CAS path into the temp roadmap, never a real vault.
    write_exec(&bin.join("pgrep"), "#!/bin/sh\nexit 1\n");
    // Offline obsidian: non-JSON on probe -> unreachable -> direct file write.
    write_exec(
        &bin.join("obsidian"),
        r##"#!/usr/bin/env python3
import sys, json
if any(a.startswith("code=") for a in sys.argv[1:]):
    print("=> " + json.dumps({"ok": True, "via": "stub"}))
"##,
    );
    // Keep temp/bin FIRST (pgrep/obsidian stubs) but leave real herdr/ssh
    // reachable on the rest of PATH.
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    // SAFETY: serialized.
    unsafe { std::env::set_var("PATH", &path) };

    // Isolated XDG: data/config for roadboard; the herdr catalog is reached
    // through a symlink so saved machines are visible but nothing is written
    // into the real ~/.config/herdr.
    let xdg_data = root.join("data");
    let xdg_config = root.join("config");
    std::fs::create_dir_all(xdg_config.join("roadboard")).unwrap();
    std::os::unix::fs::symlink(
        PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join(".config")
            .join("herdr"),
        xdg_config.join("herdr"),
    )
    .unwrap();
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &xdg_data);
        std::env::set_var("XDG_CONFIG_HOME", &xdg_config);
        std::env::set_var("ROADBOARD_REMOTE_TICK_MS", "50");
        std::env::set_var("ROADBOARD_REMOTE_POLL_MS", "20");
    }

    let work = root.join("vault").join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("roadmap.md"),
        &roadmap,
    )
    .unwrap();

    // Unique remote scratch cwd (created on the host; cleaned by Drop).
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let remote_cwd = format!("/tmp/rb-live-e2e-{uniq}");
    let mk = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", &ssh_target])
        .arg(format!("mkdir -p -- {remote_cwd}"))
        .status()
        .expect("ssh mkdir remote cwd");
    assert!(mk.success(), "could not create remote cwd");
    let _cleanup = RemoteDir(ssh_target.clone(), remote_cwd.clone());

    // Pre-open a workspace rooted at the remote cwd: the dispatcher looks for
    // an open workspace matching the cwd rather than blindly opening a tab.
    let ws = std::process::Command::new("herdr")
        .args([
            "--machine",
            &machine,
            "workspace",
            "create",
            "--cwd",
            &remote_cwd,
            "--label",
            "rbe2e",
            "--no-focus",
        ])
        .output()
        .expect("pre-open remote workspace");
    assert!(
        ws.status.success(),
        "workspace create: {}",
        String::from_utf8_lossy(&ws.stdout)
    );

    // roadboard config pointed at the temp vault + offline obsidian stub.
    std::fs::write(
        xdg_config.join("roadboard").join("config.toml"),
        format!(
            "vault_name = \"obsidian\"\npath = {:?}\nobsidian_bin = {:?}\nherdr_bin = \"herdr\"\n",
            roadmap,
            root.join("bin").join("obsidian")
        ),
    )
    .unwrap();

    // Detail note binds r1 to the remote machine + remote cwd.
    let detail_dir = work.join("roadmap-details");
    std::fs::create_dir_all(&detail_dir).unwrap();
    std::fs::write(
        detail_dir.join("r1.md"),
        format!("---\nid: r1\nmachine: {machine}\ncwd: {remote_cwd}\n---\n"),
    )
    .unwrap();

    // Start the real daemon (supervisor drain thread included).
    std::thread::spawn(|| {
        let _ = roadboard::daemon::run();
    });
    let socket = xdg_data.join("roadboard").join("roadboard.sock");
    let mut client = connect(&socket);
    client.call(&Request::GetTree).unwrap();

    // Point the ledger at the detail note, like the bind flow does.
    let db = xdg_data.join("roadboard").join("roadboard.db");
    {
        let store = Store::open(&db).unwrap();
        store
            .set_detail_path("r1", "work/roadmap-details/r1.md")
            .unwrap();
    }

    // ---- Dispatch over real ssh to the isolated remote session. ----
    let spawn = client
        .call(&Request::Dispatch(DispatchReq {
            id: "r1".into(),
            stage: None,
            harness: None,
            cwd: None,
            resume: false,
            workspace: None,
            note: None,
            machine: Some(machine.clone()),
        }))
        .expect("real remote dispatch");
    assert_eq!(spawn["spawned"].as_bool(), Some(true), "{spawn}");

    // Dispatch is async: resolve the minted open run for r1 from the ledger.
    let run_id = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(r) = Store::open(&db).unwrap().open_run("r1").unwrap() {
                break r.id;
            }
            assert!(std::time::Instant::now() < deadline, "run never created");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    eprintln!("live e2e: dispatched run {run_id} on {machine} cwd {remote_cwd}");

    // A pane for the run exists on the REMOTE session, rooted at remote_cwd.
    wait_until(
        || remote_pane_cwd(&machine, &remote_cwd).is_some(),
        "remote tab landed in the dispatched cwd",
    );

    // The deterministic agent's done/ok is drained back: run closes...
    wait_until(
        || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.query_row(
                "SELECT ended_at IS NOT NULL FROM runs WHERE id=?1",
                rusqlite::params![run_id],
                |r| {
                    let v: i64 = r.get(0)?;
                    Ok(v == 1)
                },
            )
            .unwrap_or(false)
        },
        "run closes after the remote agent's done drains back",
    );

    // ...outcome ok, one agent comment was delivered...
    let (status, outcome, ncomments): (String, Option<String>, i64) = {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.query_row(
            "SELECT r.status, r.outcome, \
             (SELECT COUNT(*) FROM comments c WHERE c.run_id=r.id AND c.author LIKE 'agent:%') \
             FROM runs r WHERE r.id=?1",
            rusqlite::params![run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!((status.as_str(), outcome.as_deref()), ("done", Some("ok")));
    assert!(
        ncomments >= 1,
        "the agent's spooled comment must arrive: {ncomments}"
    );

    // ...and the local TEMP roadmap mark flipped to review ([?]).
    wait_until(
        || {
            std::fs::read_to_string(&roadmap)
                .map(|t| t.contains("- [?] task one"))
                .unwrap_or(false)
        },
        "roadmap mark flipped to review",
    );
    eprintln!("live e2e: full dispatch → remote report → mark loop verified");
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

/// Resolve a saved machine label to its ssh target via `herdr machine list`.
fn ssh_target_of(label: &str) -> String {
    let out = std::process::Command::new("herdr")
        .args(["machine", "list"])
        .output()
        .expect("herdr machine list");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(1) == Some(&label)).then(|| f[2].to_string())
        })
        .expect("machine label found")
}

/// Return Some(pane_id) when a pane on `machine` is rooted at `cwd`.
fn remote_pane_cwd(machine: &str, cwd: &str) -> Option<String> {
    let out = std::process::Command::new("herdr")
        .args(["--machine", machine, "pane", "list"])
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v["result"]["panes"]
        .as_array()?
        .iter()
        .find(|p| p["cwd"].as_str() == Some(cwd))
        .and_then(|p| p["pane_id"].as_str().map(str::to_string))
}
