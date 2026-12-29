#!/usr/bin/env bash
# Build, test and deploy only the Roadboard Alma plugin files to the office Mac.
# This does not restart Alma or Herdr; it asks Alma to refresh its plugins.
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SSH_TARGET="${MAC_SSH_TARGET:-bytedance@host.docker.internal}"
SSH_KEY="${MAC_SSH_KEY:-/root/.ssh/id_ed25519_herdr_android}"
REMOTE_DIR="${MAC_ALMA_PLUGIN_DIR:-.config/alma/plugins/roadboard}"
MODE="${1:-deploy}"

if [[ "$MODE" != "deploy" && "$MODE" != "build" ]]; then
  echo "usage: $0 [build|deploy]" >&2
  exit 2
fi

cd "$DIR"
if [[ "$REMOTE_DIR" == *"'"* || "$REMOTE_DIR" == *$'\n'* ]]; then
  echo "MAC_ALMA_PLUGIN_DIR contains an unsupported quote or newline." >&2
  exit 2
fi

# Generated page.ts must exist before frontend tests import it.
node build-page.mjs
node --check core.js
node --check main.ts
node --check page.ts
if [[ ! -d node_modules/jsdom ]]; then
  npm ci --no-audit --no-fund
fi
node --test tests/core.test.mjs tests/backend.test.mjs tests/frontend.test.mjs

if [[ "$MODE" == "build" ]]; then
  echo "Build and mocked tests passed (no real writes)."
  exit 0
fi

ssh_args=(-F /dev/null -o BatchMode=yes -o ConnectTimeout=15)
if [[ -f "$SSH_KEY" ]]; then ssh_args+=(-i "$SSH_KEY"); fi

# Keep the default path relative: scp's SFTP backend does not expand "$HOME".
ssh "${ssh_args[@]}" "$SSH_TARGET" "mkdir -p -- '$REMOTE_DIR'"
for file in manifest.json main.ts page.ts; do
  scp "${ssh_args[@]}" "$DIR/$file" "$SSH_TARGET:$REMOTE_DIR/$file" >/dev/null
done

status_json="$(ssh "${ssh_args[@]}" "$SSH_TARGET" \
  'curl -fsS -X POST http://127.0.0.1:23001/api/plugins/refresh >/dev/null && sleep 1 && curl -fsS http://127.0.0.1:23001/api/plugins/roadboard')"

printf '%s\n' "$status_json" | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
p = d.get("plugin", d) if isinstance(d, dict) else {}
error = p.get("error") or p.get("lastError") or p.get("loadError") or ""
out = {k: p.get(k) for k in ("id", "version", "status", "enabled", "sourcePath")}
out["error"] = error
print(json.dumps(out, ensure_ascii=False))
if p.get("status") != "enabled" or p.get("enabled") is not True or error:
    sys.exit(1)
'

echo "Deployed and Alma reported enabled/no load error. Run node tests/live-readonly.mjs for read-only RPC verification."
