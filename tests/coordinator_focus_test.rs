//! Hermetic focus checks: no real herdr server or task dispatch.
use std::os::unix::fs::PermissionsExt;

use roadboard::herdr_cli::HerdrCli;
use roadboard::projects::focus_coordinator;
use roadboard::protocol::CoordinatorHandoffDto;

#[test]
fn focus_uses_recorded_server_and_exact_pane_without_dispatch() {
    for remote in [false, true] {
        for state in ["live", "gone", "reused", "offline"] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("calls");
            let bin = dir.path().join("herdr");
            let panes = match state {
                "gone" => "[]".to_string(),
                _ => format!(
                    r#"[{{"pane_id":"w3:p1","workspace_id":"w3","agent":"claude","agent_session":{{"value":"{}"}}}}]"#,
                    if state == "reused" {
                        "different"
                    } else {
                        "original"
                    }
                ),
            };
            std::fs::write(
                &bin,
                format!(
                    r#"#!/bin/sh
printf 'socket=%s args=%s\n' "$HERDR_SOCKET_PATH" "$*" >> '{}'
if [ "$1" = --machine ]; then shift 2; fi
[ '{state}' = offline ] && exit 1
if [ "$1 $2" = 'pane list' ]; then
  printf '%s\n' '{{"result":{{"panes":{panes}}}}}'
elif [ "$1 $2 $3" = 'agent focus w3:p1' ]; then
  printf '%s\n' '{{"result":{{}}}}'
else exit 1; fi
"#,
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let handoff = CoordinatorHandoffDto {
                id: 1,
                node_id: "r1".into(),
                project: "alpha".into(),
                pane_id: "w3:p1".into(),
                machine: remote.then(|| "remote-host".into()),
                socket: (!remote).then(|| "/tmp/original-server.sock".into()),
                session_id: Some("original".into()),
                created_at: "now".into(),
            };
            // The current client's server/machine is deliberately unrelated.
            let herdr = HerdrCli::new(bin.to_string_lossy()).with_machine("wrong-host");
            let result = focus_coordinator(&herdr, &handoff);
            assert_eq!(
                result.is_ok(),
                state == "live",
                "remote={remote} state={state}: {result:?}"
            );
            let calls = std::fs::read_to_string(&log).unwrap();
            assert!(!calls.contains("wrong-host"));
            assert_eq!(calls.contains("agent focus"), state == "live");
            if remote {
                assert!(
                    calls.contains("socket= args=--machine remote-host pane list"),
                    "{calls}"
                );
            } else {
                assert!(
                    calls.contains("socket=/tmp/original-server.sock args=pane list"),
                    "{calls}"
                );
                assert!(!calls.contains("--machine"));
            }
            assert!(!calls.contains("agent prompt"));
            assert!(!calls.contains("open "));
        }
    }
}
