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

## Usage

- In herdr, press the bound key to open the popup tree: `j/k` move, `h/l` fold,
  `r` refresh, `Space > / ! ? x -` set state, `e` open/create the detail note,
  `Enter` dispatches a task (folds a group/chain).
- CLI: `roadboard show`, `roadboard set r12 started`, `roadboard detail r12`,
  `roadboard run r12`, `roadboard runs r12`, `roadboard comments r12`,
  `roadboard skill`, `roadboard doctor`.
- Install the skill for agents (`roadboard setup`); on dispatch the environment
  carries `ROADBOARD_NODE_ID / ROADBOARD_RUN_ID / ROADBOARD_SOCKET`. The agent
  reports with `roadboard comment "…"` and
  `roadboard done --outcome ok|fail --summary "…"`.

## Obsidian plugin

An official-standard community plugin lives in [`obsidian/`](obsidian/): a
live, read-only 7-state board rendered inside Obsidian (ribbon icon or
**Roadboard: Open roadmap board**). It is a thin client over the same daemon
socket and never writes the roadmap itself. Desktop only.

```sh
cd obsidian
npm install && npm run build
bash install.sh            # symlink into <vault>/.obsidian/plugins/roadboard/
```

See [`obsidian/README.md`](obsidian/README.md) for details (settings, dev
watch, BRAT/store release).

## Development

- See [docs/INTEGRATION.md](docs/INTEGRATION.md): frozen interfaces, build
  facts, and safety red lines.
- `cargo build` / `cargo test` / `cargo clippy --all-targets`.
- On macOS the `cc` on PATH is Homebrew GCC (cannot link libiconv);
  `.cargo/config.toml` pins `/usr/bin/clang`.
