#!/usr/bin/env bash
# roadboard isolated sandbox: never touches the real vault / herdr / Obsidian.
#
#   scripts/sandbox.sh reset    rebuild sandbox data and copy the demo roadmap
#   scripts/sandbox.sh doctor   health check
#   scripts/sandbox.sh show     print the parsed tree (JSON)
#   scripts/sandbox.sh tui      open the TUI
#   scripts/sandbox.sh -- <args...>   pass through any roadboard subcommand
#
# How: HOME/XDG_* point at .sandbox and a fake pgrep is first on PATH (always
# reports "Obsidian not running"), so the gateway takes its flock-CAS direct
# write path and only edits .sandbox/vault/work/roadmap.md.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
BIN="$ROOT/target/release/roadboard"
SB="$ROOT/.sandbox"
VAULT="$SB/vault"
WORK="$VAULT/work"
DATA="$SB/data"
CFG="$SB/config/roadboard"
STUB="$SB/bin"

ROADMAP_REL="$WORK/roadmap.md"

reset() {
  # Reap detached sandbox daemons left by earlier TUI runs. Match by the data
  # DIRECTORY (not the socket file) so daemons whose socket/lock was rm'd by a
  # previous reset are still caught; cwd is inherited and unreliable.
  for pid in $(pgrep -f 'roadboard/target.*/roadboard daemon run' 2>/dev/null); do
    if lsof -p "$pid" 2>/dev/null | grep -q "$SB/data/roadboard"; then
      kill -9 "$pid" 2>/dev/null
    fi
  done
  sleep 0.1
  rm -rf "$SB"
  mkdir -p "$WORK" "$DATA" "$CFG" "$STUB" "$SB/workspace-proj" "$SB/other-repo"
  cp "$ROOT/scripts/demo-roadmap.md" "$ROADMAP_REL"

  # Fake pgrep: always exit 1 (Obsidian absent) -> offline direct write, never spawns the app.
  cat > "$STUB/pgrep" <<'EOF'
#!/bin/sh
exit 1
EOF
  chmod +x "$STUB/pgrep"

  # Fake herdr: answers read-only JSON (ping/workspace list/pane list) so the
  # dispatch gate and `where` show bindable workspaces, but refuses any mutating
  # dispatch command (split/rename/agent start/agent prompt) so no real agent
  # can ever be launched from the sandbox.
  cat > "$STUB/herdr" <<EOF
#!/bin/sh
# args: \$@
read_json() {
  cat <<JSON
{"id":1,"result":{
  "workspaces":[
    {"workspace_id":"wsSand","label":"sandbox-proj","focused":true},
    {"workspace_id":"wsOther","label":"other-repo","focused":false}
  ],
  "panes":[
    {"pane_id":"p1","workspace_id":"wsSand","tab_id":"t1","cwd":"$SB/workspace-proj","agent":"","agent_status":"unknown","terminal_title":"sandbox-proj","focused":true,"agent_session":{"agent_session":{"value":""}}},
    {"pane_id":"p2","workspace_id":"wsOther","tab_id":"t2","cwd":"$SB/other-repo","agent":"","agent_status":"unknown","terminal_title":"other-repo","focused":false,"agent_session":{"agent_session":{"value":""}}}
  ]
}}
JSON
}
case "\$1" in
  --machine)
    # The sandbox is local-only: remote forwarding is refused.
    echo "SANDBOX REFUSED: remote --machine dispatch is disabled" >&2; exit 3 ;;
  status|workspace|pane)
    if [ "\$1" = "pane" ] && [ "\$2" = "split" ]; then
      echo "SANDBOX REFUSED: pane split (dispatch disabled)" >&2; exit 3
    fi
    read_json ;;
  machine)
    # Empty catalog / no reachable machines: the TUI gate stays on Local.
    echo '[]' ;;
  agent)
    echo "SANDBOX REFUSED: agent dispatch is disabled" >&2; exit 3 ;;
  *)
    read_json ;;
esac
EOF
  chmod +x "$STUB/herdr"

  cat > "$CFG/config.toml" <<EOF
vault_name = "obsidian"
path = "$ROADMAP_REL"
obsidian_bin = "/nonexistent/sandbox-obsidian"
herdr_bin = "$STUB/herdr"

[dispatch]
harness = "claude"
cwd = "$SB/workspace-proj"
default_timeout_minutes = 30
EOF
  echo "sandbox reset: $ROADMAP_REL"
}

env_sandbox() {
  export HOME="$SB"
  export XDG_DATA_HOME="$DATA"
  export XDG_CONFIG_HOME="$SB/config"
  export XDG_BIN_HOME="$SB/binlocal"
  # Stubs (pgrep/herdr) must be first on PATH.
  export PATH="$STUB:${PATH}"
}

build_if_needed() {
  if [ ! -x "$BIN" ]; then
    echo "building release binary…" >&2
    (cd "$ROOT" && cargo build --release)
  fi
}

cmd="${1:-}"; shift || true
case "$cmd" in
  reset) reset ;;
  doctor|show|tui|pane|set|detail|run|comment|done|runs|comments|where|bind|bind-machine|bind-space|machine|add|rename|delete|desc|preview|skill|daemon)
    [ -d "$SB" ] || reset
    build_if_needed
    env_sandbox
    if [ "$cmd" = "tui" ]; then exec "$BIN" pane "$@"; fi
    exec "$BIN" "$cmd" "$@"
    ;;
  --)
    [ -d "$SB" ] || reset
    build_if_needed
    env_sandbox
    exec "$BIN" "$@"
    ;;
  cat)
    # Show the raw sandbox roadmap
    [ -d "$SB" ] || reset
    exec cat "$ROADMAP_REL"
    ;;
  *)
    cat >&2 <<USAGE
usage:
  scripts/sandbox.sh reset                 # reset the sandbox
  scripts/sandbox.sh tui                   # open the TUI (try this first)
  scripts/sandbox.sh show                  # print the parsed tree JSON
  scripts/sandbox.sh doctor                # health check
  scripts/sandbox.sh set r3 started        # change state (name or char)
  scripts/sandbox.sh detail r3             # create/open a task detail
  scripts/sandbox.sh runs r3               # inspect run records
  scripts/sandbox.sh comments r3           # inspect comments
  scripts/sandbox.sh cat                   # show the raw sandbox roadmap
  scripts/sandbox.sh -- <any roadboard args>
USAGE
    exit 2
    ;;
esac
