//! File watcher (phase C). Fires a debounced callback when the roadmap changes
//! on disk. CRITICAL INVARIANT: an external file change only refreshes the
//! TUI/snapshot; it NEVER dispatches a run. Dispatch happens only on explicit
//! TUI/CLI actions.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};

/// Watch `path`; invoke `on_change` (debounced) after edits settle. The watch
/// thread is detached and lives for the process lifetime.
pub fn spawn<F>(path: &Path, on_change: F) -> std::io::Result<()>
where
    F: Fn() + Send + 'static,
{
    let watch_path = if path.is_file() {
        path.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned());

    let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = notify::recommended_watcher(tx).map_err(io_err)?;
    watcher
        .watch(&watch_path, RecursiveMode::NonRecursive)
        .map_err(io_err)?;

    std::thread::spawn(move || {
        // Keep the watcher alive in this thread.
        let _w = watcher;
        let debounce = Duration::from_millis(250);
        let mut pending = false;
        loop {
            match rx.recv_timeout(debounce) {
                Ok(Ok(ev))
                    if matches!(
                        ev.kind,
                        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                    ) =>
                {
                    let relevant = ev.paths.iter().any(|p| {
                        file_name
                            .as_deref()
                            .map(|n| p.file_name().and_then(|f| f.to_str()) == Some(n))
                            .unwrap_or(true)
                    });
                    if relevant {
                        pending = true;
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if pending {
                        pending = false;
                        on_change();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    Ok(())
}

fn io_err(e: notify::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
}
