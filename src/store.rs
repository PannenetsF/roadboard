//! SQLite ledger. The roadmap FILE is the source of truth for the tree; this DB
//! is an id registry + dispatch ledger + comments. Tree snapshots
//! (parent/order/line/text) are recomputed on every reconcile and never written
//! back to the file.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{RoadError, RoadResult};
use crate::model::Tree;
use crate::protocol::{CommentDto, RunDto};

/// Schema version stored in meta; bump and add a migration step when changing.
const SCHEMA_VERSION: u64 = 1;

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> RoadResult<Store> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> RoadResult<()> {
        // A brand-new DB has no meta table yet. `.optional()` only swallows
        // "query returned no rows", not a missing-table error, so probe
        // sqlite_master first and treat a missing meta as version 0.
        let meta_exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let have: u64 = if meta_exists {
            self.conn
                .query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0))
                .optional()?
                .and_then(|v: String| v.parse().ok())
                .unwrap_or(0)
        } else {
            0
        };
        if have == 0 {
            self.conn.execute_batch(SCHEMA)?;
            self.conn.execute(
                "INSERT INTO meta(key,value) VALUES('schema_version', ?1)",
                params![SCHEMA_VERSION.to_string()],
            )?;
        } else if have != SCHEMA_VERSION {
            return Err(RoadError::Other(format!(
                "roadboard.db schema version {have} unsupported by binary v{SCHEMA_VERSION}"
            )));
        }
        Ok(())
    }

    // ---- node registry -----------------------------------------------------

    /// Register/refresh a node snapshot from a parse. Returns true if newly seen.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_node(
        &self,
        id: &str,
        kind: &str,
        chain: &str,
        parent_id: Option<&str>,
        ord: i64,
        line_no: i64,
        indent: &str,
        mark: char,
        text: &str,
    ) -> RoadResult<bool> {
        let existed: bool = self
            .conn
            .query_row("SELECT 1 FROM nodes WHERE id=?1", params![id], |_| Ok(()))
            .optional()?
            .is_some();
        self.conn.execute(
            "INSERT INTO nodes(id,kind,chain,parent_id,ord,line_no,indent,mark,text,seen_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,datetime('now'))
             ON CONFLICT(id) DO UPDATE SET
               kind=excluded.kind, chain=excluded.chain, parent_id=excluded.parent_id,
               ord=excluded.ord, line_no=excluded.line_no, indent=excluded.indent,
               mark=excluded.mark, text=excluded.text, seen_at=datetime('now')",
            params![id, kind, chain, parent_id, ord, line_no, indent, mark.to_string(), text],
        )?;
        Ok(!existed)
    }

    pub fn set_detail_path(&self, id: &str, rel: &str) -> RoadResult<()> {
        self.conn.execute("UPDATE nodes SET detail_path=?1 WHERE id=?2", params![rel, id])?;
        Ok(())
    }

    pub fn detail_path(&self, id: &str) -> RoadResult<Option<String>> {
        match self.conn.query_row(
            "SELECT detail_path FROM nodes WHERE id=?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn current_stage(&self, id: &str) -> RoadResult<Option<String>> {
        match self.conn.query_row(
            "SELECT current_stage FROM nodes WHERE id=?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_current_stage(&self, id: &str, stage: Option<&str>) -> RoadResult<()> {
        self.conn.execute("UPDATE nodes SET current_stage=?1 WHERE id=?2", params![stage, id])?;
        Ok(())
    }

    /// Highest numeric node id known (from file + registry), for minting.
    pub fn max_node_num(&self) -> RoadResult<u64> {
        let v: Option<i64> = self
            .conn
            .query_row("SELECT MAX(CAST(substr(id,2) AS INTEGER)) FROM nodes", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(v.unwrap_or(0).max(0) as u64)
    }

    /// Replace the full snapshot set atomically: the whole reconcile runs in
    /// one transaction so a failure midway can never leave a partial snapshot.
    /// Vanished rows are kept (tombstones; they may reappear).
    /// Remove a node row (and its detail path binding) after a hard delete.
    /// Comments/runs history is intentionally retained as an audit trail.
    pub fn delete_node_if_present(&self, id: &str) -> RoadResult<()> {
        self.conn.execute("DELETE FROM nodes WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn reconcile_tree(&self, tree: &Tree) -> RoadResult<()> {
        struct Snap {
            id: String,
            kind: &'static str,
            chain: String,
            parent: Option<String>,
            ord: i64,
            line_no: i64,
            indent: String,
            mark: char,
            text: String,
        }
        fn collect(out: &mut Vec<Snap>, chain: &str, parent: Option<&str>, ord: &mut i64, nodes: &[crate::model::Node]) {
            for n in nodes {
                if let Some(nid) = &n.id {
                    let kind = if n.mark.is_some() { "task" } else { "group" };
                    let mark = n.mark.as_ref().map(|m| m.as_char()).unwrap_or(' ');
                    out.push(Snap {
                        id: nid.0.clone(),
                        kind,
                        chain: chain.to_string(),
                        parent: parent.map(str::to_string),
                        ord: *ord,
                        line_no: n.line as i64 + 1,
                        indent: n.indent.clone(),
                        mark,
                        text: n.text.clone(),
                    });
                    let mut child_ord = 0;
                    collect(out, chain, Some(nid.0.as_str()), &mut child_ord, &n.children);
                } else {
                    // Un-id'd groups contribute no row but frame their children.
                    let mut child_ord = 0;
                    collect(out, chain, parent, &mut child_ord, &n.children);
                }
                *ord += 1;
            }
        }

        let mut snaps = Vec::new();
        for chain in &tree.chains {
            let mut ord = 0;
            collect(&mut snaps, &chain.title, None, &mut ord, &chain.children);
        }

        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO nodes(id,kind,chain,parent_id,ord,line_no,indent,mark,text,seen_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,datetime('now'))
                 ON CONFLICT(id) DO UPDATE SET
                   kind=excluded.kind, chain=excluded.chain, parent_id=excluded.parent_id,
                   ord=excluded.ord, line_no=excluded.line_no, indent=excluded.indent,
                   mark=excluded.mark, text=excluded.text, seen_at=datetime('now')",
            )?;
            for s in &snaps {
                stmt.execute(params![
                    s.id, s.kind, s.chain, s.parent, s.ord, s.line_no, s.indent,
                    s.mark.to_string(), s.text,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ---- runs --------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_run(
        &self,
        node_id: &str,
        stage: &str,
        harness: &str,
        cwd: &str,
        argv: &str,
        prompt_snapshot: &str,
        system_prompt_snapshot: Option<&str>,
        detail_snapshot: Option<&str>,
        workspace_id: Option<&str>,
        timeout_ms: Option<i64>,
    ) -> RoadResult<i64> {
        self.conn.execute(
            "INSERT INTO runs(node_id,stage,harness,cwd,argv_json,prompt_snapshot,
               system_prompt_snapshot,detail_snapshot,herdr_workspace_id,timeout_deadline_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                node_id,
                stage,
                harness,
                cwd,
                argv,
                prompt_snapshot,
                system_prompt_snapshot,
                detail_snapshot,
                workspace_id,
                timeout_ms
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn attach_pane(&self, run_id: i64, pane_id: &str, label: &str, session_id: Option<&str>) -> RoadResult<()> {
        self.conn.execute(
            "UPDATE runs SET pane_id=?1,pane_label=?2,session_id=?3 WHERE id=?4",
            params![pane_id, label, session_id, run_id],
        )?;
        Ok(())
    }

    pub fn finish_run(&self, run_id: i64, status: &str, outcome: Option<&str>, summary: Option<&str>) -> RoadResult<()> {
        self.conn.execute(
            "UPDATE runs SET status=?1,outcome=?2,result_summary=?3,ended_at=datetime('now') WHERE id=?4",
            params![status, outcome, summary, run_id],
        )?;
        Ok(())
    }

    pub fn open_run(&self, node_id: &str) -> RoadResult<Option<RunRow>> {
        self.conn
            .query_row(
                "SELECT * FROM runs WHERE node_id=?1 AND ended_at IS NULL ORDER BY id DESC LIMIT 1",
                params![node_id],
                RunRow::from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Authoritative identity for an agent request: the node bound to a run, but
    /// only while that run is OPEN. Returns None once the run ended (so a stale
    /// agent can no longer comment/done as it). This is what makes an
    /// agent-supplied ROADBOARD_RUN_ID safe — it cannot name another node.
    pub fn open_run_node(&self, run_id: i64) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT node_id FROM runs WHERE id=?1 AND ended_at IS NULL",
                params![run_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Node id for ANY run (open or closed) — maps a reused pane's stale run id
    /// back to the node, then to its current open run.
    pub fn node_for_run(&self, run_id: i64) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT node_id FROM runs WHERE id=?1", params![run_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?)
    }

    /// The pane id most recently captured for a node, for exact-liveness reuse.
    pub fn last_pane_id(&self, node_id: &str) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pane_id FROM runs
                 WHERE node_id=?1 AND pane_id IS NOT NULL AND pane_id <> ''
                 ORDER BY id DESC LIMIT 1",
                params![node_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The most recently captured harness conversation id for a node, taken
    /// from any run (even ended). Used for `--resume` after its pane closed.
    pub fn last_session_id(&self, node_id: &str) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id FROM runs
                 WHERE node_id=?1 AND session_id IS NOT NULL AND session_id <> ''
                 ORDER BY id DESC LIMIT 1",
                params![node_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn list_runs(&self, node_id: &str) -> RoadResult<Vec<RunDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,node_id,stage,harness,status,outcome,pane_id,pane_label,
                    result_summary,started_at,ended_at
             FROM runs WHERE node_id=?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![node_id], |r| {
            Ok(RunDto {
                id: r.get(0)?,
                node_id: r.get(1)?,
                stage: r.get(2)?,
                harness: r.get(3)?,
                status: r.get(4)?,
                outcome: r.get(5)?,
                pane_id: r.get(6)?,
                pane_label: r.get(7)?,
                result_summary: r.get(8)?,
                started_at: r.get(9)?,
                ended_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- comments ----------------------------------------------------------

    pub fn add_comment(&self, node_id: &str, run_id: Option<i64>, author: &str, body: &str) -> RoadResult<i64> {
        self.conn.execute(
            "INSERT INTO comments(node_id,run_id,author,body) VALUES(?1,?2,?3,?4)",
            params![node_id, run_id, author, body],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_comments(&self, node_id: &str) -> RoadResult<Vec<CommentDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,node_id,run_id,author,body,created_at FROM comments
             WHERE node_id=?1 AND deleted_at IS NULL ORDER BY id",
        )?;
        let rows = stmt.query_map(params![node_id], |r| {
            Ok(CommentDto {
                id: r.get(0)?,
                node_id: r.get(1)?,
                run_id: r.get(2)?,
                author: r.get(3)?,
                body: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn record_file_rev(&self, mtime_ms: i64, size: u64, sha256: &str, source: &str) -> RoadResult<()> {
        self.conn.execute(
            "INSERT INTO file_revs(mtime_ms,size,sha256,source) VALUES(?1,?2,?3,?4)",
            params![mtime_ms, size, sha256, source],
        )?;
        Ok(())
    }
}

/// Full run row for daemon-internal use.
#[derive(Debug, Clone)]
pub struct RunRow {
    pub id: i64,
    pub node_id: String,
    pub stage: String,
    pub harness: String,
    pub cwd: String,
    pub prompt_snapshot: String,
    pub system_prompt_snapshot: Option<String>,
    pub pane_id: Option<String>,
    pub pane_label: Option<String>,
    pub session_id: Option<String>,
    pub status: String,
    pub timeout_deadline_ms: Option<i64>,
}

impl RunRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(RunRow {
            id: r.get("id")?,
            node_id: r.get("node_id")?,
            stage: r.get("stage")?,
            harness: r.get("harness")?,
            cwd: r.get("cwd")?,
            prompt_snapshot: r.get("prompt_snapshot")?,
            system_prompt_snapshot: r.get("system_prompt_snapshot")?,
            pane_id: r.get("pane_id")?,
            pane_label: r.get("pane_label")?,
            session_id: r.get("session_id")?,
            status: r.get("status")?,
            timeout_deadline_ms: r.get("timeout_deadline_ms")?,
        })
    }
}

const SCHEMA: &str = r#"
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
