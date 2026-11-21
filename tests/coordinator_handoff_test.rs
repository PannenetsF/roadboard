use std::ffi::OsString;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use roadboard::herdr_cli::HerdrCli;
use roadboard::projects::{CoordinatorTarget, coordinator_new, list_for_machine};
use roadboard::remote::{MachineCatalog, SshBridge};
use serde_json::json;

static ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Fixture {
    _lock: MutexGuard<'static, ()>,
    temporary: tempfile::TempDir,
    saved: Vec<(&'static str, Option<OsString>)>,
    local_root: PathBuf,
    remote_home: PathBuf,
    remote_root: PathBuf,
    herdr: HerdrCli,
}

impl Fixture {
    fn new() -> Self {
        let lock = ENVIRONMENT_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().canonicalize().unwrap();
        let local_home = directory.join("local-home");
        let local_root = directory.join("local-projects");
        let remote_home = directory.join("remote-home");
        let remote_root = remote_home.join(".herdr-projects");
        let binaries = directory.join("bin");
        for path in [
            &local_home,
            &local_root.join("alpha"),
            &remote_home.join(".local/bin"),
            &remote_home.join(".config/herdr-projects"),
            &remote_root.join("alpha"),
            &binaries,
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let saved = [
            "HOME",
            "PATH",
            "HERDR_PROJECTS_BIN",
            "HERDR_PROJECTS_ROOT",
            "HERDR_SOCKET_PATH",
            "HERDR_SESSION",
            "HANDOFF_FIXTURE",
            "REMOTE_PROJECTS_ROOT",
        ]
        .into_iter()
        .map(|key| (key, std::env::var_os(key)))
        .collect();
        unsafe {
            std::env::set_var("HOME", &local_home);
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", binaries.display()));
            std::env::set_var("HERDR_PROJECTS_BIN", binaries.join("herdr-projects"));
            std::env::set_var("HERDR_PROJECTS_ROOT", &local_root);
            std::env::set_var("HERDR_SOCKET_PATH", "/inherited-unrelated.sock");
            std::env::remove_var("HERDR_SESSION");
            std::env::set_var("HANDOFF_FIXTURE", &directory);
            std::env::remove_var("REMOTE_PROJECTS_ROOT");
        }
        executable(
            &binaries.join("herdr"),
            r#"#!/bin/sh
printf 'socket=%s session=%s args=%s\n' "$HERDR_SOCKET_PATH" "$HERDR_SESSION" "$*" >> "$HANDOFF_FIXTURE/herdr.log"
if [ "$1 $2" = 'machine list' ]; then
    cat "$HANDOFF_FIXTURE/machines.json"
    exit 0
fi
if [ "$1 $2" = 'session list' ]; then
    cat "$HANDOFF_FIXTURE/sessions.json"
    exit 0
fi
if [ "$1" = --machine ]; then
    [ "$2" = remote-host ] || exit 8
    shift 2
fi
if [ "$1 $2" = 'pane list' ]; then
    if [ -f "$HANDOFF_FIXTURE/opened" ]; then
        if [ -f "$HANDOFF_FIXTURE/after-initial.json" ] && [ ! -f "$HANDOFF_FIXTURE/initial-seen" ]; then
            cat "$HANDOFF_FIXTURE/after-initial.json"
            touch "$HANDOFF_FIXTURE/initial-seen"
        else
            cat "$HANDOFF_FIXTURE/after.json"
        fi
    else
        cat "$HANDOFF_FIXTURE/before.json"
    fi
elif [ "$1 $2 $3" = 'agent prompt new' ]; then
    printf '%s' "$4" > "$HANDOFF_FIXTURE/prompt"
    printf '%s\n' '{"result":{}}'
else
    exit 9
fi
"#,
        );
        let plugin = r#"#!/bin/sh
printf 'socket=%s session=%s args=%s\n' "$HERDR_SOCKET_PATH" "$HERDR_SESSION" "$*" >> "$HANDOFF_FIXTURE/projects.log"
[ -f "$HANDOFF_FIXTURE/fail-open" ] && exit 1
[ "$1" = --root ] && shift 2
if [ "$1" = list ]; then
    printf 'alpha\tactive\tno threads\n'
    exit 0
fi
[ "$1 $2 $3 $4" = 'open alpha --new --tab' ] || exit 9
touch "$HANDOFF_FIXTURE/opened"
cat "$HANDOFF_FIXTURE/open-output"
"#;
        executable(&binaries.join("herdr-projects"), plugin);
        executable(&remote_home.join(".local/bin/herdr-projects"), plugin);
        executable(
            &binaries.join("ssh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HANDOFF_FIXTURE/ssh.log"
while [ "$1" = -o ]; do shift 2; done
[ "$1" = unused.invalid ] || exit 64
shift
export HOME="$HANDOFF_FIXTURE/remote-home"
export PATH="$HANDOFF_FIXTURE/bin:/usr/bin:/bin"
export HERDR_PROJECTS_ROOT="${REMOTE_PROJECTS_ROOT:-}"
export HERDR_SOCKET_PATH=/remote-stale.sock
export HERDR_SESSION=remote-stale-session
cd "$HOME" || exit 1
exec sh -c "$*"
"#,
        );
        let herdr = HerdrCli::new(binaries.join("herdr").to_string_lossy());
        let fixture = Self {
            _lock: lock,
            temporary,
            saved,
            local_root,
            remote_home,
            remote_root,
            herdr,
        };
        fixture.write("open-output", "opened `alpha` in workspace ws (pane new)\n");
        fixture.write(
            "sessions.json",
            r#"{"sessions":[{"name":"named-local","socket_path":"/discovered/named-local.sock"}]}"#,
        );
        fixture.machine_session("named-remote");
        fixture.panes(&fixture.remote_root.join("alpha"), "fresh-session", "idle");
        fixture
    }

    fn write(&self, name: &str, value: &str) {
        std::fs::write(self.temporary.path().join(name), value).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.temporary.path().join(name)).unwrap_or_default()
    }

    fn machine_session(&self, session: &str) {
        self.write(
            "machines.json",
            &json!([{
                "id": "11111111111111111111111111111111",
                "label": "remote-host",
                "target": "unused.invalid",
                "session": session,
                "enabled": true
            }])
            .to_string(),
        );
    }

    fn panes(&self, directory: &Path, session: &str, status: &str) {
        let old = json!({
            "pane_id": "old",
            "workspace_id": "ws",
            "agent": "claude",
            "agent_session": {"value": "existing-session"}
        });
        self.write(
            "before.json",
            &json!({"result": {"panes": [old]}}).to_string(),
        );
        self.write(
            "after.json",
            &json!({"result": {"panes": [old, {
                "pane_id": "new",
                "workspace_id": "ws",
                "cwd": directory,
                "agent": "claude",
                "agent_status": status,
                "agent_session": {"value": session}
            }]}})
            .to_string(),
        );
    }

    fn remote_handoff(&self) -> roadboard::error::RoadResult<CoordinatorTarget> {
        let catalog = MachineCatalog::new(self.herdr.bin.clone());
        let bridge = SshBridge::new(self.temporary.path().join("ctl"));
        coordinator_new(
            "alpha",
            "Task with 'quotes'\nand a second line",
            Some("remote-host"),
            &self.herdr.clone().with_socket("/local-daemon.sock"),
            Some(&catalog),
            Some(&bridge),
        )
    }

    fn handoff(&self, remote: bool) -> roadboard::error::RoadResult<CoordinatorTarget> {
        if remote {
            self.remote_handoff()
        } else {
            coordinator_new(
                "alpha",
                "task",
                None,
                &self.herdr.clone().with_socket("/test-daemon.sock"),
                None,
                None,
            )
        }
    }

    fn set_new_identity(&self, session: Option<&str>) -> serde_json::Value {
        let mut snapshot: serde_json::Value =
            serde_json::from_str(&self.read("after.json")).unwrap();
        let new = snapshot["result"]["panes"][1].as_object_mut().unwrap();
        if let Some(session) = session {
            new.insert("agent_session".into(), json!({"value": session}));
        } else {
            new.remove("agent_session");
        }
        snapshot
    }

    fn assert_no_prompt(&self) {
        assert!(!self.temporary.path().join("prompt").exists());
        assert!(!self.read("herdr.log").contains("agent prompt"));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[test]
fn first_local_handoff_preserves_daemon_socket_with_missing_or_empty_record() {
    for record in [None, Some("{}"), Some(r#"{"socket":""}"#)] {
        let fixture = Fixture::new();
        if let Some(record) = record {
            let state = fixture.local_root.join("alpha/.state");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join("coordinator.json"), record).unwrap();
        }
        unsafe { std::env::set_var("HERDR_SESSION", "unrelated-session") };
        fixture.panes(&fixture.local_root.join("alpha"), "fresh-session", "idle");
        let herdr = fixture
            .herdr
            .clone()
            .with_machine("wrong-host")
            .with_socket("/named/daemon.sock");
        let target = coordinator_new("alpha", "task", None, &herdr, None, None).unwrap();
        assert_eq!(target.socket.as_deref(), Some("/named/daemon.sock"));
        assert!(target.machine.is_none());
        assert_eq!(target.session_id.as_deref(), Some("fresh-session"));
        assert!(
            fixture
                .read("projects.log")
                .contains("socket= session= args=")
        );
        assert!(
            fixture
                .read("projects.log")
                .contains("--socket /named/daemon.sock")
        );
        assert!(
            fixture
                .read("herdr.log")
                .lines()
                .all(|line| line.starts_with("socket=/named/daemon.sock "))
        );
        assert!(!fixture.read("herdr.log").contains("--machine"));
        assert_eq!(fixture.read("prompt"), "task");
    }
}

#[test]
fn recorded_project_socket_takes_precedence_over_daemon_and_environment() {
    let fixture = Fixture::new();
    let state = fixture.local_root.join("alpha/.state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("coordinator.json"),
        r#"{"socket":"/project/recorded.sock"}"#,
    )
    .unwrap();
    fixture.panes(&fixture.local_root.join("alpha"), "fresh-session", "idle");
    let target = coordinator_new(
        "alpha",
        "task",
        None,
        &fixture.herdr.clone().with_socket("/daemon/other.sock"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(target.socket.as_deref(), Some("/project/recorded.sock"));
    assert!(
        fixture
            .read("projects.log")
            .contains("--socket /project/recorded.sock")
    );
    assert!(
        fixture
            .read("herdr.log")
            .lines()
            .all(|line| line.starts_with("socket=/project/recorded.sock "))
    );
}

#[test]
fn first_local_handoff_preserves_named_session_without_socket_override() {
    let fixture = Fixture::new();
    unsafe { std::env::set_var("HERDR_SESSION", "named-local") };
    fixture.panes(&fixture.local_root.join("alpha"), "fresh-session", "idle");
    let target = coordinator_new("alpha", "task", None, &fixture.herdr, None, None).unwrap();
    assert_eq!(
        target.socket.as_deref(),
        Some("/discovered/named-local.sock")
    );
    assert!(
        fixture
            .read("projects.log")
            .contains("socket= session= args=")
    );
    assert!(
        fixture
            .read("projects.log")
            .contains("--socket /discovered/named-local.sock")
    );
    assert!(
        fixture
            .read("herdr.log")
            .lines()
            .filter(|line| !line.contains("session list"))
            .all(|line| line.starts_with("socket=/discovered/named-local.sock "))
    );
}

#[test]
fn missing_named_local_session_fails_before_opening_or_prompting() {
    let fixture = Fixture::new();
    unsafe { std::env::set_var("HERDR_SESSION", "missing-local") };
    let error = coordinator_new("alpha", "task", None, &fixture.herdr, None, None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("has no known socket; no coordinator opened"),
        "{error}"
    );
    assert!(!fixture.temporary.path().join("opened").exists());
    assert!(!fixture.read("herdr.log").contains("pane list"));
    fixture.assert_no_prompt();
}

#[test]
fn remote_handoff_uses_saved_machine_session_and_fresh_native_identity() {
    for session in ["named-remote", "default"] {
        for status in ["idle", "working", "done"] {
            let fixture = Fixture::new();
            fixture.machine_session(session);
            fixture.panes(&fixture.remote_root.join("alpha"), "fresh-session", status);
            let target = fixture.remote_handoff().unwrap();
            assert_eq!(target.pane_id, "new");
            assert_eq!(target.machine.as_deref(), Some("remote-host"));
            assert_eq!(target.session_id.as_deref(), Some("fresh-session"));
            assert!(target.socket.is_none());
            assert!(
                fixture
                    .read("projects.log")
                    .contains(&format!("socket= session={session} args="))
            );
            let calls = fixture.read("herdr.log");
            assert_eq!(
                calls
                    .matches("args=--machine remote-host pane list")
                    .count(),
                2
            );
            assert!(calls.contains("args=--machine remote-host agent prompt new"));
            assert!(!calls.contains("socket=/local-daemon.sock"));
            assert!(!calls.contains("agent prompt old"));
            assert_eq!(
                fixture.read("prompt"),
                "Task with 'quotes'\nand a second line"
            );
        }
    }
}

#[test]
fn remote_handoff_rejects_reused_native_identity_before_prompt() {
    let fixture = Fixture::new();
    fixture.panes(
        &fixture.remote_root.join("alpha"),
        "existing-session",
        "idle",
    );
    let error = fixture.remote_handoff().unwrap_err().to_string();
    assert!(
        error.contains("reused an existing agent session; no prompt sent"),
        "{error}"
    );
    fixture.assert_no_prompt();
}

#[test]
fn remote_handoff_rejects_wrong_project_root_even_with_matching_suffix() {
    let fixture = Fixture::new();
    fixture.panes(
        Path::new("/somebody-else/.herdr-projects/alpha"),
        "fresh-session",
        "idle",
    );
    let error = fixture.remote_handoff().unwrap_err().to_string();
    assert!(error.contains("unexpected cwd"), "{error}");
    fixture.assert_no_prompt();
}

#[test]
fn remote_handoff_resolves_configured_roots_and_symlinks() {
    for source in [
        "environment",
        "config",
        "relative-config",
        "tilde-config",
        "symlink",
    ] {
        let fixture = Fixture::new();
        let custom_root = fixture.remote_home.join("project's custom root");
        std::fs::create_dir_all(&custom_root).unwrap();
        let project_dir = if source == "symlink" {
            let physical = fixture.remote_home.join("physical-project");
            std::fs::create_dir_all(&physical).unwrap();
            symlink(&physical, custom_root.join("alpha")).unwrap();
            physical
        } else {
            let project_dir = custom_root.join("alpha");
            std::fs::create_dir_all(&project_dir).unwrap();
            project_dir
        };
        if source == "environment" {
            unsafe { std::env::set_var("REMOTE_PROJECTS_ROOT", &custom_root) };
            std::fs::write(
                fixture
                    .remote_home
                    .join(".config/herdr-projects/config.toml"),
                "not valid TOML",
            )
            .unwrap();
        } else {
            let configured = match source {
                "relative-config" => "project's custom root".to_string(),
                "tilde-config" => "~/project's custom root".to_string(),
                _ => custom_root.to_string_lossy().into_owned(),
            };
            std::fs::write(
                fixture
                    .remote_home
                    .join(".config/herdr-projects/config.toml"),
                toml::to_string(&json!({"root": configured})).unwrap(),
            )
            .unwrap();
        }
        fixture.panes(&project_dir, "fresh-session", "idle");
        fixture.remote_handoff().unwrap();
        assert!(fixture.read("projects.log").contains(&format!(
            "--root {} open alpha --new --tab",
            custom_root.display()
        )));
    }
}

#[test]
fn remote_handoff_rejects_bad_config_or_missing_directory_before_open() {
    for config in [
        "bad TOML",
        "root = 42",
        "root = '/no-such-roadboard-test-root'",
    ] {
        let fixture = Fixture::new();
        std::fs::write(
            fixture
                .remote_home
                .join(".config/herdr-projects/config.toml"),
            config,
        )
        .unwrap();
        assert!(fixture.remote_handoff().is_err());
        assert!(!fixture.temporary.path().join("opened").exists());
        fixture.assert_no_prompt();
    }
}

#[test]
fn remote_handoff_rejects_old_or_empty_reported_pane_and_failed_open() {
    for mode in ["old", "", "failed"] {
        let fixture = Fixture::new();
        fixture.write(
            "open-output",
            &format!("opened `alpha` in workspace ws (pane {mode})\n"),
        );
        if mode == "failed" {
            fixture.write("fail-open", "");
        }
        assert!(fixture.remote_handoff().is_err());
        fixture.assert_no_prompt();
    }
}

#[test]
fn remote_project_list_accepts_saved_session_without_unsupported_list_flags() {
    let fixture = Fixture::new();
    let catalog = MachineCatalog::new(fixture.herdr.bin.clone());
    let bridge = SshBridge::new(fixture.temporary.path().join("ctl"));
    let projects = list_for_machine(Some("remote-host"), &catalog, &bridge).unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].slug, "alpha");
    assert_eq!(
        fixture.read("projects.log"),
        "socket= session=named-remote args=list\n"
    );
    fixture.assert_no_prompt();
}

#[test]
fn handoff_waits_for_native_identity_and_refuses_unknown_identity_on_timeout() {
    for remote in [false, true] {
        for session in [None, Some(""), Some(" \t\n")] {
            let fixture = Fixture::new();
            let project_dir = if remote {
                fixture.remote_root.join("alpha")
            } else {
                fixture.local_root.join("alpha")
            };
            fixture.panes(&project_dir, "fresh-session", "idle");
            let snapshot = fixture.set_new_identity(session);
            fixture.write("after.json", &snapshot.to_string());
            fixture.write(
                "before.json",
                &json!({"result": {"panes": [{
                    "pane_id": "old",
                    "workspace_id": "ws",
                    "agent_session": session.map(|session| json!({"value": session})),
                }]}})
                .to_string(),
            );
            let started = std::time::Instant::now();
            let error = fixture.handoff(remote).unwrap_err().to_string();
            assert!(
                error.contains("native session identity"),
                "remote={remote} session={session:?}: {error}"
            );
            assert!(error.contains("no prompt sent"), "{error}");
            assert!(
                started.elapsed() >= std::time::Duration::from_secs(if remote { 10 } else { 6 })
            );
            assert!(fixture.read("herdr.log").matches("pane list").count() > 2);
            fixture.assert_no_prompt();
        }
    }
}

#[test]
fn handoff_delivers_only_after_a_nonblank_fresh_identity_appears() {
    for remote in [false, true] {
        for initial_session in [None, Some(""), Some(" \t\n")] {
            let fixture = Fixture::new();
            let project_dir = if remote {
                fixture.remote_root.join("alpha")
            } else {
                fixture.local_root.join("alpha")
            };
            fixture.panes(&project_dir, "fresh-session", "idle");
            fixture.write(
                "after-initial.json",
                &fixture.set_new_identity(initial_session).to_string(),
            );
            let target = fixture.handoff(remote).unwrap();
            assert_eq!(target.session_id.as_deref(), Some("fresh-session"));
            assert_eq!(fixture.read("herdr.log").matches("pane list").count(), 3);
            assert_eq!(fixture.read("herdr.log").matches("agent prompt").count(), 1);
        }
    }
}

#[test]
fn handoff_rejects_a_reused_identity_that_appears_after_readiness_polling() {
    for remote in [false, true] {
        let fixture = Fixture::new();
        let project_dir = if remote {
            fixture.remote_root.join("alpha")
        } else {
            fixture.local_root.join("alpha")
        };
        fixture.panes(&project_dir, "existing-session", "idle");
        fixture.write(
            "after-initial.json",
            &fixture.set_new_identity(None).to_string(),
        );
        let error = fixture.handoff(remote).unwrap_err().to_string();
        assert!(
            error.contains("reused an existing agent session"),
            "{error}"
        );
        assert_eq!(fixture.read("herdr.log").matches("pane list").count(), 3);
        fixture.assert_no_prompt();
    }
}

#[test]
fn malformed_before_snapshot_cannot_erase_pane_or_session_reuse_evidence() {
    for remote in [false, true] {
        for snapshot in [
            json!({"result": {"panes": [{
                "pane_id": "new",
                "agent": "claude",
                "agent_session": {"value": "existing-session"}
            }]}}),
            json!({"result": {}}),
            json!({"result": {"panes": null}}),
            json!({"result": {"panes": {}}}),
        ] {
            let fixture = Fixture::new();
            let project_dir = if remote {
                fixture.remote_root.join("alpha")
            } else {
                fixture.local_root.join("alpha")
            };
            fixture.panes(&project_dir, "existing-session", "idle");
            fixture.write("before.json", &snapshot.to_string());
            let error = fixture.handoff(remote).unwrap_err().to_string();
            assert!(
                error.contains("invalid `herdr pane list` snapshot"),
                "{error}"
            );
            assert!(!fixture.temporary.path().join("opened").exists());
            fixture.assert_no_prompt();
        }
    }
}

#[test]
fn malformed_after_snapshot_aborts_delivery() {
    for remote in [false, true] {
        let fixture = Fixture::new();
        fixture.write("after.json", r#"{"result":{"panes":[{"pane_id":"new"}]}}"#);
        let error = fixture.handoff(remote).unwrap_err().to_string();
        assert!(
            error.contains("invalid `herdr pane list` snapshot"),
            "{error}"
        );
        assert!(fixture.temporary.path().join("opened").exists());
        fixture.assert_no_prompt();
    }
}
