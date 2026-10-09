#!/usr/bin/env bash
# roadboard 隔离沙盒：完全不碰真实 vault / 真实 herdr / Obsidian。
#
#   scripts/sandbox.sh reset    重建沙盒数据并复制 demo roadmap
#   scripts/sandbox.sh doctor   健康检查
#   scripts/sandbox.sh show     打印解析树(JSON)
#   scripts/sandbox.sh tui      打开 TUI（你在里面操作）
#   scripts/sandbox.sh -- <args...>   透传任意 roadboard 子命令
#
# 原理：HOME/XDG_* 指向 .sandbox，PATH 前置一个假 pgrep（永远"Obsidian 未运行"），
# 于是网关走直接文件写（ flock CAS ），只改 .sandbox/vault/work/roadmap.md。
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
  rm -rf "$SB"
  mkdir -p "$WORK" "$DATA" "$CFG" "$STUB"
  cp "$ROOT/scripts/demo-roadmap.md" "$ROADMAP_REL"

  # 假 pgrep：永远 exit 1（找不到 Obsidian）→ 网关走离线直写，绝不拉起真 App。
  cat > "$STUB/pgrep" <<'EOF'
#!/bin/sh
exit 1
EOF
  chmod +x "$STUB/pgrep"

  # 假 herdr：沙盒里不允许真派活；打印一行并失败，避免误操作。
  cat > "$STUB/herdr" <<'EOF'
#!/bin/sh
echo "SANDBOX: herdr is stubbed; dispatch is disabled here" >&2
exit 3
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
  # 假 pgrep/herdr 必须排在最前。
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
  doctor|show|tui|pane|set|detail|run|comment|done|runs|comments|skill|daemon)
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
    # 直接查看沙盒 roadmap 原文
    [ -d "$SB" ] || reset
    exec cat "$ROADMAP_REL"
    ;;
  *)
    cat >&2 <<USAGE
usage:
  scripts/sandbox.sh reset                 # 重置沙盒
  scripts/sandbox.sh tui                   # 打开 TUI（推荐先玩这个）
  scripts/sandbox.sh show                  # 查看解析树 JSON
  scripts/sandbox.sh doctor                # 健康检查
  scripts/sandbox.sh set r3 started        # 改状态（名字或字符都行）
  scripts/sandbox.sh detail r3             # 新建/打开任务详情
  scripts/sandbox.sh runs r3               # 查看 run 记录
  scripts/sandbox.sh comments r3           # 查看评论
  scripts/sandbox.sh cat                   # 查看沙盒 roadmap 原文
  scripts/sandbox.sh -- <任意 roadboard 参数>
USAGE
    exit 2
    ;;
esac
