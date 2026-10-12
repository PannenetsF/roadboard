#!/usr/bin/env bash
# roadboard plugin action: open the board popup pane, or close it when it is
# already the focused pane (press the key again to dismiss).
#
# An action runs headless (its output goes to `herdr plugin log`), so this does
# NOT run the TUI itself — it asks herdr to open the registered `board` pane,
# which gets a real TTY. Usage: pane.sh open [popup|overlay|split|tab|zoomed].
set -euo pipefail

herdr="${HERDR_BIN_PATH:-herdr}"
ctx="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"
plugin="${HERDR_PLUGIN_ID:-roadboard}"
title="roadboard"
placement="${2:-popup}"

case "${1:-open}" in
  open) ;;
  *) printf 'usage: pane.sh open [popup|overlay|split|tab|zoomed]\n' >&2; exit 2 ;;
esac

# Toggle off when the focused pane is our board pane and holds no agent.
if command -v jq >/dev/null 2>&1; then
  focused=$(printf '%s' "$ctx" | jq -r '.focused_pane_id // empty')
  if [ -n "$focused" ]; then
    pane=$("$herdr" pane get "$focused" 2>/dev/null | jq -r '.result.pane // empty' 2>/dev/null || true)
    label=$(printf '%s' "$pane" | jq -r '.label // empty' 2>/dev/null || true)
    agent=$(printf '%s' "$pane" | jq -r '.agent // empty' 2>/dev/null || true)
    if [ "$label" = "$title" ] && [ -z "$agent" ]; then
      exec "$herdr" plugin pane close "$focused"
    fi
  fi
fi

exec "$herdr" plugin pane open \
  --plugin "$plugin" \
  --entrypoint board \
  --placement "$placement"
