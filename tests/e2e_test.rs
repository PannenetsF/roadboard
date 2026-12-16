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

    let socket = tmp
        .path()
        .join("data")
        .join("roadboard")
        .join("roadboard.sock");
    Scratch {
        _tmp: tmp,
        socket,
        vault,
    }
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
fn hello_advertises_safe_coordinator_capability() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let hello = client
        .call(&Request::Hello {
            client: None,
            client_version: None,
        })
        .unwrap();
    assert_eq!(hello["protocol"], roadboard::protocol::PROTOCOL_VERSION);
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == roadboard::protocol::COORDINATOR_CAPABILITY)
    );
}

#[test]
fn malformed_and_unknown_requests_receive_errors_without_closing_connection() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut stream = retry_connect(&scratch.socket);
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    for request in ["not json", r#"{"type":"future_unsupported_command"}"#] {
        writeln!(stream, "{request}").unwrap();
        let frame = loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let frame: Frame = serde_json::from_str(&line).unwrap();
            if !frame.is_event() {
                break frame;
            }
        };
        assert_eq!(frame.id, Some(0));
        assert!(!frame.ok);
        assert_eq!(frame.error.unwrap().code, "unsupported_request");
    }
    writeln!(stream, r#"{{"type":"ping"}}"#).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let frame: Frame = serde_json::from_str(&line).unwrap();
    assert!(frame.ok);
    assert_eq!(frame.id, Some(1));
}

#[test]
fn coordinator_links_are_exposed_and_focus_only_the_saved_pane() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    assert_eq!(
        client.call(&Request::GetTree).unwrap()["coordinator_handoffs"],
        serde_json::json!([])
    );
    let error = client
        .call(&Request::FocusCoordinator {
            id: "r1".into(),
            handoff_id: None,
        })
        .unwrap_err();
    assert!(error.to_string().contains("no saved coordinator"));
    let store = roadboard::store::Store::open(&s.socket.with_file_name("roadboard.db")).unwrap();
    store
        .record_coordinator_handoff(
            "r1",
            "alpha",
            &roadboard::projects::CoordinatorTarget {
                pane_id: "w3:p1".into(),
                machine: None,
                socket: None,
                session_id: Some("session-1".into()),
            },
        )
        .unwrap();
    let log = s._tmp.path().join("focus.log");
    write_executable(
        &s._tmp.path().join("bin/herdr"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$1 $2" in
  'pane list') printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"w3:p1","workspace_id":"w3","agent":"claude","agent_session":{{"value":"session-1"}}}}]}}}}' ;;
  'agent focus') printf '%s\n' '{{"result":{{}}}}' ;;
  *) exit 1 ;;
esac
"#,
            log.display()
        ),
    );
    // A new client also sees persisted metadata; changing status doesn't remove it.
    let mut client = Client::connect(&s.socket).unwrap();
    client
        .call(&Request::SetMark {
            target: NodeTarget::Id("r1".into()),
            mark: "x".into(),
            expected: None,
            run_id: None,
        })
        .unwrap();
    let snapshot = client.call(&Request::GetTree).unwrap();
    assert_eq!(snapshot["coordinator_handoffs"][0]["pane_id"], "w3:p1");
    let before = std::fs::read_to_string(s.vault.join("work/roadmap.md")).unwrap();
    let focused = client
        .call(&Request::FocusCoordinator {
            id: "r1".into(),
            handoff_id: None,
        })
        .unwrap();
    assert_eq!(focused["project"], "alpha");
    assert_eq!(focused["pane_id"], "w3:p1");
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(calls.contains("agent focus w3:p1"), "{calls}");
    assert!(!calls.contains("prompt"));
    assert!(!calls.contains("open"));
    assert_eq!(
        std::fs::read_to_string(s.vault.join("work/roadmap.md")).unwrap(),
        before
    );
    assert!(store.list_runs("r1").unwrap().is_empty());
}

#[test]
fn coordinator_history_is_newest_first_and_focus_is_exact_and_node_scoped() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    // Reconcile the fixture first so its anchors exist in `nodes`; handoff rows
    // reference them and recording would otherwise fail the comments FK.
    let initial = client.call(&Request::GetTree).unwrap();
    assert_eq!(
        initial["coordinator_handoffs"],
        serde_json::json!([]),
        "fresh daemon has no saved deliveries"
    );

    let store = roadboard::store::Store::open(&s.socket.with_file_name("roadboard.db")).unwrap();
    let target = |pane: &str, socket: &str, session: &str| roadboard::projects::CoordinatorTarget {
        pane_id: pane.into(),
        machine: None,
        socket: Some(socket.into()),
        session_id: Some(session.into()),
    };
    // r1 is delivered twice (old pane then new pane); r2 has its own delivery.
    let old_id = store
        .record_coordinator_handoff(
            "r1",
            "alpha",
            &target("w3:p1", "/tmp/old.sock", "session-1"),
        )
        .unwrap();
    let other_id = store
        .record_coordinator_handoff(
            "r2",
            "alpha",
            &target("w9:p9", "/tmp/other.sock", "session-9"),
        )
        .unwrap();
    let new_id = store
        .record_coordinator_handoff("r1", "beta", &target("w3:p2", "/tmp/new.sock", "session-2"))
        .unwrap();

    // Request 32: full per-node history, newest first, with no row collapsed.
    let history = client
        .call(&Request::ListCoordinatorHandoffs { id: "r1".into() })
        .unwrap();
    assert_eq!(
        history
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![new_id, old_id]
    );
    assert_eq!(
        client
            .call(&Request::ListCoordinatorHandoffs { id: "r2".into() })
            .unwrap()[0]["id"],
        serde_json::json!(other_id)
    );

    // GetTree snapshots EVERY delivery across nodes, globally newest first.
    let snapshot = client.call(&Request::GetTree).unwrap();
    assert_eq!(
        snapshot["coordinator_handoffs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![new_id, other_id, old_id]
    );

    // Stub herdr knows both r1 panes and logs the pinned socket per call.
    let log = s._tmp.path().join("focus.log");
    write_executable(
        &s._tmp.path().join("bin/herdr"),
        &format!(
            r#"#!/bin/sh
printf 'socket=%s args=%s\n' "${{HERDR_SOCKET_PATH}}" "$*" >> '{}'
case "$1 $2" in
  'pane list') printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"w3:p1","workspace_id":"w3","agent":"claude","agent_session":{{"value":"session-1"}}}},{{"pane_id":"w3:p2","workspace_id":"w3","agent":"claude","agent_session":{{"value":"session-2"}}}}]}}}}' ;;
  'agent focus') printf '%s\n' '{{"result":{{}}}}' ;;
  *) exit 1 ;;
esac
"#,
            log.display()
        ),
    );
    let roadmap = s.vault.join("work/roadmap.md");
    let before = std::fs::read_to_string(&roadmap).unwrap();

    // Selecting the OLDER handoff focuses its exact pane through ITS server,
    // never the latest delivery's pane.
    let focused = client
        .call(&Request::FocusCoordinator {
            id: "r1".into(),
            handoff_id: Some(old_id),
        })
        .unwrap();
    assert_eq!(focused["pane_id"], "w3:p1");
    assert_eq!(focused["project"], "alpha");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("socket=/tmp/old.sock args=pane list"),
        "{calls}"
    );
    assert!(
        calls.contains("socket=/tmp/old.sock args=agent focus w3:p1"),
        "{calls}"
    );
    assert!(!calls.contains("w3:p2"), "{calls}");
    assert!(!calls.contains("prompt"), "{calls}");
    assert!(!calls.contains("open "), "{calls}");

    // handoff_id None still means the latest successful delivery.
    let latest = client
        .call(&Request::FocusCoordinator {
            id: "r1".into(),
            handoff_id: None,
        })
        .unwrap();
    assert_eq!(latest["pane_id"], "w3:p2");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("socket=/tmp/new.sock args=agent focus w3:p2"),
        "{calls}"
    );

    // Reusing another node's handoff id fails at the store boundary: the error
    // names the requested node, no herdr focus call runs, and the file is untouched.
    let error = client
        .call(&Request::FocusCoordinator {
            id: "r2".into(),
            handoff_id: Some(old_id),
        })
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no saved coordinator handoff for r2"),
        "{error}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains("w9:p9"),
        "foreign handoff must not focus: {calls}"
    );
    let focus_calls = calls.matches("agent focus").count();
    assert_eq!(
        focus_calls, 2,
        "cross-node failure adds no focus call: {calls}"
    );
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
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
    assert!(
        after.contains("- [x] task one"),
        "file did not change:\n{after}"
    );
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
            target: NodeTarget::Line {
                chain: "Chain A".into(),
                line: 6,
            },
            mark: ">".into(),
            expected: None,
            run_id: None,
        })
        .unwrap();
    let minted = v["id"].as_str().unwrap();
    assert!(minted.starts_with('r'), "got: {minted}");

    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(
        after.contains(&format!("[[{minted}]]")),
        "no inline id minted"
    );
    assert!(
        after.contains(&format!("- [>] task two  [[{minted}]]")),
        "mark/id not applied:\n{after}"
    );
    // Minting an id also creates the paired detail note immediately.
    assert!(
        s.vault
            .join(format!("work/roadmap-details/{minted}.md"))
            .exists(),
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
        .call(&Request::OpenDetail {
            target: NodeTarget::Id("r1".into()),
        })
        .unwrap();
    let rel = v["path"].as_str().unwrap();
    assert!(rel.contains("roadmap-details/r1.md"), "got: {rel}");
    assert!(detail.exists(), "detail file not created");
    let content1 = std::fs::read_to_string(&detail).unwrap();
    assert!(content1.contains("task one"));

    // Idempotent: second call does not recreate or error.
    let v2 = client
        .call(&Request::OpenDetail {
            target: NodeTarget::Id("r1".into()),
        })
        .unwrap();
    assert_eq!(v2["path"], v["path"]);
    let content2 = std::fs::read_to_string(&detail).unwrap();
    assert_eq!(content1, content2, "file was rewritten on second call");
}

#[test]
fn note_edits_preserve_metadata_and_reject_stale_or_missing_targets() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let read = Request::GetDetail { id: "r1".into() };
    let initial = client.call(&read).unwrap();
    let save = |revision: &str, body: &str| Request::SaveDetail {
        target: NodeTarget::Id("r1".into()),
        expected: revision.into(),
        body: body.into(),
    };
    assert_eq!(initial["revision"], "missing");
    let path = scratch.vault.join("work/roadmap-details/r1.md");
    assert!(!path.exists());
    let created = client
        .call(&save("missing", "## Description\n\n准备"))
        .unwrap();
    assert_eq!(created["body"], "## Description\n\n准备\n");
    assert!(client.call(&save("missing", "attempt")).is_err());
    let header = "---\r\nid: r1\r\nproject: alpha\r\nmachine: dev\r\n---\r\n# task one\r\n\r\n";
    let original = format!(
        "{header}<!-- Human-written task description/notes. roadboard never writes this file; run records live in the sidecar. -->\r\n"
    );
    std::fs::write(&path, &original).unwrap();
    assert!(
        client
            .call(&save(created["revision"].as_str().unwrap(), "stale"))
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let legacy = client.call(&read).unwrap();
    assert_eq!(legacy["body"], "");
    let body = format!(
        "## Description\n\n准备\n\n## Notes\n{}尾行\n",
        "- item\n".repeat(100)
    );
    let saved = client
        .call(&save(legacy["revision"].as_str().unwrap(), &body))
        .unwrap();
    assert_eq!(saved["body"], body);
    assert_eq!(client.call(&read).unwrap()["revision"], saved["revision"]);
    let updated = std::fs::read_to_string(&path).unwrap();
    assert_eq!(updated, format!("{header}{}", body.replace('\n', "\r\n")));
    assert_eq!(
        roadboard::details::extract_description(&updated).as_deref(),
        Some("准备")
    );
    let clear = save(saved["revision"].as_str().unwrap(), "");
    client.call(&clear).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), header);
    let missing = Request::SaveDetail {
        target: NodeTarget::Id("r999".into()),
        expected: "missing".into(),
        body: "wrong target".into(),
    };
    assert!(client.call(&missing).is_err());
    assert!(!scratch.vault.join("work/roadmap-details/r999.md").exists());
}

#[test]
fn note_for_an_unnumbered_group_only_links_that_group_once() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let path = scratch.vault.join("work/roadmap.md");
    let original = "## Topic\n- Version\n\t- Tests\n\t\t- [ ] Child  [[r21]]\n- Next\n";
    std::fs::write(&path, original).unwrap();
    let save = |line, title: &str| Request::SaveDetail {
        target: NodeTarget::Line {
            chain: "Topic".into(),
            line,
        },
        expected: title.into(),
        body: "## Notes\n\n分组备注".into(),
    };
    assert!(client.call(&save(2, "Moved")).is_err());
    assert!(client.call(&save(3, "Child")).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let saved = client.call(&save(2, "Tests")).unwrap();
    let id = saved["id"].as_str().unwrap();
    assert_eq!(saved["body"], "## Notes\n\n分组备注\n");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original.replace("Tests", &format!("Tests  [[{id}]]"))
    );
    let tree = roadboard::reconcile::load(&path).unwrap().tree;
    let group = tree.find(id).unwrap().node;
    assert_eq!(group.kind, roadboard::model::NodeKind::Group);
    assert_eq!(group.children[0].id.as_ref().unwrap().as_str(), "r21");
    assert!(client.call(&save(2, "Tests")).is_err());
    let read = client.call(&Request::GetDetail { id: id.into() }).unwrap();
    assert_eq!(read["body"], saved["body"]);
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

    let comments = client
        .call(&Request::ListComments { id: "r1".into() })
        .unwrap();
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
            .call(&Request::OpenDetail {
                target: NodeTarget::Id(bad.into()),
            })
            .unwrap_err_or_panic(bad);
        let msg = err.to_string();
        assert!(
            msg.contains("invalid") || msg.contains("escapes"),
            "id {bad}: {msg}"
        );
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
        .call(&Request::Comment(CommentReq {
            run_id: Some(12345),
            node_id: None,
            body: "x".into(),
        }))
        .unwrap_err();
    assert!(err.to_string().contains("no open run"), "{err}");
}

// ---- RenameTask / DeleteTask ----------------------------------------------

/// Recursively find a node by id inside a `chains` JSON array.
fn find_in_children<'a>(nodes: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
    for n in nodes.as_array().unwrap() {
        if n["id"] == serde_json::json!(id) {
            return Some(n);
        }
        if let Some(found) = find_in_children(&n["children"], id) {
            return Some(found);
        }
    }
    None
}

fn find_node<'a>(chains: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
    for chain in chains.as_array().unwrap() {
        if let Some(found) = find_in_children(&chain["children"], id) {
            return Some(found);
        }
    }
    None
}

#[test]
fn rename_task_preserves_id_and_reparses() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");

    let v = client
        .call(&Request::RenameTask {
            id: "r1".into(),
            text: "renamed task one".into(),
        })
        .unwrap();
    assert_eq!(v["id"], "r1");
    assert_eq!(v["renamed"], "renamed task one");

    // File: body renamed; bracket mark and the legacy ^r1 anchor untouched.
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(
        after.contains("- [ ] renamed task one\n\t^r1\n"),
        "file:\n{after}"
    );
    assert!(!after.contains("- [ ] task one\n"));

    // Re-parse via GetTree: same stable id, new text.
    let tree = client.call(&Request::GetTree).unwrap();
    let node = find_node(&tree["tree"]["chains"], "r1").expect("r1 should still resolve");
    assert_eq!(node["text"], "renamed task one");
    assert_eq!(node["id"], "r1");
}

#[test]
fn rename_topic_and_group_preserves_children_and_rejects_stale() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");
    let before = std::fs::read_to_string(&roadmap).unwrap();
    client
        .call(&Request::RenameTitle {
            chain: "Chain A".into(),
            line: 3,
            expected: "Chain A".into(),
            text: "新 Topic".into(),
        })
        .unwrap();
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert_eq!(after, before.replacen("## Chain A", "## 新 Topic", 1));
    assert!(
        client
            .call(&Request::RenameTitle {
                chain: "Chain A".into(),
                line: 3,
                expected: "Chain A".into(),
                text: "Stale edit".into(),
            })
            .is_err()
    );
    for text in ["", "two\nlines", "# heading"] {
        assert!(
            client
                .call(&Request::RenameTitle {
                    chain: "新 Topic".into(),
                    line: 3,
                    expected: "新 Topic".into(),
                    text: text.into(),
                })
                .is_err()
        );
    }
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), after);
    let group_doc = "## Topic\n-  Group  [[r9|alias]]\n\t- [/] Child  [[r1]]\n";
    std::fs::write(&roadmap, group_doc).unwrap();
    client
        .call(&Request::RenameTitle {
            chain: "Topic".into(),
            line: 1,
            expected: "Group".into(),
            text: "New group".into(),
        })
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        group_doc.replace("Group", "New group")
    );
}

#[test]
fn delete_task_soft_sets_cancelled_mark() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");

    let v = client
        .call(&Request::DeleteTask {
            id: "r1".into(),
            hard: false,
        })
        .unwrap();
    assert_eq!(v["hard"], false);
    assert_eq!(v["mark"], "-");

    // Structure preserved; only the bracket char changed to cancelled.
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(after.contains("- [-] task one\n\t^r1\n"), "file:\n{after}");
    assert!(!after.contains("- [ ] task one\n"));
}

#[test]
fn delete_task_hard_removes_leaf_and_parent_subtree() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");

    // Modernize to inline ids (no legacy ^anchor lines) so subtree line counts
    // are exact: "task two" -> r3, "task three" -> r4.
    let v = client.call(&Request::EnsureAllIds).unwrap();
    assert_eq!(v["count"], 2);

    // Build a parent-with-children subtree under r3 ("task two").
    let child = client
        .call(&Request::AddTask {
            target_id: "r3".into(),
            text: "child task".into(),
            as_child: true,
        })
        .unwrap();
    let child_id = child["id"].as_str().unwrap().to_string();
    assert_eq!(child_id, "r5");

    let attached = client
        .call(&Request::Attachments {
            id: child_id.clone(),
            add: vec![roadmap.clone()],
            remove: None,
        })
        .unwrap();
    assert_eq!(attached["files"][0]["name"], "roadmap.md");

    // Hard-delete the LEAF: exactly 1 line.
    let v = client
        .call(&Request::DeleteTask {
            id: child_id.clone(),
            hard: true,
        })
        .unwrap();
    assert_eq!(v["removed_lines"], 1);

    // Re-add a child, then hard-delete the PARENT: bullet + child = 2 lines.
    // The hard-deleted r5 id is reused (it was removed from the file and is
    // not registered in the store), so the second child is also r5.
    let child2 = client
        .call(&Request::AddTask {
            target_id: "r3".into(),
            text: "child task two".into(),
            as_child: true,
        })
        .unwrap();
    assert_eq!(child2["id"], "r5");
    assert!(client.call(&Request::GetTree).unwrap()["attachments"]["r5"].is_null());

    let before = std::fs::read_to_string(&roadmap).unwrap();
    assert!(
        before.contains("- [ ] task two  [[r3]]\n\t- [ ] child task two  [[r5]]\n"),
        "file:\n{before}"
    );

    let v = client
        .call(&Request::DeleteTask {
            id: "r3".into(),
            hard: true,
        })
        .unwrap();
    assert_eq!(v["removed_lines"], 2);

    // File: the whole subtree is gone; surrounding nodes are intact.
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(!after.contains("task two"), "file:\n{after}");
    assert!(!after.contains("child task two"));
    assert!(after.contains("task three  [[r4]]"));
    assert!(after.contains("ready task"));

    // Surrounding nodes still resolve by id afterward; r3 is gone.
    let tree = client.call(&Request::GetTree).unwrap();
    let chains = &tree["tree"]["chains"];
    assert!(find_node(chains, "r1").is_some());
    assert!(find_node(chains, "r2").is_some());
    assert!(find_node(chains, "r4").is_some());
    assert!(find_node(chains, "r3").is_none());
}

#[test]
fn delete_task_hard_refused_when_open_run_exists() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    client.call(&Request::GetTree).unwrap();

    // Create an OPEN run for r1 directly in the store.
    let db = s._tmp.path().join("data/roadboard/roadboard.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO runs(id,node_id,harness,cwd,argv_json,prompt_snapshot) \
             VALUES(11,'r1','claude','/tmp','{}','p')",
            [],
        )
        .unwrap();
    }

    // Hard delete is refused while the run is open; the file is untouched.
    let roadmap = s.vault.join("work/roadmap.md");
    let before = std::fs::read_to_string(&roadmap).unwrap();
    let err = client
        .call(&Request::DeleteTask {
            id: "r1".into(),
            hard: true,
        })
        .unwrap_err();
    assert!(err.to_string().contains("open run"), "{err}");
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
}

#[test]
fn add_under_empty_topic_and_group_creates_only_the_requested_tasks() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let roadmap = scratch.vault.join("work/roadmap.md");
    let before = "## Modeling\n- LRM\n- LLM for REC\n\t- [ ] tako  [[r9]]\n## system";
    std::fs::write(&roadmap, before).unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_roadboard"))
        .env("ROADBOARD_SOCKET", &scratch.socket)
        .args([
            "add-under",
            "--chain=system",
            "--line=4",
            "--expected=system",
            "--",
            "- 第一条",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains(r#""id":"r10""#));
    let group = Request::AddUnder {
        chain: "Modeling".into(),
        line: 1,
        expected: "LRM".into(),
        text: "first experiment".into(),
    };
    assert_eq!(client.call(&group).unwrap()["id"], "r11");
    assert!(client.call(&group).is_err());
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        "## Modeling\n- LRM\n\t- [ ] first experiment  [[r11]]\n- LLM for REC\n\t- [ ] tako  [[r9]]\n## system\n- [ ] - 第一条  [[r10]]"
    );
    let snapshot = client.call(&Request::GetTree).unwrap();
    let chains = &snapshot["tree"]["chains"];
    assert_eq!(chains.as_array().unwrap().len(), 2);
    assert!(chains[0]["children"][0]["id"].is_null());
    assert_eq!(chains[0]["children"][0]["children"][0]["id"], "r11");
    assert_eq!(chains[0]["children"][1]["children"][0]["id"], "r9");
    assert_eq!(chains[1]["children"][0]["id"], "r10");
    assert_eq!(chains[1]["children"][0]["mark"], "Open");
    let details = scratch.vault.join("work/roadmap-details");
    for (id, title) in [("r10", "- 第一条"), ("r11", "first experiment")] {
        let note = std::fs::read_to_string(details.join(format!("{id}.md"))).unwrap();
        assert!(note.contains(&format!("# {title}\n")));
    }
    assert!(!details.join("r12.md").exists());
}

#[test]
fn add_after_group_keeps_depth_and_skips_all_descendants() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let roadmap = scratch.vault.join("work/roadmap.md");
    let before = "## Compiler\n- Version A\n\t- Unit tests\n\t\t- [ ] Main  [[r21]]\n\t\t\t- [x] Done  [[r22]]\n\t\t\t- [ ] Pending  [[r34]]\n- Version B\n\t- Empty\n";
    std::fs::write(&roadmap, before).unwrap();
    let request = |line, expected: &str| Request::AddAfter {
        chain: "Compiler".into(),
        line,
        expected: expected.into(),
        text: "sibling".into(),
    };
    for invalid in [
        request(0, "Compiler"),
        request(2, "Old"),
        request(3, "Main"),
    ] {
        assert!(client.call(&invalid).is_err());
    }
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_roadboard"))
        .env("ROADBOARD_SOCKET", &scratch.socket)
        .args([
            "add-after",
            "--chain=Compiler",
            "--line=2",
            "--expected=Unit tests",
            "--",
            "New test",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(client.call(&request(7, "Empty")).is_err());
    client.call(&request(8, "Empty")).unwrap();
    let expected = before.replace("- Version B", "\t- [ ] New test  [[r35]]\n- Version B");
    assert_eq!(
        std::fs::read_to_string(roadmap).unwrap(),
        format!("{expected}\t- [ ] sibling  [[r36]]\n")
    );
    let tree = client.call(&Request::GetTree).unwrap();
    let versions = &tree["tree"]["chains"][0]["children"];
    assert!(versions[0]["children"][0]["id"].is_null());
    assert_eq!(versions[0]["children"][1]["id"], "r35");
    assert_eq!(versions[1]["children"][1]["id"], "r36");
    assert!(scratch.vault.join("work/roadmap-details/r35.md").exists());
}

#[test]
fn add_under_rejects_stale_or_invalid_targets_before_writing() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let scratch = setup();
    let mut client = Client::connect(&scratch.socket).unwrap();
    let roadmap = scratch.vault.join("work/roadmap.md");
    let before = "## Empty\n## Topic\n- Group\n  - Nested\n- [ ] Task  [[r9]]\n";
    std::fs::write(&roadmap, before).unwrap();
    let request = |chain: &str, line, expected: &str, text: &str| Request::AddUnder {
        chain: chain.into(),
        line,
        expected: expected.into(),
        text: text.into(),
    };
    for invalid in [
        request("Old", 0, "Old", "test"),
        request("Empty", 0, "Old", "test"),
        request("Empty", 3, "Nested", "test"),
        request("Topic", 1, "Topic", "test"),
        request("Topic", 2, "Group", "test"),
        request("Topic", 3, "Renamed", "test"),
        request("Topic", 4, "Task", "test"),
        request("Topic", 5, "Nested", "test"),
        request("Empty", 0, "Empty", " "),
        request("Empty", 0, "Empty", "task\n## New topic"),
    ] {
        assert!(client.call(&invalid).is_err(), "{invalid:?}");
    }
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
    assert!(!scratch.vault.join("work/roadmap-details/r10.md").exists());
    client
        .call(&request("Topic", 3, "Nested", "child"))
        .unwrap();
    client.call(&request("Empty", 0, "Empty", "first")).unwrap();
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        "## Empty\n- [ ] first  [[r11]]\n## Topic\n- Group\n  - Nested\n  \t- [ ] child  [[r10]]\n- [ ] Task  [[r9]]\n"
    );
}

#[test]
fn add_chain_appends_topic_with_first_task() {
    let _lock = lock_env();
    let _env = EnvGuard::new(BASE_VARS);
    let s = setup();
    let mut client = Client::connect(&s.socket).unwrap();
    let roadmap = s.vault.join("work/roadmap.md");

    // Fixture tops out at r2; the new first task mints r3.
    let v = client
        .call(&Request::AddChain {
            title: "Chain C".into(),
            first_task: Some("first thing".into()),
        })
        .unwrap();
    assert_eq!(v["title"], "Chain C");
    assert_eq!(v["id"], "r3");

    // One blank line separates the heading from previous content.
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(
        after.contains("\n## Chain C\n- [ ] first thing  [[r3]]"),
        "file:\n{after}"
    );

    // The new chain parses as the LAST chain, and the task resolves.
    let tree = client.call(&Request::GetTree).unwrap();
    let chains = &tree["tree"]["chains"];
    assert_eq!(
        chains.as_array().unwrap().last().unwrap()["title"],
        "Chain C"
    );
    assert!(find_node(chains, "r3").is_some());

    // A heading-only chain is allowed over the API (CLI use; TUI hides it).
    let v = client
        .call(&Request::AddChain {
            title: "Chain D".into(),
            first_task: None,
        })
        .unwrap();
    assert!(v["id"].is_null());
    let after = std::fs::read_to_string(&roadmap).unwrap();
    assert!(after.ends_with("## Chain D"), "file:\n{after}");

    // Markdown-injection titles are rejected before any write.
    let err = client
        .call(&Request::AddChain {
            title: "## nope".into(),
            first_task: None,
        })
        .unwrap_err();
    assert!(err.to_string().contains("invalid chain title"), "{err}");
}
