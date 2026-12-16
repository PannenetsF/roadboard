//! Integration tests for the loopback WebSocket server, aggregate RPCs,
//! token lifecycle, Origin checks, RFC 6455 framing, and live event forwarding.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use roadboard::cli::{Cli, Cmd};
use roadboard::config::{ChainBinding, Config, DispatchConfig, WebConfig};
use roadboard::daemon::App;
use roadboard::herdr_cli::HerdrCli;
use roadboard::obsidian::Gateway;
use roadboard::paths::Paths;
use roadboard::projects::CoordinatorTarget;
use roadboard::remote::{MachineCatalog, SshBridge};
use roadboard::store::Store;
use roadboard::web_ws::{
    bind_loopback, ensure_web_token, rotate_web_token, serve_listener,
    serve_listener_with_idle_timeout,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

// ---------------------------------------------------------------------------
// Minimal RFC 6455 test client
// ---------------------------------------------------------------------------

struct WsTestClient {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

#[derive(Debug)]
enum ServerFrame {
    Text(String),
    Pong(Vec<u8>),
    Close(Option<u16>),
    Eof,
}

impl WsTestClient {
    async fn raw_upgrade(
        addr: SocketAddr,
        path: &str,
        origin: Option<&str>,
    ) -> (String, Self) {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        req.push_str("\r\n");
        w.write_all(req.as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        let mut reader = BufReader::new(r);
        let mut resp = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 {
                break;
            }
            resp.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        (resp, WsTestClient { reader, writer: w })
    }

    async fn connect(addr: SocketAddr, path: &str, origin: Option<&str>) -> (Self, Value) {
        let (resp, mut client) = Self::raw_upgrade(addr, path, origin).await;
        assert!(
            resp.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "unexpected handshake response:\n{resp}"
        );
        assert!(
            resp.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
            "missing/wrong accept header:\n{resp}"
        );
        let hello = client.recv_json().await;
        assert_eq!(hello["id"], Value::Null);
        assert_eq!(hello["ok"], json!(true));
        assert_eq!(hello["event"], json!("hello"));
        assert_eq!(hello["result"]["server"], json!("roadboard"));
        assert_eq!(hello["result"]["protocol"], json!(1));
        assert_eq!(hello["result"]["auth_required"], json!(true));
        (client, hello)
    }

    async fn send_raw_frame(&mut self, fin: bool, opcode: u8, masked: bool, payload: &[u8]) {
        let mut buf = Vec::with_capacity(payload.len() + 14);
        buf.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0F));
        let mask_bit = if masked { 0x80 } else { 0 };
        if payload.len() < 126 {
            buf.push(mask_bit | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            buf.push(mask_bit | 126);
            buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            buf.push(mask_bit | 127);
            buf.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        if masked {
            let mask = [0x37u8, 0xFA, 0x21, 0x3D];
            buf.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                buf.push(b ^ mask[i & 3]);
            }
        } else {
            buf.extend_from_slice(payload);
        }
        self.writer.write_all(&buf).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn send_text(&mut self, text: &str) {
        self.send_raw_frame(true, 0x1, true, text.as_bytes()).await;
    }

    async fn send_json(&mut self, v: &Value) {
        self.send_text(&v.to_string()).await;
    }

    async fn recv_frame(&mut self) -> ServerFrame {
        let mut hdr = [0u8; 2];
        if self.reader.read_exact(&mut hdr).await.is_err() {
            return ServerFrame::Eof;
        }
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        assert!(!masked, "server frames must be unmasked");
        let len7 = hdr[1] & 0x7F;
        let len: usize = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let mut ext = [0u8; 2];
                self.reader.read_exact(&mut ext).await.unwrap();
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                self.reader.read_exact(&mut ext).await.unwrap();
                u64::from_be_bytes(ext) as usize
            }
            _ => unreachable!(),
        };
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.reader.read_exact(&mut payload).await.unwrap();
        }
        match opcode {
            0x1 => ServerFrame::Text(String::from_utf8(payload).unwrap()),
            0xA => ServerFrame::Pong(payload),
            0x8 => {
                let code = if payload.len() >= 2 {
                    Some(u16::from_be_bytes([payload[0], payload[1]]))
                } else {
                    None
                };
                ServerFrame::Close(code)
            }
            other => panic!("unexpected server opcode {other}"),
        }
    }

    async fn recv_json(&mut self) -> Value {
        match tokio::time::timeout(Duration::from_secs(5), self.recv_frame())
            .await
            .expect("timed out waiting for ws frame")
        {
            ServerFrame::Text(s) => serde_json::from_str(&s).unwrap(),
            other => panic!("expected text frame, got {other:?}"),
        }
    }

    async fn recv_reply_for(&mut self, req_id: u64) -> Value {
        loop {
            let v = self.recv_json().await;
            if v["id"] == json!(req_id) {
                return v;
            }
        }
    }

    async fn auth(&mut self, req_id: u64, token: &str) -> Value {
        self.send_json(&json!({
            "req_id": req_id,
            "auth": { "token": token }
        }))
        .await;
        self.recv_json().await
    }
}

// ---------------------------------------------------------------------------
// Test harness: builds an isolated App + WS server on 127.0.0.1:0
// ---------------------------------------------------------------------------

struct TestHarness {
    _event_lock: tokio::sync::OwnedMutexGuard<()>,
    _tmp: tempfile::TempDir,
    app: App,
    addr: SocketAddr,
    token: String,
    shutdown_tx: watch::Sender<bool>,
    server_task: tokio::task::JoinHandle<()>,
    cwd: PathBuf,
}

fn event_test_lock() -> Arc<tokio::sync::Mutex<()>> {
    static LOCK: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

impl TestHarness {
    async fn start(idle_timeout: Option<Duration>) -> Self {
        let event_lock = event_test_lock().lock_owned().await;
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        let work = vault.join("work");
        let details_dir = work.join("roadmap-details");
        let cwd = tmp.path().join("workspace");
        std::fs::create_dir_all(&details_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let roadmap = work.join("roadmap.md");
        std::fs::write(
            &roadmap,
            "# Test Roadmap\n\n\
             ## Alpha\n\
             - [ ] First task\n\
             \t^r1\n\
             \t- [>] Child task\n\
             \t\t^r2\n\
             - Plain group\n\
             \t- [x] Finished task\n\
             \t\t^r3\n",
        )
        .unwrap();

        // Seed detail note for r1 with frontmatter + description.
        std::fs::write(
            details_dir.join("r1.md"),
            format!(
                "---\nid: r1\nproject: nix-hm\nmachine: devbox\ncwd: {}\n---\n\
                 # First task\n\n## Description\nBuild the WebSocket bridge cleanly.\n",
                cwd.display()
            ),
        )
        .unwrap();

        let paths = Paths {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("config"),
        };
        paths.ensure().unwrap();
        let token = ensure_web_token(&paths).unwrap();

        // Non-existent stub binaries so no real obsidian/herdr is ever called.
        let cfg = Config {
            vault_name: "test-vault".into(),
            path: roadmap.clone(),
            obsidian_bin: tmp.path().join("no-obsidian").to_string_lossy().into_owned(),
            herdr_bin: tmp.path().join("no-herdr").to_string_lossy().into_owned(),
            dispatch: DispatchConfig {
                harness: "claude".into(),
                cwd: cwd.clone(),
                default_timeout_minutes: 45,
                extra_agent_args: vec![],
            },
            stages: vec![],
            chains: vec![ChainBinding {
                name: "Alpha".into(),
                cwd: Some(cwd.clone()),
                harness: Some("claude".into()),
                timeout_minutes: Some(30),
                workspace: Some("ws-alpha".into()),
                machine: None,
            }],
            web: WebConfig {
                enabled: true,
                bind: "127.0.0.1:0".into(),
                allowed_origins: WebConfig::default().allowed_origins,
            },
        };

        let store = Store::open(&paths.db()).unwrap();
        let loaded = roadboard::reconcile::load(&roadmap).unwrap();
        store.reconcile_tree(&loaded.tree).unwrap();

        // Seed comments, runs, and a coordinator handoff for r1.
        store.add_comment("r1", None, "user", "first comment").unwrap();
        store.add_comment("r1", None, "agent:1", "second comment").unwrap();
        let run1 = store
            .create_run(
                "r1",
                "run",
                "claude",
                &cwd.to_string_lossy(),
                "[]",
                "prompt 1",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .finish_run(run1, "done", Some("ok"), Some("run 1 done"))
            .unwrap();
        let run2 = store
            .create_run(
                "r1",
                "review",
                "claude",
                &cwd.to_string_lossy(),
                "[]",
                "prompt 2",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .finish_run(run2, "done", Some("ok"), Some("run 2 done"))
            .unwrap();
        store
            .record_coordinator_handoff(
                "r1",
                "nix-hm",
                &CoordinatorTarget {
                    pane_id: "w1:p2".into(),
                    machine: None,
                    socket: Some("/tmp/herdr.sock".into()),
                    session_id: Some("sess-1".into()),
                },
            )
            .unwrap();

        // Force direct offline gateway path: obsidian binary doesn't exist and
        // Gateway::new only records the path; we test direct file writes via
        // Gateway::direct_only or offline fallback.
        let gateway = Gateway::new(&cfg.obsidian_bin, &cfg.vault_name, &cfg.path).unwrap();
        let herdr = HerdrCli::new(&cfg.herdr_bin);
        let catalog = MachineCatalog::new(cfg.herdr_bin.clone());
        let ssh = SshBridge::new(paths.ssh_dir());

        let app = App {
            cfg: Arc::new(cfg),
            paths: Arc::new(paths),
            store: Arc::new(Mutex::new(store)),
            gateway: Arc::new(gateway),
            herdr: Arc::new(herdr),
            catalog: Arc::new(catalog),
            ssh: Arc::new(ssh),
        };

        let listener = bind_loopback("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let app_srv = app.clone();
        let server_task = tokio::spawn(async move {
            match idle_timeout {
                Some(d) => serve_listener_with_idle_timeout(listener, app_srv, shutdown_rx, d).await,
                None => serve_listener(listener, app_srv, shutdown_rx).await,
            }
        });

        TestHarness {
            _event_lock: event_lock,
            _tmp: tmp,
            app,
            addr,
            token,
            shutdown_tx,
            server_task,
            cwd,
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.server_task).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn origin_allowlist_and_paths() {
    let h = TestHarness::start(None).await;

    // 1. Disallowed Origin -> 403 Forbidden.
    let (resp, _) = WsTestClient::raw_upgrade(h.addr, "/ws", Some("https://evil.example")).await;
    assert!(
        resp.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "expected 403, got:\n{resp}"
    );

    // 2. Unknown path -> 404 Not Found.
    let (resp, _) = WsTestClient::raw_upgrade(h.addr, "/nope", None).await;
    assert!(
        resp.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "expected 404, got:\n{resp}"
    );

    // 3. Allowed Origin with uppercase + trailing slash -> 101 + hello.
    let (_c1, _) =
        WsTestClient::connect(h.addr, "/ws", Some("HTTPS://HERDR-MLDEV.BYTED.ORG/")).await;

    // 4. Allowed localhost origin on "/" path -> 101 + hello.
    let (_c2, _) = WsTestClient::connect(h.addr, "/", Some("http://localhost:5173")).await;

    // 5. Missing Origin -> allowed.
    let (_c3, _) = WsTestClient::connect(h.addr, "/ws", None).await;

    h.shutdown().await;
}

#[tokio::test]
async fn unauth_rejects_rpcs_leaks_zero_events_and_times_out_with_4401() {
    let h = TestHarness::start(Some(Duration::from_millis(250))).await;

    let (mut client, _) = WsTestClient::connect(h.addr, "/ws", None).await;

    // Ping is permitted before auth.
    client
        .send_json(&json!({"req_id": 1, "request": {"type": "ping"}}))
        .await;
    let pong = client.recv_json().await;
    assert_eq!(pong, json!({"id": 1, "ok": true, "result": {"ok": true}}));

    // Any other RPC is rejected with unauthorized.
    client
        .send_json(&json!({"req_id": 2, "request": {"type": "get_board_snapshot"}}))
        .await;
    let err = client.recv_json().await;
    assert_eq!(err["id"], json!(2));
    assert_eq!(err["ok"], json!(false));
    assert_eq!(err["error"]["code"], json!("unauthorized"));
    assert_eq!(err["error"]["message"], json!("authentication required"));

    // Broadcast daemon events MUST NOT reach an unauthenticated socket.
    roadboard::events::run_update();
    roadboard::events::publish(
        serde_json::to_string(&roadboard::protocol::Frame::event("tree_changed")).unwrap(),
    );

    // Wait for idle timeout -> must receive Close 4401 with zero events in between.
    let frame = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
        .await
        .expect("expected 4401 close on idle");
    match frame {
        ServerFrame::Close(Some(4401)) => {}
        other => panic!("expected Close(4401), got {other:?}"),
    }

    h.shutdown().await;
}

#[tokio::test]
async fn auth_failure_4401_and_immediate_token_rotation() {
    let h = TestHarness::start(None).await;

    // Wrong token -> error frame + Close 4401.
    let (mut bad, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    let resp = bad.auth(10, "0000000000000000000000000000000000000000000000000000000000000000").await;
    assert_eq!(resp["id"], json!(10));
    assert_eq!(resp["ok"], json!(false));
    assert_eq!(resp["error"]["code"], json!("unauthorized"));
    assert_eq!(resp["error"]["message"], json!("invalid token"));
    match bad.recv_frame().await {
        ServerFrame::Close(Some(4401)) => {}
        other => panic!("expected Close(4401), got {other:?}"),
    }

    // Valid token succeeds.
    let (mut good, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    let ok = good.auth(11, &h.token).await;
    assert_eq!(ok["id"], json!(11));
    assert_eq!(ok["ok"], json!(true));
    assert_eq!(ok["result"]["authenticated"], json!(true));
    assert_eq!(ok["result"]["server"], json!("roadboard"));
    assert_eq!(ok["result"]["protocol"], json!(1));
    assert_eq!(
        ok["result"]["capabilities"],
        json!(["coordinator_handoff_v1", "web_snapshot_v1"])
    );

    // Rotate token on disk: old token immediately fails, new token immediately succeeds.
    let new_token = rotate_web_token(&h.app.paths).unwrap();
    assert_ne!(new_token, h.token);

    let (mut stale, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    let stale_resp = stale.auth(12, &h.token).await;
    assert_eq!(stale_resp["ok"], json!(false));
    assert_eq!(stale_resp["error"]["code"], json!("unauthorized"));
    match stale.recv_frame().await {
        ServerFrame::Close(Some(4401)) => {}
        other => panic!("expected Close(4401) for rotated-out token, got {other:?}"),
    }

    let (mut fresh, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    let fresh_resp = fresh.auth(13, &new_token).await;
    assert_eq!(fresh_resp["ok"], json!(true));
    assert_eq!(fresh_resp["result"]["authenticated"], json!(true));

    h.shutdown().await;
}

#[tokio::test]
async fn snapshot_bundle_mutations_cas_shutdown_and_live_events() {
    let h = TestHarness::start(None).await;

    let (mut c1, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    assert_eq!(c1.auth(1, &h.token).await["ok"], json!(true));

    let (mut c2, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    assert_eq!(c2.auth(1, &h.token).await["ok"], json!(true));

    // 1. GetBoardSnapshot schema & values.
    c1.send_json(&json!({"req_id": 2, "request": {"type": "get_board_snapshot"}}))
        .await;
    let snap = c1.recv_reply_for(2).await;
    assert_eq!(snap["ok"], json!(true), "snapshot failed: {snap}");
    let res = &snap["result"];
    assert_eq!(res["meta"]["vault_name"], json!("test-vault"));
    assert_eq!(res["meta"]["title"], json!("Test Roadmap"));
    assert_eq!(res["meta"]["file"], res["meta"]["path"]);
    assert!(res["meta"]["file"].as_str().unwrap().ends_with("roadmap.md"));
    assert!(res["meta"]["mtime_ms"].is_i64());
    assert!(res["meta"]["size"].as_u64().unwrap() > 0);
    assert!(res["meta"]["details_dir"].as_str().unwrap().ends_with("roadmap-details"));
    assert_eq!(res["defaults"]["harness"], json!("claude"));
    assert_eq!(res["defaults"]["cwd"], json!(h.cwd.to_string_lossy()));
    assert_eq!(res["defaults"]["default_timeout_minutes"], json!(45));
    assert_eq!(res["defaults"]["chains"].as_array().unwrap().len(), 1);
    assert!(res["machines"].is_array());
    assert!(res["projects"].is_array());
    assert!(res["projects_root"].is_string());
    assert_eq!(res["tree"]["title"], json!("Test Roadmap"));
    assert_eq!(res["tree"]["chains"][0]["title"], json!("Alpha"));

    let r1 = &res["node_summaries"]["r1"];
    assert_eq!(r1["own_project"], json!("nix-hm"));
    assert_eq!(r1["own_machine"], json!("devbox"));
    assert_eq!(r1["own_cwd"], json!(h.cwd.to_string_lossy()));
    // 2 explicit comments + 1 automatic human comment from record_coordinator_handoff
    assert_eq!(r1["comment_count"], json!(3));
    assert_eq!(r1["run_count"], json!(2));
    assert_eq!(r1["latest_run"]["stage"], json!("review"));
    assert_eq!(r1["latest_run"]["result_summary"], json!("run 2 done"));
    assert_eq!(r1["latest_handoff"]["project"], json!("nix-hm"));
    assert_eq!(r1["latest_handoff"]["pane_id"], json!("w1:p2"));
    assert_eq!(r1["has_detail"], json!(true));
    assert_eq!(r1["has_description"], json!(true));

    let r2 = &res["node_summaries"]["r2"];
    assert_eq!(r2["own_project"], Value::Null);
    assert_eq!(r2["comment_count"], json!(0));
    assert_eq!(r2["run_count"], json!(0));
    assert_eq!(r2["latest_run"], Value::Null);
    assert_eq!(r2["latest_handoff"], Value::Null);
    assert_eq!(r2["has_detail"], json!(false));
    assert_eq!(r2["has_description"], json!(false));

    // 2. GetNodeBundle (probe_binding = false).
    c1.send_json(&json!({
        "req_id": 3,
        "request": {"type": "get_node_bundle", "id": "r1", "probe_binding": false}
    }))
    .await;
    let bundle = c1.recv_reply_for(3).await;
    assert_eq!(bundle["ok"], json!(true), "bundle failed: {bundle}");
    let b = &bundle["result"];
    assert_eq!(b["id"], json!("r1"));
    assert_eq!(b["detail"]["exists"], json!(true));
    assert_eq!(b["detail"]["frontmatter"]["project"], json!("nix-hm"));
    assert_eq!(b["detail"]["frontmatter"]["machine"], json!("devbox"));
    assert_eq!(
        b["detail"]["description"],
        json!("Build the WebSocket bridge cleanly.")
    );
    assert_eq!(b["comments"].as_array().unwrap().len(), 3);
    assert_eq!(b["runs"].as_array().unwrap().len(), 2);
    assert_eq!(b["handoffs"].as_array().unwrap().len(), 1);
    assert_eq!(b["binding"]["machine"], json!("devbox"));
    assert_eq!(b["binding"]["project"], json!("nix-hm"));
    assert_eq!(b["binding"]["bound_workspace"], json!("ws-alpha"));
    assert_eq!(b["binding"]["has_description"], json!(true));
    assert_eq!(b["binding"]["cwd_exists"], Value::Null); // remote + probe_binding=false
    assert_eq!(b["binding"]["needs_binding"], json!(false));
    assert_eq!(b["binding"]["sources"]["project"], json!("detail:r1"));
    assert_eq!(b["binding"]["sources"]["workspace"], json!("chain"));
    assert!(b["binding"].get("open_workspaces").is_none());

    // Local node r2 checks cwd_exists locally without probing herdr.
    c1.send_json(&json!({
        "req_id": 4,
        "request": {"type": "get_node_bundle", "id": "r2", "probe_binding": false}
    }))
    .await;
    let b2 = c1.recv_reply_for(4).await;
    assert_eq!(b2["ok"], json!(true));
    assert_eq!(b2["result"]["binding"]["machine"], json!("devbox")); // inherited from r1
    assert_eq!(b2["result"]["binding"]["project"], json!("nix-hm")); // inherited from r1
    assert_eq!(b2["result"]["binding"]["sources"]["project"], json!("ancestor:r1"));

    // 3. SetMark CAS success (canonical target) -> c2 receives tree_changed event.
    c1.send_json(&json!({
        "req_id": 5,
        "request": {
            "type": "set_mark",
            "target": {"id": "r1"},
            "mark": "x",
            "expected": " "
        }
    }))
    .await;
    let mark_ok = c1.recv_reply_for(5).await;
    assert_eq!(mark_ok["ok"], json!(true), "set_mark failed: {mark_ok}");
    assert_eq!(mark_ok["result"]["mark"], json!("x"));

    let ev = c2.recv_json().await;
    assert_eq!(
        ev,
        json!({"id": null, "ok": true, "event": "tree_changed"})
    );

    // 4. SetMark CAS mismatch -> stale error.
    c1.send_json(&json!({
        "req_id": 6,
        "request": {
            "type": "set_mark",
            "id": "r1",
            "mark": "/",
            "expected": " "
        }
    }))
    .await;
    let stale_err = c1.recv_reply_for(6).await;
    assert_eq!(stale_err["ok"], json!(false));
    assert_eq!(stale_err["error"]["code"], json!("stale"));

    // 5. SetMark shorthand `"id": "r1"` with matching expected `"x"` -> succeeds.
    c1.send_json(&json!({
        "req_id": 7,
        "request": {
            "type": "set_mark",
            "id": "r1",
            "mark": "/",
            "expected": "x"
        }
    }))
    .await;
    let shorthand_ok = c1.recv_reply_for(7).await;
    assert_eq!(shorthand_ok["ok"], json!(true));
    assert_eq!(shorthand_ok["result"]["mark"], json!("/"));
    assert_eq!(c2.recv_json().await["event"], json!("tree_changed"));

    // 6. AddTask -> creates new task and emits tree_changed.
    c1.send_json(&json!({
        "req_id": 8,
        "request": {
            "type": "add_task",
            "target_id": "r1",
            "text": "Added via WS",
            "as_child": true
        }
    }))
    .await;
    let added = c1.recv_reply_for(8).await;
    assert_eq!(added["ok"], json!(true), "add_task failed: {added}");
    let new_id = added["result"]["id"].as_str().unwrap().to_string();
    assert!(new_id.starts_with('r'));
    assert_eq!(c2.recv_json().await["event"], json!("tree_changed"));

    // 7. Comment -> emits run_update.
    c1.send_json(&json!({
        "req_id": 9,
        "request": {
            "type": "comment",
            "node_id": "r1",
            "run_id": null,
            "body": "hello from web"
        }
    }))
    .await;
    let cm = c1.recv_reply_for(9).await;
    assert_eq!(cm["ok"], json!(true));
    assert_eq!(
        c2.recv_json().await,
        json!({"id": null, "ok": true, "event": "run_update"})
    );

    for request in [
        json!({"type": "attachments", "id": "r1", "add": ["/tmp/example.txt"]}),
        json!({"type": "handoff_to_coordinator", "id": "r1", "project": "alpha", "attachments": ["key"]}),
    ] {
        c1.send_json(&json!({"req_id": 12, "request": request}))
            .await;
        let denied = c1.recv_reply_for(12).await;
        assert_eq!(denied["error"]["code"], "forbidden");
        assert_eq!(
            denied["error"]["message"],
            "attachments are unix-socket only"
        );
    }

    // 8. Shutdown over WS -> forbidden, server stays alive.
    c1.send_json(&json!({
        "req_id": 10,
        "request": {"type": "shutdown"}
    }))
    .await;
    let shut = c1.recv_reply_for(10).await;
    assert_eq!(shut["ok"], json!(false));
    assert_eq!(shut["error"]["code"], json!("forbidden"));
    assert_eq!(
        shut["error"]["message"],
        json!("shutdown is unix-socket only")
    );

    // Confirm server is still alive after rejected shutdown.
    c1.send_json(&json!({"req_id": 11, "request": {"type": "ping"}}))
        .await;
    assert_eq!(c1.recv_reply_for(11).await["ok"], json!(true));

    // Graceful server shutdown sends Close 1001 to open clients.
    let _ = h.shutdown_tx.send(true);
    let close_frame = tokio::time::timeout(Duration::from_secs(2), c2.recv_frame())
        .await
        .expect("expected Close 1001 on shutdown");
    match close_frame {
        ServerFrame::Close(Some(1001)) => {}
        other => panic!("expected Close(1001), got {other:?}"),
    }
    h.shutdown().await;
}

#[tokio::test]
async fn fragmented_frames_interleaved_ping_pong_and_protocol_errors() {
    let h = TestHarness::start(None).await;

    // 1. Fragmented text frame with interleaved Ping/Pong.
    let (mut c, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    let msg = json!({"req_id": 42, "request": {"type": "ping"}}).to_string();
    let split = msg.len() / 2;

    // First fragment (FIN=0, opcode=0x1).
    c.send_raw_frame(false, 0x1, true, &msg.as_bytes()[..split])
        .await;
    // Interleaved Ping (FIN=1, opcode=0x9).
    c.send_raw_frame(true, 0x9, true, b"ping-payload").await;
    match c.recv_frame().await {
        ServerFrame::Pong(p) => assert_eq!(p, b"ping-payload"),
        other => panic!("expected Pong, got {other:?}"),
    }
    // Final continuation fragment (FIN=1, opcode=0x0).
    c.send_raw_frame(true, 0x0, true, &msg.as_bytes()[split..])
        .await;
    let reply = c.recv_json().await;
    assert_eq!(reply, json!({"id": 42, "ok": true, "result": {"ok": true}}));

    // 2. Unmasked client frame -> Close 1002.
    let (mut c_unmasked, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    c_unmasked.send_raw_frame(true, 0x1, false, b"{}").await;
    match c_unmasked.recv_frame().await {
        ServerFrame::Close(Some(1002)) => {}
        other => panic!("expected Close(1002) for unmasked frame, got {other:?}"),
    }

    // 3. Binary frame -> Close 1003.
    let (mut c_bin, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    c_bin.send_raw_frame(true, 0x2, true, &[1, 2, 3]).await;
    match c_bin.recv_frame().await {
        ServerFrame::Close(Some(1003)) => {}
        other => panic!("expected Close(1003) for binary frame, got {other:?}"),
    }

    // 4. Invalid UTF-8 in text frame -> Close 1007.
    let (mut c_utf8, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    c_utf8
        .send_raw_frame(true, 0x1, true, &[0xFF, 0xFE, 0xFD])
        .await;
    match c_utf8.recv_frame().await {
        ServerFrame::Close(Some(1007)) => {}
        other => panic!("expected Close(1007) for invalid UTF-8, got {other:?}"),
    }

    h.shutdown().await;
}

#[test]
fn cli_web_token_and_config_web_section() {
    let cli = Cli::try_parse_from(["roadboard", "web-token"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::WebToken { rotate: false }));

    let cli_rot = Cli::try_parse_from(["roadboard", "web-token", "--rotate"]).unwrap();
    assert!(matches!(cli_rot.cmd, Cmd::WebToken { rotate: true }));

    // Default [web] config when omitted.
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.web.enabled);
    assert_eq!(cfg.web.bind, "127.0.0.1:7319");
    assert!(
        cfg.web
            .allowed_origins
            .contains(&"https://herdr-mldev.byted.org".to_string())
    );

    // Custom [web] config.
    let cfg2: Config = toml::from_str(
        r#"
[web]
enabled = false
bind = "127.0.0.1:7999"
allowed_origins = ["http://localhost:3000"]
"#,
    )
    .unwrap();
    assert!(!cfg2.web.enabled);
    assert_eq!(cfg2.web.bind, "127.0.0.1:7999");
    assert_eq!(cfg2.web.allowed_origins, vec!["http://localhost:3000"]);
}

#[test]
fn store_bulk_helpers_comment_counts_and_latest_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("rb.db")).unwrap();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "one")
        .unwrap();
    store
        .upsert_node("r2", "task", "C", None, 1, 2, "", ' ', "two")
        .unwrap();

    store.add_comment("r1", None, "user", "a").unwrap();
    store.add_comment("r1", None, "user", "b").unwrap();
    store.add_comment("r2", None, "user", "c").unwrap();

    let counts = store.comment_counts().unwrap();
    assert_eq!(counts.get("r1"), Some(&2));
    assert_eq!(counts.get("r2"), Some(&1));

    let run1 = store
        .create_run("r1", "s1", "claude", "/tmp", "[]", "p1", None, None, None, None, None, None, None)
        .unwrap();
    store.finish_run(run1, "done", Some("ok"), Some("first")).unwrap();
    let run2 = store
        .create_run("r1", "s2", "claude", "/tmp", "[]", "p2", None, None, None, None, None, None, None)
        .unwrap();
    store.finish_run(run2, "failed", Some("fail"), Some("second")).unwrap();

    let latest = store.latest_runs_by_node().unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest["r1"].id, run2);
    assert_eq!(latest["r1"].stage, "s2");
    assert_eq!(latest["r1"].result_summary.as_deref(), Some("second"));

    let rc = store.run_counts().unwrap();
    assert_eq!(rc.get("r1"), Some(&2));
    assert_eq!(rc.get("r2"), None);
}

#[tokio::test]
async fn unauth_deadline_not_reset_by_repeated_pings() {
    let h = TestHarness::start(Some(Duration::from_millis(250))).await;
    let (mut client, _) = WsTestClient::connect(h.addr, "/ws", None).await;

    let started = tokio::time::Instant::now();
    let mut got_4401 = false;
    for i in 1..=25u64 {
        // Alternate JSON ping RPC and RFC 6455 Ping control frames every 40ms.
        // Without a fixed deadline, these would reset the 250ms timer forever.
        if i % 2 == 1 {
            let msg = json!({"req_id": i, "request": {"type": "ping"}}).to_string();
            let mut buf = Vec::with_capacity(msg.len() + 14);
            buf.push(0x81);
            buf.push(0x80 | (msg.len() as u8));
            let mask = [0x11, 0x22, 0x33, 0x44];
            buf.extend_from_slice(&mask);
            for (idx, &b) in msg.as_bytes().iter().enumerate() {
                buf.push(b ^ mask[idx & 3]);
            }
            if client.writer.write_all(&buf).await.is_err() {
                break;
            }
            let _ = client.writer.flush().await;
        } else {
            let mut buf = vec![0x89, 0x82, 0x11, 0x22, 0x33, 0x44, b'h' ^ 0x11, b'i' ^ 0x22];
            if client.writer.write_all(&buf).await.is_err() {
                break;
            }
            let _ = client.writer.flush().await;
            buf.clear();
        }

        match tokio::time::timeout(Duration::from_millis(50), client.recv_frame()).await {
            Ok(ServerFrame::Close(Some(4401))) => {
                got_4401 = true;
                break;
            }
            Ok(ServerFrame::Text(_)) | Ok(ServerFrame::Pong(_)) => {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            Ok(other) => panic!("unexpected frame before 4401 close: {other:?}"),
            Err(_) => {}
        }
    }

    assert!(
        got_4401,
        "expected Close(4401) even while sending repeated pings"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "auth deadline appears to have been extended: elapsed={:?}",
        started.elapsed()
    );

    h.shutdown().await;
}

#[tokio::test]
async fn oversized_single_http_header_line_without_newline_rejected_cleanly() {
    let h = TestHarness::start(None).await;

    let stream = TcpStream::connect(h.addr).await.unwrap();
    let (r, mut w) = stream.into_split();

    // Send 32 KiB of 'A' with NO '\n' and keep the write half open.
    // Server must cap reads at MAX_HTTP_HEADER_BYTES (16 KiB) and reply 400 immediately.
    let payload = vec![b'A'; 32 * 1024];
    let _ = w.write_all(&payload).await;
    let _ = w.flush().await;

    let mut reader = BufReader::new(r);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut status_line))
        .await
        .expect("server hung waiting for newline on oversized header")
        .unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 400 Bad Request"),
        "expected 400 Bad Request, got {status_line:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn delete_task_defaults_hard_false_and_clear_bindings_removes_frontmatter() {
    let h = TestHarness::start(None).await;
    let (mut c, _) = WsTestClient::connect(h.addr, "/ws", None).await;
    assert_eq!(c.auth(1, &h.token).await["ok"], json!(true));

    // 1. Clear project (with null), machine (with ""), and cwd (with null) on r1.
    c.send_json(&json!({
        "req_id": 2,
        "request": {"type": "bind_project", "id": "r1", "project": null}
    }))
    .await;
    let rp = c.recv_reply_for(2).await;
    assert_eq!(rp["ok"], json!(true), "clear project failed: {rp}");
    assert_eq!(rp["result"]["project"], Value::Null);

    c.send_json(&json!({
        "req_id": 3,
        "request": {"type": "bind_machine", "id": "r1", "machine": ""}
    }))
    .await;
    let rm = c.recv_reply_for(3).await;
    assert_eq!(rm["ok"], json!(true), "clear machine failed: {rm}");
    assert_eq!(rm["result"]["machine"], Value::Null);

    c.send_json(&json!({
        "req_id": 4,
        "request": {"type": "bind_cwd", "id": "r1", "cwd": null}
    }))
    .await;
    let rc = c.recv_reply_for(4).await;
    assert_eq!(rc["ok"], json!(true), "clear cwd failed: {rc}");
    assert_eq!(rc["result"]["cwd"], Value::Null);

    // Verify cleared bindings in snapshot while detail + description remain intact.
    c.send_json(&json!({"req_id": 5, "request": {"type": "get_board_snapshot"}}))
        .await;
    let snap = c.recv_reply_for(5).await;
    let r1 = &snap["result"]["node_summaries"]["r1"];
    assert_eq!(r1["own_project"], Value::Null);
    assert_eq!(r1["own_machine"], Value::Null);
    assert_eq!(r1["own_cwd"], Value::Null);
    assert_eq!(r1["has_detail"], json!(true));
    assert_eq!(r1["has_description"], json!(true));

    // 2. Clearing on r2 (no detail file) succeeds without creating a detail note.
    c.send_json(&json!({
        "req_id": 6,
        "request": {"type": "bind_project", "id": "r2", "project": ""}
    }))
    .await;
    assert_eq!(c.recv_reply_for(6).await["ok"], json!(true));
    assert!(
        !roadboard::paths::detail_path(&h.app.cfg.path, "r2").exists(),
        "clearing binding on node without detail file should not create one"
    );

    // 3. Re-bind project and clear again via empty string.
    c.send_json(&json!({
        "req_id": 7,
        "request": {"type": "bind_project", "id": "r1", "project": "nix-hm"}
    }))
    .await;
    assert_eq!(c.recv_reply_for(7).await["result"]["project"], json!("nix-hm"));

    c.send_json(&json!({
        "req_id": 8,
        "request": {"type": "bind_project", "id": "r1", "project": ""}
    }))
    .await;
    assert_eq!(c.recv_reply_for(8).await["result"]["project"], Value::Null);

    // 4. DeleteTask omitting `hard` defaults to soft delete (hard=false, mark="-").
    c.send_json(&json!({
        "req_id": 9,
        "request": {"type": "delete_task", "id": "r2"}
    }))
    .await;
    let del = c.recv_reply_for(9).await;
    assert_eq!(del["ok"], json!(true), "delete_task failed: {del}");
    assert_eq!(del["result"]["hard"], json!(false));
    assert_eq!(del["result"]["mark"], json!("-"));

    h.shutdown().await;
}
