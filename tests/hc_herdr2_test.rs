//! Integration tests for the Herdr 2 (`hc` + `herdr-app`) backend.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use roadboard::config::{Config, DispatchConfig};
use roadboard::dispatch::Dispatcher;
use roadboard::herdr_cli::{HerdrCli, is_hc_bin};
use roadboard::obsidian::Gateway;
use roadboard::paths::Paths;
use roadboard::projects::{coordinator_new, focus_coordinator, list_for_machine};
use roadboard::protocol::CoordinatorHandoffDto;
use roadboard::remote::{MachineCatalog, SshBridge};
use roadboard::store::Store;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn hc_bin_detection() {
    assert!(is_hc_bin("hc"));
    assert!(is_hc_bin("/Users/alice/.local/bin/hc"));
    assert!(is_hc_bin("herdr-core"));
    assert!(is_hc_bin("/tmp/hc-stub"));
    assert!(!is_hc_bin("herdr"));
    assert!(!is_hc_bin("/tmp/herdr-stub"));
}

#[test]
fn hc_machine_catalog_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let hc_bin = dir.path().join("hc-stub");
    write_exec(
        &hc_bin,
        r#"#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "ls" ]; then
  printf '%s\n' '{"machines":[{"id":"m1","name":"dev-a","target":"dev-a","state":"connected","session":null},{"id":"m2","name":"dev-b","target":"dev-b","state":"disconnected","session":null}]}'
  exit 0
fi
exit 1
"#,
    );
    let bin_s = hc_bin.to_string_lossy();
    let rows = HerdrCli::machine_list(&bin_s).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].label, "dev-a");
    assert_eq!(rows[0].target, "dev-a");
    assert!(rows[0].enabled);
    assert!(HerdrCli::machine_status(&bin_s, "dev-a").unwrap());
    assert!(!HerdrCli::machine_status(&bin_s, "dev-b").unwrap());
    assert!(!HerdrCli::machine_status(&bin_s, "missing").unwrap());
}

#[test]
fn hc_panes_and_workspaces_local_and_remote() {
    let dir = tempfile::tempdir().unwrap();
    let hc_bin = dir.path().join("hc-stub");
    write_exec(
        &hc_bin,
        r#"#!/bin/sh
if [ "$1" = "ls" ]; then
  printf '%s\n' '{"machines":[{"name":"dev-a","state":"connected"}],"terminals":[{"address":"t1","agent":"zsh","cwd":"/tmp/local","state":"live","where":"Local / 1"},{"address":"t2","agent":"claude-code","cwd":"/tmp/alpha","state":"live","status":"idle","where":"Alpha / Main"},{"address":"dev-a/t7","agent":"claude-code","cwd":"/srv/repo","state":"live","status":"working","where":"Repo / Task"},{"address":"dev-a/t8","agent":"claude-code","cwd":"/srv/repo","state":"finished","status":"done","where":"Repo / Old"}]}'
  exit 0
fi
exit 1
"#,
    );
    let local = HerdrCli::new(hc_bin.to_string_lossy());
    let local_panes = local.panes(None).unwrap();
    assert_eq!(local_panes.len(), 2);
    assert_eq!(local_panes[0].pane_id, "t1");
    assert_eq!(local_panes[0].agent, ""); // bare shell
    assert_eq!(local_panes[1].pane_id, "t2");
    assert_eq!(local_panes[1].agent, "claude-code");
    assert_eq!(local_panes[1].agent_status, "idle");

    let remote = local.clone().with_machine("dev-a");
    let remote_panes = remote.panes(None).unwrap();
    assert_eq!(remote_panes.len(), 1);
    assert_eq!(remote_panes[0].pane_id, "t7"); // machine-local id (Ovis-compatible)
    assert_eq!(remote_panes[0].agent, "claude-code");
    assert_eq!(remote_panes[0].agent_status, "working");
    assert_eq!(remote.hc_addr(&remote_panes[0].pane_id), "dev-a/t7");
}

#[test]
fn hc_projects_list_coordinator_handoff_and_focus() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let proj_root = dir.path().join("projects");
    std::fs::create_dir_all(proj_root.join("alpha")).unwrap();
    std::fs::create_dir_all(proj_root.join("archived-one")).unwrap();
    std::fs::create_dir_all(proj_root.join("alpha.skeleton-2026")).unwrap();
    std::fs::create_dir_all(proj_root.join(".hidden")).unwrap();

    std::fs::write(
        proj_root.join("alpha/PROJECT.md"),
        "+++\nname = \"Alpha\"\ngoal = \"Ship fast.\"\n+++\n",
    )
    .unwrap();
    std::fs::write(
        proj_root.join("archived-one/PROJECT.md"),
        "+++\nname = \"Old\"\narchived = true\n+++\n",
    )
    .unwrap();
    std::fs::write(
        proj_root.join("alpha.skeleton-2026/PROJECT.md"),
        "+++\nname = \"Skel\"\n+++\n",
    )
    .unwrap();
    std::fs::write(
        proj_root.join(".hidden/PROJECT.md"),
        "+++\nname = \"Hidden\"\n+++\n",
    )
    .unwrap();

    let alpha_canon = proj_root.join("alpha").canonicalize().unwrap();
    let hc_log = dir.path().join("hc.log");
    let app_log = dir.path().join("app.log");
    let created_file = dir.path().join("created_ms");
    std::fs::write(&created_file, "1700000000000").unwrap();

    let hc_bin = dir.path().join("hc-stub");
    write_exec(
        &hc_bin,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{hc_log}'
cmd="$1"
case "$cmd" in
  ls)
    printf '%s\n' '{{"terminals":[{{"address":"t1","agent":"claude-code","cwd":"{cwd}","state":"live","status":"idle","where":"Alpha / Existing"}}]}}'
    ;;
  get)
    addr="$2"
    if [ "$addr" = "t1" ]; then
      printf '%s\n' '{{"address":"t1","cwd":"{cwd}","state":"live","created_ms":1600000000000,"labels":{{"herdr.space":"sp-alpha"}}}}'
    elif [ "$addr" = "t42" ]; then
      cms=$(cat '{created_file}')
      printf '%s\n' "{{\"address\":\"t42\",\"cwd\":\"{cwd}\",\"state\":\"live\",\"created_ms\":$cms,\"status\":{{\"app\":\"claude-code\",\"state\":\"idle\"}}}}"
    else
      exit 1
    fi
    ;;
  run)
    printf '%s\n' '{{"address":"t42","state":"live"}}'
    ;;
  send)
    printf '%s\n' '{{"ok":true,"status":"idle"}}'
    ;;
  *)
    exit 1
    ;;
esac
"#,
            hc_log = hc_log.display(),
            cwd = alpha_canon.display(),
            created_file = created_file.display(),
        ),
    );

    let app_bin = dir.path().join("herdr-app-stub");
    write_exec(
        &app_bin,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            app_log.display()
        ),
    );

    unsafe {
        std::env::set_var("HERDR_PROJECTS_ROOT", &proj_root);
        std::env::set_var("HERDR_APP_BIN", &app_bin);
        std::env::set_var("ROADBOARD_HC_POLL_MS", "10");
    }

    let hc = HerdrCli::new(hc_bin.to_string_lossy());
    let catalog = MachineCatalog::new(hc_bin.to_string_lossy().into_owned());
    let ssh = SshBridge::new(dir.path().join("ssh"));

    let listed = list_for_machine(None, &catalog, &ssh).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].slug, "alpha");
    assert!(listed[0].summary.contains("Ship fast."));

    let target = coordinator_new("alpha", "Deliver task X", None, &hc, None, None).unwrap();
    assert_eq!(target.pane_id, "t42");
    assert_eq!(target.session_id.as_deref(), Some("hc:t42:1700000000000"));

    let log_text = std::fs::read_to_string(&hc_log).unwrap();
    assert!(log_text.contains("--label hp_project=alpha"), "{log_text}");
    assert!(log_text.contains("--label hp_role=coordinator"), "{log_text}");
    assert!(log_text.contains("--label herdr.space=sp-alpha"), "{log_text}");
    assert!(log_text.contains("--label herdr.tab=tb"), "{log_text}");
    assert!(log_text.contains("send --json t42 Deliver task X"), "{log_text}");

    let handoff = CoordinatorHandoffDto {
        id: 1,
        node_id: "r1".into(),
        project: "alpha".into(),
        pane_id: target.pane_id.clone(),
        machine: None,
        socket: None,
        session_id: target.session_id.clone(),
        created_at: "2026-01-01T00:00:00Z".into(),
    };
    focus_coordinator(&hc, &handoff).unwrap();
    let app_calls = std::fs::read_to_string(&app_log).unwrap();
    assert!(
        app_calls.contains("do pane.focus --terminal t42"),
        "{app_calls}"
    );

    // Recycled terminal (different created_ms) must fail closed.
    std::fs::write(&created_file, "1999999999999").unwrap();
    let err = focus_coordinator(&hc, &handoff).unwrap_err();
    assert!(
        err.to_string().contains("no longer contains the original"),
        "{err}"
    );

    unsafe {
        std::env::remove_var("HERDR_PROJECTS_ROOT");
        std::env::remove_var("HERDR_APP_BIN");
        std::env::remove_var("ROADBOARD_HC_POLL_MS");
    }
}

#[test]
fn cli_handoff_targets_the_selected_machine_project_and_issue() {
    check_targeted_handoff(false);
}

#[test]
fn cli_handoff_requires_native_images_in_the_selected_remote_session() {
    check_targeted_handoff(true);
}

fn check_targeted_handoff(with_images: bool) {
    use std::process::Command;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let project = home.join("remote projects/alpha");
    let config = home.join(".config/roadboard");
    let bin = home.join(".local/bin");
    for folder in [&project, &config, &bin] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(project.join("PROJECT.md"), "+++\nname = \"Alpha\"\n+++\n").unwrap();
    std::fs::write(
        home.join("roadmap.md"),
        "## Topic\n- [ ] Selected issue  [[r1]]\n- [ ] Other  [[r2]]\n",
    )
    .unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "path = \"{}/roadmap.md\"\nherdr_bin = \"hc-stub\"\nobsidian_bin = \"false\"\n",
            home.display()
        ),
    )
    .unwrap();
    write_exec(&bin.join("pgrep"), "#!/bin/sh\nexit 1\n");
    write_exec(
        &bin.join("connect"),
        r#"#!/usr/bin/env python3
import json, struct, sys
from pathlib import Path
home = Path.home()
reader = sys.stdin.buffer
def frame(expected):
    channel, kind, length = struct.unpack("<IBI", reader.read(9))
    assert (channel, kind) == expected
    return reader.read(length)
assert json.loads(reader.readline())["method"] == "hello"
print('{"id":1,"result":{"generation":1,"framed":true}}', flush=True)
request = json.loads(frame((0, 0)))
assert request["method"] == "terminal.attach"
assert request["params"]["terminal"] == "remote/t42"
terminal = {"address":"remote/t42", "created_ms":123, "state":"live",
            "cwd":str(home/"remote projects/alpha"), "status":{"app":"claude-code","state":"idle"}}
if (home/"wrong-machine").exists():
    terminal["address"] = "other/t42"
payload = json.dumps({"id":2, "result":{"channel":7, "automatic_input":True, "terminal":terminal}}).encode()
sys.stdout.buffer.write(struct.pack("<IBI", 0, 0, len(payload)) + payload)
sys.stdout.buffer.flush()
if terminal["address"] != "remote/t42" and not reader.peek(1):
    sys.exit(0)
(home/"pasted").write_bytes(frame((7, 6)))
"#,
    );
    write_exec(
        &bin.join("hc-stub"),
        r#"#!/bin/sh
set -eu
root="$HOME/remote projects"
case "$1" in
  machine) echo '{"machines":[{"name":"remote","state":"connected"}]}' ;;
  exec)
    [ "$2" = --on ] && [ "$3" = remote ] || exit 1
    shift 5
    if [ "$1" = -i ]; then
      if [ -e "$HOME/fail-upload" ] && [ "${10}" != 0 ]; then exit 17; fi
      shift
    fi
    [ "$1" = -- ]
    shift
    export HERDR_PROJECTS_ROOT="$root"
    exec "$@" ;;
  ls) printf '{"terminals":[{"address":"t1","cwd":"%s/alpha"},{"address":"remote/t1","cwd":"%s"},{"address":"remote/t2","cwd":"%s/alpha"}]}\n' "$root" "$HOME" "$root" ;;
  get)
    case "$2" in
      remote/t2) echo '{"labels":{"herdr.space":"sp-project"}}' ;;
      remote/t42) printf '{"address":"remote/t42","cols":100,"rows":30,"state":"live","created_ms":123,"cwd":"%s/alpha","status":{"app":"claude-code","state":"idle"}}\n' "$root" ;;
      *) echo '{"labels":{"herdr.space":"sp-wrong"}}' ;;
    esac ;;
  run)
    echo "$*" >> "$HOME/runs"
    echo '{"address":"remote/t42"}' ;;
  connect) exec "$HOME/.local/bin/connect" ;;
  read)
    [ "$3" = remote/t42 ] && [ -s "$HOME/pasted" ] || exit 1
    printf '%s\n' '{"text":"❯ [Image #1] [Image #2]\n────────"}' ;;
  send)
    printf '%s\n' "$3" "$4" >> "$HOME/deliveries"
    echo '{"ok":true}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_roadboard"));
        cmd.env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin");
        cmd
    };
    let mut daemon = cli().args(["daemon", "run"]).spawn().unwrap();
    let socket = home.join(".local/share/roadboard/roadboard.sock");
    let _client = roadboard::client::Client::connect(&socket).unwrap();
    let listed = cli()
        .args(["projects", "--machine", "remote"])
        .output()
        .unwrap();
    let name = "复现 'case' $log.bin";
    let source = home.join(name);
    let original = vec![0x9b; 9 * 1024 * 1024];
    std::fs::write(&source, &original).unwrap();
    let mut add = cli();
    add.args(["attachments", "r1", "--add"]).arg(&source);
    let images = ["a photo.PNG", "b's image.jpg"];
    if with_images {
        for image in images {
            let path = home.join(image);
            std::fs::write(&path, image).unwrap();
            add.arg(path);
        }
    }
    let added = add.output().unwrap();
    let attached: serde_json::Value = serde_json::from_slice(&added.stdout).unwrap_or_default();
    let files = attached["files"].as_array().unwrap();
    std::fs::write(&source, "updated separately").unwrap();
    let send = || {
        let mut command = cli();
        command.args([
            "handoff",
            "r1",
            "--project",
            "alpha",
            "--machine",
            "remote",
            "--note=one shot",
        ]);
        for file in files {
            command.args(["--attachment", file["key"].as_str().unwrap()]);
        }
        command.output().unwrap()
    };
    std::fs::write(home.join("fail-upload"), "").unwrap();
    let failed = send();
    let unchanged = std::fs::read_to_string(home.join("roadmap.md")).unwrap();
    let partial = std::fs::read_dir(project.join("uploads/roadboard"))
        .unwrap()
        .count();
    std::fs::remove_file(home.join("fail-upload")).unwrap();
    let wrong_destination = with_images.then(|| {
        std::fs::write(home.join("wrong-machine"), "").unwrap();
        let wrong = send();
        std::fs::remove_file(home.join("wrong-machine")).unwrap();
        let sent = home.join("pasted").exists() || home.join("deliveries").exists();
        let after = std::fs::read_to_string(home.join("roadmap.md")).unwrap();
        (wrong, sent, after)
    });
    let success = send();
    std::fs::write(project.join("PROJECT.md"), "+++\narchived = true\n+++\n").unwrap();
    let rejected = send();
    let snapshot = cli().arg("show").output().unwrap();
    let _ = daemon.kill();
    daemon.wait().unwrap();
    assert!(added.status.success(), "{added:?}");
    assert_eq!(files.last().unwrap()["name"], name);
    assert_eq!(files.last().unwrap()["image"], false);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("No issue sent."));
    assert_eq!(partial, 0);
    assert!(unchanged.contains("[ ] Selected issue"));
    if let Some((wrong, sent, after)) = wrong_destination {
        assert!(!wrong.status.success());
        assert!(
            String::from_utf8_lossy(&wrong.stderr).contains("Image paste failed. No issue sent.")
        );
        assert!(!sent);
        assert_eq!(after, unchanged);
    }
    assert!(listed.status.success(), "{listed:?}");
    let catalog: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(catalog["machine"], "remote");
    assert_eq!(catalog["projects"][0]["slug"], "alpha");
    assert!(success.status.success(), "{success:?}");
    assert!(!rejected.status.success());
    let runs = std::fs::read_to_string(home.join("runs")).unwrap();
    assert_eq!(runs.lines().count(), if with_images { 2 } else { 1 });
    assert!(runs.contains(&format!("--cwd {} --on remote", project.display())));
    assert!(runs.contains("herdr.space=sp-project"));
    assert!(runs.contains("hp_project=alpha"));
    let deliveries = std::fs::read_to_string(home.join("deliveries")).unwrap();
    assert!(deliveries.starts_with("remote/t42\n"));
    assert!(deliveries.contains("Selected issue") && deliveries.contains("one shot"));
    let uploaded = std::fs::read_dir(project.join("uploads/roadboard"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join(name))
        .find(|path| deliveries.contains(path.to_str().unwrap()))
        .unwrap();
    if with_images {
        let batch = uploaded.parent().unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join("pasted")).unwrap(),
            format!(
                "\x1b[200~'{}/{}'\n\"{}/{}\"\x1b[201~",
                batch.display(),
                images[0],
                batch.display(),
                images[1]
            )
        );
        for (index, image) in images.iter().enumerate() {
            assert_eq!(files[index]["image"], true);
            assert_eq!(std::fs::read_to_string(batch.join(image)).unwrap(), *image);
            assert!(!deliveries.contains(image));
        }
        assert!(!deliveries.contains("[Image"));
    }
    assert!(!deliveries.contains(source.to_str().unwrap()));
    assert!(std::fs::read(uploaded).unwrap() == original);
    let show: serde_json::Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    let links = show["coordinator_handoffs"].as_array().unwrap();
    assert_eq!(show["attachments"]["r1"], attached["files"]);
    assert!(show["attachments"]["r2"].is_null());
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["node_id"], "r1");
    assert_eq!(links[0]["project"], "alpha");
    assert_eq!(links[0]["machine"], "remote");
    assert_eq!(links[0]["pane_id"], "t42");
    assert_eq!(show["tree"]["chains"][0]["children"][0]["mark"], "Started");
    assert_eq!(show["tree"]["chains"][0]["children"][1]["mark"], "Open");
}

#[test]
fn hc_local_dispatch_spawns_and_waits() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let work_dir = dir.path().join("repo");
    std::fs::create_dir_all(&work_dir).unwrap();
    let vault_dir = dir.path().join("vault");
    std::fs::create_dir_all(&vault_dir).unwrap();
    let roadmap = vault_dir.join("roadmap.md");
    std::fs::write(&roadmap, "## Chain\n- [ ] Ship Herdr 2 support\n\t^r1\n").unwrap();

    let hc_log = dir.path().join("hc.log");
    let hc_bin = dir.path().join("hc-stub");
    write_exec(
        &hc_bin,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{hc_log}'
case "$1" in
  ls)
    printf '%s\n' '{{"terminals":[]}}'
    ;;
  run)
    printf '%s\n' '{{"address":"t99","state":"live"}}'
    ;;
  get)
    printf '%s\n' '{{"address":"t99","cwd":"{cwd}","state":"live","created_ms":1700000000123,"status":{{"app":"claude-code","state":"idle"}}}}'
    ;;
  send)
    printf '%s\n' '{{"ok":true,"status":"done"}}'
    ;;
  *)
    exit 1
    ;;
esac
"#,
            hc_log = hc_log.display(),
            cwd = work_dir.display(),
        ),
    );

    let obs_bin = dir.path().join("obsidian-stub");
    write_exec(&obs_bin, "#!/bin/sh\nexit 1\n");

    unsafe {
        std::env::set_var("ROADBOARD_HC_POLL_MS", "10");
    }

    let cfg = Config {
        vault_name: "test".into(),
        path: roadmap.clone(),
        obsidian_bin: obs_bin.to_string_lossy().into_owned(),
        herdr_bin: hc_bin.to_string_lossy().into_owned(),
        dispatch: DispatchConfig {
            cwd: work_dir.clone(),
            default_timeout_minutes: 1,
            ..Default::default()
        },
        ..Default::default()
    };

    let paths = Paths {
        config_dir: dir.path().join("cfg"),
        data_dir: dir.path().join("state"),
    };
    paths.ensure().unwrap();
    let store = Arc::new(Mutex::new(Store::open(&paths.db()).unwrap()));
    let gateway = Gateway::new(&cfg.obsidian_bin, &cfg.vault_name, &cfg.path).unwrap();
    let herdr = HerdrCli::new(cfg.herdr_bin.clone());
    let tree = roadboard::parser::parse(&std::fs::read_to_string(&roadmap).unwrap());
    store.lock().unwrap().reconcile_tree(&tree).unwrap();
    store
        .lock()
        .unwrap()
        .set_detail_path("r1", "roadmap-details/r1.md")
        .unwrap();

    let dispatcher = Dispatcher {
        cfg: &cfg,
        store: &store,
        gateway: &gateway,
        herdr: &herdr,
        paths: &paths,
        catalog: None,
        ssh: None,
    };

    let run_id = dispatcher
        .dispatch(&tree, "r1", None, None, None, false, None, None)
        .unwrap();
    let runs = store.lock().unwrap().list_runs("r1").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run_id);
    assert_eq!(runs[0].pane_id.as_deref(), Some("t99"));

    let log_text = std::fs::read_to_string(&hc_log).unwrap();
    assert!(log_text.contains("ROADBOARD_NODE_ID=r1"), "{log_text}");
    assert!(log_text.contains("send --wait --timeout"), "{log_text}");

    unsafe {
        std::env::remove_var("ROADBOARD_HC_POLL_MS");
    }
}
