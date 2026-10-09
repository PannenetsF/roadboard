# roadboard 集成契约（实现者必读，勿擅自改动冻结面）

7 态工作链树，roadmap.md 为唯一规划真相源。先读 `README` 之外的本文件。

## 构建事实（不要"修复"）

- PATH 上的 `cc` 是 Homebrew GCC 14，链不了 macOS `-liconv`（rusqlite bundled 需要）。
  `.cargo/config.toml` 已把 darwin 的 linker/CC/CXX 钉到 `/usr/bin/clang`。**不要删除它，不要改回 cc。**
- Rust 1.96 / edition 2024：`std::env::set_var` 是 unsafe；非 ASCII 标识符规则；`regex` 不支持 lookahead。
- 常用：`cargo build`、`cargo test`、`cargo clippy --all-targets`。基线应始终保持编译通过。

## 冻结的公共类型（改前必须协调）

- `model.rs`：`Mark`（Open/Ready/Started/Blocked/Review/Done/Cancelled/Unknown，char 映射
  ` '/' '!' '?' 'x' '-' '>'`）、`NodeId("r12")`、`Node{id,kind,line,indent,text,mark,children}`、
  `Chain{title,line,children}`、`Tree{title,chains,line_count}`、`NodeRef{chain,node,ancestors}`。
- `parser::parse(&str)->Tree`：文件级 fence、frontmatter title、H2 开链、tab 按 1 字符计、
  独占行 `^rN` anchor 附着"上一个 bullet"。
- `obsidian.rs`：`Gateway::new(obsidian_bin, vault_name, roadmap_abs)`、`apply(&[Edit])->RoadResult<String>`
  （返回 via）、`ensure_detail(rel,&str)`、`running()`；`Edit::{SetMark{anchor,expected,mark},AddAnchor{line,anchor}}`。
- `protocol.rs`：NDJSON over UDS。`Request`/`Frame`/`TreeSnapshot`/`RunDto`/`CommentDto`。
- `store.rs`：`Store`（rusqlite，WAL）。文件为主、库为台账；树快照每次 reconcile 全量重算，不回写文件。
- `client.rs::Client::connect/call`；`daemon.rs::{run,kick,App}`；`dispatch.rs::Dispatcher`。
- `paths.rs`：data=`~/.local/share/roadboard`（db/sock/lock/prompts/logs），config=`~/.config/roadboard`。

## 已验证的外部事实

- block id **必须独占一行**，且放在 bullet 之后、第一个子节点之前才附着父项（Obsidian 缓存实测）。
- `obsidian eval code="..."`：成功 stdout 为 `=> <值>`；**JS throw 时退出码仍是 0**，错误也在 stdout。
  所以网关只解析信封，不靠退出码。eval 前用 `pgrep -x Obsidian` 探活，避免 CLI 拉起 App。
- herdr 命令**默认输出**单个 JSON `{"id","result"| "error"}`，没有 `--json` flag（pane list 会报 unknown option）。
  - `result.panes[].{pane_id,workspace_id,tab_id,cwd,agent,agent_status,terminal_title,focused,agent_session.value}`
  - `herdr workspace list` → `result.workpaces[].{workspace_id,label,focused}`
  - `herdr pane split [PANE_ID] --direction right --cwd P --env K=V --focus|--no-focus`
  - `herdr pane rename <pane> <label>...`
  - `herdr agent start <name> --kind claude --pane <p> --timeout <ms> [-- --append-system-prompt-file F --resume UUID]`
  - `herdr agent prompt <target> <text> --wait --until idle --until done --until blocked --timeout <ms>`
  - `herdr agent wait <target> --until …`
- vault 路径：roadmap=`~/Documents/obsidian/work/roadmap.md`，vault 名 `obsidian`。
  details=`~/Documents/obsidian/work/roadmap-details/rN.md`。

## 安全红线

- 不要修改真实 `~/Documents/obsidian/work/roadmap.md`。任何 live 验证只用
  `tmp/roadboard-scratch/` 下的临时文件并在同一段脚本里删除（用 obsidian eval 的 try/finally）。
- 不要重启/退出 Obsidian，不要跑真 herdr agent，不要 sudo / `darwin-rebuild`。
- agent 结果只进 sidecar（SQLite），**不**自动写 vault。
- 文件 watch 只刷新视图/快照，**任何路径都不得触发 dispatch**。
