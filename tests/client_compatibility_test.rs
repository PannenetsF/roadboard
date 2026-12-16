use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use roadboard::client::Client;
use roadboard::protocol::{
    ATTACHMENTS_CAPABILITY, COORDINATOR_CAPABILITY, Frame, IMAGE_PASTE_CAPABILITY,
    PROTOCOL_VERSION, Request,
};
use serde_json::{Value, json};

fn hello_request() -> Value {
    json!({
        "type": "hello",
        "client": "roadboard",
        "client_version": env!("CARGO_PKG_VERSION"),
    })
}

fn coordinator_requests() -> Vec<Request> {
    vec![
        Request::ListCoordinatorHandoffs { id: "r1".into() },
        Request::FocusCoordinator {
            id: "r1".into(),
            handoff_id: Some(1),
        },
        Request::HandoffToCoordinator {
            id: "r1".into(),
            project: Some("alpha".into()),
            note: None,
            machine: None,
            attachments: Vec::new(),
        },
    ]
}

fn mock_server(steps: Vec<(Value, Vec<Frame>)>) -> (Client, JoinHandle<()>) {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = Client::connect(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let _directory = directory;
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for (expected, replies) in steps {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
            for reply in replies {
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        }
    });
    (client, server)
}

#[test]
fn legacy_daemon_rejects_coordinator_actions_before_sending_them() {
    for capabilities in [None, Some(json!([])), Some(json!(["unrelated_feature"]))] {
        let mut hello = json!({"server": "roadboard", "protocol": 1, "version": "0.1.0"});
        if let Some(capabilities) = capabilities {
            hello["capabilities"] = capabilities;
        }
        let (mut client, server) = mock_server(vec![
            (hello_request(), vec![Frame::ok(21, hello)]),
            (
                json!({"type": "ping"}),
                vec![Frame::ok(1, json!({"ok": true}))],
            ),
        ]);
        for request in coordinator_requests() {
            let error = client.call(&request).unwrap_err().to_string();
            assert!(error.contains(COORDINATOR_CAPABILITY), "{error}");
            assert!(error.contains("roadboard daemon stop"), "{error}");
            assert!(error.contains("XDG_DATA_HOME"), "{error}");
            assert!(error.contains("no coordinator action was sent"), "{error}");
        }
        assert_eq!(
            client.underlying().read_timeout().unwrap(),
            Some(Duration::from_secs(30))
        );
        assert_eq!(client.call(&Request::Ping).unwrap(), json!({"ok": true}));
        server.join().unwrap();
    }
}

#[test]
fn remote_commands_never_fall_back_to_a_local_only_daemon() {
    let (mut client, server) = mock_server(vec![
        (
            hello_request(),
            vec![Frame::ok(
                21,
                json!({
                    "server":"roadboard", "protocol":PROTOCOL_VERSION,
                    "capabilities":[COORDINATOR_CAPABILITY],
                }),
            )],
        ),
        (json!({"type":"ping"}), vec![Frame::ok(1, json!({}))]),
    ]);
    for request in [
        Request::ListProjects {
            machine: Some("remote".into()),
        },
        Request::HandoffToCoordinator {
            id: "r1".into(),
            machine: Some("remote".into()),
            project: Some("alpha".into()),
            note: None,
            attachments: Vec::new(),
        },
    ] {
        let error = client.call(&request).unwrap_err().to_string();
        assert!(error.contains("targeted_handoff_v1"), "{error}");
    }
    client.call(&Request::Ping).unwrap();
    server.join().unwrap();
}

#[test]
fn file_handoff_does_not_degrade_to_text_on_an_old_daemon() {
    check_file_capabilities(&[COORDINATOR_CAPABILITY], ATTACHMENTS_CAPABILITY);
    check_file_capabilities(
        &[COORDINATOR_CAPABILITY, ATTACHMENTS_CAPABILITY],
        IMAGE_PASTE_CAPABILITY,
    );
}

fn check_file_capabilities(capabilities: &[&str], missing: &str) {
    let (mut client, server) = mock_server(vec![
        (
            hello_request(),
            vec![Frame::ok(
                21,
                json!({
                    "server":"roadboard", "protocol":PROTOCOL_VERSION,
                    "capabilities": capabilities,
                }),
            )],
        ),
        (json!({"type":"ping"}), vec![Frame::ok(1, json!({}))]),
    ]);
    let error = client
        .call(&Request::HandoffToCoordinator {
            id: "r1".into(),
            machine: None,
            project: Some("alpha".into()),
            note: None,
            attachments: vec!["reviewed".into()],
        })
        .unwrap_err();
    assert!(error.to_string().contains(missing));
    client.call(&Request::Ping).unwrap();
    server.join().unwrap();
}

#[test]
fn supported_daemon_negotiates_once_and_dispatches_normally() {
    let mut steps = vec![(
        hello_request(),
        vec![Frame::ok(
            21,
            json!({
                "server": "roadboard", "protocol": PROTOCOL_VERSION,
                "capabilities": [COORDINATOR_CAPABILITY],
            }),
        )],
    )];
    for (request, response_id) in coordinator_requests().into_iter().zip([32, 31, 28]) {
        steps.push((
            serde_json::to_value(request).unwrap(),
            vec![Frame::ok(response_id, json!({"accepted": true}))],
        ));
    }
    let (mut client, server) = mock_server(steps);
    for request in coordinator_requests() {
        assert_eq!(client.call(&request).unwrap(), json!({"accepted": true}));
    }
    server.join().unwrap();
}

#[test]
fn incompatible_protocol_is_rejected_before_coordinator_action() {
    let (mut client, server) = mock_server(vec![(
        hello_request(),
        vec![Frame::ok(
            21,
            json!({
                "server": "roadboard", "protocol": PROTOCOL_VERSION + 1,
                "capabilities": [COORDINATOR_CAPABILITY],
            }),
        )],
    )]);
    let error = client
        .call(&coordinator_requests()[0])
        .unwrap_err()
        .to_string();
    assert!(error.contains("incompatible daemon handshake"), "{error}");
    server.join().unwrap();
}

#[test]
fn uncorrelated_protocol_error_is_not_ignored() {
    let (mut client, server) = mock_server(vec![(
        json!({"type": "ping"}),
        vec![
            Frame::event("tree_changed"),
            Frame::err(0, "unsupported_request", "upgrade required"),
        ],
    )]);
    let error = client.call(&Request::Ping).unwrap_err().to_string();
    assert_eq!(error, "unsupported_request: upgrade required");
    server.join().unwrap();
}

#[test]
fn handshake_deadline_is_not_extended_by_broadcast_events() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = Client::connect(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            hello_request()
        );
        for _ in 0..100 {
            if writeln!(
                stream,
                "{}",
                serde_json::to_string(&Frame::event("tree_changed")).unwrap()
            )
            .is_err()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let started = Instant::now();
    let error = client
        .call(&coordinator_requests()[0])
        .unwrap_err()
        .to_string();
    assert!(error.contains("capability handshake failed"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(client);
    server.join().unwrap();
}

#[test]
fn fragmented_handshake_cannot_extend_the_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = Client::connect(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            hello_request()
        );
        for byte in b"{\"server\":\"roadboard\"}" {
            if stream.write_all(&[*byte]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    });
    let started = Instant::now();
    let error = client
        .call(&coordinator_requests()[0])
        .unwrap_err()
        .to_string();
    assert!(error.contains("capability handshake failed"), "{error}");
    assert!(error.contains("timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(4));
    drop(client);
    server.join().unwrap();
}
