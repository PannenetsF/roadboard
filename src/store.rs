//! SQLite ledger. The roadmap FILE is the source of truth for the tree; this DB
//! is an id registry + dispatch ledger + comments. Tree snapshots
//! (parent/order/line/text) are recomputed on every reconcile and never written
//! back to the file.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{RoadError, RoadResult};
use crate::model::Tree;
use crate::protocol::{CommentDto, CoordinatorHandoffDto, RunDto};

/// Schema version stored in meta; bump and add a migration step when changing.
/// v2: runs gain herdr_machine/report_token/remote_base; adds remote_endpoints,
/// remote_reports (nonce dedup), machines catalog cache.
/// v3: durable coordinator handoffs (separate from agent runs).
const SCHEMA_VERSION: u64 = 3;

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
        let mut have: u64 = if meta_exists {
            self.conn
                .query_row(
                    "SELECT value FROM meta WHERE key='schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .and_then(|v: String| v.parse().ok())
                .unwrap_or(0)
        } else {
            0
        };
        if have == 0 {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(COORDINATOR_SCHEMA)?;
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('schema_version', ?1)",
                params![SCHEMA_VERSION.to_string()],
            )?;
            tx.commit()?;
            return Ok(());
        }
        if have == 1 {
            // First-ever migration. All DDL in one transaction (SQLite supports
            // ALTER TABLE within a transaction); existing runs are local (NULL
            // machine/token/base) and keep byte-identical behavior.
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE runs ADD COLUMN herdr_machine TEXT;\n\
                 ALTER TABLE runs ADD COLUMN report_token TEXT;\n\
                 ALTER TABLE runs ADD COLUMN remote_base TEXT;\n\
                 CREATE TABLE IF NOT EXISTS remote_endpoints (\n\
                   id        INTEGER PRIMARY KEY,\n\
                   machine   TEXT NOT NULL,\n\
                   node_id   TEXT NOT NULL,\n\
                   spool_dir TEXT NOT NULL,\n\
                   reaped    INTEGER NOT NULL DEFAULT 0,\n\
                   created_at TEXT NOT NULL DEFAULT (datetime('now')),\n\
                   UNIQUE(machine,node_id)\n\
                 );\n\
                 CREATE TABLE IF NOT EXISTS remote_reports (\n\
                   run_id      INTEGER NOT NULL REFERENCES runs(id),\n\
                   nonce       TEXT NOT NULL,\n\
                   ingested_at TEXT NOT NULL DEFAULT (datetime('now')),\n\
                   PRIMARY KEY(run_id,nonce)\n\
                 );\n\
                 CREATE TABLE IF NOT EXISTS machines (\n\
                   label       TEXT PRIMARY KEY,\n\
                   profile_id  TEXT,\n\
                   target      TEXT,\n\
                   remote_home TEXT,\n\
                   remote_base TEXT,\n\
                   login_path  TEXT,\n\
                   seen_at     TEXT NOT NULL DEFAULT (datetime('now'))\n\
                 );\n",
            )?;
            tx.execute("UPDATE meta SET value='2' WHERE key='schema_version'", [])?;
            tx.commit()?;
            have = 2;
        }
        if have == 2 {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(COORDINATOR_SCHEMA)?;
            tx.execute(
                "UPDATE meta SET value=?1 WHERE key='schema_version'",
                params![SCHEMA_VERSION.to_string()],
            )?;
            tx.commit()?;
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
            params![
                id,
                kind,
                chain,
                parent_id,
                ord,
                line_no,
                indent,
                mark.to_string(),
                text
            ],
        )?;
        Ok(!existed)
    }

    pub fn set_detail_path(&self, id: &str, rel: &str) -> RoadResult<()> {
        self.conn.execute(
            "UPDATE nodes SET detail_path=?1 WHERE id=?2",
            params![rel, id],
        )?;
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
        self.conn.execute(
            "UPDATE nodes SET current_stage=?1 WHERE id=?2",
            params![stage, id],
        )?;
        Ok(())
    }

    /// Highest numeric node id known (from file + registry), for minting.
    pub fn max_node_num(&self) -> RoadResult<u64> {
        let v: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(CAST(substr(id,2) AS INTEGER)) FROM nodes",
                [],
                |r| r.get(0),
            )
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
        self.conn
            .execute("DELETE FROM nodes WHERE id = ?1", params![id])?;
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
        fn collect(
            out: &mut Vec<Snap>,
            chain: &str,
            parent: Option<&str>,
            ord: &mut i64,
            nodes: &[crate::model::Node],
        ) {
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
                    collect(
                        out,
                        chain,
                        Some(nid.0.as_str()),
                        &mut child_ord,
                        &n.children,
                    );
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
                    s.id,
                    s.kind,
                    s.chain,
                    s.parent,
                    s.ord,
                    s.line_no,
                    s.indent,
                    s.mark.to_string(),
                    s.text,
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
        machine: Option<&str>,
        report_token: Option<&str>,
        remote_base: Option<&str>,
    ) -> RoadResult<i64> {
        self.conn.execute(
            "INSERT INTO runs(node_id,stage,harness,cwd,argv_json,prompt_snapshot,
               system_prompt_snapshot,detail_snapshot,herdr_workspace_id,timeout_deadline_ms,
               herdr_machine,report_token,remote_base)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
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
                timeout_ms,
                machine,
                report_token,
                remote_base
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn attach_pane(
        &self,
        run_id: i64,
        pane_id: &str,
        label: &str,
        session_id: Option<&str>,
    ) -> RoadResult<()> {
        self.conn.execute(
            "UPDATE runs SET pane_id=?1,pane_label=?2,session_id=?3 WHERE id=?4",
            params![pane_id, label, session_id, run_id],
        )?;
        Ok(())
    }

    pub fn finish_run(
        &self,
        run_id: i64,
        status: &str,
        outcome: Option<&str>,
        summary: Option<&str>,
    ) -> RoadResult<()> {
        self.conn.execute(
            "UPDATE runs SET status=?1,outcome=?2,result_summary=?3,ended_at=datetime('now') WHERE id=?4",
            params![status, outcome, summary, run_id],
        )?;
        Ok(())
    }

    /// True while the run is still open (`ended_at IS NULL`). Lets a concurrent
    /// path (e.g. the remote drain supervisor closing a run on a late done)
    /// make the dispatch settle loop stop acting on a run it no longer owns.
    pub fn run_is_open(&self, run_id: i64) -> RoadResult<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM runs WHERE id=?1 AND ended_at IS NULL",
            params![run_id],
            |r| r.get(0),
        )?;
        Ok(n != 0)
    }

    /// Finish the run ONLY if it is still open. Returns false when another path
    /// already closed it (a drained done/late-rescue), so a settle-loop deadline
    /// can never overwrite a `done/ok` row with `lost/timeout`.
    pub fn finish_run_if_open(
        &self,
        run_id: i64,
        status: &str,
        outcome: Option<&str>,
        summary: Option<&str>,
    ) -> RoadResult<bool> {
        let n = self.conn.execute(
            "UPDATE runs SET status=?1,outcome=?2,result_summary=?3,ended_at=datetime('now') \
             WHERE id=?4 AND ended_at IS NULL",
            params![status, outcome, summary, run_id],
        )?;
        Ok(n > 0)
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
            .query_row(
                "SELECT node_id FROM runs WHERE id=?1",
                params![run_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Full row for any run id (supervisor frame validation).
    pub fn get_run(&self, run_id: i64) -> RoadResult<Option<RunRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM runs WHERE id=?1",
                params![run_id],
                RunRow::from_row,
            )
            .optional()?)
    }

    /// Whether the run has reached a terminal state (has an ended_at). Used to
    /// classify a replayed Done's "no open run" reply as a benign ack (G8).
    pub fn is_run_terminal(&self, run_id: i64) -> RoadResult<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT ended_at IS NOT NULL FROM runs WHERE id=?1",
                params![run_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some_and(|v| v == 1))
    }

    /// Reap eligibility for a remote endpoint: no open run for the node, no
    /// `lost` run within `lost_hours` (late-done window), and its latest run
    /// ended at least `grace_min` ago. Pure DB check (G7 + 10-min grace).
    pub fn endpoint_reapable(
        &self,
        node_id: &str,
        grace_min: i64,
        lost_hours: i64,
    ) -> RoadResult<bool> {
        if self.open_run(node_id)?.is_some() {
            return Ok(false);
        }
        if self.recent_lost_run(node_id, lost_hours)?.is_some() {
            return Ok(false);
        }
        let fresh_ended: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE node_id=?1 AND ended_at IS NOT NULL
               AND (julianday('now')-julianday(ended_at))*1440 < ?2)",
            params![node_id, grace_min],
            |r| r.get::<_, i64>(0),
        )? != 0;
        Ok(!fresh_ended)
    }

    /// The pane id most recently captured for a node, for exact-liveness reuse.
    /// Scoped by machine: pane ids are per-herdr-server and collide across
    /// servers (both may have `w3:p1`). `machine` None matches only local rows
    /// (herdr_machine IS NULL), never remote ones.
    pub fn last_pane_id(&self, node_id: &str, machine: Option<&str>) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pane_id FROM runs
                 WHERE node_id=?1 AND pane_id IS NOT NULL AND pane_id <> ''
                   AND herdr_machine IS ?2
                 ORDER BY id DESC LIMIT 1",
                params![node_id, machine],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The most recently captured harness conversation id for a node, taken
    /// from any run (even ended). Used for `--resume` after its pane closed.
    /// Machine-scoped like [`Store::last_pane_id`].
    pub fn last_session_id(
        &self,
        node_id: &str,
        machine: Option<&str>,
    ) -> RoadResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id FROM runs
                 WHERE node_id=?1 AND session_id IS NOT NULL AND session_id <> ''
                   AND herdr_machine IS ?2
                 ORDER BY id DESC LIMIT 1",
                params![node_id, machine],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// All OPEN runs that execute on a remote machine (daemon-start adoption).
    pub fn open_remote_runs(&self) -> RoadResult<Vec<RunRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM runs WHERE ended_at IS NULL AND herdr_machine IS NOT NULL ORDER BY id",
        )?;
        let rows = stmt.query_map([], RunRow::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Highest run id for a node (open or ended). The late-done rescue of an old
    /// `lost` run is valid only while that run is STILL the node's latest run:
    /// once a newer run has taken a verdict, a stale agent's late done must not
    /// overwrite it (the unique open index means the newer run has ended).
    pub fn latest_run_id(&self, node_id: &str) -> RoadResult<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM runs WHERE node_id=?1 ORDER BY id DESC LIMIT 1",
                params![node_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The node's most recent run that ended `lost` within `hours` (late-done
    /// rescue) and has no currently-open run. None otherwise.
    pub fn recent_lost_run(&self, node_id: &str, hours: i64) -> RoadResult<Option<RunRow>> {
        if self.open_run(node_id)?.is_some() {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM runs
                 WHERE node_id=?1 AND status='lost'
                   AND ended_at IS NOT NULL
                   AND (julianday('now') - julianday(ended_at))*24 <= ?2
                 ORDER BY id DESC LIMIT 1",
                params![node_id, hours],
                RunRow::from_row,
            )
            .optional()?)
    }

    // ---- remote endpoints / report dedup / machine cache ------------------

    /// Register (or refresh) a provisioned per-node remote spool endpoint.
    pub fn endpoint_upsert(&self, machine: &str, node_id: &str, spool_dir: &str) -> RoadResult<()> {
        self.conn.execute(
            "INSERT INTO remote_endpoints(machine,node_id,spool_dir,reaped)
             VALUES(?1,?2,?3,0)
             ON CONFLICT(machine,node_id) DO UPDATE SET spool_dir=excluded.spool_dir, reaped=0",
            params![machine, node_id, spool_dir],
        )?;
        Ok(())
    }

    pub fn active_endpoints(&self) -> RoadResult<Vec<Endpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,machine,node_id,spool_dir,reaped FROM remote_endpoints
             WHERE reaped=0 ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Endpoint {
                id: r.get(0)?,
                machine: r.get(1)?,
                node_id: r.get(2)?,
                spool_dir: r.get(3)?,
                reaped: r.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark an endpoint reaped ONLY while the node has no open run. This closes
    /// a TOCTU window against a concurrent re-dispatch: the reap decision
    /// (`endpoint_reapable`) and the remote `gc` are separated by a network
    /// round-trip, during which dispatch may already have created a fresh open
    /// run (and `endpoint_upsert` flipped `reaped` back to 0). An unconditional
    /// mark there would hide the NEW run's endpoint from the supervisor,
    /// blackholing every frame it spools. Returns false when the row was not
    /// reaped because an open run appeared.
    pub fn mark_reaped_if_idle(&self, machine: &str, node_id: &str) -> RoadResult<bool> {
        let n = self.conn.execute(
            "UPDATE remote_endpoints SET reaped=1
             WHERE machine=?1 AND node_id=?2 AND reaped=0
               AND NOT EXISTS (
                 SELECT 1 FROM runs r
                 WHERE r.node_id=?2 AND r.ended_at IS NULL
               )",
            params![machine, node_id],
        )?;
        Ok(n > 0)
    }

    /// Record an ingested frame nonce. Returns true if the (run,nonce) was
    /// ALREADY seen, so the caller skips duplicate ingestion. Nonce — not a
    /// seq high-water — is the dedup authority, so a recreated spool can
    /// never blackhole later frames.
    pub fn report_seen(&self, run_id: i64, nonce: &str) -> RoadResult<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO remote_reports(run_id,nonce) VALUES(?1,?2)",
            params![run_id, nonce],
        )?;
        Ok(n == 0)
    }

    /// Undo a nonce reservation when delivery failed and must be retried.
    pub fn forget_report(&self, run_id: i64, nonce: &str) -> RoadResult<()> {
        self.conn.execute(
            "DELETE FROM remote_reports WHERE run_id=?1 AND nonce=?2",
            params![run_id, nonce],
        )?;
        Ok(())
    }

    /// Boot recovery for the reserve-before-deliver window: a hard daemon
    /// death (SIGKILL/power/`process::exit`) between committing a nonce and
    /// the daemon arm applying the frame would otherwise blackhole that frame
    /// forever (the leftover drain replays, dedup says "seen"). Drop
    /// reservations for runs whose outcome is still undecided — OPEN runs and
    /// `lost` runs inside the late-done rescue window — so their leftover
    /// drains redeliver. Reservations for runs that ended normally stay
    /// committed (their replays are benign acks).
    pub fn reset_unconfirmed_reports(&self) -> RoadResult<usize> {
        Ok(self.conn.execute(
            "DELETE FROM remote_reports
             WHERE run_id IN (
               SELECT id FROM runs
               WHERE status='running'
                  OR (status='lost' AND ended_at IS NOT NULL
                      AND (julianday('now')-julianday(ended_at))*24 <= 24)
             )",
            [],
        )?)
    }

    /// Look up one active (non-reaped) endpoint, e.g. to drain a run's spool
    /// during boot adoption before deciding to cancel it.
    pub fn endpoint_for(&self, machine: &str, node_id: &str) -> RoadResult<Option<Endpoint>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,machine,node_id,spool_dir,reaped FROM remote_endpoints
                 WHERE machine=?1 AND node_id=?2 AND reaped=0",
                params![machine, node_id],
                |r| {
                    Ok(Endpoint {
                        id: r.get(0)?,
                        machine: r.get(1)?,
                        node_id: r.get(2)?,
                        spool_dir: r.get(3)?,
                        reaped: r.get::<_, i64>(4)? != 0,
                    })
                },
            )
            .optional()?)
    }

    pub fn cache_machine(&self, m: &MachineCacheRow) -> RoadResult<()> {
        self.conn.execute(
            "INSERT INTO machines(label,profile_id,target,remote_home,remote_base,login_path,seen_at)
             VALUES(?1,?2,?3,?4,?5,?6,datetime('now'))
             ON CONFLICT(label) DO UPDATE SET
               profile_id=excluded.profile_id, target=excluded.target,
               remote_home=excluded.remote_home, remote_base=excluded.remote_base,
               login_path=excluded.login_path, seen_at=datetime('now')",
            params![m.label, m.profile_id, m.target, m.remote_home, m.remote_base, m.login_path],
        )?;
        Ok(())
    }

    pub fn get_machine(&self, label: &str) -> RoadResult<Option<MachineCacheRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT label,profile_id,target,remote_home,remote_base,login_path
                 FROM machines WHERE label=?1",
                params![label],
                |r| {
                    Ok(MachineCacheRow {
                        label: r.get(0)?,
                        profile_id: r.get(1)?,
                        target: r.get(2)?,
                        remote_home: r.get(3)?,
                        remote_base: r.get(4)?,
                        login_path: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Finish a run AND leave a system comment in one call (adoption/cancel/
    /// contact-lost paths).
    pub fn finish_with_comment(
        &self,
        run_id: i64,
        node_id: &str,
        status: &str,
        outcome: Option<&str>,
        summary: Option<&str>,
        comment_body: &str,
    ) -> RoadResult<()> {
        self.add_comment(node_id, Some(run_id), "system", comment_body)?;
        self.finish_run(run_id, status, outcome, summary)?;
        Ok(())
    }

    pub fn list_runs(&self, node_id: &str) -> RoadResult<Vec<RunDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,node_id,stage,harness,status,outcome,pane_id,pane_label,
                    result_summary,started_at,ended_at,herdr_machine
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
                machine: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Most recent run (highest id) per node_id, in a single query.
    pub fn latest_runs_by_node(&self) -> RoadResult<std::collections::HashMap<String, RunDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, r.node_id, r.stage, r.harness, r.status, r.outcome,
                    r.pane_id, r.pane_label, r.result_summary, r.started_at, r.ended_at,
                    r.herdr_machine
             FROM runs r
             INNER JOIN (
               SELECT node_id, MAX(id) AS max_id FROM runs GROUP BY node_id
             ) latest ON r.id = latest.max_id",
        )?;
        let rows = stmt.query_map([], |r| {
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
                machine: r.get(11)?,
            })
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let dto = row?;
            out.insert(dto.node_id.clone(), dto);
        }
        Ok(out)
    }

    /// Total run counts per node_id, in a single query.
    pub fn run_counts(&self) -> RoadResult<std::collections::HashMap<String, usize>> {
        let mut stmt = self
            .conn
            .prepare("SELECT node_id, COUNT(*) FROM runs GROUP BY node_id")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (node_id, count) = row?;
            out.insert(node_id, count.max(0) as usize);
        }
        Ok(out)
    }

    // ---- coordinator handoffs ---------------------------------------------

    /// Persist delivery before changing the roadmap mark, so a failed CAS
    /// cannot lose the already-running coordinator. This is not an agent run.
    pub fn record_coordinator_handoff(
        &self,
        node_id: &str,
        project: &str,
        target: &crate::projects::CoordinatorTarget,
    ) -> RoadResult<i64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO coordinator_handoffs(node_id,project,pane_id,machine,socket,session_id)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                node_id,
                project,
                target.pane_id,
                target.machine,
                target.socket,
                target.session_id
            ],
        )?;
        let id = tx.last_insert_rowid();
        let location = target.machine.as_deref().unwrap_or("local");
        tx.execute(
            "INSERT INTO comments(node_id,author,body) VALUES(?1,'human',?2)",
            params![node_id, format!(
                "handed off to new herdr-projects coordinator `{project}` in pane {} @{location}",
                target.pane_id
            )],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn latest_coordinator_handoff(
        &self,
        node_id: &str,
    ) -> RoadResult<Option<CoordinatorHandoffDto>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,node_id,project,pane_id,machine,created_at,socket,session_id
             FROM coordinator_handoffs WHERE node_id=?1 ORDER BY id DESC LIMIT 1",
                params![node_id],
                coordinator_handoff_from_row,
            )
            .optional()?)
    }

    pub fn list_coordinator_handoffs(
        &self,
        node_id: &str,
    ) -> RoadResult<Vec<CoordinatorHandoffDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,node_id,project,pane_id,machine,created_at,socket,session_id
             FROM coordinator_handoffs WHERE node_id=?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![node_id], coordinator_handoff_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Fetch a specific historical delivery while ensuring it belongs to the
    /// requested node; a handoff id from another task cannot be reused here.
    pub fn coordinator_handoff_by_id(
        &self,
        node_id: &str,
        handoff_id: i64,
    ) -> RoadResult<Option<CoordinatorHandoffDto>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id,node_id,project,pane_id,machine,created_at,socket,session_id
                 FROM coordinator_handoffs WHERE node_id=?1 AND id=?2",
                params![node_id, handoff_id],
                coordinator_handoff_from_row,
            )
            .optional()?)
    }

    /// Saved deliveries for the tree, newest first, without a request per row.
    pub fn all_coordinator_handoffs(&self) -> RoadResult<Vec<CoordinatorHandoffDto>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,node_id,project,pane_id,machine,created_at,socket,session_id
             FROM coordinator_handoffs ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], coordinator_handoff_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- comments ----------------------------------------------------------

    pub fn add_comment(
        &self,
        node_id: &str,
        run_id: Option<i64>,
        author: &str,
        body: &str,
    ) -> RoadResult<i64> {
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

    /// Non-deleted comment counts per node_id, in a single query.
    pub fn comment_counts(&self) -> RoadResult<std::collections::HashMap<String, usize>> {
        let mut stmt = self.conn.prepare(
            "SELECT node_id, COUNT(*) FROM comments
             WHERE deleted_at IS NULL
             GROUP BY node_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (node_id, count) = row?;
            out.insert(node_id, count.max(0) as usize);
        }
        Ok(out)
    }

    pub fn record_file_rev(
        &self,
        mtime_ms: i64,
        size: u64,
        sha256: &str,
        source: &str,
    ) -> RoadResult<()> {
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
    /// Remote herdr machine label; None = local run.
    pub machine: Option<String>,
    /// Per-run reporting token (remote runs only).
    pub report_token: Option<String>,
    /// Remote XDG state base dir (where the spool lives).
    pub remote_base: Option<String>,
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
            machine: r.get("herdr_machine")?,
            report_token: r.get("report_token")?,
            remote_base: r.get("remote_base")?,
        })
    }
}

/// A provisioned per-node remote spool endpoint.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub id: i64,
    pub machine: String,
    pub node_id: String,
    pub spool_dir: String,
    pub reaped: bool,
}

/// Cached discovery results for one herdr machine.
#[derive(Debug, Clone)]
pub struct MachineCacheRow {
    pub label: String,
    pub profile_id: Option<String>,
    pub target: Option<String>,
    pub remote_home: Option<String>,
    pub remote_base: Option<String>,
    pub login_path: Option<String>,
}

fn coordinator_handoff_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CoordinatorHandoffDto> {
    Ok(CoordinatorHandoffDto {
        id: r.get(0)?,
        node_id: r.get(1)?,
        project: r.get(2)?,
        pane_id: r.get(3)?,
        machine: r.get(4)?,
        created_at: r.get(5)?,
        socket: r.get(6)?,
        session_id: r.get(7)?,
    })
}

const COORDINATOR_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS coordinator_handoffs (
  id         INTEGER PRIMARY KEY,
  node_id    TEXT NOT NULL,
  project    TEXT NOT NULL,
  pane_id    TEXT NOT NULL,
  machine    TEXT,
  socket     TEXT,
  session_id TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_coordinator_handoffs_node ON coordinator_handoffs(node_id, id);
"#;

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
  herdr_machine           TEXT,
  report_token            TEXT,
  remote_base             TEXT,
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

CREATE TABLE IF NOT EXISTS remote_endpoints (
  id         INTEGER PRIMARY KEY,
  machine    TEXT NOT NULL,
  node_id    TEXT NOT NULL,
  spool_dir  TEXT NOT NULL,
  reaped     INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  UNIQUE(machine,node_id)
);

CREATE TABLE IF NOT EXISTS remote_reports (
  run_id      INTEGER NOT NULL REFERENCES runs(id),
  nonce       TEXT NOT NULL,
  ingested_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY(run_id,nonce)
);

CREATE TABLE IF NOT EXISTS machines (
  label       TEXT PRIMARY KEY,
  profile_id  TEXT,
  target      TEXT,
  remote_home TEXT,
  remote_base TEXT,
  login_path  TEXT,
  seen_at     TEXT NOT NULL DEFAULT (datetime('now'))
);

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
