# roadboard

Turn a hand-written `roadmap.md` work-chain tree in Obsidian into a **7-state,
stably-id'ed tree that can dispatch tasks to agents**, while keeping the
markdown file the single source of truth for planning. Ships as a
[herdr](https://herdr.dev) plugin with a TUI, a daemon, and a CLI.

## Data model

`roadmap.md` barely changes: checkboxes gain a state character and may carry a
block id on its own line.

```markdown
## Torch 2.10
- Inference
	- [/] validate lts1.8 torch 2.10
		^r12
	- [x] review the neek MR
		^r7
	- [!] split into multiple sdks
		^r13
```

| Bracket | State | | Bracket | State |
|---|---|---|---|---|
| `[ ]` | open | | `[!]` | blocked |
| `[>]` | ready | | `[?]` | review (an agent stops here; a human checks `x`) |
| `[/]` | started | | `[x]` | done (humans only) |
| | | | `[-]` | cancelled |

- The state character is a **native Dataview field**: `TASK WHERE status="/"`.
- `^rN` is a native Obsidian block id. It **must be on its own line**, inserted
  after the bullet and before its first child. Ids are lazily assigned; deleted
  rows leave a tombstone and numbers are never reused. Link with
  `[[roadmap#^r12]]`.
- Long per-task notes live in `work/roadmap-details/rN.md` (one file per task,
  lazily created, written and read by humans).
- Every agent run (prompt snapshot, comments, outcome, logs) is written only to
  the vault-external `~/.local/share/roadboard/` (SQLite + logs); it is **never
  auto-written into the vault**.

## Single-writer topology

The daemon never races Obsidian for the file. When Obsidian is running, every
mutation goes through `obsidian eval` and is applied inside the Obsidian
process via an editor transaction or `vault.process`. When Obsidian is not
running it falls back to an in-place direct write guarded by flock + mtime CAS.
Agents and the TUI can only act through the daemon CLI/socket; they never edit
the file directly.

The filesystem watcher only refreshes the view/snapshot after a manual edit and
**never dispatches**. Dispatch happens only from an explicit action.

## One-time setup

```sh
roadboard init /abs/path/to/vault/work/roadmap.md --vault obsidian --install-skill
```

- Writes `~/.config/roadboard/config.toml` (roadmap path, binaries, dispatch
  defaults).
- The details directory is derived from the roadmap path (a sibling
  `roadmap-details/`); no separate configuration.
- `--install-skill` also installs the agent reporting skill to
  `~/.claude/skills/roadboard/` (read by both herdr-spawned claude and normal
  claude code). Run `roadboard setup` separately later if you prefer.
- Point at a different roadmap for one run:
  `ROADBOARD_PATH=other.md roadboard pane` (overrides config).

## Development install

```sh
cd ~/Documents/workspace/roadboard
cargo build --release
herdr plugin link .          # register the local plugin
herdr server reload-config
```

Updating the binary does not replace an already-running roadboard daemon.
After active runs have finished, restart the matching daemon with the same
`XDG_DATA_HOME` and Herdr session environment:

```sh
roadboard daemon stop
roadboard daemon kick
```

Coordinator actions negotiate the daemon's `coordinator_sessions_v2`
capability before sending any task or focus request. An older daemon produces
an actionable upgrade error instead of silently ignoring new commands for
30 seconds. Ordinary reporting remains compatible; no daemon or agent is
automatically stopped during this check.

Bind a key in `~/.config/herdr/config.toml`. A `plugin_action` spawns the binary
non-interactively, so use `type = "popup"` (a real TTY, like lazygit):

```toml
[[keys.command]]
key = "ctrl+alt+r"
type = "popup"
command = "sh -c 'exec $HOME/Documents/workspace/roadboard/target/release/roadboard pane'"
description = "roadboard: roadmap tree"
width = "78%"
height = "88%"
```

Config file `~/.config/roadboard/config.toml` (defaults shown):

```toml
vault_name = "obsidian"
path = "/Users/you/Documents/obsidian/work/roadmap.md"
obsidian_bin = "obsidian"
herdr_bin = "herdr"

[dispatch]
harness = "claude"
cwd = "/Users/you/Documents/workspace"
default_timeout_minutes = 30

# Chain-level defaults for every task under a `## heading` (optional)
# [[chains]]
# name = "Torch 2.10"
# cwd = "~/Documents/workspace/lg-torch"
# harness = "claude"
# timeout_minutes = 45
# machine = "ec2-fyq"                 # every task in the chain runs on this remote host

# Optional pipeline stages (phase C)
[[stages]]
name = "run"
trigger = "manual"                 # manual = approval gate; auto = run on enter
system_prompt_file = "~/.config/roadboard/prompts/run.md"
require_children_done = false
on_success = "?"
on_fail = "!"
```

## Execution bindings (where a task runs)

A dispatched task needs a working directory (and optionally harness/timeout).
Resolution order (highest first):

1. the node's own detail note frontmatter (`work/roadmap-details/rN.md`):
   ```yaml
   ---
   id: r12
   cwd: ~/Documents/workspace/lg-torch   # ~ expands from $HOME
   harness: claude                        # optional
   timeout_minutes: 45                    # optional
   ---
   ```
2. the nearest ancestor task/group that carries such a binding;
3. a chain-level `[[chains]]` config whose `name` equals the `## heading`;
4. the global `[dispatch]` defaults.

''Preview the resolved location without launching anything:

```sh
roadboard where r12           # show cwd/harness/timeout + open workspaces + fix hints
roadboard bind r12 /path/repo # write that cwd into the node's detail frontmatter
```

When nothing resolves to a valid directory, `where` lists the open herdr
workspaces you can bind and prints the exact fixes. In the TUI, pressing Enter
on a task opens a confirmation gate: with no valid cwd it shows the open
workspaces to pick (Enter binds the highlighted cwd into the note, `e` edits the
note); with a valid cwd it shows the target and requires `y` to dispatch.

Dispatch refuses to start when the resolved cwd does not exist. For the
workspace, M0 reuses an already-open workspace operating in that cwd (exact
match, else the longest cwd prefix); it never creates a new workspace and falls
back to the focused workspace only when nothing matches.

## Remote machines

A node can dispatch onto a **saved remote herdr machine** (herdr ≥ 0.9.5,
registered with `herdr machine add`). The agent then runs on that host over
herdr's own SSH forwarding, while every mark transition stays under the Mac
daemon's authority — the remote host never holds a roadboard daemon, Rust
binary, or tunnel.

Bind a machine the same way as a cwd — own note, ancestor note, chain config,
or a one-shot override:

```yaml
---
id: r12
machine: ec2-fyq          # a `herdr machine list` label
cwd: ~/work/repo          # interpreted ON THE REMOTE HOST (not expanded on the Mac)
---
```

```sh
roadboard bind-machine r12 ec2-fyq        # write machine: into the detail note
roadboard bind r12 ~/work/repo --machine ec2-fyq   # validate the cwd remotely, bind both
roadboard where r12 --machine ec2-fyq     # preview as if bound (reachability, remote cwd)
roadboard run r12 --machine ec2-fyq       # one-shot override for a single dispatch
roadboard machine list                    # saved labels + reachability (JSON)
roadboard machine doctor ec2-fyq          # connectivity, discovered base, shim version
roadboard machine provision ec2-fyq       # pre-install shim + skill (normally automatic)
```

In the TUI confirm gate, `m` cycles **Local → each enabled machine → Local**;
workspace rows show their `@machine`, and remote namespaces never mix with
local ones.

**How reports get back (spool-and-poll).** On first remote dispatch roadboard
provisions a small POSIX-sh shim and a copy of the agent skill under the
remote `$XDG_STATE_HOME/roadboard/`. The agent calls the *same* verbs —
`roadboard comment` / `roadboard done`; the shim appends one frame per call to
a per-node spool. The Mac daemon drains the spool over its **own** SSH
ControlMaster (never herdr's), checks a per-run 32-hex token, dedups by random
nonce, and feeds the frames through the same Comment/Done arms a local agent
uses. Consequences worth knowing:

- reports survive disconnects and daemon restarts (frames are spooled until
  drained; drain files are replayed and nonce-deduped);
- a `done` arriving within 24h after a run was declared `lost` is still
  accepted (late-done rescue);
- cwd is fail-closed: dispatch SSH-checks the directory and re-checks the
  pane's actual cwd after creation (herdr silently falls back to `$HOME`),
  cancelling on mismatch;
- pane/session IDs are machine-scoped — a remote `w3:p1` can never be confused
  with a local `w3:p1`.

## Usage

- In herdr, press the bound key to open the popup tree: `j/k` move, `h/l` fold,
  `r` refresh, `Space > / ! ? x -` set state, `e` edit a task/topic title inline (Left/Right, Home/End, Delete),
  `E` edit its title in `$VISUAL` / `$EDITOR` / `nvim`, `o` open/create the detail note,
  `Enter` opens the project/coordinator picker for a task (groups/chains fold), `C` is
  the explicit coordinator shortcut; in the picker/preview, `a` opens the
  description in `$VISUAL`/`$EDITOR`/`nvim` and `i` edits the one-shot note. `R`
  opens the explicit workspace dispatch gate, and `T` appends a new
  `## topic` chain with its first task.
- CLI: `roadboard show`, `roadboard set r12 started`, `roadboard detail r12`,
  `roadboard run r12`, `roadboard runs r12`, `roadboard comments r12`,
  `roadboard add-chain "Torch 2.20" --task "summarize the release"`,
  `roadboard skill`, `roadboard doctor`.
- To add the first task to an existing empty topic or unnumbered group, use
  `roadboard add-under --chain="Modeling" --line=12 --expected="LRM" -- "Plan experiments"`.
  Use the zero-based `line` from `roadboard show` and the selected group's text
  or the topic title for `--expected`. Refresh if the branch has changed.
- To add a sibling after an unnumbered group and all its descendants, use
  `roadboard add-after --chain="Modeling" --line=12 --expected="LRM" -- "Review results"`.
  In the Herdr 2 Roadboard Map, select the group and press `Enter` for a
  sibling or `Tab` to add a task inside the group.
- Install the skill for agents (`roadboard setup`); on dispatch the environment
  carries `ROADBOARD_NODE_ID / ROADBOARD_RUN_ID` (plus `ROADBOARD_TOKEN /
  ROADBOARD_SPOOL` on a remote machine — no socket there; the shim spools
  reports). The agent reports with `roadboard comment "…"` and
  `roadboard done --outcome ok|fail --summary "…"`.

## Editing a detail note

In the Herdr 2 Map or List, select a task or group and press `O`. The editor
opens in **Details note** in the right sidebar, keeping the board in view.
You can also click an empty note, double-click the text, or choose **Add note**
or **Edit**. Use **Preview** to check Markdown in place.

Press `Cmd+S` or click **Save** before switching tasks. `Esc` cancels.
If the draft has changes, press `Esc` again to discard it.

- Only the `## Description` section of a task note goes into the dispatch
  prompt. Start a `## Notes` section for material you want to keep separate.
- Saving keeps the note's existing frontmatter, bindings and generated title.
  Saving a group's first note adds an ID to that group and preserves its
  child tasks. Opening or cancelling the editor makes no changes.
- If the note changed in Obsidian, the editor keeps your draft. Copy the
  draft before discarding it, then reopen the note to merge your changes.
- `roadboard note r12` returns the Markdown `body` and `revision` without
  creating a file. Use `roadboard note r12 --expected="$revision" --body="$body"`
  to save against that revision. `roadboard detail r12` still opens Obsidian.

## Coordinator handoff (herdr-projects)

Each project handoff starts a **new herdr-projects coordinator** in a new
tab/pane with a fresh agent session. Herdr 2 starts Claude in the selected
project directory. Legacy Herdr uses the project's configured profile.

- In the Herdr 2 Map or List, select a numbered issue and press `A` or click
  **Assign**. Choose a machine, pick one of its active projects, and optionally
  add a note. Click **Send issue** or press `Cmd+Enter` to confirm. `Esc`
  cancels the draft. `G` jumps to the linked session. The picker remembers
  the last delivery for this issue and leaves inherited project bindings intact.
- Herdr 2 lists remote projects through `hc exec --on <machine>` using the
  existing connection. It rechecks the project before launch and verifies
  the new terminal's machine, readiness and working directory before sending.
- TUI: `C` on a task → pick a project (`j/k`) → review the assembled message →
  `y` creates a new coordinator and sends the task only to that new pane.
- The target project binds like cwd: detail-note frontmatter
  `project: <slug>` on the node or any ancestor, so a whole subtree can default
  to one project. Picking a row in the `C` gate writes that binding.
- The message carries the same chain path, `## Description`, unfinished
  sub-tasks and prior comments as a dispatch, with a chat closeout (no agent
  protocol — a coordinator must not call `roadboard done`; there is no run).
- After successful delivery the node flips to `[/]` started and a sidecar
  comment records the handoff. The later `?`/`x` transition stays the human's.
- The task keeps a durable link to the **actual coordinator pane** that received
  it (including its machine/server and session identity when available). Use
  `J` on the task, detail, or comments view, or `roadboard focus r12`
  (`--handoff <id>` for a specific delivery), to jump back without sending
  another message. The tree shows the saved coordinator target and an
  `N history` count once a task has been handed off more than once; reopening
  roadboard or completing the task does not remove it. A repeat handoff appends
  a delivery and keeps the full history, newest first.
- With exactly one saved delivery `J` focuses it directly. With several, `J`
  opens a newest-first chooser: `j`/`k` move, `Enter` (or `y`) focuses the
  selected row, `Esc` (or `q`/`h`/`Left`) cancels. Cancelling sends nothing and
  leaves the task and its history untouched.
- A closed/offline coordinator reports an error; jump never starts a replacement
  or falls back to another coordinator. Links are saved before the started-mark
  update, so even a mark conflict after delivery keeps the jump target.
  Historical text-only handoff comments from older versions are not converted
  into links because they lack reliable machine/server identity.
- A saved link without a native agent session ID cannot safely distinguish the
  original coordinator from a replacement in the same pane. Jump refuses that
  link and asks for manual inspection; it never guesses or resends the task.
- On legacy Herdr, a project's recorded socket takes precedence. For a project's first
  handoff, roadboard preserves its daemon's bound socket or named session rather
  than silently opening the project in the default session. Remote coordinator
  launches use the saved machine's session, validate the resolved project
  directory, and reject reused native sessions before delivery.
- Delivery is fail-closed: launch failure, an unready/incorrect new pane, a dead
  plugin or a bad slug errors out before any roadmap mark changes; it never
  falls back to an existing coordinator. A new pane may remain open on error
  for inspection. Preview alone creates nothing.
- Legacy Herdr waits for a nonblank native agent session ID, not just an idle
  screen. Missing identity or an invalid Herdr pane snapshot prevents delivery;
  enable the agent's Herdr integration and inspect the new pane before retrying.
- Use `roadboard projects [--machine name]` to list available projects and
  `roadboard handoff r12 [--machine name] [--project slug] [--note '…']` to
  send an issue. Omit `--machine` for the local machine. A one-time
  `--project` overrides the issue's default for this delivery only.
- CLI: `roadboard bind-project r12 lagrange-system`,
  `roadboard handoffs r12` (every saved delivery, newest first),
  `roadboard focus r12 [--handoff <id>]`,
  `roadboard preview r12 --coordinator`.
- The herdr-projects binary is found at `$HERDR_PROJECTS_BIN`,
  `~/.local/bin/herdr-projects`, or PATH; the projects root is
  `$HERDR_PROJECTS_ROOT` or `~/.herdr-projects`.

### Issue attachments in Herdr 2

Select a numbered issue in Map or List. Click **Attach files** in the
inspector or in **Assign**, or drop files into **Files**. You can add
several regular files at once. Rename duplicate filenames before adding them.
Directories and symbolic links are rejected.

On macOS, paste a screenshot with **Cmd+V** inside `## Description` or the
optional instructions in **Assign**. The image appears immediately in **Files**.
Pasting leaves the Markdown and cursor unchanged. If you only pasted an image,
**Cmd+S** closes the editor. Other note sections do not accept image pastes.

Roadboard saves a private copy under its local data directory in `attachments/`.
The copy stays with the issue when you cancel Assign or change the original.
Use **×** to remove the copy, then attach the file again to update it.
Hard deletion clears the copies for the entire deleted subtree. The originals
and files already delivered to projects remain in place.

Choose the machine and project, review the filenames and count, then click
**Send issue**. Each delivery gets a fresh `uploads/roadboard/<id>-<batch>/`
directory inside the selected project. Roadboard verifies each file with
SHA-256 before starting the coordinator. Claude Code receives PNG, JPEG, GIF
and WebP files as native images, numbered `[Image #1]`, `[Image #2]` and so
on in **Files** order. Only other files appear as paths in the task text.
If the transfer fails or Claude Code does not confirm every image, Roadboard
keeps the Assign draft and leaves the issue status unchanged. Check the new
session before retrying. If the file list changes, review it before sending.

The local CLI also supports attachments. Review `files` in the listing and
repeat `--attachment` once for each current key. Omit `--machine` for a local
project. Clients that cannot confirm all keys cannot hand off an attached issue.

```sh
roadboard attachments r12 --add ./trace.json ./notes.md
roadboard attachments r12 --paste-image
roadboard attachments r12
roadboard handoff r12 --machine "$machine" --project "$project" \
  --attachment "$trace_key" --attachment "$notes_key" --attachment "$image_key"
roadboard attachments r12 --remove "$trace_key"
```

## Development

- See [docs/INTEGRATION.md](docs/INTEGRATION.md): frozen interfaces, build
  facts, and safety red lines.
- `cargo build` / `cargo test` / `cargo clippy --all-targets`.
- `scripts/acceptance.sh --help`: isolated real-Herdr/Projects acceptance with
  a deterministic no-model agent.
  Requires Python 3.11+, Herdr and the coordinator-based Projects plugin;
  `--dry-run` checks arguments without starting anything. The optional legacy
  binary exercises safe mixed-version rejection. Never point its fixtures at
  a real roadmap; the harness creates and cleans its own named sessions and data.
- On macOS the `cc` on PATH is Homebrew GCC (cannot link libiconv);
  `.cargo/config.toml` pins `/usr/bin/clang`.

```sh
scripts/acceptance.sh \
  --roadboard /absolute/path/to/roadboard \
  --legacy-roadboard /absolute/path/to/previous/roadboard \
  --evidence-dir /var/tmp/rb-acceptance
```
