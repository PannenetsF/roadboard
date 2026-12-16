# roadboard integration contract (read before changing frozen surfaces)

A 7-state work-chain tree where roadmap.md is the single source of truth for
planning. Read this alongside the README.

## Build facts (do not "fix" these)

- On this machine `cc` on PATH is Homebrew GCC 14, which cannot link macOS
  `-liconv` (needed by bundled rusqlite). `.cargo/config.toml` pins the darwin
  linker/CC/CXX to `/usr/bin/clang`. **Do not remove it or switch back to cc.**
- Rust 1.96 / edition 2024: `std::env::set_var` is unsafe; non-ASCII identifier
  rules apply; the `regex` crate has no lookahead.
- Common commands: `cargo build`, `cargo test`, `cargo clippy --all-targets`.
  The baseline must always build.

## Frozen public types (coordinate before changing)

- `model.rs`: `Mark` (Open/Ready/Started/Blocked/Review/Done/Cancelled/Unknown,
  chars `' ' '>' '/' '!' '?' 'x' '-'`), `NodeId("r12")`,
  `Node{id,kind,line,indent,text,mark,children}`, `Chain{title,line,children}`,
  `Tree{title,chains,line_count}`, `NodeRef{chain,node,ancestors}`.
- `parser::parse(&str)->Tree`: file-level fence, frontmatter title, H2 opens a
  chain, a tab counts as one indent, a standalone `^rN` line attaches to the
  immediately preceding bullet.
- `obsidian.rs`: `Gateway::new(obsidian_bin, vault_name, roadmap_abs)`,
  `apply(&[Edit])->RoadResult<String>` (returns the via), `ensure_detail(rel,&str)`,
  `running()`; `Edit::{SetMark{anchor,expected,mark}, AddAnchor{line,anchor}}`.
- `protocol.rs`: NDJSON over a unix domain socket. `Request`/`Frame`/
  `TreeSnapshot`/`RunDto`/`CommentDto`.
- `store.rs`: `Store` (rusqlite, WAL). The file is primary and the DB is a
  ledger; the tree snapshot is fully recomputed on every reconcile and never
  written back to the file.
- `client.rs::Client::connect/call`; `daemon.rs::{run,kick,App}`;
  `dispatch.rs::Dispatcher`.
- `Hello` additively advertises `capabilities`. `coordinator_sessions_v2`
  covers safe coordinator handoff/history/focus; the client requires it before
  sending those actions and reports an upgrade/restart error when absent.
  Protocol generation remains 1, and legacy reporting/stop requests remain
  available without negotiation. Unknown or malformed requests receive an
  `unsupported_request` error with reserved correlation id 0 instead of being
  silently dropped. No capability check restarts a daemon or launches an agent.
- File handoffs require `issue_attachments_v1` and `native_image_paste_v1`.
  Each attachment has an `image` flag. The coordinator pastes verified image
  paths into a fresh Claude Code input via `hc connect` and waits for the
  corresponding image tokens before submitting the task. A missing token or
  mismatched terminal stops the handoff before the issue changes state.
- Coordinator handoff (additive, 2026-10): new module `projects.rs`
  (`{bin,root,list,coordinator_prompt,valid_slug}` — CLI bridge to
  herdr-projects); new requests `ListProjects` / `BindProject {id,project}` /
  `HandoffToCoordinator {id,project,note}` (ids 26/27/28); `PreviewPrompt`
  gains serde-default `coordinator: bool`; detail frontmatter gains the
  inherited scalar key `project` (same own→ancestor resolution as cwd);
  `prompt::build_coordinator` reuses assembly without the run-protocol
  trailer; `Dispatcher::handoff_to_coordinator` delivers BEFORE any mark
  change, persists the delivery + sidecar comment, then sets `/` (no run row).
  Both local and remote delivery wait for a nonblank native session identity
  and reject reuse against the pre-launch snapshot. Invalid pane snapshots
  are errors, never an empty set of existing panes. First local handoffs keep
  the daemon's server target; remote opens use the saved machine's session
  and compare against the remotely resolved canonical project directory.
- Coordinator jump (additive, 2026-11): DB v3 adds `coordinator_handoffs`
  (delivery history with node/project/pane/machine/socket/session identity).
  Successful prompt delivery commits its link + audit comment before mark CAS;
  failures before delivery leave the previous link unchanged. Every successful
  delivery appends a row; nothing is grouped or overwritten, so a task can keep
  its whole coordinator history. `GetTree` gains `coordinator_handoffs`: ALL
  saved rows across nodes, globally newest-first (`ORDER BY id DESC`), not one
  row per node. This lets the TUI show a durable `N history` count after a
  reopen; `TreeSnapshot` and the on-disk tree stay unchanged. Request
  `ListCoordinatorHandoffs {id}` (id 32) returns one node's full history,
  newest first. `FocusCoordinator {id, handoff_id?}` (id 31) focuses the stored
  exact pane through its recorded server/machine: an omitted `handoff_id`
  selects the latest delivery, an explicit id selects that historical delivery,
  and the lookup is node-scoped (`WHERE node_id=? AND id=?`) so a handoff id
  belonging to another task is rejected as `NotFound` before any herdr call.
  Gone/reused sessions and links without native session identity are errors;
  focus never starts, prompts, or resends to an
  agent. TUI `J` embeds this: one saved delivery focuses directly, several open
  a newest-first chooser (`j`/`k`, `Enter`/`y`, `Esc`/`q`/`h`/`Left` cancels);
  CLI `roadboard handoffs <id>` and
  `roadboard focus <id> [--handoff <id>]` expose the same. Text-only historical
  comments are not backfilled because their server/machine is ambiguous.
- New topic/chain (additive, 2026-10): request `AddChain {title, first_task:
  Option<String>}` (id 29; `first_task` serde-default) →
  `reconcile::create_chain` appends `## title` (plus an optional first open
  task with a minted inline id + detail note) at END of file via sequential
  `Edit::InsertLine`s in array order, separated from prior content by one
  blank line, then re-parses to confirm. `Edit::InsertLine` validation now
  permits an empty line (a blank separator); only the 4096-byte cap remains.
  The TUI always requires a first task (task-less chains are filtered out of
  the flattened tree); the CLI allows heading-only chains.
- TUI tree rendering wraps rows ITSELF (`wrap_visual`, double-width aware via
  `unicode-width`) instead of letting Paragraph wrap: the tree scroll offset
  counts visual lines (`follow_scroll`, minimum-movement follow-cursor), so
  long/CJK rows can never push the selected row past the popup bottom edge.
  `Ui::tree_scroll` is adjusted inside `draw` (which takes `&mut Ui`).
- `paths.rs`: data=`~/.local/share/roadboard` (db/sock/lock/prompts/logs),
  config=`~/.config/roadboard`.

## Verified external facts

- A block id **must be on its own line**, placed after the bullet and before its
  first child to attach to the parent (verified against the Obsidian cache).
- `obsidian eval code="..."`: on success stdout is `=> <value>`; **on a JS throw
  the exit code is still 0** and the error is also on stdout. The gateway
  therefore parses the envelope, never the exit code. Before calling eval it
  probes with `pgrep -x Obsidian` so the CLI cannot launch the app as a side
  effect.
- herdr commands emit a single JSON object `{"id","result"|"error"}` by default;
  there is no `--json` flag (`pane list --json` errors with unknown option).
  - `result.panes[].{pane_id,workspace_id,tab_id,cwd,agent,agent_status,terminal_title,focused,agent_session.value}`
  - `herdr workspace list` -> `result.workspaces[].{workspace_id,label,focused}`
  - `herdr pane split [PANE_ID] --direction right --cwd P --env K=V --focus|--no-focus`
  - `herdr pane rename <pane> <label>...`
  - `herdr agent start <name> --kind claude --pane <p> --timeout <ms> [-- --append-system-prompt-file F --resume UUID]`
  - `herdr agent prompt <target> <text> --wait --until idle --until done --until blocked --timeout <ms>`
  - `herdr agent wait <target> --until …`
- Default convention: roadmap=`<vault>/work/roadmap.md` (vault name comes from
  config `vault_name`). details=`<vault>/work/roadmap-details/rN.md` (derived
  from the roadmap path).

## Safety red lines

- Never modify the user's real roadmap. Any live verification must use a
  temporary scratch file inside the vault and remove it in the same script
  (obsidian eval inside try/finally).
- Do not restart/quit Obsidian, do not launch a real herdr agent, and do not use
  sudo / `darwin-rebuild`.
- Agent results go only to the sidecar (SQLite) and are **never** auto-written
  into the vault.
- The file watcher only refreshes views/snapshots; **no code path may ever
  dispatch from a watch event**.

## Remote machines (spool-and-poll; frozen wire v1)

A node bound to a saved `herdr machine` label runs the agent remotely but keeps
all authority (vault, DB, marks) in the Mac daemon. The remote host holds only
a POSIX-sh shim + a per-node spool; there is no remote daemon, Rust binary, or
tunnel. Requires herdr ≥ 0.9.5.

### Verified herdr facts (2026-10-17, ec2-fyq)

- `herdr machine list --json` is an UNPREFIXED local verb → array of
  `{id(32hex),label,target,session,enabled,selected}`;
  `herdr machine status <label> --json` → `{…,status:"reachable"}`. These
  management verbs never take `--machine`.
- `herdr --machine <label> <api verb>`: the flag is GLOBAL and MUST precede the
  subcommand. Forwards workspace/pane/tab/agent verbs over herdr's own SSH
  bridge. IDs are per-server — both servers may have a `w3:p1`, so every
  pane/session lookup is machine-scoped (`herdr_machine IS ?`, NULL-safe).
- `tab create --cwd` does NOT validate: a missing dir silently falls back to
  `$HOME`. roadboard therefore `ssh test -d`s itself and post-checks the
  returned pane cwd.
- `agent prompt --wait` is optional; remote dispatch omits it and polls
  `pane list` (5 s then 10 s, override `ROADBOARD_REMOTE_POLL_MS`).
- Remote Linux login PATH (via `sh -lc`) includes nix-profile dirs; discover
  it once and PREPEND `<base>/bin` — never ship a fixed PATH.
- ControlMaster mux ~0.04 s vs 0.31 s cold. herdr rides a private
  `/tmp/hssh-*` master; roadboard uses its own ControlPath under
  `paths.ssh_dir()` and never `-O exit`es herdr's.

### Invariants (do not regress)

1. **Nonce, not seq, is the dedup authority.** The shim mints a 16-hex random
   nonce per frame; `remote_reports(run_id,nonce)` insert-or-ignore decides.
   Recreated spools / drain replays must never blackhole or duplicate a frame.
2. The shim works **without flock(1)**: flock when present, else a mkdir
   spin-lock (macOS test host path).
3. Remote PATH = discovered login PATH + prepended roadboard bin.
4. **Fail-closed bring-up**: machine reachable + shim `__version` round trip
   before tab creation; post-create cwd guard closes the tab and cancels on
   mismatch.
5. `ReportTransport` is the trait seam (`drain / cleanup / health / gc`);
   `SshBridge` is the one v1 impl.
6. Bad token/node → at most ONE system comment per run; never finish the run.
7. Reap is gated on the 24 h late-done window plus a 10-min grace drain.
8. A replayed Done against an ended run is a benign ACK; separately the Done
   daemon arm rescues a `lost` run whose done arrives within 24 h.
9. Payload cap 32 KiB per comment/summary (shim rejects, exit 2).
10. Boot: stale ControlPath is recreated; open remote runs with a live pane are
    adopted, a gone pane (confirmed twice) cancels, an unreachable machine
    leaves the run open.

### Frozen frame (NDJSON, one object per line, appended under lock)

```json
{"v":1,"run":42,"node":"r7","seq":3,"nonce":"<16hex>","ts":1792,"verb":"comment","body_b64":"…","tok":"<32hex>"}
{"v":1,"run":42,"node":"r7","seq":4,"nonce":"…","ts":…,"verb":"done","outcome":"ok","summary_b64":"…","tok":"…"}
```

Scalars are validated in shell before interpolation; free text travels only as
base64. Shim exits: 0 ok, 2 usage, 3 missing pane env, 4 spool mkdir, 5 lock.
Shim id is content-addressed `v<N>-<sha16>`; the `__version` suffix and the
embedded hash MUST be derived from the same canonical sentinel render
(`remote_shim::shim_id`), or provisioning can never verify. Remote layout:

```
${XDG_STATE_HOME:-$HOME/.local/state}/roadboard/
  shim/v<N>-<sha16>/roadboard   bin/roadboard (symlink)
  skill/<sha16>/SKILL.md        staged/run-<id>.md
  spool/<node>/spool.ndjson (+ .lock, seq, *.drain-* leftovers)
```

Drain order per ssh call: cat leftover `*.drain-*` first, then under lock
`mv` the live file aside + recreate, cat the new drain. A drain file is rm'd
only after its frames are ingested and the nonce is committed; malformed lines
are skipped, never fatal. Remote snippets take all values as `sh -c SCRIPT --
positional` args (no interpolation); the one tilde prelude accepts `~`,
`~/x`, absolute and rejects relative — and must not write a literal `~` in a
`${d#…}` strip word (POSIX tilde-expands it).

### Schema / protocol (additive; PROTOCOL_VERSION stays 1)

- DB v1→v2: `runs` gains nullable `herdr_machine/report_token/remote_base`
  (NULL = local, behavior identical); new `remote_endpoints`,
  `remote_reports`, `machines`. `idx_runs_one_open` stays global.
- Token: 16 bytes from /dev/urandom → 32 hex, remote runs only, no new crate.
- `Request` additions are serde-default: `DispatchReq.machine`,
  `ResolveBinding{machine}`, `BindCwd{machine}`, `BindMachine`,
  `RemoteStatus`, `RemoteProvision`, `RemoteReap`. `RunDto.machine` is
  additive. Local responses stay byte-identical.
- Surface: `run|where|bind --machine L`, `bind-machine`,
  `machine list|doctor|provision|reap|shim`; TUI gate key `m` cycles
  Local→enabled machines→Local, workspace rows tagged `@label`.
- The injected remote env has `ROADBOARD_NODE_ID/RUN_ID/TOKEN/SPOOL` and a
  prepended PATH, but **no `ROADBOARD_SOCKET` and no local
  `HERDR_WORKSPACE_ID`**.

Tests: `tests/remote_test.rs` (transport over a fake ssh that runs POSIX
scripts against a temp "remote HOME"), `tests/remote_e2e_test.rs` (real daemon
supervisor → loopback arms → vault mark, incl. nonce replay and G8 rescue),
remote cases in `tests/dispatch_test.rs`, and the v1→v2 migration in
`tests/store_test.rs`. A real-machine check is manual only
(`scripts/smoke.sh` REMOTE=1); never launch a real agent in CI.
