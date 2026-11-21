use std::os::unix::fs::PermissionsExt;

use roadboard::herdr_cli::HerdrCli;
use serde_json::{Value, json};

fn panes_from_snapshot(
    snapshot: Value,
    remote: bool,
) -> roadboard::error::RoadResult<Vec<roadboard::herdr_cli::Pane>> {
    let temporary = tempfile::tempdir().unwrap();
    let binary = temporary.path().join("herdr");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\ncat <<'SNAPSHOT'\n{snapshot}\nSNAPSHOT\n"),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let client = HerdrCli::new(binary.to_string_lossy()).with_socket("/test-server.sock");
    let client = if remote {
        client.with_machine("test-remote")
    } else {
        client
    };
    client.panes(Some("ws"))
}

#[test]
fn pane_snapshot_accepts_explicit_empty_array_and_valid_panes() {
    for remote in [false, true] {
        let empty = panes_from_snapshot(json!({"result": {"panes": []}}), remote).unwrap();
        assert!(empty.is_empty());
        let panes = panes_from_snapshot(json!({"result": {"panes": [
            {"pane_id": "shell", "workspace_id": "ws"},
            {"pane_id": "agent", "workspace_id": "ws", "agent_session": {"value": "native-id"}, "future_field": true}
        ]}}), remote).unwrap();
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].pane_id, "shell");
        assert_eq!(panes[1].session_id(), Some("native-id"));
    }
}

#[test]
fn pane_snapshot_rejects_missing_or_nonarray_panes() {
    for remote in [false, true] {
        for snapshot in [
            json!({}),
            json!({"result": {}}),
            json!({"result": null}),
            json!({"result": []}),
            json!({"result": {"panes": null}}),
            json!({"result": {"panes": {}}}),
            json!({"result": {"panes": "[]"}}),
            json!({"result": {"panes": false}}),
        ] {
            let error = panes_from_snapshot(snapshot, remote)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("invalid `herdr pane list` snapshot"),
                "{error}"
            );
        }
    }
}

#[test]
fn pane_snapshot_rejects_any_malformed_entry_without_dropping_evidence() {
    for remote in [false, true] {
        for malformed in [
            json!(null),
            json!("pane"),
            json!([]),
            json!({"pane_id": "existing-pane"}),
            json!({"workspace_id": "ws"}),
            json!({"pane_id": 42, "workspace_id": "ws"}),
            json!({"pane_id": "existing-pane", "workspace_id": "ws", "agent_session": "invalid"}),
            json!({"pane_id": "existing-pane", "workspace_id": "ws", "agent_session": {"value": 42}}),
        ] {
            let error = panes_from_snapshot(
                json!({"result": {"panes": [
                    {"pane_id": "valid-pane", "workspace_id": "ws"},
                    malformed
                ]}}),
                remote,
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("invalid `herdr pane list` snapshot"),
                "{error}"
            );
        }
    }
}
