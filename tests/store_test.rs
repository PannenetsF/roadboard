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
    conn.busy_timeout(Duration::from_secs(5))
        .expect("probe busy_timeout");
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
        .query_row("SELECT parent_id FROM nodes WHERE id=?1", [id], |r| {
            r.get(0)
        })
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
        assert_eq!(schema_version(&path).as_deref(), Some("3"));
        for tbl in ["meta", "nodes", "runs", "comments", "file_revs"] {
            assert!(table_exists(&path, tbl), "table {tbl} missing after init");
        }
        assert!(
            index_exists(&path, "idx_runs_one_open"),
            "partial unique index missing"
        );
        assert!(index_exists(&path, "idx_nodes_parent"));
    }

    // Reopen: no error, version unchanged, objects not duplicated.
    {
        let _store = Store::open(&path).expect("reopen");
        assert_eq!(schema_version(&path).as_deref(), Some("3"));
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
        assert_eq!(schema_version(&path).as_deref(), Some("3"));
    }

    // Simulate a newer binary having stamped a future schema version.
    let n = probe(&path)
        .execute("UPDATE meta SET value='99' WHERE key='schema_version'", [])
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

/// The exact v1 DDL (pre-remote-machines), kept verbatim so the v1→v2
/// migration is exercised against the real historical shape — including its
/// pre-existing rows, which must survive.
const V1_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS nodes (
  id            TEXT PRIMARY KEY,
  kind          TEXT NOT NULL DEFAULT 'task',
  chain         TEXT NOT NULL,
  parent_id     TEXT REFERENCES nodes(id),
  ord           INTEGER NOT NULL,
  line_no       INTEGER,
  indent        TEXT NOT NULL DEFAULT '',
  mark           TEXT NOT NULL DEFAULT ' ',
  text          TEXT NOT NULL,
  detail_path   TEXT,
  current_stage TEXT,
  first_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
  seen_at       TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_nodes_parent ON nodes(parent_id, ord);
CREATE TABLE IF NOT EXISTS runs (
  id                      INTEGER PRIMARY KEY,
  node_id                 TEXT NOT NULL REFERENCES nodes(id),
  stage                   TEXT NOT NULL DEFAULT 'run',
  harness                 TEXT NOT NULL,
  cwd                     TEXT,
  argv_json               TEXT NOT NULL,
  prompt_snapshot         TEXT NOT NULL,
  system_prompt_snapshot  TEXT,
  detail_snapshot         TEXT,
  herdr_workspace_id      TEXT,
  pane_id                 TEXT,
  pane_label              TEXT,
  session_id              TEXT,
  status                  TEXT NOT NULL DEFAULT 'running'
                            CHECK (status IN ('running','done','failed','cancelled','lost')),
  started_at              TEXT NOT NULL DEFAULT (datetime('now')),
  timeout_deadline_ms     INTEGER,
  timeout_paused_at_ms    INTEGER,
  ended_at                TEXT,
  outcome                 TEXT CHECK (outcome IN (NULL,'ok','fail','cancelled','lost','timeout')),
  result_summary          TEXT,
  log_path                TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_runs_one_open ON runs(node_id) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_runs_node ON runs(node_id, started_at);
CREATE TABLE IF NOT EXISTS comments (
  id         INTEGER PRIMARY KEY,
  node_id    TEXT NOT NULL REFERENCES nodes(id),
  run_id     INTEGER REFERENCES runs(id),
  author     TEXT NOT NULL,
  body       TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  deleted_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_comments_node ON comments(node_id, created_at);
CREATE TABLE IF NOT EXISTS file_revs (
  mtime_ms INTEGER NOT NULL,
  size     INTEGER NOT NULL,
  sha256   TEXT NOT NULL,
  source   TEXT NOT NULL,
  parsed_at TEXT NOT NULL DEFAULT (datetime('now'))
);
"#;

#[test]
fn migration_v1_to_latest_preserves_rows_and_adds_remote_objects() {
    let (_dir, path) = temp_db();

    // Build a genuine v1 database: DDL + stamp + one open local run.
    {
        let conn = probe(&path);
        conn.execute_batch(V1_SCHEMA).expect("seed v1 schema");
        conn.execute(
            "INSERT INTO meta(key,value) VALUES('schema_version','1')",
            [],
        )
        .expect("stamp v1");
        conn.execute(
            "INSERT INTO nodes(id,kind,chain,ord,indent,mark,text)
             VALUES('r1','task','C',0,'',' ','old task')",
            [],
        )
        .expect("seed node");
        conn.execute(
            "INSERT INTO runs(node_id,harness,cwd,argv_json,prompt_snapshot,pane_id)
             VALUES('r1','claude','/tmp','[]','prompt','w3:p1')",
            [],
        )
        .expect("seed open run");
    }

    // Opening migrates once…
    {
        let store = Store::open(&path).expect("migrating open");
        assert_eq!(schema_version(&path).as_deref(), Some("3"));
        // …and the historical local run survives, machine-scoped NULL.
        let run = store
            .get_run(1)
            .expect("query migrated run")
            .expect("run 1 exists");
        assert_eq!(run.node_id, "r1");
        assert!(
            run.machine.is_none(),
            "old run must be local: {:?}",
            run.machine
        );
        // Local-only identity lookups still find it (NULL-safe scoping).
        assert_eq!(
            store
                .last_pane_id("r1", None)
                .expect("last pane")
                .as_deref(),
            Some("w3:p1")
        );
        assert_eq!(
            store
                .last_pane_id("r1", Some("ec2-fyq"))
                .expect("remote pane lookup"),
            None,
            "a remote machine must never match a local pane id",
        );
    }

    // New remote objects exist and are functional (nonce dedup).
    {
        let store = Store::open(&path).expect("reopen v2");
        assert!(table_exists(&path, "remote_endpoints"));
        assert!(table_exists(&path, "remote_reports"));
        assert!(table_exists(&path, "machines"));
        assert!(!store.report_seen(1, "abc123").expect("first nonce unseen"));
        assert!(store.report_seen(1, "abc123").expect("second nonce dup"));
        assert!(table_exists(&path, "coordinator_handoffs"));
        // Reopen stays at the latest version (idempotent, no error).
    }
    assert_eq!(schema_version(&path).as_deref(), Some("3"));
}

#[test]
fn migration_v2_adds_handoffs_without_changing_existing_history() {
    let (_dir, path) = temp_db();
    {
        let store = Store::open(&path).unwrap();
        store
            .upsert_node("r1", "task", "C", None, 0, 0, "", '/', "task")
            .unwrap();
        store
            .add_comment("r1", None, "human", "old handoff without machine metadata")
            .unwrap();
    }
    probe(&path).execute_batch(
        "DROP TABLE coordinator_handoffs; UPDATE meta SET value='2' WHERE key='schema_version';"
    ).unwrap();
    let store = Store::open(&path).unwrap();
    assert_eq!(schema_version(&path).as_deref(), Some("3"));
    assert!(table_exists(&path, "coordinator_handoffs"));
    assert_eq!(store.list_comments("r1").unwrap().len(), 1);
    // Old unstructured comments cannot safely infer which machine owned a pane.
    assert!(store.latest_coordinator_handoff("r1").unwrap().is_none());
}

#[test]
fn coordinator_handoffs_survive_reopen_and_reconcile_and_keep_latest_delivery() {
    use roadboard::projects::CoordinatorTarget;
    let (_dir, path) = temp_db();
    let tree = parser::parse("## C\n- [/] one\n  ^r1\n- [ ] two\n  ^r2\n");
    let local = CoordinatorTarget {
        pane_id: "w3:p1".into(),
        machine: None,
        socket: Some("/tmp/original.sock".into()),
        session_id: Some("original".into()),
    };
    let remote = CoordinatorTarget {
        pane_id: "w3:p1".into(),
        machine: Some("remote".into()),
        socket: None,
        session_id: Some("remote-session".into()),
    };
    {
        let store = Store::open(&path).unwrap();
        store.reconcile_tree(&tree).unwrap();
        store
            .record_coordinator_handoff("r1", "alpha", &local)
            .unwrap();
        store
            .record_coordinator_handoff("r2", "alpha", &local)
            .unwrap();
        store
            .record_coordinator_handoff("r1", "beta", &remote)
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    store.reconcile_tree(&tree).unwrap();
    let latest = store.latest_coordinator_handoff("r1").unwrap().unwrap();
    assert_eq!(latest.project, "beta");
    assert_eq!(latest.pane_id, "w3:p1");
    assert_eq!(latest.machine.as_deref(), Some("remote"));
    assert_eq!(latest.session_id.as_deref(), Some("remote-session"));
    assert!(latest.socket.is_none());
    let other = store.latest_coordinator_handoff("r2").unwrap().unwrap();
    assert_eq!(other.socket.as_deref(), Some("/tmp/original.sock"));
    assert!(other.machine.is_none());
    // The tree snapshot exports EVERY delivery (no per-node collapse), globally
    // newest first so the TUI history count survives a reopen.
    let all = store.all_coordinator_handoffs().unwrap();
    assert_eq!(all.len(), 3, "snapshot keeps the full history");
    assert!(
        all.windows(2).all(|w| w[0].id > w[1].id),
        "snapshot must be newest first: {all:?}"
    );
    assert_eq!(all.iter().filter(|h| h.node_id == "r1").count(), 2);
    assert_eq!(store.list_comments("r1").unwrap().len(), 2);
    assert!(store.list_runs("r1").unwrap().is_empty());
    let count: i64 = probe(&path)
        .query_row("SELECT count(*) FROM coordinator_handoffs", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 3, "repeat handoff retains earlier deliveries");
}

#[test]
fn coordinator_handoff_history_is_newest_first_and_by_id_is_node_scoped() {
    use roadboard::projects::CoordinatorTarget;
    let (_dir, path) = temp_db();
    let store = Store::open(&path).unwrap();
    // Handoff audit comments reference `nodes`, so register the anchors first.
    store
        .reconcile_tree(&parser::parse("## C\n- [/] one\n  ^r1\n- [ ] two\n  ^r2\n"))
        .unwrap();
    let old = CoordinatorTarget {
        pane_id: "w1:p1".into(),
        machine: None,
        socket: Some("/tmp/old.sock".into()),
        session_id: Some("session-old".into()),
    };
    let new = CoordinatorTarget {
        pane_id: "w1:p2".into(),
        machine: Some("remote".into()),
        socket: None,
        session_id: Some("session-new".into()),
    };
    let id_old = store
        .record_coordinator_handoff("r1", "alpha", &old)
        .unwrap();
    let id_other = store
        .record_coordinator_handoff("r2", "alpha", &old)
        .unwrap();
    let id_new = store
        .record_coordinator_handoff("r1", "beta", &new)
        .unwrap();

    // Full per-node history: nothing is collapsed, order is newest first.
    let history = store.list_coordinator_handoffs("r1").unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(
        history.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![id_new, id_old]
    );
    assert_eq!(history[0].pane_id, "w1:p2");
    assert_eq!(history[1].pane_id, "w1:p1");
    assert_eq!(history[1].socket.as_deref(), Some("/tmp/old.sock"));
    assert_eq!(
        store.list_coordinator_handoffs("r2").unwrap()[0].id,
        id_other
    );

    // Snapshot listing spans nodes and stays globally newest first.
    let all = store.all_coordinator_handoffs().unwrap();
    assert_eq!(
        all.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![id_new, id_other, id_old]
    );

    // An older delivery is still selectable by id with its exact pane/session,
    // which is what focusing an old coordinator must jump to.
    let fetched = store
        .coordinator_handoff_by_id("r1", id_old)
        .unwrap()
        .expect("old handoff still present");
    assert_eq!(fetched.pane_id, "w1:p1");
    assert_eq!(fetched.session_id.as_deref(), Some("session-old"));
    assert_eq!(fetched.socket.as_deref(), Some("/tmp/old.sock"));
    // A handoff id owned by another node cannot be reused: no row is returned,
    // so the daemon never hands focus_coordinator a foreign destination.
    assert!(
        store
            .coordinator_handoff_by_id("r2", id_old)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .coordinator_handoff_by_id("r1", 9999)
            .unwrap()
            .is_none()
    );
    // The single-row helper still resolves only the newest delivery.
    assert_eq!(
        store.latest_coordinator_handoff("r1").unwrap().unwrap().id,
        id_new
    );
}

#[test]
fn boot_reset_clears_only_unconfirmed_report_nonces() {
    let (store, _dir, path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 0, "", ' ', "t")
        .unwrap();
    // Four runs: open; recent `lost`; old `lost` (>24h); normally done.
    let conn = probe(&path);
    conn.execute(
        "INSERT INTO runs(id,node_id,harness,argv_json,prompt_snapshot,status,\
         started_at,ended_at,outcome,herdr_machine)
         VALUES (1,'r1','c','{}','p','running',datetime('now'),NULL,NULL,'m'),
                (2,'r1','c','{}','p','lost',datetime('now','-2 hours'),\
                 datetime('now','-2 hours'),'timeout','m'),
                (3,'r1','c','{}','p','lost',datetime('now','-30 hours'),\
                 datetime('now','-30 hours'),'timeout','m'),
                (4,'r1','c','{}','p','done',datetime('now','-1 hour'),\
                 datetime('now','-1 hour'),'ok','m')",
        [],
    )
    .unwrap();
    for id in 1..=4 {
        conn.execute(
            "INSERT INTO remote_reports(run_id,nonce) VALUES(?1,'n')",
            [id],
        )
        .unwrap();
    }
    drop(conn);

    let cleared = store.reset_unconfirmed_reports().expect("reset");
    assert_eq!(cleared, 2, "open + recent-lost nonces are cleared");

    let conn = probe(&path);
    let remaining: Vec<i64> = conn
        .prepare("SELECT run_id FROM remote_reports ORDER BY run_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    // Old-lost and normally-done runs keep their nonces (replays are acks).
    assert_eq!(remaining, vec![3, 4]);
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
    assert_eq!(
        first_seen, seen_insert,
        "on insert, seen_at == first_seen_at"
    );

    // Let the wall clock advance so a seen_at refresh is observable.
    std::thread::sleep(Duration::from_millis(1100));

    // Second sighting: not new, snapshot overwritten, first_seen preserved,
    // seen_at refreshed.
    let is_new = store
        .upsert_node(
            "r1",
            "task",
            "Chain",
            None,
            0,
            9,
            "\t",
            'x',
            "do thing (edited)",
        )
        .expect("update");
    assert!(!is_new, "second upsert must report existing");
    let (first_seen_2, seen_update) = read_seen(&path, "r1");
    assert_eq!(
        first_seen_2, first_seen,
        "first_seen_at must be preserved across update"
    );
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
    store
        .reconcile_tree(&parser::parse(doc1))
        .expect("reconcile 1");
    assert_eq!(parent_of(&path, "r2"), Some("r1".to_string()));

    // Re-parse with an edited r1 and a brand-new id'd node. Parent chains must
    // hold and the edited snapshot must land.
    let doc2 = include_str!("fixtures/store/reparse_v2.md");
    store
        .reconcile_tree(&parser::parse(doc2))
        .expect("reconcile 2");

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
        .create_run(
            "r1", "run", "claude", "/tmp", "[]", "prompt", None, None, None, None, None, None, None,
        )
        .expect("first run");
    assert_eq!(run1, 1);

    // A second concurrent open run for the same node is rejected by the
    // partial unique index idx_runs_one_open.
    let err = store
        .create_run(
            "r1", "run", "claude", "/tmp", "[]", "prompt2", None, None, None, None, None, None,
            None,
        )
        .expect_err("partial unique index must reject a second open run");
    assert!(
        matches!(err, RoadError::Sqlite(_)),
        "expected sqlite error, got: {err}"
    );

    // open_run sees the still-running one.
    let open = store.open_run("r1").expect("open_run");
    let open = open.expect("an open run should be visible");
    assert_eq!(open.id, run1);

    // finish_run clears the open slot.
    store
        .finish_run(run1, "done", Some("ok"), Some("all good"))
        .expect("finish");
    assert!(
        store
            .open_run("r1")
            .expect("open_run after finish")
            .is_none(),
        "no open run should remain after finish"
    );

    // Now a new run can be opened for the same node.
    let run2 = store
        .create_run(
            "r1", "run", "claude", "/tmp", "[]", "prompt3", None, None, None, None, None, None,
            None,
        )
        .expect("run after finish");
    assert!(
        run2 > run1,
        "new run id should be greater than the finished one"
    );
}

#[test]
fn attach_pane_and_list_runs_ordering() {
    let (store, _dir, _path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");

    let r1 = store
        .create_run(
            "r1",
            "run",
            "claude",
            "/a",
            "[]",
            "p1",
            None,
            None,
            Some("ws1"),
            None,
            None,
            None,
            None,
        )
        .expect("run 1");
    store
        .attach_pane(r1, "pane-1", "label-1", Some("sess-1"))
        .expect("attach 1");
    store
        .finish_run(r1, "done", Some("ok"), None)
        .expect("finish 1");

    let r2 = store
        .create_run(
            "r1",
            "run",
            "codex",
            "/b",
            "[]",
            "p2",
            None,
            None,
            Some("ws2"),
            None,
            None,
            None,
            None,
        )
        .expect("run 2");
    store
        .attach_pane(r2, "pane-2", "label-2", None)
        .expect("attach 2");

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
        .execute(
            "UPDATE comments SET deleted_at=datetime('now') WHERE id=?1",
            [c2],
        )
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

#[test]
fn finish_run_if_open_never_overwrites_an_ended_run() {
    let (store, _dir, _path) = open_store();
    store
        .upsert_node("r1", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");
    let rid = store
        .create_run(
            "r1", "run", "claude", "/tmp", "[]", "prompt", None, None, None, None, None, None, None,
        )
        .expect("open run");
    assert!(store.run_is_open(rid).expect("open"));

    // A drain/late-rescue closes the run first as done/ok.
    store
        .finish_run(rid, "done", Some("ok"), Some("shipped"))
        .expect("finish done");
    assert!(!store.run_is_open(rid).expect("closed"));

    // The settle-loop deadline then must NOT overwrite it with lost/timeout.
    let acted = store
        .finish_run_if_open(rid, "lost", Some("timeout"), Some("wait timeout"))
        .expect("conditional finish");
    assert!(!acted, "must not re-close an already-ended run");

    let row = store.get_run(rid).expect("query").expect("row");
    assert_eq!(
        row.status, "done",
        "done/ok must not be overwritten by lost"
    );
}

#[test]
fn finish_run_if_open_closes_a_still_open_run() {
    let (store, _dir, _path) = open_store();
    store
        .upsert_node("r2", "task", "C", None, 0, 1, "", ' ', "n")
        .expect("seed node");
    let rid = store
        .create_run(
            "r2", "run", "claude", "/tmp", "[]", "prompt", None, None, None, None, None, None, None,
        )
        .expect("open run");
    assert!(
        store
            .finish_run_if_open(rid, "lost", Some("timeout"), None)
            .expect("conditional finish"),
        "first call must close the open run"
    );
    assert!(!store.run_is_open(rid).expect("now closed"));
    assert_eq!(store.get_run(rid).unwrap().unwrap().status, "lost");
}
