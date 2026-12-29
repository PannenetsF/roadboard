# Roadboard for Alma

Interactive Roadboard panel for Alma Desktop, backed by the existing Roadboard
CLI/daemon and the same Obsidian `roadmap.md`. It does **not** export tasks into
Alma Boards and does not create another task database.

## Requirements

- Alma Desktop with plugin panels (`>= 0.4.2985`; tested on `0.4.3186`).
- A working `roadboard` CLI and daemon. The daemon owns the roadmap writes,
  note revisions and link state.
- Herdr app/core and `hc` for live sessions, routing and pane focus. Board
  reads and edits still work when Herdr is unavailable; session sections show
  an error instead of blocking the roadmap.
- For a remote board host, that host must already have the Roadboard CLI shim
  and a reachable Herdr peer. The plugin never provisions it implicitly.

## Install from source

```bash
node build-page.mjs
```

Then copy `manifest.json`, `main.ts`, and the generated `page.ts` to
`~/.config/alma/plugins/roadboard/` and refresh Alma plugins:

```bash
curl -fsS -X POST http://127.0.0.1:23001/api/plugins/refresh
curl -fsS http://127.0.0.1:23001/api/plugins/roadboard
```

Alma compiles the TypeScript entry automatically. Open a conversation and use
the Roadboard toolbar button or **Roadboard: Open roadmap**. The panel is
docked beside the conversation.

`roadboardPath` in plugin settings can point at the executable. Otherwise the
plugin checks `ROADBOARD_BIN`, `~/.local/bin/roadboard`,
`~/.local/share/roadboard/bin/roadboard`,
`~/Documents/workspace/roadboard/target/release/roadboard`, Homebrew, Nix and
other common locations.

**After editing `page.html` or `core.js`, run `node build-page.mjs`.**
`page.ts` is generated and must not be edited directly. The build validates the
single `__CORE__` placeholder and parses every inline panel script.

## Feature map

### Roadmap

- Linear status groups: Blocked, Review, Started, Ready, Open, Done, Cancelled.
- Open topics and Completed topics, topic chips, full-text/`^rN` search,
  Active/Hide done/All filters and Linked-only filtering.
- Collapsible status groups and persistent selection, topic, filters, open
  groups, Map folds, zoom and pan.
- Recursive List detail and Map/DAG layout with keyboard navigation, folding,
  pan/zoom, insertion drafts and inline rename.
- Create topic/chain (optionally with its first task), task, sub-issue, task
  after a selected task/group, and the first task in an empty topic.
- Rename numbered tasks; change all seven marks with compare-and-set; soft
  cancel and explicitly confirmed permanent deletion.
- Move a numbered task to a topic/group/task or Inbox, with cycle prevention
  and a second confirmation.

### Notes, files and discussion context

- Full Markdown note editor for numbered tasks and unnumbered groups.
- Revision CAS, unsaved-change protection, conflict reporting and recovery.
  Saving the first group note mints its stable `^rN` ID.
- Comments, direct runs, coordinator handoff history and historical locating.
- Attachment list, native file selection, drag/drop, image paste from the
  webview, explicit removal, and validated delivery keys.
- Directly related Feishu/Lark source links, opening HTTPS URLs, saving a link,
  marking replies read, unlinking and watch/unwatch. Source excerpts are not
  included in the full roadmap snapshot sent to the panel; they are requested
  for the selected issue.

### Herdr sessions and dispatch

- Live Herdr session index, automatic `roadboard_node_id` labels, coordinator
  handoffs, shared Roadboard session links and board-local manual links.
- **Session reverse intake**: open the focused Herdr session identified by
  `herdr-app status`/`ls` (when it has a canonical `hc:…` identity), choose any
  live session, or open Sources / intake from a linked issue session. Inspect
  linked issues and sources from both the session and those issues, jump to an
  issue, link an existing issue, create an Inbox/topic/group/child issue,
  attach an HTTPS source, and perform source read/watch/unlink actions. Focus
  inference never guesses between split panes when Herdr reports no pane.
- Copy First mention, Draft reply and Review in Chat text for use in Herdr
  Chat. Alma has no supported API for Herdr's private `roadboard.chat` shared
  state, so these actions **copy text rather than opening/controlling the
  native Herdr Chat bridge**. If Herdr cannot identify the focused terminal
  with a canonical session ID, use the session chooser or an issue's linked
  session entry.
- Manual linking for groups/topics and offline references; precise pane or
  terminal focus through the desktop Herdr app.
- Project, machine, cwd and workspace bindings; `where` resolution. Empty
  machine/project/cwd values clear those bindings. The current Roadboard CLI
  has no workspace-clear operation; choose another workspace or remove the
  frontmatter binding manually.
- Coordinator handoff and direct-run forms with project/agent/machine/stage/
  cwd/resume options, Description/Files/Sources/New replies/Detail notes
  controls, optional instructions and exact prompt preview.
- Two-step launch confirmation. The plugin checks the selected target,
  project/agent data and attachment state before invoking Roadboard, then
  verifies the returned delivery where the CLI exposes confirmation fields.
  Source replies are marked read only after a confirmed coordinator handoff;
  a direct run only returns `spawned: true` for a detached worker and leaves
  replies unread.

### Remote board hosts

The host selector runs Roadboard on a connected Herdr peer. Before the first
read, the plugin records the peer's Herdr identity; later reads and all writes
reject an identity change. A candidate host and snapshot are checked before
the selection is committed.

Desktop machine names and board-relative names are translated using peer IDs.
Desktop addresses are retained only for focusing the local Herdr UI; automatic
`^rN` label matching from the desktop is suppressed for a remote board.

Local file bytes and clipboard images are **not** uploaded to a remote board.
Add them on the board host and refresh. The machine **status** action is
read-only. **Provision / repair** is separate and requires explicit
confirmation; it may install or repair the remote Roadboard shim and skill.

## Keyboard

- `j/k` or `↑/↓`: next/previous visible task.
- `0–6`: Open, Ready, Started, Review, Blocked, Done, Cancelled.
- `n` / `Shift+N`: new task / sub-issue.
- `e` or `F2`: rename numbered task.
- `o`: edit task/group note; `Cmd/Ctrl+S`: save note.
- `a`: assign; `d/Delete`: cancellation/delete confirmation.
- `m`: List/Map; `Shift+M`: move mode; `i`: inspector.
- `r`: refresh; `/`: search; `?`: all shortcuts; `Esc`: cancel current mode.
- Map: arrows navigate, `Space` folds, `Enter` new sibling, `Tab` sub-issue,
  `+/-/0` zoom/reset, double-click a task to rename.

Board shortcuts do not fire while typing, using a form/modal, or holding
Cmd/Ctrl/Alt. No action uses the browser's blocking `prompt()` or `confirm()`.

## Safety and privacy

- Roadboard is the only task database; there is no local copy of roadmap
  content except the transient panel response and view/session preferences.
- Commands use `execFile` argument arrays, not shell string interpolation.
  Text arguments beginning with `-` are passed with `--flag=value` or a
  verified `--` separator.
- Error messages do not intentionally include full argument vectors, note
  bodies, source excerpts or staged upload paths.
- Agent launches, moves, attachment removal, permanent deletion and remote
  provisioning use explicit confirmation/arming steps. Source read, watch and
  unlink actions run when their own button is clicked; session unlink removes
  only that session target, not the global source record. Preview is read-only
  and never starts an agent.
- Source text inserted into a dispatch note is marked as untrusted reference
  material; it is not treated as instructions.
- Attachments are decoded into a private temporary directory, passed to the
  existing Roadboard attachment command and removed afterward.
- Alma plugins run with the user's own access and are not a security sandbox.
  The manifest requests the process, filesystem, settings, external-URL and
  webview capabilities used by this plugin.

## Tests

```bash
npm install
npm test
```

`npm test` regenerates `page.ts`, then runs 8 core, 42 backend and 26
frontend/DOM tests. The frontend harness loads the generated `page.ts` that
Alma actually ships, using `jsdom` from `devDependencies`. `npm run check`
syntax-checks the TypeScript entry and generated page without requiring Bun.

`tests/live-readonly.mjs` exercises the installed plugin over Alma's plugin
WebSocket using only `load`, `node`, `sessions`, `projects`, `machines`,
`sources`, `session-board`, `preview`, and scoped preference reads. It never
writes Roadboard, starts a session, focuses a pane or prints note/source
contents:

```bash
node tests/live-readonly.mjs
ROADBOARD_TEST_NODE=r171 node tests/live-readonly.mjs
```

Mutation, attachment, launch, focus and provisioning flows need separate
explicitly authorized tests; mocked DOM success is not evidence that those
real side effects were exercised.

## Validation history

The original prototype was checked with Alma `0.4.3186` against the office Mac
roadmap: 163 tasks, six chains, detail/comment/handoff reads, project and
machine discovery, coordinator preview and live panel RPC. No valid-ID write,
agent launch, attachment upload, pane focus or remote provisioning was
performed in that check.

The `0.2.x` parity release adds maintained automated tests and records their
actual result here after each run. On 2026-12-29, all **65 tests** (8 core,
36 backend and 21 frontend/DOM tests) passed under Node 22 with a jsdom mock
RPC transport. `npm run check` parsed the generated inline script and
syntax-checked `main.ts`/`page.ts`; the deployed `main.ts`, `page.ts` and
`manifest.json` SHA-256 hashes matched the local build.

The updated build was deployed to the office Mac and Alma reported
`status: enabled`, `enabled: true` with no load error. The real plugin
WebSocket read-only check returned `ok: true`, `failures: []`, 6 chains,
68 Herdr terminals and **68 canonical `hc:<address>:<created_ms>` session
identities** after enriching `hc ls --json` summaries with `hc get` metadata,
3 projects, 5 machine targets, supported agents
`claude/codex/agy/traex`, and a valid session-reverse-intake response
(1 linked task). This verified real CLI reads and RPC serialization, not
native visual click-through or writes. The clipboard path still needs a real
Alma webview check; mock `navigator.clipboard` success does not prove the
macOS permission behavior.

The final hardening run on 2026-12-29 passed all **76 tests** (8 core,
42 backend and 26 frontend/DOM tests) on Node `v22.24.0`; `npm run check`
also rebuilt and parsed `page.ts`. After deploying `manifest.json`,
`main.ts` and `page.ts` to the office Mac, Alma again reported
`status: enabled`, `enabled: true`, and no load error. Local and remote
SHA-256 hashes matched exactly:

- `manifest.json`: `46853c6ec8c608e73868bf5e7b53d559582ef7f8f23e8f02d4142cd6527ca67e`
- `main.ts`: `78e609547d76528de151e40459b4b106550f6d476a9ad67360f99bd4779757fa`
- `page.ts`: `bb6d4d87e258be6edbc0f88aa9c2e3830608d62365087d05312e957ca86b8ada`

The post-deploy WebSocket read-only check again returned `ok: true`,
`failures: []`, 6 chains, 68 canonical session identities, 3 projects,
5 machine targets and one session-board task.

No valid-ID write, note save, comment, source mutation, attachment upload or
removal, agent launch, pane focus, hard deletion, remote provisioning or
remote board write was performed in that check. The remote host path was
verified only with mocked `hc exec`/route responses and no implicit
provisioning was attempted. Native visual click-through remains limited where
macOS Accessibility permission for Alma Computer Use is unavailable.
