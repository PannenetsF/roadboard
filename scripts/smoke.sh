#!/usr/bin/env bash
# roadboard REAL-AGENT smoke test (unlike sandbox.sh, this launches a real
# claude in a real herdr pane). It stays isolated from your real board:
#   - operates on a COPY of the real roadmap:  <vault>/rb-smoke/roadmap.md
#     (sibling of work/, so the live Obsidian gateway can write it back),
#   - own config/DB/socket under .smoke/ (never the real roadboard.db),
#   - agent cwd is an empty dir: ~/Documents/workspace/rb-smoke-cwd,
#   - the task is strictly read-only.
#
# Run the TUI FROM A HERDR PANE so the agent splits into that workspace:
#   scripts/smoke.sh reset
#   scripts/smoke.sh tui            # then: Enter on r9001 → y → y
# Inspect:   scripts/smoke.sh runs r9001
#            scripts/smoke.sh comments r9001
#            scripts/smoke.sh cat
# CLI dispatch from anywhere (picks workspace explicitly):
#   HERDR_WORKSPACE_ID=wM scripts/smoke.sh run r9001
# Full teardown: scripts/smoke.sh purge
#
# REMOTE mode (manual only — launches a REAL agent on a saved herdr machine):
#   REMOTE=1 scripts/smoke.sh reset         # machine defaults to $REMOTE_MACHINE
#   REMOTE=1 REMOTE_MACHINE=ec2-fyq scripts/smoke.sh tui   # gate: m -> the machine, Enter
# The remote host only gets a throwaway ~/rb-smoke-cwd; reports spool back to
# THIS Mac daemon over roadboard's own ssh. Never run REMOTE=1 in CI.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
BIN="$ROOT/target/release/roadboard"
SM="$ROOT/.smoke"

VAULT_ROOT="$HOME/Documents/obsidian"
REAL_ROADMAP="$VAULT_ROOT/work/roadmap.md"
SM_DIR="$VAULT_ROOT/rb-smoke"
SM_ROADMAP="$SM_DIR/roadmap.md"
SM_DETAILS="$SM_DIR/roadmap-details"
CWD="$HOME/Documents/workspace/rb-smoke-cwd"

# Remote mode (REMOTE=1): the agent runs on a saved `herdr machine` label and
# its cwd is a throwaway dir ON THAT HOST. The tilde is deliberately preserved
# (roadboard interprets it remotely, never on the Mac).
REMOTE_MACHINE="${REMOTE_MACHINE:-ec2-fyq}"
REMOTE_CWD="${REMOTE_CWD:-~/rb-smoke-cwd}"

DATA="$SM/data"
CFG="$SM/config/roadboard"
ID="r9001"
# One herdr server hosts every workspace; default to the standard socket when
# not already provided (e.g. when run from an ordinary terminal).
export HERDR_SOCKET_PATH="${HERDR_SOCKET_PATH:-$HOME/.config/herdr/herdr.sock}"

build_if_needed() {
  if [ ! -x "$BIN" ]; then
    echo "building release binary…" >&2
    (cd "$ROOT" && cargo build --release)
  fi
}

reap_daemons() {
  # Match by the data DIRECTORY (not the socket file) so daemons whose socket
  # or lock file was rm'd by a previous reset are still reaped.
  for pid in $(pgrep -f 'roadboard/target.*/roadboard daemon run' 2>/dev/null); do
    if lsof -p "$pid" 2>/dev/null | grep -q "$SM/data/roadboard"; then
      kill -9 "$pid" 2>/dev/null || true
    fi
  done
}

# Close agent panes left in the isolated cwd (matched by cwd, not title). In
# REMOTE mode every herdr call rides --machine and the cwd is the remote one.
close_agent_panes() {
  command -v herdr >/dev/null 2>&1 || return 0
  local prefix=() match_cwd="$CWD"
  if [ "${REMOTE:-0}" = 1 ]; then
    prefix=(--machine "$REMOTE_MACHINE")
    match_cwd="$(ssh "$REMOTE_MACHINE" 'printf %s "$HOME/rb-smoke-cwd"' 2>/dev/null || true)"
  fi
  [ -n "$match_cwd" ] || return 0
  herdr "${prefix[@]}" pane list 2>/dev/null | python3 - "$match_cwd" "${prefix[@]}" <<'PY' || true
import json, subprocess, sys
cwd = sys.argv[1]
prefix = sys.argv[2:]
try:
    panes = json.load(sys.stdin)["result"]["panes"]
except Exception:
    raise SystemExit(0)
for p in panes:
    if p.get("cwd") == cwd:
        subprocess.run(["herdr", *prefix, "pane", "close", p["pane_id"]],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
}

# Ensure (REMOTE=1) / remove the throwaway cwd on the remote machine.
remote_cwd_setup() {
  ssh "$REMOTE_MACHINE" 'mkdir -p "$HOME/rb-smoke-cwd"'
}
remote_cwd_teardown() {
  ssh "$REMOTE_MACHINE" 'rm -rf "$HOME/rb-smoke-cwd"' 2>/dev/null || true
}

write_note() {
  mkdir -p "$SM_DETAILS"
  local bind_cwd="$CWD"
  if [ "${REMOTE:-0}" = 1 ]; then
    bind_cwd="$REMOTE_CWD"   # tilde kept verbatim: interpreted on the remote host
  fi
  {
    echo "---"
    echo "id: $ID"
    echo "cwd: \"$bind_cwd\""
    [ "${REMOTE:-0}" = 1 ] && echo "machine: $REMOTE_MACHINE"
    cat <<MD
tags:
  - roadboard-detail
---
# [只读自测] 验证 roadboard 派活闭环

## Description
这是 roadboard 的只读自测任务，用于验证「派活 → agent 收到 prompt → comment → done」整条链路。

严格要求：
- 这是只读任务：绝对不要创建、修改或删除任何文件，不要 git 操作，不要联网提交。
- 先运行 \`pwd\` 和 \`roadboard runs $ID\` 确认自己所在目录和运行身份。
- 然后用一句话汇报：你是谁（harness）、当前工作目录、是否能看到 ROADBOARD_NODE_ID=$ID 这个环境变量。
- 按 roadboard 协议，先 \`roadboard comment "<你的汇报>"\`，再 \`roadboard done --outcome ok\` 结束。
MD
  } > "$SM_DETAILS/$ID.md"
}

reset() {
  build_if_needed
  reap_daemons
  close_agent_panes
  rm -rf "$SM"
  rm -rf "$SM_DIR"; mkdir -p "$DATA" "$CFG" "$SM_DETAILS"
  if [ "${REMOTE:-0}" = 1 ]; then
    remote_cwd_setup
  else
    mkdir -p "$CWD"
  fi
  cp "$REAL_ROADMAP" "$SM_ROADMAP"
  cat >> "$SM_ROADMAP" <<MD

## roadboard-smoke
- [ ] [只读自测] 验证 roadboard 派活闭环：不要修改/创建任何文件  [[$ID]]
MD
  write_note
  dispatch_cwd="$CWD"
  [ "${REMOTE:-0}" = 1 ] && dispatch_cwd="$REMOTE_CWD"
  cat > "$CFG/config.toml" <<TOML
vault_name = "obsidian"
path = "$SM_ROADMAP"
obsidian_bin = "obsidian"
herdr_bin = "$(command -v herdr || echo /opt/homebrew/bin/herdr)"

[dispatch]
harness = "claude"
cwd = "$dispatch_cwd"
default_timeout_minutes = 10
TOML
  echo "reset complete:"
  echo "  copy:    $SM_ROADMAP"
  echo "  detail:  $SM_DETAILS/$ID.md"
  if [ "${REMOTE:-0}" = 1 ]; then
    echo "  remote:  $REMOTE_MACHINE (cwd $REMOTE_CWD)"
    echo "  TUI: press 'm' in the gate to pick $REMOTE_MACHINE, then Enter."
  else
    echo "  agent cwd: $CWD"
    if [ "${HERDR_ENV:-}" != "1" ]; then
      echo "  note: not inside a herdr pane — open the TUI in one, or run with HERDR_WORKSPACE_ID=wM."
    fi
  fi
}

env_smoke() {
  export XDG_CONFIG_HOME="$SM/config"
  export XDG_DATA_HOME="$SM/data"
}

purge() {
  reap_daemons
  close_agent_panes
  if [ "${REMOTE:-0}" = 1 ]; then
    remote_cwd_teardown
    rm -rf "$SM" "$SM_DIR"
    echo "removed .smoke, $SM_DIR, and $REMOTE_MACHINE:~/rb-smoke-cwd"
  else
    rm -rf "$SM" "$SM_DIR" "$CWD"
    echo "removed .smoke, $SM_DIR, $CWD"
  fi
}

cmd="${1:-}"; shift || true
case "$cmd" in
  reset) reset ;;
  purge) purge ;;
  tui|pane)
    [ -d "$SM" ] || reset
    build_if_needed; env_smoke
    exec "$BIN" pane "$@"
    ;;
  run|runs|comments|comment|done|where|preview|show|doctor|daemon|detail|set|bind|bind-machine|bind-space|machine)
    [ -d "$SM" ] || { echo "run 'scripts/smoke.sh reset' first" >&2; exit 2; }
    build_if_needed; env_smoke
    exec "$BIN" $cmd "$@"
    ;;
  cat) exec cat "$SM_ROADMAP" ;;
  *)
    cat >&2 <<USAGE
usage:
  scripts/smoke.sh reset        # fresh copy + isolated cwd/DB (close old panes)
  scripts/smoke.sh tui          # TUI; Enter on $ID → y (review) → y (dispatch)
  scripts/smoke.sh runs $ID      # run ledger
  scripts/smoke.sh comments $ID  # agent reports
  scripts/smoke.sh preview $ID   # exact prompt, no launch
  scripts/smoke.sh cat           # show the copy roadmap
  HERDR_WORKSPACE_ID=wM scripts/smoke.sh run $ID   # CLI dispatch
  scripts/smoke.sh purge        # remove ALL smoke artifacts

remote (manual only; launches a REAL agent on a saved herdr machine):
  REMOTE=1 scripts/smoke.sh reset
  REMOTE=1 scripts/smoke.sh tui                 # gate: press 'm' to pick the machine
  REMOTE=1 scripts/smoke.sh run $ID --machine <label>
  REMOTE=1 scripts/smoke.sh purge
USAGE
    exit 2
    ;;
esac
