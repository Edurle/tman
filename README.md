# tman

给 Agent 用的任务台账，附带一个桌面查看器和一个 MCP 服务器。

Agent 从命令行或通过 MCP 登记任务、流转状态、写进度备注；人和别的 Agent 随时能查到什么在做、什么卡住了、什么被打断了。所有数据在一个 SQLite 文件里，多个 Agent 同时读写是安全的。

- **来龙去脉可查**：每次改动都记一条历史（谁、何时、改了什么），`tman log ID` 是一个任务的完整经过，适合 Agent 之间交接。
- **项目**：每个任务属于一个项目；一个项目可以挂多个目录：相关的几个仓库、worktree、资源目录。
- **中断检测**：`doing` 任务的工作目录长时间没有文件改动，就自动标成 `break`；目录重新有改动再自动恢复。
- **机器友好**：所有命令支持 `--json`，`tman add` 只打印新任务的 id，`tman guide` 是给 Agent 看的速查协议。
- **MCP**：`tman mcp` 把常用命令变成工具，接进 ZCode 这类支持 MCP 的客户端。

## 安装

需要 [rustup](https://rustup.rs)；`rust-toolchain.toml` 固定了 Rust 版本，进入目录后 rustup 会自动装好。目前只在 Linux（Ubuntu 26.04）上构建和测试过。

```bash
git clone https://github.com/Edurle/tman.git
cd tman
sudo apt install build-essential pkg-config libxkbcommon-dev libxkbcommon-x11-dev   # Ubuntu / Debian
cargo install --path . --force  # 装到 ~/.cargo/bin/tman；重装也要带上 --force
```

其他发行版装对应的 C 工具链和 xkbcommon 开发包。桌面查看器需要图形会话（Wayland 或 X11）。

数据默认在 `~/.local/share/tman/tasks.db`（设置了 `$XDG_DATA_HOME` 时在它下面），和代码目录无关；`cargo uninstall tman` 卸载，删掉那个目录就清空数据。

## 上手

```bash
export TM_ACTOR=zcode          # 记录"是谁改的"，Agent 必设
cd ~/code/shop                 # 在 git 仓库里：任务自动归到以仓库名命名的项目

tman add "修复登录崩溃" -p high --tag bug,auth --desc "访问 /login 返回 500"   # → 1
tman add "写回归测试" --parent 1                                             # → 2
tman start 1
tman block 1 --note "等运维给 staging 账号"
tman note 1 "定位到 auth.rs:42，token 过期后没有刷新"
tman add "整理数据库迁移脚本"                                                  # → 3
tman break 3 --note "额度用完了"
tman list
```

```
#  MARK  P  TITLE               ASSIGNEE  TAGS      DUE  UPDATED
1  [!]   H  修复登录崩溃 [0/1]            bug,auth       just now
2  [ ]   -    > 写回归测试                               just now
3  [~]   -  整理数据库迁移脚本                           just now
```

`tman show 1` 是详情、子任务和历史：

```
#1 [!] 修复登录崩溃 (high)
status    blocked
project   shop
workdir   ~/code/shop
tags      bug, auth
created   12-17 19:07 by zcode
updated   12-17 19:07 by zcode

访问 /login 返回 500

Subtasks 0/1 done
  #2 [ ] 写回归测试

History
  12-17 19:07         zcode  created
  12-17 19:07         zcode  status: todo → doing
  12-17 19:07         zcode  status: doing → blocked
  12-17 19:07         zcode  note: 等运维给 staging 账号
  12-17 19:07         zcode  note: 定位到 auth.rs:42，token 过期后没有刷新
```

`tman log` 是整个项目的活动流，`tman gui` 打开桌面查看器。

## 状态

| 状态 | 含义 | 标记 |
| --- | --- | --- |
| `todo` | 待办 | `[ ]` |
| `doing` | 在做 | `[>]` |
| `blocked` | 卡住了，在等外部条件 | `[!]` |
| `break` | 中断：额度用完、会话丢失等，还会回来 | `[~]` |
| `done` | 完成 | `[x]` |
| `cancelled` | 不做了 | `[-]` |

`open` 指 `todo` `doing` `blocked` `break`，`tman list` 默认只列它们。流转用同名的命令：`start` → doing，`done`、`block`、`break`、`cancel`，`reopen` → todo；都能一次带多个 id 和 `--note "原因"`。也可以 `tman status <STATUS> <ID>...` 直接写状态名，常见别名都认：`in_progress`、`waiting`/`stuck`、`paused`/`interrupted`/`suspended`、`completed`、`dropped`。优先级是 `-p low|normal|high|urgent`，列表的 P 列显示成 `L` `-` `H` `!`。

## 项目

每个任务都属于一个项目。在 git 仓库（或它的任何 worktree）里执行 `tman add`，任务就归到以仓库名命名的项目，项目第一次用到时自动建立；`TM_PROJECT` / `--project` 可以直接指定。

一个项目可以挂任意多个目录，不要求是 git 仓库：

```bash
tman project add shop -d "商城后端" --workdir ~/code/shop --workdir ~/code/shop-web --workdir ~/shop-assets
tman project add-dir shop ~/wt/shop-login       # 以后再挂，比如新开的 worktree
tman project remove-dir shop ~/shop-assets      # 取下
tman project list                               # 所有项目的计数、描述、目录
tman project show shop                          # 它的描述、目录和 open 任务
tman project rename shop store                  # 改名，任务和目录跟着走
tman project remove store --to archive          # 任务先挪到 archive 再删项目；--force 相当于 --to _default
```

- 挂了目录后，在这些目录的任何子目录里执行 tman，任务自动归到这个项目；两个同名的仓库靠它区分。
- 一个目录最多属于一个项目。
- 项目里没有自己指定目录的任务，中断检测会盯着项目的全部目录。
- `tman move <PROJECT> <ID>...` 把任务挪到别的项目，子任务跟着走。

## 中断检测

Agent 有时因为额度用完、会话丢失等原因中途停下，任务就永远停在 `doing`。tman 用**工作目录多久没有文件改动**来判断：

- 任务创建或 `start` 时记下所在的 git 仓库（worktree 记它自己的根目录）作为 workdir，也可以用 `--workdir DIR` 指定；都没有时盯项目的全部目录。
- `doing` 任务那里没有文件改动、也没有人在 tman 里动它，超过 1 小时（`--after` / `$TM_BREAK_AFTER` 可改）→ 自动变成 `break`，历史里记的 actor 是 `scan:<你的名字>`。
- 目录重新有改动后，扫描器设的 `break` 自动回到 `doing`；手动设的 `break` 扫描器不会碰。

```bash
tman scan                      # 当前项目；--all-projects 是所有项目
tman scan --dry-run            # 只看会改什么，不写库
tman scan --after 30m          # 这一轮用 30 分钟阈值
```

扫描跳过 `.git`、`node_modules`、`target`、`build`、`dist`、`.venv` 等目录，`--ignore NAME` 和 `TM_SCAN_IGNORE` 可以再加。桌面查看器会自动扫描（启动时一次，之后每 5 分钟一次）；只用 CLI 的话，把 `tman scan --all-projects` 放进 cron，或者让 Agent 收尾时跑一下；超过 15 分钟没扫过，`tman list` 列出 doing 任务时会在 stderr 提醒。

同一个目录里有多个 Agent 时，只要有人在干活，里面的任务就都算活跃。确定自己要停下的 Agent 直接 `tman break ID --note "原因"`，比等扫描器准。

## 命令

全局选项放在子命令前后都行：`--db PATH`、`--project NAME`、`--actor NAME`、`--json`。截止时间 `--due` 接受 `2026-12-31`、`"2026-12-31 18:00"`、RFC 3339、unix 秒，或相对的 `90m` / `3h` / `2d` / `1w`；`none` 清除。

| 命令 | 作用 |
| --- | --- |
| `add <标题>` | 新建任务，只打印 id。`-d/--desc`、`-p/--priority`、`--tag`、`--parent`、`--due`、`-a/--assignee`、`-s/--status`、`--workdir` |
| `list` | 默认列 open 任务，子任务缩进。`-s/--status`、`--all`、`--tag`、`-a`、`-q`、`--top`、`--parent`、`--all-projects`、`-n`、`--flat` |
| `show <ID>` | 详情、子任务、历史 |
| `update <ID>` | 改字段：`-t/--title`、`-d/--desc`、`-p`、`--tag`/`--untag`/`--tags`、`--due`、`-a`、`--parent`/`--unparent`、`-s`、`--workdir` |
| `start` `done` `block` `break` `reopen` `cancel` | 流转状态，可带多个 id 和 `--note` |
| `status <STATUS> <ID>...` | 用状态名流转 |
| `claim <ID>` | 指派给自己；`todo`/`blocked` 的任务同时开始，`break` 的要用 `start` 续上。`--force` 抢占 |
| `note <ID> [文本]` | 加备注；文本是 `-` 或省略时读 stdin |
| `log [ID]` | 不带 ID：当前项目的活动流（新→旧）；带 ID：该任务的完整历史（旧→新） |
| `move <PROJECT> <ID>...` | 挪到另一个项目，子任务跟着 |
| `project` | `add`、`list`、`show`、`set`、`add-dir`、`remove-dir`、`rename`、`remove` |
| `projects` | 各项目的任务计数 |
| `scan` | 中断检测：`--after`、`--dry-run`、`--all-projects`、`--ignore` |
| `delete` / `restore` | 软删除（级联子任务）与恢复 |
| `gui` | 桌面查看器：`--all-projects`、`--select ID` |
| `path` | 数据库路径、当前项目、新任务会盯的目录 |
| `mcp` | 作为 MCP 服务器运行（stdio），把常用命令提供给 ZCode 等客户端 |
| `guide` | 给 Agent 的速查协议 |

## 给 Agent 的约定

```bash
export TM_ACTOR=zcode                              # 必设：每条历史都记 actor
id=$(tman add "标题")                               # 只打印 id
tman list --json | jq '.[] | select(.status == "blocked")'
tman show 7 --json | jq '.events[-1]'              # {"task":…, "children":[…], "events":[旧→新]}
tman list --status break                           # 被打断、等着续的任务
tman guide                                         # 完整的速查协议，零上下文也能上手
```

- **JSON**：每个命令都支持 `--json`。`list`、`log`、`projects` 和多 id 命令输出数组，其余输出对象；时间戳是 RFC 3339 UTC 字符串。
- **退出码**：`0` 成功；`1` 任务或项目不存在、输入非法、认领冲突、项目已存在或还有任务；`2` 用法错误。多 id 命令部分失败时，成功的已经生效，失败的汇总在 stderr。
- **交接**：接手别的 Agent 的任务前先 `tman log` 看最近的流转和备注；解开 `blocked`、续上 `break` 都用 `start`，并写清楚原因。
- **并发**：多个 Agent 同时写是安全的（SQLite WAL + 写入排队），`claim` 是原子的。

让别的 Agent 零上下文上手：在它的指令里写一句"先执行 `tman guide`"；通过 MCP 接入的，让它先调用 `guide` 工具。

## MCP

`tman mcp` 是同一个二进制里的 MCP 服务器（stdio）：把 16 个常用命令变成工具，行为和命令行完全一致，工具内部执行的就是命令行。

| 工具 | 参数 |
| --- | --- |
| `guide` | 速查协议，第一次用先读它 |
| `add` | `title`（必填）、`desc`、`priority`、`tags`、`parent`、`due`、`assignee`、`status`、`workdir`、`cwd`、`project`、`actor` |
| `list` | `status`、`all`、`tag`、`assignee`、`search`、`top`、`parent`、`all_projects`、`limit`、`cwd`、`project`、`json` |
| `show` | `id`（必填）、`limit`、`json` |
| `log` | `id`、`limit`、`all_projects`、`cwd`、`project`、`json` |
| `start` | `ids`（必填）、`note`、`workdir`、`actor`、`json` |
| `done` `block` `break` `reopen` `cancel` | `ids`（必填）、`note`、`actor`、`json` |
| `note` | `id`、`text`（都必填）、`actor`、`json` |
| `claim` | `id`（必填）、`force`、`actor`、`json` |
| `update` | `id`（必填）、`title`、`desc`、`priority`、`add_tags`、`remove_tags`、`tags`、`due`、`assignee`、`parent`、`unparent`、`workdir`、`actor`、`json` |
| `scan` | `after`、`dry_run`、`all_projects`、`ignore`、`cwd`、`project`、`json` |
| `projects` | `cwd`、`project`、`json` |

- **`cwd`**：MCP 客户端在它自己的目录里启动服务器，所以依赖位置的五个工具（`add` `list` `log` `scan` `projects`）要传 `cwd`，也就是当前工作目录的绝对路径；命令就在那里执行，项目识别、workdir 的记录和在 shell 里一样。
- **`actor`**：写操作带上你的名字，记进任务历史；不传用服务器环境里的 `TM_ACTOR`。
- **返回**：默认是人类可读的文本，`"json": true` 要 JSON；`add` 总是返回任务的 JSON。参数写错会返回一段说明文字，照着改即可。

一个 Agent 开始干活时大致是：`guide` → `add`（带 `cwd`）→ `start`，过程中 `note`，收尾 `done`；知道自己要中断时 `break`。

接进 ZCode（`~/.zcode/cli/config.json`，所有项目可用；要写绝对路径）：

```json
{
  "mcp": {
    "servers": {
      "tman": {
        "type": "stdio",
        "command": "/home/me/.cargo/bin/tman",
        "args": ["mcp"],
        "env": { "TM_ACTOR": "zcode" }
      }
    }
  }
}
```

MCP 服务器在会话启动时连接，状态在 ZCode 的 **Settings → MCP** 里看。

用 `mcpServers` 写法的客户端（`tman` 要在 PATH 里）：

```json
{
  "mcpServers": {
    "tman": { "command": "tman", "args": ["mcp"], "env": { "TM_ACTOR": "claude" } }
  }
}
```

`env` 里的 `TM_ACTOR` 是这个客户端所有写入的默认 actor，窗口里一眼能认出是谁做的。项目管理、`move`、`delete` 没有做成工具，继续用命令行。

## 桌面查看器

```bash
tman gui                  # 当前项目
tman gui --all-projects   # 所有项目
tman gui --select 7       # 打开时选中 #7
```

左侧是项目栏（`●` 标记当前项目，`!n` 是阻塞数、`~n` 是中断数，最右是 open 数），顶部是过滤芯片，中间是任务列表，右侧是详情：元信息、描述、子任务、历史。窗口每秒重读数据库，Agent 在命令行里的改动直接出现。

鼠标：单击选中，双击切换完成，详情里的按钮改状态，**Move to…** 把任务挪到别的项目。

| 键 | 作用 |
| --- | --- |
| `↑` `↓`（或 `ctrl-p` `ctrl-n`） | 选择 |
| `space` | 完成 / 撤销完成 |
| `s` `b` `i` `u` `x` | start · block · break · reopen · cancel |
| `1`–`5` | 过滤：Open · Blocked · Doing · Break · All |
| `esc` | 取消选择 |
| `r` | 刷新并立即重扫 |
| `ctrl-q` | 退出 |

窗口里做的变更 actor 记为 `gui:<用户名>`。窗口里不能输入文字：新建任务、写备注、新建项目用 CLI。

## 环境变量

| 变量 | 作用 | 默认 |
| --- | --- | --- |
| `TM_ACTOR` | 变更记录的 actor | `用户名@主机名` |
| `TM_PROJECT` | 任务归属的项目 | 所在目录挂给的项目，否则所在 git 仓库（worktree 算主仓库）的名字，否则 `_default` |
| `TM_DB_PATH` | 数据库文件 | `$XDG_DATA_HOME/tman/tasks.db`，通常是 `~/.local/share/tman/tasks.db` |
| `TM_BREAK_AFTER` | 多久没改动算中断（`45m`、`3h`、`2d`） | `1h` |
| `TM_SCAN_IGNORE` | 扫描时额外跳过的目录名，逗号分隔 | 只跳过内置的那些 |

同名的命令行选项优先于环境变量。

## 开发

```bash
cargo test                # 单元测试 + 端到端测试，只用临时目录，不访问网络
cargo clippy --all-targets
cargo build --release     # 日常用 release：debug 二进制大而且慢
```

`src/store.rs` SQLite 存储与迁移，`src/scan.rs` 中断检测，`src/config.rs` 项目识别与环境变量，`src/cli.rs` 命令行，`src/mcp.rs` MCP 服务器，`src/gui/` 桌面查看器（gpui）。
