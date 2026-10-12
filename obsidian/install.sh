#!/usr/bin/env bash
# Dev install: symlink this plugin directory into an Obsidian vault's
# community-plugins folder and enable it, then rebuild main.js.
#
#   ./install.sh [vault_root]
#
# vault_root defaults to the two parents of the roadboard roadmap (the vault
# that holds work/roadmap.md). Idempotent; safe on repeat (build artifacts live
# in place, so `npm run dev` hot-rebuilds into the linked folder).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"

vault_root="${1:-}"
if [ -z "$vault_root" ]; then
  for cand in \
    "${ROADBOARD_VAULT:-}" \
    "$HOME/Documents/obsidian"
  do
    [ -n "$cand" ] && [ -f "$cand/work/roadmap.md" ] && { vault_root="$cand"; break; }
  done
fi
[ -n "$vault_root" ] || { echo "vault root not found; pass it as arg1 or set ROADBOARD_VAULT" >&2; exit 2; }
[ -d "$vault_root" ] || { echo "no such vault: $vault_root" >&2; exit 2; }

plugins="$vault_root/.obsidian/plugins"
dest="$plugins/roadboard"
mkdir -p "$plugins"

if [ -L "$dest" ]; then
  ln -sfn "$HERE" "$dest"
elif [ -d "$dest" ] && [ "$(readlink "$dest" 2>/dev/null || echo)" != "$HERE" ]; then
  echo "warning: $dest exists and is not a symlink to this checkout; leaving it." >&2
else
  ln -sfn "$HERE" "$dest"
fi

# Enable the plugin in community-plugins.json.
cp="$vault_root/.obsidian/community-plugins.json"
node - "$cp" <<'NODE'
const fs = require('fs');
const p = process.argv[2];
let ids = [];
try { ids = JSON.parse(fs.readFileSync(p, 'utf8')); } catch {}
if (!ids.includes('roadboard')) { ids.push('roadboard'); fs.writeFileSync(p, JSON.stringify(ids, null, 2) + '\n'); }
NODE

echo "linked: $dest"
echo "enabled: roadboard in $(basename "$vault_root")"
echo "now: cd obsidian && npm install && npm run build"
