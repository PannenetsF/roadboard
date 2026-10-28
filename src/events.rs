//! Process-local fan-out of daemon events to connected clients.
//!
//! The file watcher never dispatches; after a debounced external edit it only
//! reconciles the snapshot and publishes a `tree_changed` event so open TUIs
//! can re-render. Subscribers are per-connection std mpsc senders keyed by an
//! opaque token; a closed TUI is dropped on the next send.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SUBS: OnceLock<Mutex<HashMap<u64, Sender<String>>>> = OnceLock::new();

fn subs() -> &'static Mutex<HashMap<u64, Sender<String>>> {
    SUBS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a client event channel and return its opaque subscription token.
pub fn subscribe(tx: Sender<String>) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    subs().lock().unwrap().insert(id, tx);
    id
}

/// Remove a subscriber (on disconnect).
pub fn unsubscribe(token: u64) {
    subs().lock().unwrap().remove(&token);
}

/// Publish an event line (already serialized JSON, no trailing newline) to
/// every live subscriber; dead receivers are pruned.
pub fn publish(event: String) {
    let mut s = subs().lock().unwrap();
    s.retain(|_, tx| tx.send(event.clone()).is_ok());
}

/// Broadcast the right events after a successful mutating request, so external
/// front-ends (the Obsidian plugin, extra TUIs) refresh without polling.
///
/// - `tree_changed`: anything that rewrites roadmap.md (marks, rename/add/
///   delete, and `done` which flips the node to review/blocked).
/// - `run_update`: run ledger/binding/detail changes (dispatch ack/terminal,
///   comment, done, description/binding writes).
pub fn emit_for(req: &crate::protocol::Request) {
    use crate::protocol::Frame;
    use crate::protocol::Request;
    let run_changed = matches!(
        req,
        Request::Dispatch(_)
            | Request::Comment(_)
            | Request::Done(_)
            | Request::SetDescription { .. }
            | Request::BindCwd { .. }
            | Request::BindWorkspace { .. }
    );
    let tree_changed = matches!(
        req,
        Request::SetMark { .. }
            | Request::RenameTask { .. }
            | Request::RenameTitle { .. }
            | Request::AddTask { .. }
            | Request::DeleteTask { .. }
            | Request::Done(_)
    );
    if run_changed {
        publish(serde_json::to_string(&Frame::event("run_update")).unwrap());
    }
    if tree_changed {
        publish(serde_json::to_string(&Frame::event("tree_changed")).unwrap());
    }
}

/// Publish a run lifecycle event from the background dispatch thread.
pub fn run_update() {
    publish(serde_json::to_string(&crate::protocol::Frame::event("run_update")).unwrap());
}
