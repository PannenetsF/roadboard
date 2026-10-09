# roadboard

把 Obsidian 里手写的 `roadmap.md` 工作链，升级成 **7 状态 + 稳定 id + 可派 agent 执行**的树，
同时保持 markdown 文件为唯一规划真相源。以 [herdr](https://herdr.dev) 插件形式提供 TUI、
daemon、CLI。

## 数据模型

`roadmap.md` 几乎不变，只是 checkbox 多了状态字符，并可带独占一行的 block id：

```markdown
## Torch 2.10
- Inference
	- [/] lts1.8 torch 2.10 验证
		^r12
	- [x] 验证 neek 的 MR
		^r7
	- [!] 拆分多个 sdk
		^r13
```

| 括号 | 状态 | | 括号 | 状态 |
|---|---|---|---|---|
| `[ ]` | open | | `[!]` | blocked |
| `[>]` | ready | | `[?]` | review（agent 完成后停在这里，等人勾 x）|
| `[/]` | started | | `[x]` | done（只有人勾）|
| | | | `[-]` | cancelled |

- 状态字符是 **Dataview 原生字段**：`TASK WHERE status="/"` 即可查询。
- `^rN` 是 Obsidian 原生 block id，**必须独占一行**、插在 bullet 之后第一个子节点之前；
  惰性分配，删除留墓碑、编号不复用，可 `[[roadmap#^r12]]` 反链。
- 任务的长描述放在 `work/roadmap-details/rN.md`（每任务一个文件，惰性创建，人写人读）。
- agent 的每次 run（prompt 快照、评论、outcome、日志）只写 vault 外
  `~/.local/share/roadboard/`（SQLite + logs），**不会自动写进 vault**。

## 单写者拓扑

daemon 永远不与 Obsidian 抢文件：Obsidian 运行时，所有改动经 `obsidian eval` 在 Obsidian
进程内用 editor transaction / `vault.process` 完成；Obsidian 未运行时降级为 flock + mtime
CAS 的原地直写。agent/TUI 只能经 daemon 的 CLI/socket 操作，不能裸编辑文件。

文件系统 watcher 只在文件被手改后刷新视图与快照，**绝不触发派活**；派活只来自显式操作。

## 初始化（一次性）

```sh
roadboard init /abs/path/to/vault/work/roadmap.md --vault obsidian --install-skill
```

- 写 `~/.config/roadboard/config.toml`（roadmap 路径、bin、dispatch 默认）。
- details 目录由 roadmap 路径自动推出（同目录 `roadmap-details/`），无需另配。
- `--install-skill` 同时把 agent 回报 skill 装到 `~/.claude/skills/roadboard/`
  （herdr 派出的 claude 与普通 claude code 共读该目录）。也可之后单独 `roadboard setup`。
- 临时换一份 roadmap：`ROADBOARD_PATH=other.md roadboard pane`（优先级高于 config）。

## 安装（开发）

```sh
cd ~/Documents/workspace/roadboard
cargo build --release
herdr plugin link .          # 注册本地插件
herdr server reload-config
```

在 `~/.config/herdr/config.toml` 绑定一个键：

```toml
[[keys.command]]
key = "prefix+shift+r"
type = "plugin_action"
command = "roadboard.open"
description = "roadboard: roadmap tree"
```

配置文件 `~/.config/roadboard/config.toml`（缺省即默认值）：

```toml
vault_name = "obsidian"
path = "/Users/you/Documents/obsidian/work/roadmap.md"
obsidian_bin = "obsidian"
herdr_bin = "herdr"

[dispatch]
harness = "claude"
cwd = "/Users/you/Documents/workspace"
default_timeout_minutes = 30

# 阶段流水线（可选，C 期）
[[stages]]
name = "run"
trigger = "manual"                 # manual=审批门；auto=进入即跑
system_prompt_file = "~/.config/roadboard/prompts/run.md"
require_children_done = false
on_success = "?"
on_fail = "!"
```

## 用法

- herdr 内按绑定键打开 popup 树：`j/k` 移动、`h/l` 折叠、`r` 刷新、
  `Space/>/ / !/?/x/-` 改状态、`e` 打开/新建详情、`Enter` 派活（task）/折叠（group）。
- CLI：`roadboard show`、`roadboard set r12 started`、`roadboard detail r12`、
  `roadboard run r12`、`roadboard runs r12`、`roadboard comments r12`、
  `roadboard skill`、`roadboard doctor`。
- 给 agent 装 skill：把 `roadboard skill` 的输出放进其 skills 目录；派活时环境会带
  `ROADBOARD_NODE_ID / ROADBOARD_RUN_ID / ROADBOARD_SOCKET`。agent 用
  `roadboard comment "…"` 与 `roadboard done --outcome ok|fail --summary "…"` 汇报。

## 开发

- 见 [docs/INTEGRATION.md](docs/INTEGRATION.md)：冻结接口、构建事实、安全红线。
- `cargo build` / `cargo test` / `cargo clippy --all-targets`。
- macOS 上 PATH 的 `cc` 是 Homebrew GCC（链不了 libiconv），`.cargo/config.toml` 已固定
  用 `/usr/bin/clang`。
