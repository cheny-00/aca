# 常用命令

[English](commands.md) | 简体中文

最常用的命令,每条一个例子。

界面里能做的事都有对应的命令。会话的 id 只写开头几位就行,也可以直接写会话的标题。

```sh
aca new claude ~/code/app                 # 在某个目录里启动一个 Claude 会话
aca new codex . -t "修登录" -g work       # 指定标题,并放进一个分组
aca new claude:work . --say '先读一下 README'    # 使用名为 work 的账号,并带上第一句话
aca ls                                    # 列出所有会话
aca ls -g work                            # 只列 work 分组的会话,附未完成的单号
aca attach 3f2a                           # 进入会话(Ctrl+Q 回来)
aca send 3f2a -m '接着做第二步'           # 在会话的输入框里输入一句话并回车
aca wait 3f2a                             # 等待它完成这一轮、提出问题或出错
aca answer 3f2a 2                         # 替它选第 2 个选项
aca interrupt 3f2a                        # 方向不对时:中断它正在运行的这一轮
aca stop 3f2a && aca start 3f2a           # 停止,再在原处启动
aca chdir 3f2a ~/code/app-v2              # 更改会话工作目录并保留原对话
aca restart 3f2a --dir ~/code/app-v2      # 更改目录并在新目录直接启动
aca fork 3f2a -t "试试另一个方案"         # 从它当前的对话分出一个新会话
aca rename 3f2a "登录页改版"              # tmux 会话名也一起修改
aca cost                                  # 用量和花费
aca help                                  # 一屏列出所有命令;aca help <命令> 查看某个命令的详细说明
```

对 Claude router,`aca start <id>` 和 `aca restart <id>` 都开一段新对话,第一句话是交接。
`aca msg <id> '…'` 可以叫醒停着的 Claude router。`aca stop --idle 3h` 对它用 `[router] idle` 的时限。
Codex router 空闲时不停,停着时来话暂存,启动时继续原对话。

想让派单方收到进展时就盯这张单。新单默认不盯,已有单不写开关就沿用原设置。以 9 号单和名为 `worker` 的会话为例:

```sh
aca task add -g work -t "修登录" --watch
aca task give 9 worker --no-watch
aca task set 9 --watch
aca new claude --task 9 --no-watch       # 改交给新会话,取消盯单
```

输出到终端时会排版并着色;通过管道传给其他程序时是纯文本。
`ls`、`show`、`new`、`adopt`、`chdir` 加上 `--json` 输出供程序读取的 JSON。

## 更改会话目录

把已登记会话改到新目录并保留登记与原对话，旧目录已被删除的停止会话同样可以救回：

```sh
# 清理 git worktree 后，把会话搬回主仓库目录并续接
git worktree remove ~/code/app-wt
aca restart 3f2a --dir ~/code/app

# 重命名项目目录后，把会话改指向新路径
mv ~/code/old-name ~/code/new-name
aca chdir 3f2a ~/code/new-name            # 运行中的会话会重启；已停止的保持停止
```

加 `--no-restart` 只改停止会话的登记而不启动，加 `--fresh` 在新目录开始新对话。在 `aca ui` 中选中已登记会话按 `C`（`^T` 切换保留对话 / `--fresh`）。

- **不改分组**：`chdir` 只改工作目录，换分组请用 `aca move`。
- **工具支持**：Claude 会把对话记录复制到新项目键下，Codex 在新目录续接，Antigravity 与 shell 照常可用。`pi`、`omp`、`opencode` 与自订声明工具在已有对话时仅支持 `--fresh`（从未说过话的会话不受限制）。
- **相对路径参数**：会话自身的相对 `--settings` 在旧目录文件仍在时改写为绝对路径，否则按新目录校验；工具／账号层的相对 `--settings` 只校验不改写；Codex 指向旧目录的 `-C`/`--cd` 会被拒绝；其他疑似相对路径参数会输出提示。改目录后，跨会话相对 `artifact_ref` 路径按新目录解析。
- **受限目录**：非 Owner 不能把会话搬入或搬出受限目录。Owner 把会话搬出受限目录后，看得到该会话的人也能读取它搬移前的旧对话记录。

## 在 Rex 里创建会话和窗格

先启动本机 Rex。用 `--backend rex` 指定本次启动的位置，保留默认后端。ACA 把同一分组里的 Agent 放在同一个 Rex Session 中，每个 Agent 使用独立的标签页和终端 Block。

```sh
aca new codex . --backend rex -g app
```

在 tmux、Tern 或 Rex 中执行 `aca ls --json`，每个会话的 `backend` 和 `pane` 都指向它所在的后端和窗格。可以从任一后端按会话 ID 执行 `show`、`screen`、`send`、`answer`、`restart`、`stop` 和 `history add`。例如，在 tmux 中运行 `aca restart <id>`，正在 Rex 里运行的会话会在原窗格中重启。

Rex 服务失联或窗格归属冲突时，列表显示 `state: "unknown"`，ACA 暂停对该会话的操作。检查 Rex 服务和 `REX_SERVER` 后重试。对仍在其他后端运行的会话执行 `aca start <id>` 会提示它当前所在的位置。

在 `aca ui` 里，同一个工作区的已登记会话共用一份列表。普通终端仍遵循当前总览的可见范围。按 `F` 后用 `r`、`t`、`m` 筛选 Rex、Tern、tmux，按 `Esc` 清除筛选。

- **进入**　按 `Enter` 跳到会话所在的后端。在 Rex 常驻总览里进入 tmux 时，ACA 会新建或复用专用的 Rex 查看窗格，按 `Ctrl+Q` 返回总览。从其他终端跳到 Rex 时，请只连接一个 Rex.app 客户端，并开启 Remote Control。
- **新建**　按 `n` 或 `N` 新建会话，默认使用当前总览所在的后端。需要调整时，在工具菜单或目录输入框按 `←`，用 `↑↓` 选择，回车确定，`Esc` 保留原选择。只影响本次新建。
- **迁移**　选中已登记会话，按 `B`，用 `↑↓` 或 `Tab` 选择目标，再按 `y` 确认。运行中的会话需要空闲且有可恢复的对话。ACA 在目标后端恢复对话，保留原会话 ID。命令行可用 `ACA_BACKEND=rex aca start --take <id>` 迁入 Rex。
- **接管**　在 Rex 总览里选中手动启动了受支持 agent 的普通窗格，按 `A` 核对识别结果，按 `y` 登记。用 `aca release <id>` 解除接管，agent 会继续运行。停止接管的 agent 会保留启动它的 shell。

Rex 直接启动 ACA 的运行进程，无需等待 shell 提示符或粘贴命令。回到 ACA 总览，选中一行后按 `d`、`y` 确认。

| 选中项 | `d` 删除 | `D` 停止 |
| --- | --- | --- |
| ACA 管理的对话 | 停止并关闭该窗格，对话移入历史，可按 `Ctrl+Z` 撤销 | 关闭该窗格，保留主列表记录，按 `Enter` 继续 |
| 普通终端或辅助分屏 | 关闭选中的窗格，无法撤销 | 同样先确认，再关闭该窗格 |

同一标签页中的其他分屏会保留。若旧版留下的 shell 正在运行其他程序，先退出该程序再操作。

若只需要普通终端，可用下面的命令。第一步创建 Rex Session 和第一个终端，第二步在该分组加一个标签页，第三步在新标签页右侧分屏。普通终端不会登记为 ACA Agent。

```sh
sid=$(aca rex session new playground)
block=$(aca rex block new --session "$sid")
aca rex block new --beside "$block" --cwd . --json
```

加 `--below` 可改为下方分屏。默认打开 shell，在 `--` 后可直接传程序名和参数。创建命令的 `--json` 输出包含 `session_id`、`window_id`、`block_id`。指定目标时使用完整 ID。
