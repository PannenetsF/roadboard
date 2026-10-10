//! Process-local fan-out of daemon events to connected clients.
//!
//! The file watcher never dispatches; after a debounced external edit it only
//! reconciles the snapshot and publishes a `tree_changed` event so open TUIs
//! can re-render. Subscribers are per-connection std mpsc senders keyed by an
//! opaque token; a closed TUI is dropped on the next send.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::sync::mpsc::Sender;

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
