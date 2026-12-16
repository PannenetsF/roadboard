//! Roadboard daemon: single-instance unix-socket server. Clients (CLI, TUI,
//! dispatched agents) connect over NDJSON. The daemon owns the store and all
//! vault mutations; file-watch events refresh state but never dispatch.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::client::Client;
use crate::config::Config;
use crate::error::RoadResult;
use crate::herdr_cli::HerdrCli;
use crate::obsidian::Gateway;
use crate::paths::Paths;
use crate::protocol::{DoneReq, Frame, NodeTarget, Request, TreeSnapshot};
use crate::remote::{MachineCatalog, ReportTransport, SshBridge};
use crate::store::Store;

static ATTACHMENT_EDITS: Mutex<()> = Mutex::new(());

/// Shared, sendable application services. The SQLite connection sits behind a
/// Mutex (short transactions only).
#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub paths: Arc<Paths>,
    pub store: Arc<Mutex<Store>>,
    pub gateway: Arc<Gateway>,
    pub herdr: Arc<HerdrCli>,
    /// herdr SSH-machine catalog + roadboard's own ssh bridge (remote runs).
    pub catalog: Arc<MachineCatalog>,
    pub ssh: Arc<SshBridge>,
}

impl App {
    /// Absolute path of a vault-relative file (work/...).
    pub fn vault_path_of(&self, rel: &str) -> std::path::PathBuf {
        self.cfg
            .path
            .parent()
            .and_then(|p| p.parent())
            .map(|root| root.join(rel))
            .unwrap_or_else(|| std::path::PathBuf::from(rel))
    }
}

/// Daemon entry. Returns immediately if another instance holds the lock.
pub fn run() -> RoadResult<()> {
    let paths = Paths::default();
    paths.ensure()?;
    let cfg = Arc::new(Config::load(&paths.config_file())?);
    let store = Arc::new(Mutex::new(Store::open(&paths.db())?));
    let gateway = Arc::new(Gateway::new(
        cfg.obsidian_bin.clone(),
        cfg.vault_name.clone(),
        &cfg.path,
    )?);
    // Pin the herdr server this daemon was kicked from. The CLI otherwise
    // derives its socket from XDG_CONFIG_HOME (which a roadboard instance may
    // override independently of herdr's config), and HerdrCli scrubs an
    // inherited socket var when unpinned. The pane/workspace still come per
    // dispatch from the request body, not from this daemon's environment.
    let mut herdr_cli = HerdrCli::new(cfg.herdr_bin.clone());
    if let Ok(sock) = std::env::var("HERDR_SOCKET_PATH")
        && !sock.is_empty()
    {
        herdr_cli = herdr_cli.with_socket(sock);
    }
    let herdr = Arc::new(herdr_cli);

    // Remote-machine services: the saved-machine catalog and roadboard's own
    // ssh ControlMaster (separate from herdr's private bridge).
    let catalog = Arc::new(MachineCatalog::new(cfg.herdr_bin.clone()));
    let ssh = Arc::new(SshBridge::new(paths.ssh_dir()));

    // Single-instance lock; a second daemon exits quietly.
    let _guard = match FileGuard::try_lock(paths.lock().as_path()) {
        Some(g) => g,
        None => return Ok(()),
    };

    // Tighten the file creation mask BEFORE binding so the socket is created
    // 0600 atomically (no bind→chmod window). This also hardens the db/logs
    // this single-purpose daemon writes.
    set_safe_umask();

    let sock = paths.socket();
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    // Defense in depth: assert the bound socket is owner-only.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&sock)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    }

    let app = App {
        cfg,
        paths: Arc::new(paths),
        store,
        gateway,
        herdr,
        catalog,
        ssh,
    };

    // Start the remote-report drain/adoption thread before serving clients.
    let _ = crate::remote::RemoteSupervisor::spawn(
        app.paths.clone(),
        app.store.clone(),
        app.cfg.herdr_bin.clone(),
    );

    // File watcher: reconcile the snapshot, then publish a tree_changed event
    // so open TUIs re-render. Never dispatches.
    let watch_app = app.clone();
    let _ = crate::watcher::spawn(&app.cfg.path, move || {
        if let Ok(loaded) = crate::reconcile::load(&watch_app.cfg.path)
            && let Ok(s) = watch_app.store.lock()
            && s.reconcile_tree(&loaded.tree).is_ok()
        {
            let frame = Frame::event("tree_changed");
            if let Ok(line) = serde_json::to_string(&frame) {
                crate::events::publish(line);
            }
        }
    });

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let web_ws_handle = if app.cfg.web.enabled {
        Some(crate::web_ws::spawn(app.clone(), shutdown_rx))
    } else {
        None
    };
    let shutdown_tx = Arc::new(shutdown_tx);

    for stream in listener.incoming().flatten() {
        let app = app.clone();
        let shutdown_tx = shutdown_tx.clone();
        let web_ws_handle = web_ws_handle.clone();
        std::thread::spawn(move || {
            let _ = handle_connection(app, stream, shutdown_tx, web_ws_handle);
        });
    }
    Ok(())
}

/// Startup hook: ensure a daemon is running, spawning a detached instance if
/// the socket is not answering.
pub fn kick(paths: &Paths) -> RoadResult<()> {
    paths.ensure()?;
    if Client::connect(&paths.socket()).is_ok() {
        return Ok(());
    }
    spawn_detached()?;
    // Best-effort wait for the socket.
    for _ in 0..40 {
        if Client::connect(&paths.socket()).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(unix)]
fn spawn_detached() -> RoadResult<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()?;
    // setsid in the child: become a new session/p-group leader so the daemon
    // survives the parent CLI exiting and any terminal process-group cleanup.
    // Safety: between fork and exec the child only calls setsid(), which is
    // async-signal-safe and touches no inherited Rust state.
    unsafe {
        Command::new(exe)
            .arg("daemon")
            .arg("run")
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

fn handle_connection(
    app: App,
    stream: UnixStream,
    shutdown_tx: Arc<tokio::sync::watch::Sender<bool>>,
    web_ws_handle: Option<crate::web_ws::WebWsHandle>,
) -> RoadResult<()> {
    use std::sync::mpsc;
    // One shared writer: request/response loop and the event-forwarder thread
    // both send frames down the same socket.
    let writer = std::sync::Arc::new(std::sync::Mutex::new(stream.try_clone()?));

    // Subscribe this connection to broadcast events (file changes).
    let (tx, rx) = mpsc::channel::<String>();
    let token = crate::events::subscribe(tx);
    let w2 = writer.clone();
    let ev_join = std::thread::spawn(move || {
        while let Ok(frame_line) = rx.recv() {
            let mut buf = frame_line;
            buf.push('\n');
            let mut w = w2.lock().unwrap();
            use std::io::Write;
            if w.write_all(buf.as_bytes()).is_err() {
                break; // client gone
            }
        }
    });

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.trim().is_empty() {
            continue;
        }
        let req = match serde_json::from_str::<Request>(line.trim()) {
            Ok(req) => req,
            Err(_) => {
                if send_frame(
                    &mut *writer.lock().unwrap(),
                    &Frame::err(
                        0,
                        "unsupported_request",
                        "unsupported or malformed request; query hello for daemon capabilities",
                    ),
                )
                .is_err()
                {
                    break;
                }
                continue;
            }
        };
        if matches!(req, Request::Shutdown) {
            let _ = send_frame(
                &mut *writer.lock().unwrap(),
                &Frame::ok(frame_id(&req), serde_json::json!({"shutting_down": true})),
            );
            let _ = shutdown_tx.send(true);
            if let Some(handle) = &web_ws_handle {
                let _ = handle.wait_timeout(std::time::Duration::from_millis(500));
            }
            let _ = std::fs::remove_file(app.paths.socket());
            std::process::exit(0);
        }
        let id = frame_id(&req);
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dispatch(&app, &req)));
        let mut out = writer.lock().unwrap();
        match result {
            Ok(Ok(v)) => {
                let _ = send_frame(&mut *out, &Frame::ok(id, v));
                drop(out);
                // Notify other front-ends of a successful mutation.
                crate::events::emit_for(&req);
            }
            Ok(Err(e)) => {
                let _ = send_frame(&mut *out, &Frame::err(id, "failed", e.to_string()));
            }
            Err(_) => {
                let _ = send_frame(&mut *out, &Frame::err(id, "panic", "handler panicked"));
            }
        }
    }
    crate::events::unsubscribe(token);
    // Dropping tx (when the connection closes) ends the event thread's recv.
    let _ = ev_join.join();
    Ok(())
}

fn frame_id(req: &Request) -> u64 {
    match req {
        Request::Ping => 1,
        Request::GetTree => 2,
        Request::GetBoardSnapshot => 33,
        Request::GetNodeBundle { .. } => 34,
        Request::SetMark { .. } => 3,
        Request::OpenDetail { .. } => 4,
        Request::GetDetail { .. } => 11,
        Request::Attachments { .. } => 38,
        Request::SaveDetail { .. } => 37,
        Request::ResolveBinding { .. } => 12,
        Request::BindCwd { .. } => 13,
        Request::AddTask { .. } => 14,
        Request::AddUnder { .. } => 35,
        Request::AddAfter { .. } => 36,
        Request::EnsureAllIds => 15,
        Request::RenameTask { .. } => 16,
        Request::RenameTitle { .. } => 30,
        Request::DeleteTask { .. } => 17,
        Request::SetDescription { .. } => 18,
        Request::PreviewPrompt { .. } => 19,
        Request::BindWorkspace { .. } => 20,
        Request::Hello { .. } => 21,
        Request::BindMachine { .. } => 22,
        Request::RemoteStatus => 23,
        Request::RemoteProvision { .. } => 24,
        Request::RemoteReap { .. } => 25,
        Request::ListProjects { .. } => 26,
        Request::BindProject { .. } => 27,
        Request::HandoffToCoordinator { .. } => 28,
        Request::FocusCoordinator { .. } => 31,
        Request::ListCoordinatorHandoffs { .. } => 32,
        Request::AddChain { .. } => 29,
        Request::Dispatch(_) => 5,
        Request::Comment(_) => 6,
        Request::Done(_) => 7,
        Request::ListRuns { .. } => 8,
        Request::ListComments { .. } => 9,
        Request::Shutdown => 10,
    }
}

fn send_frame(out: &mut impl Write, frame: &Frame) -> RoadResult<()> {
    let mut s = serde_json::to_string(frame)?;
    s.push('\n');
    out.write_all(s.as_bytes())?;
    Ok(())
}

/// Handle one request against shared services.
pub(crate) fn dispatch(app: &App, req: &Request) -> RoadResult<serde_json::Value> {
    match req {
        Request::Ping => Ok(serde_json::json!({"ok":true})),

        Request::Hello {
            client,
            client_version,
        } => Ok(serde_json::json!({
            "server": "roadboard",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": crate::protocol::PROTOCOL_VERSION,
            "capabilities": [
                crate::protocol::COORDINATOR_CAPABILITY,
                crate::protocol::TARGETED_HANDOFF_CAPABILITY,
                crate::protocol::ATTACHMENTS_CAPABILITY,
                crate::protocol::IMAGE_PASTE_CAPABILITY,
                crate::protocol::WEB_SNAPSHOT_CAPABILITY,
            ],
            "socket": app.paths.socket().to_string_lossy(),
            "client": client,
            "client_version": client_version,
        })),

        // Shutdown is intercepted in handle_connection before dispatch.
        Request::Shutdown => Err(crate::RoadError::Other("shutdown".into())),

        Request::GetTree => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let attachments =
                crate::attachments::Library::new(&app.paths, &app.cfg.path).snapshot(&loaded.tree);
            {
                let store = app.store.lock().unwrap();
                store.reconcile_tree(&loaded.tree)?;
            }
            let snap = TreeSnapshot {
                path: app.cfg.path.to_string_lossy().into_owned(),
                mtime_ms: loaded.mtime_ms,
                size: loaded.size,
                tree: loaded.tree,
            };
            let mut value = serde_json::to_value(snap)?;
            value["attachments"] = serde_json::to_value(attachments)?;
            value["coordinator_handoffs"] =
                serde_json::to_value(app.store.lock().unwrap().all_coordinator_handoffs()?)?;
            Ok(value)
        }

        Request::GetBoardSnapshot => handle_get_board_snapshot(app),

        Request::GetNodeBundle { id, probe_binding } => {
            handle_get_node_bundle(app, id, *probe_binding)
        }

        Request::SetMark {
            target,
            mark,
            expected,
            run_id,
        } => {
            let mark_char = mark.chars().next().unwrap_or(' ');
            let expected_char = expected.as_ref().and_then(|e| e.chars().next());

            // Agent-scoped request: the run binds the node, and the mark is
            // limited to review/blocked. An agent can never set x/done or touch
            // a node that is not its open run.
            if let Some(run) = run_id {
                let bound = app
                    .store
                    .lock()
                    .unwrap()
                    .open_run_node(*run)?
                    .ok_or_else(|| {
                        crate::RoadError::Other(
                            "no open run for this agent; cannot set state".into(),
                        )
                    })?;
                let requested = resolve_id(app, target)?;
                if requested != bound {
                    return Err(crate::RoadError::Other(
                        "agent may only change the node of its own open run".into(),
                    ));
                }
                if !matches!(mark_char, '?' | '!') {
                    return Err(crate::RoadError::Other(
                        "agent may only set review (?) or blocked (!); final done is a human action".into(),
                    ));
                }
            }

            let id = resolve_id(app, target)?;
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if loaded.tree.count_id(&id) > 1 {
                return Err(crate::RoadError::Other(format!(
                    "ambiguous node id {id}: appears more than once; fix the duplicate anchor"
                )));
            }
            let node = loaded
                .tree
                .find(&id)
                .ok_or_else(|| crate::RoadError::NotFound(id.clone()))?;
            // Agent-scoped writes may not resurrect a node a human finalized
            // (x/done) or soft-deleted (-). The run lifecycle is closed by the
            // Done arm regardless; this guard only protects the roadmap mark.
            if run_id.is_some()
                && matches!(
                    node.node.mark,
                    Some(crate::model::Mark::Done) | Some(crate::model::Mark::Cancelled)
                )
            {
                return Ok(serde_json::json!({
                    "id": id,
                    "mark": node.node.mark.as_ref().map(crate::model::Mark::as_char).map(|c| c.to_string()),
                    "left": "human-final",
                }));
            }
            // CAS: an explicitly supplied `expected` wins and must match the
            // current mark or the write is refused. When omitted, pin against
            // the mark read from this fresh parse.
            let file_mark = node.node.mark.as_ref().map(crate::model::Mark::as_char);
            let expect = match expected_char {
                Some(want) => {
                    if file_mark != Some(want) {
                        return Err(crate::RoadError::Stale(format!(
                            "CAS expected '{want}' but current is '{:?}'",
                            file_mark.unwrap_or(' ')
                        )));
                    }
                    Some(want)
                }
                None => file_mark,
            };
            app.gateway.apply(&[crate::obsidian::Edit::SetMark {
                anchor: id.clone(),
                expected: expect,
                mark: mark_char,
            }])?;
            let loaded2 = crate::reconcile::load(&app.cfg.path)?;
            app.store.lock().unwrap().reconcile_tree(&loaded2.tree)?;
            Ok(serde_json::json!({"id": id, "mark": mark_char.to_string()}))
        }

        Request::OpenDetail { target } => {
            let id = resolve_id(app, target)?;
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded
                .tree
                .find(&id)
                .map(|r| r.node.text.clone())
                .unwrap_or_else(|| id.clone());
            let rel = crate::details::ensure(&app.gateway, &app.cfg.path, &id, &title)?;
            app.store.lock().unwrap().set_detail_path(&id, &rel)?;
            // Try to open/focus it in Obsidian; in a headless sandbox this is a
            // harmless no-op (the TUI also shows the content directly).
            let _ = std::process::Command::new(&app.cfg.obsidian_bin)
                .arg(format!("path={rel}"))
                .spawn();
            Ok(serde_json::json!({"path": rel}))
        }

        Request::Attachments { id, add, remove } => {
            let _edit = ATTACHMENT_EDITS.lock().unwrap();
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if !loaded
                .tree
                .find(id)
                .is_some_and(|entry| entry.node.kind == crate::model::NodeKind::Task)
            {
                return Err(crate::RoadError::NotFound(format!("task {id}")));
            }
            let files = crate::attachments::Library::new(&app.paths, &app.cfg.path).update(
                id,
                add,
                remove.as_deref(),
            )?;
            Ok(serde_json::json!({"id": id, "files": files}))
        }

        Request::GetDetail { id } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            // Resolve the relative path: prefer the stored one, else derive it.
            let rel = {
                let store = app.store.lock().unwrap();
                store.detail_path(id)?.unwrap_or_else(|| {
                    crate::details::rel_path(&app.cfg.path, id).unwrap_or_default()
                })
            };
            let abs = app.vault_path_of(&rel);
            let exists = abs.exists();
            let content = if exists {
                std::fs::read_to_string(&abs)?
            } else {
                String::new()
            };
            Ok(serde_json::json!({
                "id": id,
                "path": rel,
                "abs_path": abs.to_string_lossy(),
                "exists": exists,
                "revision": crate::details::revision(exists.then_some(content.as_str())),
                "body": crate::details::editable_body(&content)?,
                "content": content,
            }))
        }

        Request::SaveDetail {
            target,
            expected,
            body,
        } => {
            let (id, title, revision) = match target {
                NodeTarget::Id(id) => {
                    let loaded = crate::reconcile::load(&app.cfg.path)?;
                    let title = loaded
                        .tree
                        .find(id)
                        .filter(|_| loaded.tree.count_id(id) == 1)
                        .ok_or_else(|| {
                            crate::RoadError::Stale(format!("missing or ambiguous node {id}"))
                        })?
                        .node
                        .text
                        .clone();
                    (id.clone(), title, expected.clone())
                }
                NodeTarget::Line { chain, line } => {
                    let store = app.store.lock().unwrap();
                    let loaded = crate::reconcile::load(&app.cfg.path)?;
                    let group = loaded.tree.walk().any(|entry| {
                        entry.chain == chain
                            && entry.node.line == *line
                            && entry.node.kind == crate::model::NodeKind::Group
                            && entry.node.id.is_none()
                            && entry.node.text == *expected
                    });
                    if !group || body.trim().is_empty() {
                        return Err(crate::RoadError::Stale(
                            "group changed or note is empty".into(),
                        ));
                    }
                    let id = crate::reconcile::ensure_id(
                        &app.gateway,
                        &store,
                        &loaded,
                        &app.cfg.path,
                        chain,
                        *line,
                    )?;
                    let initial = crate::details::initial_content(&id, expected);
                    let revision = crate::details::revision(Some(&initial));
                    (id, expected.clone(), revision)
                }
            };
            let content = crate::details::save_body(
                &app.gateway,
                &app.cfg.path,
                &id,
                &title,
                &revision,
                body,
            )?;
            Ok(serde_json::json!({
                "id": id,
                "revision": crate::details::revision(Some(&content)),
                "body": crate::details::editable_body(&content)?,
            }))
        }

        Request::ResolveBinding {
            id,
            machine: machine_override,
        } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if loaded.tree.find(id.as_str()).is_none() {
                return Err(crate::RoadError::NotFound(format!("node {id}")));
            }
            let roadmap = app.cfg.path.clone();
            let mut resolved =
                crate::binding::resolve(&loaded.tree, &app.cfg, id.as_str(), &|node| {
                    crate::paths::detail_path(&roadmap, node)
                });
            // The gate's 'm' key previews AS-IF bound to a machine without
            // writing. Empty-string override is the explicit "preview as
            // local Mac" sentinel (distinct from no override, which keeps the
            // node's actual binding).
            match machine_override.as_deref() {
                Some("") => resolved.machine = None,
                Some(s) if !s.is_empty() => resolved.machine = Some(s.to_string()),
                _ => {}
            }
            let machine = resolved.machine.clone();

            // Open workspaces + matched/focused are read from whichever server
            // the effective machine names. Remote reads are best-effort.
            let (matched_ws, open_ws, focused, machine_reachable, cwd_exists) = match &machine {
                None => {
                    let disp = crate::dispatch::Dispatcher {
                        cfg: &app.cfg,
                        paths: &app.paths,
                        herdr: &app.herdr,
                        gateway: &app.gateway,
                        store: &app.store,
                        catalog: Some(&app.catalog),
                        ssh: Some(&app.ssh),
                    };
                    let open = disp.open_workspaces();
                    let focused = open
                        .iter()
                        .find(|w| w.focused)
                        .map(|w| w.workspace_id.clone());
                    let matched = resolved
                        .cwd
                        .as_ref()
                        .and_then(|c| disp.workspace_for_cwd(c).ok().flatten());
                    let exists = resolved.cwd.as_ref().is_some_and(|c| c.is_dir());
                    (
                        serde_json::json!({ "matched": matched, "focused": focused }),
                        open.iter()
                            .map(|w| {
                                serde_json::json!({
                                    "workspace_id": w.workspace_id, "cwd": w.cwd,
                                    "focused": w.focused, "label": w.label, "machine": "",
                                })
                            })
                            .collect::<Vec<_>>(),
                        focused,
                        true,
                        Some(exists),
                    )
                }
                Some(label) => {
                    let mrec = match app.catalog.resolve(label) {
                        Ok(m) => m,
                        Err(e) => {
                            return Ok(serde_json::json!({
                                "id": id,
                                "cwd": resolved.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
                                "cwd_exists": serde_json::Value::Null,
                                "machine": machine,
                                "machine_reachable": false,
                                "machine_error": e.to_string(),
                                "harness": resolved.harness,
                                "timeout_minutes": resolved.timeout_minutes,
                                "needs_binding": false,
                                "bound_workspace": resolved.workspace,
                                "open_workspaces": [],
                            }));
                        }
                    };
                    let reachable =
                        crate::herdr_cli::HerdrCli::machine_status(&app.cfg.herdr_bin, &mrec.label)
                            .unwrap_or(false);
                    let hc = HerdrCli::clone(&app.herdr).with_machine(mrec.label.clone());
                    let open = crate::dispatch::open_workspaces_on(&hc);
                    let focused = open
                        .iter()
                        .find(|w| w.focused)
                        .map(|w| w.workspace_id.clone());
                    let cwdstr = resolved
                        .cwd
                        .as_ref()
                        .map(|p| p.to_string_lossy().to_string());
                    let matched = cwdstr.as_deref().and_then(|c| {
                        // Expand a remote ~ against the cached discovered HOME
                        // so a tilde cwd matches its absolute pane cwd.
                        let home = app
                            .store
                            .lock()
                            .ok()
                            .and_then(|s| s.get_machine(&mrec.label).ok().flatten())
                            .and_then(|c| c.remote_home);
                        crate::dispatch::remote_workspace_for_cwd(&hc, c, home.as_deref())
                            .ok()
                            .flatten()
                    });
                    let exists = if reachable && let Some(c) = &cwdstr {
                        app.ssh.cwd_exists(&mrec, c).ok()
                    } else {
                        None
                    };
                    (
                        serde_json::json!({ "matched": matched, "focused": focused }),
                        open.iter()
                            .map(|w| {
                                serde_json::json!({
                                    "workspace_id": w.workspace_id, "cwd": w.cwd,
                                    "focused": w.focused, "label": w.label, "machine": label,
                                })
                            })
                            .collect::<Vec<_>>(),
                        focused,
                        reachable,
                        exists,
                    )
                }
            };
            // needs_binding: local = missing dir. Remote with an unprobeable
            // machine is NOT treated as missing (avoid a false "bind me").
            let needs_binding = match (&machine, cwd_exists) {
                (None, _) => resolved.cwd.as_ref().map(|c| !c.is_dir()).unwrap_or(true),
                (Some(_), Some(exists)) => !exists,
                (Some(_), None) => false,
            };
            let description =
                crate::details::read_description(&crate::paths::detail_path(&app.cfg.path, id));
            let has_description = description.is_some();
            Ok(serde_json::json!({
                "id": id,
                "cwd": resolved.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
                "cwd_exists": cwd_exists,
                "harness": resolved.harness,
                "timeout_minutes": resolved.timeout_minutes,
                "needs_binding": needs_binding,
                "has_description": has_description,
                "description": description,
                "machine": machine,
                "machine_reachable": machine_reachable,
                "bound_workspace": resolved.workspace,
                "project": resolved.project,
                "sources": {
                    "cwd": resolved.sources.cwd.map(srclabel),
                    "harness": resolved.sources.harness.map(srclabel),
                    "timeout_minutes": resolved.sources.timeout_minutes.map(srclabel),
                    "workspace": resolved.sources.workspace.map(srclabel),
                    "machine": resolved.sources.machine.map(srclabel),
                    "project": resolved.sources.project.map(srclabel),
                },
                "workspace": matched_ws,
                "focused_workspace": focused,
                "open_workspaces": open_ws,
            }))
        }

        Request::BindCwd { id, cwd, machine } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let cwd_trimmed = cwd.trim();
            if cwd_trimmed.is_empty() {
                crate::details::clear_binding(&app.gateway, &app.cfg.path, id.as_str(), "cwd")?;
                return Ok(serde_json::json!({
                    "id": id,
                    "cwd": serde_json::Value::Null,
                    "machine": serde_json::Value::Null,
                    "validated": true,
                    "warning": serde_json::Value::Null,
                }));
            }
            let machine = machine
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let mut validated = true;
            let mut warning: Option<String> = None;
            match machine.as_deref() {
                None => {
                    if !std::path::Path::new(cwd_trimmed).is_dir() {
                        return Err(crate::RoadError::Other(format!(
                            "cwd does not exist: {cwd_trimmed} — open that workspace first"
                        )));
                    }
                }
                Some(label) => {
                    let m = app.catalog.resolve(label)?;
                    let reachable =
                        crate::herdr_cli::HerdrCli::machine_status(&app.cfg.herdr_bin, &m.label)
                            .unwrap_or(false);
                    if reachable {
                        match app.ssh.cwd_exists(&m, cwd_trimmed) {
                            Ok(true) => {}
                            Ok(false) => {
                                return Err(crate::RoadError::Other(format!(
                                    "remote cwd does not exist on {}: {cwd_trimmed}",
                                    m.label
                                )));
                            }
                            Err(e) => {
                                validated = false;
                                warning = Some(format!(
                                    "cwd not validated ({e}); written anyway; checked at dispatch"
                                ));
                            }
                        }
                    } else {
                        validated = false;
                        warning = Some(format!(
                            "machine {} unreachable; cwd written and will be checked at dispatch",
                            m.label
                        ));
                    }
                }
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded
                .tree
                .find(id.as_str())
                .map(|r| r.node.text.clone())
                .unwrap_or_else(|| id.clone());
            let pairs: Vec<(&str, &str)> = match &machine {
                Some(m) => vec![("machine", m.as_str()), ("cwd", cwd_trimmed)],
                None => vec![("cwd", cwd_trimmed)],
            };
            crate::details::set_bindings(&app.gateway, &app.cfg.path, id.as_str(), &title, &pairs)?;
            Ok(serde_json::json!({
                "id": id, "cwd": cwd_trimmed, "machine": machine,
                "validated": validated, "warning": warning,
            }))
        }

        Request::BindMachine { id, machine } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let machine = machine.trim();
            if machine.is_empty() {
                crate::details::clear_binding(
                    &app.gateway,
                    &app.cfg.path,
                    id.as_str(),
                    "machine",
                )?;
                return Ok(serde_json::json!({"id": id, "machine": serde_json::Value::Null}));
            }
            let m = app.catalog.resolve(machine)?;
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded
                .tree
                .find(id.as_str())
                .map(|r| r.node.text.clone())
                .unwrap_or_else(|| id.clone());
            crate::details::set_binding(
                &app.gateway,
                &app.cfg.path,
                id.as_str(),
                &title,
                "machine",
                &m.label,
            )?;
            Ok(serde_json::json!({"id": id, "machine": m.label}))
        }

        Request::BindWorkspace { id, workspace } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            // Must reference a workspace the LOCAL herdr has open (workspace
            // pins for remote nodes travel with the node's remote cwd matching;
            // a raw local id can never name a remote pane).
            let known: Vec<String> = app
                .herdr
                .workspaces()
                .map(|ws| ws.into_iter().map(|w| w.workspace_id).collect())
                .unwrap_or_default();
            if !known.iter().any(|w| w == workspace.trim()) {
                return Err(crate::RoadError::Other(format!(
                    "no open herdr workspace {workspace:?}; open ones: {}",
                    known.join(", ")
                )));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded
                .tree
                .find(id.as_str())
                .map(|r| r.node.text.clone())
                .unwrap_or_else(|| id.clone());
            crate::details::set_binding(
                &app.gateway,
                &app.cfg.path,
                id.as_str(),
                &title,
                "workspace",
                workspace.trim(),
            )?;
            Ok(serde_json::json!({"id": id, "workspace": workspace.trim()}))
        }

        Request::ListProjects { machine } => {
            let items =
                crate::projects::list_for_machine(machine.as_deref(), &app.catalog, &app.ssh)?;
            Ok(serde_json::json!({
                "projects": items.iter().map(|p| serde_json::json!({
                    "slug": p.slug, "summary": p.summary,
                })).collect::<Vec<_>>(),
                "root": machine.is_none().then(crate::projects::root),
                "machine": machine,
            }))
        }

        Request::BindProject { id, project } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let project = project.trim();
            if project.is_empty() {
                crate::details::clear_binding(
                    &app.gateway,
                    &app.cfg.path,
                    id.as_str(),
                    "project",
                )?;
                return Ok(serde_json::json!({"id": id, "project": serde_json::Value::Null}));
            }
            if !crate::projects::valid_slug(project) {
                return Err(crate::RoadError::Other(format!(
                    "invalid project slug {project:?}"
                )));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded
                .tree
                .find(id.as_str())
                .map(|r| r.node.text.clone())
                .unwrap_or_else(|| id.clone());
            crate::details::set_binding(
                &app.gateway,
                &app.cfg.path,
                id.as_str(),
                &title,
                "project",
                project,
            )?;
            Ok(serde_json::json!({"id": id, "project": project}))
        }

        Request::HandoffToCoordinator {
            id,
            project,
            note,
            machine,
            attachments,
        } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if loaded.tree.find(id.as_str()).is_none() {
                return Err(crate::RoadError::NotFound(format!("node {id}")));
            }
            app.store.lock().unwrap().reconcile_tree(&loaded.tree)?;
            // Explicit slug wins; otherwise take the node's resolved binding
            // (own note → ancestor → chain).
            let project = match project.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => p.to_string(),
                None => {
                    let roadmap = app.cfg.path.clone();
                    let resolved = crate::binding::resolve(&loaded.tree, &app.cfg, id, &|node| {
                        crate::paths::detail_path(&roadmap, node)
                    });
                    resolved.project.ok_or_else(|| {
                        crate::RoadError::Other(
                            "no project bound to this node (frontmatter project: <slug> on its \
                             detail note or an ancestor's); pick one in the gate to bind it"
                                .into(),
                        )
                    })?
                }
            };
            let note = note.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let disp = crate::dispatch::Dispatcher {
                cfg: &app.cfg,
                paths: &app.paths,
                herdr: &app.herdr,
                gateway: &app.gateway,
                store: &app.store,
                catalog: Some(&app.catalog),
                ssh: Some(&app.ssh),
            };
            let pane = disp.handoff_with_files(
                &loaded.tree,
                id,
                &project,
                note,
                machine.as_deref(),
                attachments,
            )?;
            crate::events::run_update();
            Ok(serde_json::json!({
                "id": id, "project": project, "machine": machine,
                "handed_off": true, "pane_id": pane,
                "attachments": attachments,
            }))
        }

        Request::ListCoordinatorHandoffs { id } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            Ok(serde_json::to_value(
                app.store.lock().unwrap().list_coordinator_handoffs(id)?,
            )?)
        }

        Request::FocusCoordinator { id, handoff_id } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let store = app.store.lock().unwrap();
            let handoff = match handoff_id {
                Some(handoff_id) => store.coordinator_handoff_by_id(id, *handoff_id)?,
                None => store.latest_coordinator_handoff(id)?,
            }
            .ok_or_else(|| {
                crate::RoadError::NotFound(format!("no saved coordinator handoff for {id}"))
            })?;
            drop(store);
            crate::projects::focus_coordinator(&app.herdr, &handoff)?;
            Ok(serde_json::to_value(handoff)?)
        }

        Request::RemoteStatus => {
            let rows = app.catalog.list().unwrap_or_default();
            let out: Vec<serde_json::Value> = rows
                .iter()
                .map(|m| {
                    let cached = app
                        .store
                        .lock()
                        .unwrap()
                        .get_machine(&m.label)
                        .ok()
                        .flatten();
                    serde_json::json!({
                        "id": m.id, "label": m.label, "target": m.target,
                        "enabled": m.enabled,
                        // Do not probe every machine while opening a picker.
                        // Connectivity is checked by the operation that uses
                        // the selected machine (and surfaced there).
                        "reachable": serde_json::Value::Null,
                        "remote_base": cached.and_then(|c| c.remote_base),
                    })
                })
                .collect();
            Ok(serde_json::json!({ "machines": out }))
        }

        Request::RemoteProvision { machine } => {
            let m = app.catalog.resolve(machine.trim())?;
            // Read any cached base in ONE critical section and DROP the guard
            // before the slow ssh discovery. Holding the store guard across a
            // network call — or taking a second lock while the scrutinee's
            // temporary guard is still alive (temporary lifetime in a `match`
            // scrutinee extends to the end of the match → non-reentrant
            // self-deadlock) — wedges the whole daemon.
            let cached = app.store.lock().unwrap().get_machine(&m.label)?;
            let rb = match cached {
                Some(c) if c.remote_base.is_some() => crate::remote::RemoteBase {
                    home: c.remote_home.unwrap_or_default(),
                    base: c.remote_base.unwrap_or_default(),
                    login_path: c.login_path.unwrap_or_default(),
                },
                _ => {
                    let rb = app.ssh.discover(&m)?;
                    app.store
                        .lock()
                        .unwrap()
                        .cache_machine(&crate::store::MachineCacheRow {
                            label: m.label.clone(),
                            profile_id: Some(m.id.clone()),
                            target: Some(m.target.clone()),
                            remote_home: Some(rb.home.clone()),
                            remote_base: Some(rb.base.clone()),
                            login_path: Some(rb.login_path.clone()),
                        })?;
                    rb
                }
            };
            app.ssh.provision(&m, &rb)?;
            Ok(
                serde_json::json!({"machine": m.label, "base": rb.base, "shim": crate::remote_shim::shim_id()}),
            )
        }

        Request::RemoteReap { machine } => {
            let m = app.catalog.resolve(machine.trim())?;
            let eps = app.store.lock().unwrap().active_endpoints()?;
            let mut n = 0;
            for ep in eps.into_iter().filter(|e| e.machine == m.label) {
                // TOCTU guard against a concurrent re-dispatch is the
                // conditional mark after gc: the shim recreates a deleted spool
                // and the endpoint must stay visible while a run is open.
                if app
                    .store
                    .lock()
                    .unwrap()
                    .endpoint_reapable(&ep.node_id, 10, 24)
                    .unwrap_or(false)
                    && app.ssh.gc(&m, &ep.spool_dir).is_ok()
                    && app
                        .store
                        .lock()
                        .unwrap()
                        .mark_reaped_if_idle(&ep.machine, &ep.node_id)
                        .unwrap_or(false)
                {
                    n += 1;
                }
            }
            Ok(serde_json::json!({"machine": m.label, "reaped": n}))
        }

        Request::AddTask {
            target_id,
            text,
            as_child,
        } => {
            if !crate::parser::is_valid_id(target_id) {
                return Err(crate::RoadError::Other(format!(
                    "invalid target id {target_id}"
                )));
            }
            if text.trim().is_empty() {
                return Err(crate::RoadError::Other("task text is empty".into()));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let store = app.store.lock().unwrap();
            let id = crate::reconcile::create_task(
                &app.gateway,
                &store,
                &loaded,
                &app.cfg.path,
                target_id,
                text.trim(),
                *as_child,
            )?;
            drop(store);
            Ok(serde_json::json!({"id": id, "as_child": as_child}))
        }

        Request::AddUnder {
            chain,
            line,
            expected,
            text,
        }
        | Request::AddAfter {
            chain,
            line,
            expected,
            text,
        } => {
            let store = app.store.lock().unwrap();
            let id = crate::reconcile::create_branch_task(
                &app.gateway,
                &store,
                &app.cfg.path,
                crate::reconcile::BranchTarget {
                    chain,
                    line: *line,
                    expected,
                    after: matches!(req, Request::AddAfter { .. }),
                },
                text,
            )?;
            Ok(serde_json::json!({"id": id}))
        }

        Request::EnsureAllIds => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let count = crate::reconcile::unid_task_count(&loaded.tree);
            if count == 0 {
                return Ok(serde_json::json!({"minted": [], "count": 0}));
            }
            let store = app.store.lock().unwrap();
            let minted =
                crate::reconcile::ensure_all_ids(&app.gateway, &store, &loaded, &app.cfg.path)?;
            drop(store);
            let n = minted.len();
            Ok(serde_json::json!({"minted": minted, "count": n}))
        }

        Request::AddChain { title, first_task } => {
            let title = title.trim();
            if title.is_empty() {
                return Err(crate::RoadError::Other("chain title is empty".into()));
            }
            if title.contains('\n') || title.starts_with('#') {
                return Err(crate::RoadError::Other(format!(
                    "invalid chain title {title:?}"
                )));
            }
            let first = first_task
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let store = app.store.lock().unwrap();
            let (chain_title, new_id) = crate::reconcile::create_chain(
                &app.gateway,
                &store,
                &loaded,
                &app.cfg.path,
                title,
                first.as_deref(),
            )?;
            drop(store);
            Ok(serde_json::json!({"title": chain_title, "id": new_id}))
        }

        Request::RenameTitle {
            chain,
            line,
            expected,
            text,
        } => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            crate::reconcile::rename_title(&app.gateway, &loaded, chain, *line, expected, text)?;
            Ok(serde_json::json!({"renamed": text.trim()}))
        }

        Request::RenameTask { id, text } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid id {id}")));
            }
            if text.trim().is_empty() {
                return Err(crate::RoadError::Other("new text is empty".into()));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            crate::reconcile::rename_task(&app.gateway, &loaded, &app.cfg.path, id, text.trim())?;
            Ok(serde_json::json!({"id": id, "renamed": text.trim()}))
        }

        Request::SetDescription { id, text } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            if text.trim().is_empty() {
                return Err(crate::RoadError::Other("description is empty".into()));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let node = loaded
                .tree
                .find(id.as_str())
                .map(|r| r.node)
                .ok_or_else(|| crate::RoadError::NotFound(format!("node {id}")))?;
            crate::details::set_description(
                &app.gateway,
                &app.cfg.path,
                id,
                &node.text,
                text.trim(),
            )?;
            Ok(serde_json::json!({"id": id, "description_set": true}))
        }

        Request::PreviewPrompt {
            id,
            note,
            coordinator,
        } => {
            if !crate::parser::is_valid_id(id.as_str()) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if loaded.tree.find(id.as_str()).is_none() {
                return Err(crate::RoadError::NotFound(format!("node {id}")));
            }
            // Nodes must exist in the registry before reads; reconcile cheaply.
            app.store.lock().unwrap().reconcile_tree(&loaded.tree)?;
            let note = note.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let description =
                crate::details::read_description(&crate::paths::detail_path(&app.cfg.path, id));
            let comments: Vec<(String, String)> = {
                let store = app.store.lock().unwrap();
                store
                    .list_comments(id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| (c.author, c.body))
                    .collect()
            };
            let inputs = crate::prompt::PromptInputs {
                tree: &loaded.tree,
                id,
                description: description.as_deref(),
                operator_note: note,
                stage: None,
                comments: &comments,
            };
            if *coordinator {
                let prompt = crate::prompt::build_coordinator(&inputs)
                    .ok_or_else(|| crate::RoadError::Dispatch("prompt build failed".into()))?;
                return Ok(
                    serde_json::json!({"id": id, "prompt": prompt, "system": serde_json::Value::Null}),
                );
            }
            let disp = crate::dispatch::Dispatcher {
                cfg: &app.cfg,
                paths: &app.paths,
                herdr: &app.herdr,
                gateway: &app.gateway,
                store: &app.store,
                catalog: None,
                ssh: None,
            };
            let (prompt, system) = disp.preview_prompt(&loaded.tree, id, None, note)?;
            Ok(serde_json::json!({"id": id, "prompt": prompt, "system": system}))
        }

        Request::DeleteTask { id, hard } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid id {id}")));
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            if *hard {
                let _edit = ATTACHMENT_EDITS.lock().unwrap();
                let store = app.store.lock().unwrap();
                let (removed, removed_ids) = crate::reconcile::hard_delete(
                    &app.gateway,
                    &store,
                    &loaded,
                    &app.cfg.path,
                    id,
                )?;
                let library = crate::attachments::Library::new(&app.paths, &app.cfg.path);
                for removed_id in removed_ids {
                    library.clear(&removed_id)?;
                }
                Ok(serde_json::json!({"id": id, "hard": true, "removed_lines": removed}))
            } else {
                crate::reconcile::soft_delete(&app.gateway, &loaded, id)?;
                Ok(serde_json::json!({"id": id, "hard": false, "mark": "-"}))
            }
        }

        Request::Dispatch(d) => {
            // A dispatch must never mint or target an invalid token.
            if !crate::parser::is_valid_id(&d.id) {
                return Err(crate::RoadError::Other(format!("invalid node id {}", d.id)));
            }
            let app = app.clone();
            let req = d.clone();
            // Launch in a background thread so the long agent wait doesn't block
            // the socket; the agent later reports back via `done`.
            std::thread::spawn(move || {
                let loaded = match crate::reconcile::load(&app.cfg.path) {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("dispatch load: {e}");
                        return;
                    }
                };
                // Make sure the node (and its id FK) exists before create_run,
                // even if GetTree was never called on this daemon/db.
                if let Err(e) = app.store.lock().unwrap().reconcile_tree(&loaded.tree) {
                    eprintln!("dispatch reconcile: {e}");
                    return;
                }
                let stage = req.stage.as_deref().and_then(|n| app.cfg.stage(n));
                // Workspace comes from the REQUEST BODY (captured by the TUI/CLI
                // client from its env), never from this daemon's own env.
                let workspace = req.workspace.as_deref();
                let disp = crate::dispatch::Dispatcher {
                    cfg: &app.cfg,
                    paths: &app.paths,
                    herdr: &app.herdr,
                    gateway: &app.gateway,
                    store: &app.store,
                    catalog: Some(&app.catalog),
                    ssh: Some(&app.ssh),
                };
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    disp.dispatch(
                        &loaded.tree,
                        &req.id,
                        stage,
                        workspace,
                        req.cwd.as_deref(),
                        req.resume,
                        req.note.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        req.machine.as_deref(),
                    )
                }));
                match run {
                    Err(p) => {
                        eprintln!("dispatch {} panicked: {p:?}", req.id);
                        crate::events::run_update();
                    }
                    Ok(Err(e)) => {
                        eprintln!("dispatch {} failed: {e:?}", req.id);
                        crate::events::run_update();
                    }
                    Ok(Ok(_)) => crate::events::run_update(),
                }
            });
            Ok(serde_json::json!({"spawned": true, "id": d.id}))
        }

        Request::Comment(c) => {
            // Identity: an agent supplies run_id; the daemon binds it to that
            // run's node. On a REUSED pane the injected RUN_ID can point at a
            // previous (closed) run, so when it is not open we fall back to the
            // node's currently-open run. A human CLI (no run_id) names the node.
            let (node_id, author, eff_run) = match c.run_id {
                Some(run) => {
                    let store = app.store.lock().unwrap();
                    if let Some(node) = store.open_run_node(run)? {
                        (node, format!("agent:{run}"), Some(run))
                    } else if let Some(node) = store.node_for_run(run)? {
                        let open = store.open_run(&node)?;
                        match open {
                            Some(r) => (node, format!("agent:{}", r.id), Some(r.id)),
                            None => {
                                return Err(crate::RoadError::Other(
                                    "no open run for this agent (the previous run already ended)"
                                        .into(),
                                ));
                            }
                        }
                    } else {
                        return Err(crate::RoadError::Other("no open run for this agent".into()));
                    }
                }
                None => {
                    let node = c
                        .node_id
                        .clone()
                        .ok_or_else(|| crate::RoadError::Other("no node id".into()))?;
                    if !crate::parser::is_valid_id(&node) {
                        return Err(crate::RoadError::Other(format!("invalid node id {node}")));
                    }
                    (node, "user".to_string(), None)
                }
            };
            // Comments FK to nodes; make sure the node row exists by refreshing
            // the snapshot from the file (idempotent) before inserting. This
            // lets a human comment even before any TUI/tree view has run.
            {
                let loaded = crate::reconcile::load(&app.cfg.path)?;
                app.store.lock().unwrap().reconcile_tree(&loaded.tree)?;
                if loaded.tree.find(&node_id).is_none() {
                    return Err(crate::RoadError::NotFound(format!(
                        "node {node_id} is not in the roadmap; cannot comment"
                    )));
                }
            }
            let id = app
                .store
                .lock()
                .unwrap()
                .add_comment(&node_id, eff_run, &author, &c.body)?;
            Ok(serde_json::json!({"comment_id": id}))
        }

        Request::Done(DoneReq {
            run_id,
            outcome,
            summary,
        }) => {
            // Resolve the node from the run. A reused pane may carry a stale,
            // already-closed RUN_ID; fall back to that node's currently open
            // run. A REMOTE agent that was declared `lost` can still report
            // later through the spool: within a 24h late-done window its done
            // is accepted and flips the lost run + mark (G8).
            let supplied = run_id.ok_or_else(|| {
                crate::RoadError::Other("done requires an agent run id (ROADBOARD_RUN_ID)".into())
            })?;
            let (node_id, run_id, late_rescue) =
                {
                    let store = app.store.lock().unwrap();
                    if let Some(node) = store.open_run_node(supplied)? {
                        (node, supplied, false)
                    } else if let Some(node) = store.node_for_run(supplied)? {
                        if let Some(lost) = store.recent_lost_run(&node, 24)?
                            && lost.id == supplied
                        {
                            // Rescue only if this lost run is STILL the node's
                            // latest run. A newer run that already took a verdict
                            // owns the mark; a stale agent's late done must never
                            // flip it (e.g. old lost/ok over a newer fail).
                            if store.latest_run_id(&node)? != Some(supplied) {
                                return Ok(serde_json::json!({
                                    "id": node,
                                    "outcome": "ignored",
                                    "reason": "a newer run already settled this node",
                                }));
                            }
                            (node, supplied, true)
                        } else {
                            match store.open_run(&node)? {
                                Some(open) => (node, open.id, false),
                                None => return Err(crate::RoadError::Other(
                                    "no open run for this agent (the previous run already ended)"
                                        .into(),
                                )),
                            }
                        }
                    } else {
                        return Err(crate::RoadError::Other(
                            "no open run for this agent (run id not found)".into(),
                        ));
                    }
                };
            let stage_name = app.store.lock().unwrap().current_stage(&node_id)?;
            let require = stage_name
                .as_deref()
                .and_then(|n| app.cfg.stage(n))
                .is_some_and(|s| s.require_children_done);
            let ok = matches!(outcome, crate::protocol::Outcome::Ok);
            let disp = crate::dispatch::Dispatcher {
                cfg: &app.cfg,
                paths: &app.paths,
                herdr: &app.herdr,
                gateway: &app.gateway,
                store: &app.store,
                catalog: Some(&app.catalog),
                ssh: Some(&app.ssh),
            };
            let applied = disp.complete(&node_id, run_id, ok, summary.as_deref(), require)?;
            let left_human_final = applied == crate::dispatch::CompleteOutcome::LeftHumanFinal;
            if left_human_final {
                let _ = app.store.lock().unwrap().add_comment(
                    &node_id,
                    Some(run_id),
                    "system",
                    "the node was already finalized by a human (x/-); the run is closed and the \
                     mark was left as-is",
                );
            } else if late_rescue {
                let _ = app.store.lock().unwrap().add_comment(
                    &node_id,
                    Some(run_id),
                    "system",
                    "late done received after the run had been marked lost; reconciled to the reported outcome",
                );
            }
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            app.store.lock().unwrap().reconcile_tree(&loaded.tree)?;
            Ok(serde_json::json!({
                "id": node_id,
                "outcome": if ok {"ok"} else {"fail"},
                "late_rescue": late_rescue,
                "mark": if left_human_final { "left" } else { "set" },
            }))
        }

        Request::ListRuns { id } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let runs = app.store.lock().unwrap().list_runs(id)?;
            Ok(serde_json::to_value(runs)?)
        }
        Request::ListComments { id } => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            let comments = app.store.lock().unwrap().list_comments(id)?;
            Ok(serde_json::to_value(comments)?)
        }
    }
}

/// Aggregate board snapshot for web clients: meta, defaults, machines,
/// projects, full tree, and per-node summaries in one RPC.
fn handle_get_board_snapshot(app: &App) -> RoadResult<serde_json::Value> {
    let loaded = crate::reconcile::load(&app.cfg.path)?;

    // Gather subprocess-backed lists outside the store mutex.
    let machine_rows = app.catalog.list().unwrap_or_default();
    let project_items =
        crate::projects::list_for_machine(None, &app.catalog, &app.ssh).unwrap_or_default();
    let projects_root = crate::projects::root().to_string_lossy().into_owned();

    // Bulk SQLite reads under a single lock acquisition.
    let (comment_counts, run_counts, latest_runs, all_handoffs, cached_machines) = {
        let store = app.store.lock().unwrap();
        store.reconcile_tree(&loaded.tree)?;
        let comment_counts = store.comment_counts()?;
        let run_counts = store.run_counts()?;
        let latest_runs = store.latest_runs_by_node()?;
        let all_handoffs = store.all_coordinator_handoffs()?;
        let cached: Vec<Option<String>> = machine_rows
            .iter()
            .map(|m| {
                store
                    .get_machine(&m.label)
                    .ok()
                    .flatten()
                    .and_then(|c| c.remote_base)
            })
            .collect();
        (
            comment_counts,
            run_counts,
            latest_runs,
            all_handoffs,
            cached,
        )
    };

    // all_coordinator_handoffs() is ordered by id DESC, so the first entry per
    // node_id is the latest handoff.
    let mut latest_handoffs: std::collections::HashMap<
        String,
        crate::protocol::CoordinatorHandoffDto,
    > = std::collections::HashMap::new();
    let mut handoff_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for h in all_handoffs {
        *handoff_counts.entry(h.node_id.clone()).or_insert(0) += 1;
        latest_handoffs.entry(h.node_id.clone()).or_insert(h);
    }

    let machines: Vec<serde_json::Value> = machine_rows
        .iter()
        .zip(cached_machines)
        .map(|(m, remote_base)| {
            serde_json::json!({
                "id": m.id,
                "label": m.label,
                "target": m.target,
                "session": m.session,
                "enabled": m.enabled,
                "reachable": serde_json::Value::Null,
                "remote_base": remote_base,
            })
        })
        .collect();

    let projects: Vec<serde_json::Value> = project_items
        .iter()
        .map(|p| {
            serde_json::json!({
                "slug": p.slug,
                "summary": p.summary,
            })
        })
        .collect();

    let mut node_summaries = serde_json::Map::new();
    for r in loaded.tree.walk() {
        let Some(nid) = &r.node.id else {
            continue;
        };
        let id = nid.as_str();
        let (has_detail, own_project, own_machine, own_cwd, has_description) =
            if crate::parser::is_valid_id(id) {
                let abs = crate::paths::detail_path(&app.cfg.path, id);
                match std::fs::read_to_string(&abs) {
                    Ok(text) => {
                        let fm = crate::binding::parse_frontmatter(&text);
                        let non_empty = |k: &str| {
                            fm.get(k)
                                .map(|s| s.trim())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        };
                        (
                            true,
                            non_empty("project"),
                            non_empty("machine"),
                            non_empty("cwd"),
                            crate::details::extract_description(&text).is_some(),
                        )
                    }
                    Err(_) => (false, None, None, None, false),
                }
            } else {
                (false, None, None, None, false)
            };

        let summary = serde_json::json!({
            "own_project": own_project,
            "own_machine": own_machine,
            "own_cwd": own_cwd,
            "comment_count": comment_counts.get(id).copied().unwrap_or(0),
            "run_count": run_counts.get(id).copied().unwrap_or(0),
            "handoff_count": handoff_counts.get(id).copied().unwrap_or(0),
            "latest_run": latest_runs.get(id),
            "latest_handoff": latest_handoffs.get(id),
            "has_detail": has_detail,
            "has_description": has_description,
        });
        node_summaries.insert(id.to_string(), summary);
    }

    let details_dir = crate::paths::details_dir(&app.cfg.path)
        .to_string_lossy()
        .into_owned();
    let title = loaded
        .tree
        .title
        .clone()
        .unwrap_or_else(|| app.cfg.vault_name.clone());
    let file = app.cfg.path.to_string_lossy();

    Ok(serde_json::json!({
        "meta": {
            "path": file,
            "file": file,
            "title": title,
            "mtime_ms": loaded.mtime_ms,
            "size": loaded.size,
            "vault_name": app.cfg.vault_name,
            "details_dir": details_dir,
        },
        "defaults": {
            "harness": app.cfg.dispatch.harness,
            "cwd": app.cfg.dispatch.cwd.to_string_lossy(),
            "default_timeout_minutes": app.cfg.dispatch.default_timeout_minutes,
            "chains": app.cfg.chains,
        },
        "machines": machines,
        "projects": projects,
        "projects_root": projects_root,
        "tree": loaded.tree,
        "node_summaries": node_summaries,
    }))
}

/// Aggregate detail, comments, runs, handoffs, and binding bundle for one node.
fn handle_get_node_bundle(
    app: &App,
    id: &str,
    probe_binding: bool,
) -> RoadResult<serde_json::Value> {
    if !crate::parser::is_valid_id(id) {
        return Err(crate::RoadError::Other(format!("invalid node id {id}")));
    }
    let loaded = crate::reconcile::load(&app.cfg.path)?;
    if loaded.tree.find(id).is_none() {
        return Err(crate::RoadError::NotFound(format!("node {id}")));
    }

    let (stored_rel, comments, runs, handoffs) = {
        let store = app.store.lock().unwrap();
        (
            store.detail_path(id)?,
            store.list_comments(id)?,
            store.list_runs(id)?,
            store.list_coordinator_handoffs(id)?,
        )
    };

    let rel = stored_rel
        .unwrap_or_else(|| crate::details::rel_path(&app.cfg.path, id).unwrap_or_default());
    let abs = if rel.is_empty() {
        crate::paths::detail_path(&app.cfg.path, id)
    } else {
        app.vault_path_of(&rel)
    };
    let exists = abs.exists();
    let content = if exists {
        std::fs::read_to_string(&abs)?
    } else {
        String::new()
    };
    let frontmatter = crate::binding::parse_frontmatter(&content);
    let description = crate::details::extract_description(&content);
    let has_description = description.is_some();

    let roadmap = app.cfg.path.clone();
    let resolved = crate::binding::resolve(&loaded.tree, &app.cfg, id, &|node| {
        crate::paths::detail_path(&roadmap, node)
    });

    let mut sources = serde_json::Map::new();
    for (k, v) in [
        ("cwd", &resolved.sources.cwd),
        ("harness", &resolved.sources.harness),
        ("timeout_minutes", &resolved.sources.timeout_minutes),
        ("workspace", &resolved.sources.workspace),
        ("machine", &resolved.sources.machine),
        ("project", &resolved.sources.project),
    ] {
        if let Some(src) = v {
            sources.insert(
                k.to_string(),
                serde_json::Value::String(srclabel(src.clone())),
            );
        }
    }

    let cwd_str = resolved
        .cwd
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut binding = serde_json::Map::new();
    binding.insert("cwd".into(), serde_json::Value::String(cwd_str.clone()));
    binding.insert(
        "harness".into(),
        serde_json::Value::String(resolved.harness.clone().unwrap_or_default()),
    );
    binding.insert(
        "timeout_minutes".into(),
        serde_json::json!(
            resolved
                .timeout_minutes
                .unwrap_or(app.cfg.dispatch.default_timeout_minutes)
        ),
    );
    binding.insert("machine".into(), serde_json::json!(resolved.machine));
    binding.insert(
        "bound_workspace".into(),
        serde_json::json!(resolved.workspace),
    );
    binding.insert("project".into(), serde_json::json!(resolved.project));
    binding.insert("sources".into(), serde_json::Value::Object(sources));
    binding.insert("has_description".into(), serde_json::json!(has_description));

    let cwd_exists: Option<bool> = if !probe_binding {
        match &resolved.machine {
            None => Some(resolved.cwd.as_ref().is_some_and(|c| c.is_dir())),
            Some(_) => None,
        }
    } else {
        match &resolved.machine {
            None => {
                let disp = crate::dispatch::Dispatcher {
                    cfg: &app.cfg,
                    paths: &app.paths,
                    herdr: &app.herdr,
                    gateway: &app.gateway,
                    store: &app.store,
                    catalog: Some(&app.catalog),
                    ssh: Some(&app.ssh),
                };
                let open = disp.open_workspaces();
                let focused = open
                    .iter()
                    .find(|w| w.focused)
                    .map(|w| w.workspace_id.clone());
                let open_ids: Vec<String> =
                    open.iter().map(|w| w.workspace_id.clone()).collect();
                binding.insert("open_workspaces".into(), serde_json::json!(open_ids));
                binding.insert("focused_workspace".into(), serde_json::json!(focused));
                binding.insert("machine_reachable".into(), serde_json::json!(true));
                Some(resolved.cwd.as_ref().is_some_and(|c| c.is_dir()))
            }
            Some(label) => match app.catalog.resolve(label) {
                Ok(mrec) => {
                    let reachable =
                        crate::herdr_cli::HerdrCli::machine_status(&app.cfg.herdr_bin, &mrec.label)
                            .unwrap_or(false);
                    let hc = HerdrCli::clone(&app.herdr).with_machine(mrec.label.clone());
                    let open = crate::dispatch::open_workspaces_on(&hc);
                    let focused = open
                        .iter()
                        .find(|w| w.focused)
                        .map(|w| w.workspace_id.clone());
                    let open_ids: Vec<String> =
                        open.iter().map(|w| w.workspace_id.clone()).collect();
                    binding.insert("open_workspaces".into(), serde_json::json!(open_ids));
                    binding.insert("focused_workspace".into(), serde_json::json!(focused));
                    binding.insert("machine_reachable".into(), serde_json::json!(reachable));
                    if reachable && !cwd_str.is_empty() {
                        app.ssh.cwd_exists(&mrec, &cwd_str).ok()
                    } else {
                        None
                    }
                }
                Err(_) => {
                    binding.insert("open_workspaces".into(), serde_json::json!([]));
                    binding.insert("focused_workspace".into(), serde_json::Value::Null);
                    binding.insert("machine_reachable".into(), serde_json::json!(false));
                    None
                }
            },
        }
    };

    let needs_binding = match (&resolved.machine, cwd_exists) {
        (None, _) => resolved.cwd.as_ref().map(|c| !c.is_dir()).unwrap_or(true),
        (Some(_), Some(exists)) => !exists,
        (Some(_), None) => false,
    };
    binding.insert("cwd_exists".into(), serde_json::json!(cwd_exists));
    binding.insert("needs_binding".into(), serde_json::json!(needs_binding));

    Ok(serde_json::json!({
        "id": id,
        "detail": {
            "path": rel,
            "abs_path": abs.to_string_lossy(),
            "exists": exists,
            "content": content,
            "frontmatter": frontmatter,
            "description": description,
        },
        "comments": comments,
        "runs": runs,
        "handoffs": handoffs,
        "binding": serde_json::Value::Object(binding),
    }))
}

/// Stable string label for a binding source (dry-run output).
fn srclabel(s: crate::binding::BindingSource) -> String {
    use crate::binding::BindingSource;
    match s {
        BindingSource::Detail(id) => format!("detail:{id}"),
        BindingSource::Ancestor(id) => format!("ancestor:{id}"),
        BindingSource::Chain => "chain".into(),
        BindingSource::Defaults => "defaults".into(),
    }
}

/// Resolve a target to a stable `rN` id, minting one for a line target./// Id targets are validated (`r<digits>`) so traversal/foreign tokens die here.
fn resolve_id(app: &App, target: &NodeTarget) -> RoadResult<String> {
    match target {
        NodeTarget::Id(id) => {
            if !crate::parser::is_valid_id(id) {
                return Err(crate::RoadError::Other(format!("invalid node id {id}")));
            }
            Ok(id.clone())
        }
        NodeTarget::Line { chain, line } => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            crate::reconcile::ensure_id(
                &app.gateway,
                &app.store.lock().unwrap(),
                &loaded,
                &app.cfg.path,
                chain,
                *line,
            )
        }
    }
}

/// flock single-instance guard.
/// Tighten file creation so the socket (and other daemon files) are owner-only
/// from the moment they are created, eliminating a bind→chmod window.
fn set_safe_umask() {
    // SAFETY: umask only affects this daemon process's file creation mode; it
    // has no aliasing/memory concerns.
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }
    #[cfg(not(unix))]
    {}
}

/// flock single-instance guard.
struct FileGuard {
    file: std::fs::File,
}

impl FileGuard {
    fn try_lock(path: &Path) -> Option<FileGuard> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return None;
        }
        Some(FileGuard { file })
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
