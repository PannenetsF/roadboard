//! End-to-end socket tests: the real daemon (`daemon::run`) runs on a thread
//! against temp dirs and stub binaries. Every test mutates process-global env
//! vars, so they are serialized by `ENV_MUTEX`.
//!
//! Safety: the configured `obsidian_bin` is a stub (never the real app), so
//! Obsidian.app can never be invoked. A stub `pgrep` makes `obsidian_running()`
//! return false, so the gateway takes its direct (offline) write path, which is
//! hermetic and correct. The real `~/Documents/obsidian/work/roadmap.md` is
//! never touched. `Request::Shutdown` is never sent (it calls `process::exit`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use roadboard::client::Client;
use roadboard::protocol::{CommentReq, Frame, NodeTarget, Request};

/// Serializes all tests in this file (they mutate process-global env vars).
static ENV_MUTEX: Mutex<()> = Mutex::new(());

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_MUTEX.lock().unwrap_or_else(|p| p.into_inner())
}

/// Saves process-global env vars on construction and restores them on drop, so
/// one test's env mutations don't leak into the next.
struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn new(vars: &[&'static str]) -> Self {
        EnvGuard {
            saved: vars.iter().map(|v| (*v, std::env::var_os(v))).collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            // SAFETY: restoring previously saved values in a single-threaded
            // test context. `set_var`/`remove_var` are unsafe in edition 2024.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

/// Per-test scratch: owns the tempdir (cleaned on drop) and the paths the test
/// needs. The daemon thread is detached and outlives this struct.
struct Scratch {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    vault: PathBuf,
}

/// Vars every test touches.
const BASE_VARS: &[&str] = &[
    "HOME",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "ROADBOARD_NODE_ID",
    "ROADBOARD_RUN_ID",
    "PATH",
];

/// Create a fresh tempdir with a vault, config, and stub binaries; point env at
/// it; spawn the real daemon on a detached thread.
fn setup() -> Scratch {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let work = vault.join("work");
    std::fs::create_dir_all(&work).unwrap();

    // Fixture roadmap -> <tmp>/vault/work/roadmap.md.
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/roadmap.md");
    std::fs::copy(&fixture, work.join("roadmap.md")).unwrap();

    // Stub binaries.
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let obsidian_bin = bin.join("obsidian");
    let herdr_bin = bin.join("herdr");
    write_stub_obsidian(&obsidian_bin);
    write_stub_herdr(&herdr_bin);

    // Stub pgrep: never find Obsidian, so the gateway uses its direct path.
    let stub_path = tmp.path().join("stub-bin");
    std::fs::create_dir_all(&stub_path).unwrap();
    write_executable(&stub_path.join("pgrep"), "#!/bin/sh\nexit 1\n");
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = stub_path.into_os_string();
    new_path.push(":");
    new_path.push(&old_path);
    // SAFETY: single-threaded test context (env mutex held).
    unsafe {
        std::env::set_var("PATH", &new_path);
    }

    // Config -> <tmp>/config/roadboard/config.toml.
    let cfg_dir = tmp.path().join("config").join("roadboard");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let config_toml = format!(
        "vault_name = \"obsidian\"\npath = \"{}\"\nobsidian_bin = \"{}\"\nherdr_bin = \"{}\"\n",
        work.join("roadmap.md").display(),
        obsidian_bin.display(),
        herdr_bin.display(),
    );
    std::fs::write(cfg_dir.join("config.toml"), config_toml).unwrap();

    // Point Paths::default() at the tempdir.
    // SAFETY: single-threaded test context (env mutex held).
    unsafe {
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("XDG_DATA_HOME", tmp.path().join("data"));
        std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("config"));
    }

    // Spawn the real daemon; the thread is detached at test end.
    std::thread::spawn(|| {
        let _ = roadboard::daemon::run();
    });

    let socket = tmp.path().join("data").join("roadboard").join("roadboard.sock");
    Scratch { _tmp: tmp, socket, vault }
}

/// Connect with retries (the daemon needs a moment to bind).
fn retry_connect(socket: &Path) -> UnixStream {
    for _ in 0..50 {
        if let Ok(s) = UnixStream::connect(socket) {
            return s;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("daemon did not bind at {}", socket.display());
}

/// Write the stub obsidian: emits a valid envelope for any eval call. The
/// gateway's direct path performs the actual file edits.
fn write_stub_obsidian(path: &Path) {
    let body = r##"#!/usr/bin/env python3
import sys, json

# Stub obsidian: emit a valid envelope for any eval call. The gateway's direct
# path handles the actual file edits (the eval path's output capture is broken
# upstream; see frozen_change_requests in the integration report).
args = sys.argv[1:]
if any(a.startswith("code=") for a in args):
    print("=> " + json.dumps({"ok": True, "via": "stub"}))
sys.exit(0)
"##;
    write_executable(path, body);
}

/// Write a stub herdr that exits 0 (never invoked by these tests).
fn write_stub_herdr(path: &Path) {
    write_executable(path, "#!/bin/sh\nexit 0\n");
}

/// Write `body` to `path` and make it executable.
fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

// ---- tests ----------------------------------------------------------------

#[test]
fn ping_over_real_socket() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let v = client.call(&Request::Ping).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true));
}

#[test]
fn get_tree_returns_parsed_tree() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let v = client.call(&Request::GetTree).unwrap();
    assert_eq!(
        v["path"],
        s.vault.join("work/roadmap.md").display().to_string()
    );
    let chains = v["tree"]["chains"].as_array().unwrap();
    assert_eq!(chains.len(), 2);
    assert_eq!(chains[0]["title"], "Chain A");
    // r1 and r2 registered.
    let ids: Vec<&str> = chains
        .iter()
        .flat_map(|c| {
            c["children"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|n| n["id"].as_str())
        })
        .collect();
    assert!(ids.contains(&"r1"));
    assert!(ids.contains(&"r2"));
}

#[test]
fn setmark_by_id_flips_bracket() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");
    let before = std::fs::read_to_string(&roadmap).unwrap();
    assert!(before.contains("- [ ] task one"));

    let v = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r1".into()),
            mark: "x".into(),
            expected: None,
            run_id: None,
        })
        .unwrap();
    assert_eq!(v["mark"], "x");

    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(after.contains("- [x] task one"), "file did not change:\n{after}");
    assert!(!after.contains("- [ ] task one"));
}

#[test]
fn setmark_unknown_id_errors_cleanly() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let err = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r999".into()),
            mark: "x".into(),
            expected: None,
            run_id: None,
        })
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("r999"), "got: {msg}");
}

#[test]
fn setmark_line_target_mints_anchor() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");

    // "task two" is on line 6 (0-based) with no id.
    let v = client
        .call(&Request::SetMark {
            target: NodeTarget::Line { chain: "Chain A".into(), line: 6 },
            mark: ">".into(),
            expected: None,
            run_id: None,
        })
        .unwrap();
    let minted = v["id"].as_str().unwrap();
    assert!(minted.starts_with('r'), "got: {minted}");

    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(after.contains(&format!("[[{minted}]]")), "no inline id minted");
    assert!(
        after.contains(&format!("- [>] task two  [[{minted}]]")),
        "mark/id not applied:\n{after}"
    );
    // Minting an id also creates the paired detail note immediately.
    assert!(
        s.vault.join(format!("work/roadmap-details/{minted}.md")).exists(),
        "detail note should be created when the id is minted"
    );
}

#[test]
fn opendetail_creates_file_once() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let detail = s.vault.join("work/roadmap-details/r1.md");
    assert!(!detail.exists());

    let v = client
        .call(&Request::OpenDetail { target: NodeTarget::Id("r1".into()) })
        .unwrap();
    let rel = v["path"].as_str().unwrap();
    assert!(rel.contains("roadmap-details/r1.md"), "got: {rel}");
    assert!(detail.exists(), "detail file not created");
    let content1 = std::fs::read_to_string(&detail).unwrap();
    assert!(content1.contains("task one"));

    // Idempotent: second call does not recreate or error.
    let v2 = client
        .call(&Request::OpenDetail { target: NodeTarget::Id("r1".into()) })
        .unwrap();
    assert_eq!(v2["path"], v["path"]);
    let content2 = std::fs::read_to_string(&detail).unwrap();
    assert_eq!(content1, content2, "file was rewritten on second call");
}

#[test]
fn comment_then_list_returns_it() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    // Register nodes first (comments have a FK to nodes).
    client.call(&Request::GetTree).unwrap();

    // Simulate a dispatched agent's environment. A real agent's RUN_ID
    // references a run row; create one directly in the store so the comment's
    // run_id FK is satisfied.
    let db_path = s._tmp.path().join("data/roadboard/roadboard.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO runs(id, node_id, harness, argv_json, prompt_snapshot) \
             VALUES(42, 'r1', 'claude', '{}', 'test prompt')",
            [],
        )
        .unwrap();
    }
    // An agent carries its run id IN THE REQUEST BODY; the daemon binds it to
    // that OPEN run's node (r1). It never supplies or trusts a node id.
    let v = client
        .call(&Request::Comment(CommentReq {
            run_id: Some(42),
            node_id: None,
            body: "agent was here".into(),
        }))
        .unwrap();
    assert!(v["comment_id"].is_number());

    let comments = client.call(&Request::ListComments { id: "r1".into() }).unwrap();
    let arr = comments.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["body"], "agent was here");
    assert_eq!(arr[0]["author"], "agent:42");
}

#[test]
fn error_frame_shape_for_bad_request() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut stream = retry_connect(&s.socket);

    // Ensure no node id is available, so the daemon must error.
    // SAFETY: single-threaded test context (env mutex held).
    unsafe {
        std::env::remove_var("ROADBOARD_NODE_ID");
    }

    let req = Request::Comment(CommentReq {
        run_id: None,
        node_id: None,
        body: "x".into(),
    });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    reader.read_line(&mut buf).unwrap();
    let frame: Frame = serde_json::from_str(buf.trim()).unwrap();
    assert!(!frame.ok, "expected error frame, got: {buf}");
    assert!(frame.id.is_some(), "error frame missing id: {buf}");
    let err = frame.error.unwrap();
    assert_eq!(err.code, "failed");
    assert!(err.message.contains("no node id"), "got: {}", err.message);
}

// ---- Security regressions --------------------------------------------------

#[test]
fn path_traversal_id_is_rejected() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    client.call(&Request::GetTree).unwrap();

    // A crafted id with .. must never create a file outside the vault.
    for bad in ["../../../esc", "..", "r1/../../x", "/abs/x", "abc"] {
        let err = client
            .call(&Request::OpenDetail { target: NodeTarget::Id(bad.into()) })
            .unwrap_err_or_panic(bad);
        let msg = err.to_string();
        assert!(msg.contains("invalid") || msg.contains("escapes"), "id {bad}: {msg}");
    }
    // And nothing escaped above the vault root.
    assert!(!s.vault.parent().unwrap().join("esc.md").exists());
}

trait UnwrapErrOrPanic {
    fn unwrap_err_or_panic(self, ctx: &str) -> roadboard::error::RoadError;
}
impl UnwrapErrOrPanic for Result<serde_json::Value, roadboard::error::RoadError> {
    fn unwrap_err_or_panic(self, ctx: &str) -> roadboard::error::RoadError {
        match self {
            Err(e) => e,
            Ok(v) => panic!("expected error for {ctx}, got {v}"),
        }
    }
}

#[test]
fn agent_cannot_set_done_or_touch_other_node() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    client.call(&Request::GetTree).unwrap();

    // Create an OPEN run for r1 directly.
    let db = s._tmp.path().join("data/roadboard/roadboard.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,argv_json,prompt_snapshot) \
             VALUES(7,'r1','claude','{}','p')",
            [],
        )
        .unwrap();
    }

    // r1's agent trying to mark done (x) is rejected.
    let err = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r1".into()),
            mark: "x".into(),
            expected: None,
            run_id: Some(7),
        })
        .unwrap_err();
    assert!(err.to_string().contains("review"), "{err}");

    // r1's agent trying to mark a different node is rejected.
    let err = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r2".into()),
            mark: "?".into(),
            expected: None,
            run_id: Some(7),
        })
        .unwrap_err();
    assert!(err.to_string().contains("own open run"), "{err}");

    // A run id that is not open cannot authorize anything.
    let err = client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r1".into()),
            mark: "?".into(),
            expected: None,
            run_id: Some(999),
        })
        .unwrap_err();
    assert!(err.to_string().contains("no open run"), "{err}");
}

#[test]
fn comment_done_bind_to_open_run_node_only() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    client.call(&Request::GetTree).unwrap();

    // Comment for a non-existent/closed run is refused (cannot spoof author).
    let err = client
        .call(&Request::Comment(CommentReq { run_id: Some(12345), node_id: None, body: "x".into() }))
        .unwrap_err();
    assert!(err.to_string().contains("no open run"), "{err}");
}
