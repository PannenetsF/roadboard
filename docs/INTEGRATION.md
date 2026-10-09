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
