//! Integration tests for the SQLite ledger (`src/store.rs`).
//!
//! Hermetic: every test gets a fresh tempfile DB; no network, no real
//! obsidian/herdr, no touching the live vault. Where the test needs to poke at
//! rows the `Store` API doesn't expose (schema version, soft-delete, parent
//! chains), it opens a short-lived second `rusqlite::Connection` to the same
//! file — the "manual" path the ledger is designed to tolerate.

use std::path::{Path, PathBuf};
use std::time::Duration;

use roadboard::RoadError;
use roadboard::parser;
use roadboard::store::Store;
use rusqlite::OptionalExtension;
use tempfile::TempDir;

// ---- helpers ---------------------------------------------------------------

fn temp_db() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("create tempdir");
    let path = dir.path().join("roadboard.db");
    (dir, path)
}

/// Open a fresh store. Returned as `(Store, TempDir, PathBuf)` so the TempDir
/// outlives the Store on drop.
fn open_store() -> (Store, TempDir, PathBuf) {
    let (dir, path) = temp_db();
    let store = Store::open(&path).expect("open store");
    (store, dir, path)
}

/// A short-lived second connection to the same DB, for "manual" assertions.
fn probe(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).expect("probe open");
    conn.busy_timeout(Duration::from_secs(5)).expect("probe busy_timeout");
    conn
}

fn schema_version(path: &Path) -> Option<String> {
    probe(path)
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .expect("query schema_version")
}

fn table_exists(path: &Path, name: &str) -> bool {
    let n: i64 = probe(path)
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get(0),
        )
        .expect("count table");
    n == 1
}

fn index_exists(path: &Path, name: &str) -> bool {
    let n: i64 = probe(path)
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1",
            [name],
            |r| r.get(0),
        )
        .expect("count index");
    n == 1
}

fn parent_of(path: &Path, id: &str) -> Option<String> {
    probe(path)
        .query_row("SELECT parent_id FROM nodes WHERE id=?1", [id], |r| r.get(0))
        .expect("query parent_id")
}

fn chain_of(path: &Path, id: &str) -> String {
    probe(path)
        .query_row("SELECT chain FROM nodes WHERE id=?1", [id], |r| r.get(0))
        .expect("query chain")
}

fn read_seen(path: &Path, id: &str) -> (String, String) {
    probe(path)
        .query_row(
            "SELECT first_seen_at, seen_at FROM nodes WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("read seen timestamps")
}

// ---- schema ----------------------------------------------------------------

#[test]
fn schema_initializes_once_and_is_idempotent_on_reopen() {
    let (_dir, path) = temp_db();

    // First open: schema created, version recorded, core objects present.
    {
        let _store = Store::open(&path).expect("first open");
        assert_eq!(schema_version(&path).as_deref(), Some("1"));
        for tbl in ["meta", "nodes", "runs", "comments", "file_revs"] {
            assert!(table_exists(&path, tbl), "table {tbl} missing after init");
        }
        assert!(index_exists(&path, "idx_runs_one_open"), "partial unique index missing");
        assert!(index_exists(&path, "idx_nodes_parent"));
    }

    // Reopen: no error, version unchanged, objects not duplicated.
    {
        let _store = Store::open(&path).expect("reopen");
        assert_eq!(schema_version(&path).as_deref(), Some("1"));
        for tbl in ["meta", "nodes", "runs", "comments", "file_revs"] {
            assert!(table_exists(&path, tbl), "table {tbl} missing after reopen");
        }
    }
}

#[test]
fn migration_path_future_version_is_rejected() {
    let (_dir, path) = temp_db();

    // Establish a v1 DB.
    {
        let _store = Store::open(&path).expect("init v1");
        assert_eq!(schema_version(&path).as_deref(), Some("1"));
    }

    // Simulate a newer binary having stamped a future schema version.
    let n = probe(&path)
        .execute(
            "UPDATE meta SET value='99' WHERE key='schema_version'",
            [],
        )
        .expect("bump schema_version");
    assert_eq!(n, 1);

    // This binary must refuse to open rather than silently migrate/downgrade.
    match Store::open(&path) {
        Err(err) => {
            let msg = err.to_string();
            assert!(msg.contains("schema version 99 unsupported"), "got: {msg}");
        }
        Ok(_) => panic!("future schema version must be rejected"),
    }
}

// ---- node registry ---------------------------------------------------------

#[test]
fn upsert_node_insert_vs_update_and_seen_timestamps() {
    let (store, _dir, path) = open_store();

    // First sighting: newly seen, timestamps stamped equal.
    let is_new = store
        .upsert_node("r1", "task", "Chain", None, 0, 5, "\t", '/', "do thing")
        .expect("insert");
    assert!(is_new, "first upsert must report new");
    let (first_seen, seen_insert) = read_seen(&path, "r1");
    assert!(!first_seen.is_empty());
    assert_eq!(first_seen, seen_insert, "on insert, seen_at == first_seen_at");

    // Let the wall clock advance so a seen_at refresh is observable.
    std::thread::sleep(Duration::from_millis(1100));

    // Second sighting: not new, snapshot overwritten, first_seen preserved,
    // seen_at refreshed.
    let is_new = store
        .upsert_node("r1", "task", "Chain", None, 0, 9, "\t", 'x', "do thing (edited)")
        .expect("update");
    assert!(!is_new, "second upsert must report existing");
    let (first_seen_2, seen_update) = read_seen(&path, "r1");
    assert_eq!(first_seen_2, first_seen, "first_seen_at must be preserved across update");
    assert!(
        seen_update > seen_insert,
        "seen_at should refresh on update: {seen_insert} -> {seen_update}"
    );

    // Snapshot fields were overwritten with the new values.
    let (text, mark, line_no): (String, String, i64) = probe(&path)
        .query_row(
            "SELECT text, mark, line_no FROM nodes WHERE id='r1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("read snapshot");
    assert_eq!(text, "do thing (edited)");
    assert_eq!(mark, "x");
    assert_eq!(line_no, 9);
}

#[test]
fn reconcile_tree_registers_nested_and_unid_groups_at_correct_parents() {
    let (store, _dir, path) = open_store();

    // r1 is an id'd top-level task; under it an UN-ID'd group wraps r2; r3 is
    // an id'd top-level sibling.
    let doc = include_str!("fixtures/store/nested_unid_groups.md");
    let tree = parser::parse(doc);
    store.reconcile_tree(&tree).expect("reconcile");

    // The un-id'd middle group is transparent: r2's parent is r1, not the
    // group. r1 and r3 are top-level.
    assert_eq!(parent_of(&path, "r1"), None);
    assert_eq!(parent_of(&path, "r2"), Some("r1".to_string()));
    assert_eq!(parent_of(&path, "r3"), None);
    for id in ["r1", "r2", "r3"] {
        assert_eq!(chain_of(&path, id), "Chain A");
    }
}

#[test]
fn reconcile_tree_survives_reparse() {
    let (store, _dir, path) = open_store();

    let doc1 = include_str!("fixtures/store/reparse_v1.md");
    store.reconcile_tree(&parser::parse(doc1)).expect("reconcile 1");
    assert_eq!(parent_of(&path, "r2"), Some("r1".to_string()));

    // Re-parse with an edited r1 and a brand-new id'd node. Parent chains must
    // hold and the edited snapshot must land.
    let doc2 = include_str!("fixtures/store/reparse_v2.md");
    store.reconcile_tree(&parser::parse(doc2)).expect("reconcile 2");

    assert_eq!(parent_of(&path, "r1"), None);
    assert_eq!(parent_of(&path, "r2"), Some("r1".to_string()));
    assert_eq!(parent_of(&path, "r4"), None);

    let text: String = probe(&path)
        .query_row("SELECT text FROM nodes WHERE id='r1'", [], |r| r.get(0))
        .expect("read r1 text");
    assert_eq!(text, "top (renamed)");
}

// ---- runs ------------------------------------------------------------------

#[test]
fn second_open_run_rejected_until_finish_clears() {
    let (store, _dir, _path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");

    let run1 = store
        .create_run("r1", "run", "claude", "/tmp", "[]", "prompt", None, None, None, None)
        .expect("first run");
    assert_eq!(run1, 1);

    // A second concurrent open run for the same node is rejected by the
    // partial unique index idx_runs_one_open.
    let err = store
        .create_run("r1", "run", "claude", "/tmp", "[]", "prompt2", None, None, None, None)
        .expect_err("partial unique index must reject a second open run");
    assert!(matches!(err, RoadError::Sqlite(_)), "expected sqlite error, got: {err}");

    // open_run sees the still-running one.
    let open = store.open_run("r1").expect("open_run");
    let open = open.expect("an open run should be visible");
    assert_eq!(open.id, run1);

    // finish_run clears the open slot.
    store
        .finish_run(run1, "done", Some("ok"), Some("all good"))
        .expect("finish");
    assert!(
        store.open_run("r1").expect("open_run after finish").is_none(),
        "no open run should remain after finish"
    );

    // Now a new run can be opened for the same node.
    let run2 = store
        .create_run("r1", "run", "claude", "/tmp", "[]", "prompt3", None, None, None, None)
        .expect("run after finish");
    assert!(run2 > run1, "new run id should be greater than the finished one");
}

#[test]
fn attach_pane_and_list_runs_ordering() {
    let (store, _dir, _path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");

    let r1 = store
        .create_run("r1", "run", "claude", "/a", "[]", "p1", None, None, Some("ws1"), None)
        .expect("run 1");
    store
        .attach_pane(r1, "pane-1", "label-1", Some("sess-1"))
        .expect("attach 1");
    store.finish_run(r1, "done", Some("ok"), None).expect("finish 1");

    let r2 = store
        .create_run("r1", "run", "codex", "/b", "[]", "p2", None, None, Some("ws2"), None)
        .expect("run 2");
    store.attach_pane(r2, "pane-2", "label-2", None).expect("attach 2");

    let runs = store.list_runs("r1").expect("list_runs");
    assert_eq!(runs.len(), 2, "both runs should be listed");

    // Ordering: by id ascending.
    assert_eq!(runs[0].id, r1);
    assert_eq!(runs[1].id, r2);

    // Pane info attached to each.
    assert_eq!(runs[0].pane_id.as_deref(), Some("pane-1"));
    assert_eq!(runs[0].pane_label.as_deref(), Some("label-1"));
    assert_eq!(runs[0].status, "done");
    assert!(runs[0].ended_at.is_some(), "finished run has ended_at");
    assert_eq!(runs[1].pane_id.as_deref(), Some("pane-2"));
    assert_eq!(runs[1].pane_label.as_deref(), Some("label-2"));
    assert_eq!(runs[1].status, "running");
    assert!(runs[1].ended_at.is_none(), "open run has no ended_at");

    // Per-run fields preserved.
    assert_eq!(runs[0].harness, "claude");
    assert_eq!(runs[1].harness, "codex");
}

// ---- comments --------------------------------------------------------------

#[test]
fn list_comments_excludes_soft_deleted_and_orders_by_id() {
    let (store, _dir, path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");

    let c1 = store.add_comment("r1", None, "alice", "first").expect("c1");
    let c2 = store.add_comment("r1", None, "bob", "second").expect("c2");
    let c3 = store.add_comment("r1", None, "carol", "third").expect("c3");
    assert!(c1 < c2 && c2 < c3, "comment ids should be increasing");

    // Before soft-delete: all three, in id order.
    let all = store.list_comments("r1").expect("list before delete");
    assert_eq!(all.len(), 3);
    assert_eq!(
        all.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );

    // Manually soft-delete c2 (set deleted_at), as an external/retention path
    // would.
    let n = probe(&path)
        .execute("UPDATE comments SET deleted_at=datetime('now') WHERE id=?1", [c2])
        .expect("soft delete c2");
    assert_eq!(n, 1);

    // After: c2 excluded, remaining ordered by id.
    let live = store.list_comments("r1").expect("list after delete");
    assert_eq!(live.len(), 2, "soft-deleted comment must be excluded");
    assert_eq!(
        live.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        vec!["first", "third"]
    );
    assert_eq!(live[0].id, c1);
    assert_eq!(live[1].id, c3);
    assert_eq!(live[0].author, "alice");
    assert_eq!(live[1].author, "carol");
}

// ---- max node num ----------------------------------------------------------

#[test]
fn max_node_num_reflects_r_numbers_and_is_monotonic() {
    let (store, _dir, _path) = open_store();

    // Empty registry: 0.
    assert_eq!(store.max_node_num().expect("empty max"), 0);

    // r12 -> 12 proves the CAST(substr) numeric parse (not a string max, which
    // would rank "r3" > "r12"). Adding a smaller id later must not lower the
    // max (monotonic).
    for (id, expect) in [
        ("r3", 3u64),
        ("r12", 12),
        ("r1", 12), // smaller id, max unchanged
        ("r20", 20),
    ] {
        store
            .upsert_node(id, "task", "C", None, 0, 1, "", ' ', "x")
            .expect("upsert");
        assert_eq!(store.max_node_num().expect("max after {id}"), expect);
    }
}
