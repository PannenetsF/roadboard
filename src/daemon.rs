//! Roadboard daemon: single-instance unix-socket server. Clients (CLI, TUI,
//! dispatched agents) connect over NDJSON. The daemon owns the store and all
//! vault mutations; file-watch events refresh state but never dispatch.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use crate::client::Client;
use crate::config::Config;
use crate::error::RoadResult;
use crate::herdr_cli::HerdrCli;
use crate::obsidian::Gateway;
use crate::paths::Paths;
use crate::protocol::{DoneReq, Frame, NodeTarget, Request, TreeSnapshot};
use crate::store::Store;

/// Shared, sendable application services. The SQLite connection sits behind a
/// Mutex (short transactions only).
#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub paths: Arc<Paths>,
    pub store: Arc<Mutex<Store>>,
    pub gateway: Arc<Gateway>,
    pub herdr: Arc<HerdrCli>,
}

/// Daemon entry. Returns immediately if another instance holds the lock.
pub fn run() -> RoadResult<()> {
    let paths = Paths::default();
    paths.ensure()?;
    let cfg = Arc::new(Config::load(&paths.config_file())?);
    let store = Arc::new(Mutex::new(Store::open(&paths.db())?));
    let gateway = Arc::new(Gateway::new(cfg.obsidian_bin.clone(), cfg.vault_name.clone(), &cfg.path)?);
    let herdr = Arc::new(HerdrCli::new(cfg.herdr_bin.clone()));

    // Single-instance lock; a second daemon exits quietly.
    let _guard = match FileGuard::try_lock(paths.lock().as_path()) {
        Some(g) => g,
        None => return Ok(()),
    };

    let sock = paths.socket();
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;

    let app = App { cfg, paths: Arc::new(paths), store, gateway, herdr };

    // Phase C: warm the file watcher (refresh only).
    let watch_app = app.clone();
    let _ = crate::watcher::spawn(&app.cfg.path, move || {
        if let Ok(loaded) = crate::reconcile::load(&watch_app.cfg.path) {
            if let Ok(s) = watch_app.store.lock() {
                let _ = s.reconcile_tree(&loaded.tree);
            }
        }
    });

    for stream in listener.incoming().flatten() {
        let app = app.clone();
        std::thread::spawn(move || {
            let _ = handle_connection(app, stream);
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
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()?;
    Command::new(exe)
        .arg("daemon").arg("run")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn handle_connection(app: App, stream: UnixStream) -> RoadResult<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_millis(300)))?;
    let write_stream = stream.try_clone()?;
    let mut out = write_stream;
    let (tx, rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = channel();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return Ok(()),
        }
        if !line.trim().is_empty() {
            if let Ok(req) = serde_json::from_str::<Request>(line.trim()) {
                if matches!(req, Request::Shutdown) {
                    let _ = send_frame(&mut out, &Frame::ok(0, serde_json::json!({"shutting_down":true})), 0);
                    std::process::exit(0);
                }
                let id = frame_id(&req);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dispatch(&app, &req)));
                match result {
                    Ok(Ok(v)) => { let _ = send_frame(&mut out, &Frame::ok(id, v), id); }
                    Ok(Err(e)) => { let _ = send_frame(&mut out, &Frame::err(id, "failed", e.to_string()), id); }
                    Err(_) => { let _ = send_frame(&mut out, &Frame::err(id, "panic", "handler panicked"), id); }
                }
            }
        }
        // Drain broadcast events (currently unused channel; reserved).
        while let Ok(bytes) = rx.try_recv() {
            let _ = out.write_all(&bytes);
        }
    }
}

fn frame_id(req: &Request) -> u64 {
    match req {
        Request::Ping => 1,
        Request::GetTree => 2,
        Request::SetMark { .. } => 3,
        Request::OpenDetail { .. } => 4,
        Request::Dispatch(_) => 5,
        Request::Comment(_) => 6,
        Request::Done(_) => 7,
        Request::ListRuns { .. } => 8,
        Request::ListComments { .. } => 9,
        Request::Shutdown => 10,
    }
}

fn send_frame(out: &mut impl Write, frame: &Frame, _id: u64) -> RoadResult<()> {
    let mut s = serde_json::to_string(frame)?;
    s.push('\n');
    out.write_all(s.as_bytes())?;
    Ok(())
}

/// Handle one request against shared services.
fn dispatch(app: &App, req: &Request) -> RoadResult<serde_json::Value> {
    match req {
        Request::Ping => Ok(serde_json::json!({"ok":true})),

        // Shutdown is intercepted in handle_connection before dispatch.
        Request::Shutdown => Err(crate::RoadError::Other("shutdown".into())),

        Request::GetTree => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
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
            Ok(serde_json::to_value(snap)?)
        }

        Request::SetMark { target, mark, expected } => {
            let mark_char = mark.chars().next().unwrap_or(' ');
            let expected_char = expected.as_ref().and_then(|e| e.chars().next());
            let id = resolve_id(app, target)?;
            // Refresh, then apply through the gateway.
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let node = loaded.tree.find(&id).ok_or_else(|| crate::RoadError::NotFound(id.clone()))?;
            let cur = node.node.mark.as_ref().map(crate::model::Mark::as_char).or(expected_char);
            app.gateway.apply(&[crate::obsidian::Edit::SetMark {
                anchor: id.clone(),
                expected: cur,
                mark: mark_char,
            }])?;
            let loaded2 = crate::reconcile::load(&app.cfg.path)?;
            app.store.lock().unwrap().reconcile_tree(&loaded2.tree)?;
            Ok(serde_json::json!({"id": id, "mark": mark_char.to_string()}))
        }

        Request::OpenDetail { target } => {
            let id = resolve_id(app, target)?;
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            let title = loaded.tree.find(&id).map(|r| r.node.text.clone()).unwrap_or_else(|| id.clone());
            let rel = crate::details::ensure(&app.gateway, &app.cfg.path, &id, &title)?;
            app.store.lock().unwrap().set_detail_path(&id, &rel)?;
            // Open it in Obsidian for the human.
            let _ = std::process::Command::new(&app.cfg.obsidian_bin)
                .arg(format!("path={rel}")).spawn();
            Ok(serde_json::json!({"path": rel}))
        }

        Request::Dispatch(d) => {
            let app = app.clone();
            let req = d.clone();
            // Launch in a background thread so the long agent wait doesn't block
            // the socket; the agent later reports back via `done`.
            std::thread::spawn(move || {
                let loaded = match crate::reconcile::load(&app.cfg.path) {
                    Ok(l) => l,
                    Err(e) => { eprintln!("dispatch load: {e}"); return; }
                };
                let stage = req.stage.as_deref().and_then(|n| app.cfg.stage(n));
                let disp = crate::dispatch::Dispatcher {
                    cfg: &app.cfg, paths: &app.paths, herdr: &app.herdr,
                    gateway: &app.gateway, store: &app.store,
                };
                if let Err(e) = disp.dispatch(&loaded.tree, &req.id, stage, std::env::var("HERDR_WORKSPACE_ID").ok().as_deref(), req.resume) {
                    eprintln!("dispatch {id}: {e}", id = req.id);
                }
            });
            Ok(serde_json::json!({"spawned": true, "id": d.id}))
        }

        Request::Comment(c) => {
            let node_id = c.node_id.clone().or_else(|| std::env::var("ROADBOARD_NODE_ID").ok())
                .ok_or_else(|| crate::RoadError::Other("no node id".into()))?;
            let run_id = c.run_id.or_else(|| std::env::var("ROADBOARD_RUN_ID").ok().and_then(|v| v.parse().ok()));
            let author = run_id.map(|r| format!("agent:{r}")).unwrap_or_else(|| "user".into());
            let id = app.store.lock().unwrap().add_comment(&node_id, run_id, &author, &c.body)?;
            Ok(serde_json::json!({"comment_id": id}))
        }

        Request::Done(DoneReq { run_id, outcome, summary }) => {
            let node_id = std::env::var("ROADBOARD_NODE_ID")
                .map_err(|_| crate::RoadError::Other("ROADBOARD_NODE_ID not set".into()))?;
            let run_id = run_id.or_else(|| std::env::var("ROADBOARD_RUN_ID").ok().and_then(|v| v.parse().ok()))
                .ok_or_else(|| crate::RoadError::Other("ROADBOARD_RUN_ID not set".into()))?;
            let stage_name = app.store.lock().unwrap().current_stage(&node_id)?;
            let require = stage_name
                .as_deref()
                .and_then(|n| app.cfg.stage(n))
                .is_some_and(|s| s.require_children_done);
            let ok = matches!(outcome, crate::protocol::Outcome::Ok);
            let disp = crate::dispatch::Dispatcher {
                cfg: &app.cfg, paths: &app.paths, herdr: &app.herdr,
                gateway: &app.gateway, store: &app.store,
            };
            disp.complete(&node_id, run_id, ok, summary.as_deref(), require)?;
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            app.store.lock().unwrap().reconcile_tree(&loaded.tree)?;
            Ok(serde_json::json!({"id": node_id, "outcome": if ok {"ok"} else {"fail"}}))
        }

        Request::ListRuns { id } => {
            let runs = app.store.lock().unwrap().list_runs(id)?;
            Ok(serde_json::to_value(runs)?)
        }
        Request::ListComments { id } => {
            let comments = app.store.lock().unwrap().list_comments(id)?;
            Ok(serde_json::to_value(comments)?)
        }
    }
}

/// Resolve a target to a stable `rN` id, minting one for a line target.
fn resolve_id(app: &App, target: &NodeTarget) -> RoadResult<String> {
    match target {
        NodeTarget::Id(id) => Ok(id.clone()),
        NodeTarget::Line { chain, line } => {
            let loaded = crate::reconcile::load(&app.cfg.path)?;
            crate::reconcile::ensure_id(&app.gateway, &app.store.lock().unwrap(), &loaded, chain, *line)
        }
    }
}

/// flock single-instance guard.
struct FileGuard {
    file: std::fs::File,
}

impl FileGuard {
    fn try_lock(path: &Path) -> Option<FileGuard> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new().create(true).read(true).write(true).open(path).ok()?;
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
