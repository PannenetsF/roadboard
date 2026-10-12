# Roadboard — Obsidian plugin

A live, read-only **7-state task board** for your `roadmap.md`, rendered inside
Obsidian. It is a front-end for the [roadboard](../README.md) daemon: it never
writes the roadmap itself — it talks to `roadboard` over a local unix socket
(the daemon applies every change through Obsidian).

Desktop only (`isDesktopOnly`) — the daemon and unix socket do not exist on
mobile.

## Features (v0.1)

- Sidebar/ribbon board grouped by chain, nested tasks, collapsible.
- The seven marks rendered as colored badges (`[ ] [>] [/] [!] [?] [x] [-]`).
- Live updates: external edits, TUI actions, runs and comments refresh the
  board over daemon events (`tree_changed` / `run_update`), no polling.
- Connection health dot; click a task to open its detail note or jump to its
  roadmap line.

State changing (flip mark / add / rename / delete / write description) and the
full dispatch confirmation flow reuse the same socket protocol and will land
in the next release.

## Prerequisites

The roadboard daemon installed and running:

```sh
roadboard daemon kick
roadboard doctor      # daemon: up
```

## Develop / install into a vault

From this directory (`obsidian/`):

```sh
npm install
npm run build         # type-check + bundle -> main.js
bash install.sh [path/to/vault]
```

`install.sh` symlinks this folder into
`<vault>/.obsidian/plugins/roadboard/` and adds `roadboard` to
`community-plugins.json`. The vault defaults to the one containing
`work/roadmap.md` (`~/Documents/obsidian`), or pass it explicitly / set
`ROADBOARD_VAULT`.

Then reload Obsidian (or toggle the plugin in Settings → Community plugins)
and open the board from the ribbon icon or the **Roadboard: Open roadmap
board** command.

`npm run dev` watches and rebuilds `main.js` in place.

Settings → Roadboard lets you override the daemon socket path (normally
`$XDG_DATA_HOME/roadboard/roadboard.sock`, default `~/.local/share/...`) and
reconnect.

## Distribution (community store / BRAT)

Release zip contains `main.js`, `manifest.json`, `styles.css`; bump the version
in both `manifest.json` and `versions.json`. The plugin follows the standard
Obsidian community-plugin layout, so it can be submitted or installed via BRAT.
