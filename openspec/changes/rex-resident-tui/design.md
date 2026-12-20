# ACA 在 Rex 里的常驻总览

**2026-12-20 · 本机单窗口试用**　[使用方案](proposal.md)　[按键入口](../../../integrations/rex/aca.lua)　[往返测试](../../../crates/aca/tests/rex_e2e.rs)

在 Rex 按一次 **Ctrl+Q** 回到 ACA。选中对话按 **Enter**，Rex 打开原来的终端，ACA 列表留在自己的分组。再按 **Ctrl+Q**，继续查阅刚才的筛选结果。新建、待处理、搜索、回复、改动和历史都在一个 TUI 里完成。

## 模块边界

```mermaid
flowchart TB
    A["Rex 窗格里的 Ctrl+Q"] --> B["Rex Lua 动作"]
    B --> C["aca rex tui"]
    C --> D["ACA 常驻 TUI"]
    D -->|Enter| E["Rex 宿主适配器"]
    E --> F["aca-core 定位和切换"]
    F --> G["Rex 客户端显示原窗格"]
    F --> H["ACA 已读回执"]
    I["Rex 路径与链接选择"] --> J["Glow、Neovim、Chrome"]
```

| 模块 | 负责的事情 | 保留的数据 |
| --- | --- | --- |
| [Rex Lua](../../../integrations/rex/aca.lua) | 绑定 `Ctrl+Q`，传入来源窗格、发起客户端和本地服务器。用 Rex 的按键回调显示总览。前台进程为 tmux 时把按键交还给它 | 无会话列表 |
| [RexHost](../../../crates/aca-tui/src/host/rex/home.rs) | 处理 `aca rex tui`、复用总览、关联客户端。进入对话后返回 `Stayed`，TUI 继续运行 | 总览实例、客户端和分组 ID |
| [控制通道](../../../crates/aca-tui/src/host/control.rs) · [TUI 导航](../../../crates/aca-tui/src/ui/term.rs) | 沿用本地 socket、焦点事件和现有列表。来源在筛选结果内才移动光标，输入中暂缓定位 | 搜索词、选中项、工作区、滚动位置都留在 TUI |
| [Rex 终端创建](../../../crates/aca-core/src/backend/rex/open.rs) | 实现 `Backend::open`，可以新建分组、标签页和分屏。指定目标时按完整 ID 查找 | Rex 返回的分组、标签页和窗格 ID |
| [窗格管理](../../../crates/aca-core/src/backend/rex/manage.rs) · [移入历史](../../../crates/aca-core/src/session/history.rs) | 用窗格 ID 定位，核对会话、服务地址和运行进程，关闭时保留同页的分屏 | 沿用 ACA 的运行记录 |
| [Rex 后端](../../../crates/aca-core/src/backend/rex/resident.rs) · [已读回执](../../../crates/aca-core/src/marks.rs) | 查找精确窗格，检查目标归属、客户端和焦点，按展示前记录的消息序号提交已读 | 复用 ACA 的运行记录和已读状态 |
| 本机 `rex-hints` · [Chrome 启动器](../../../integrations/rex/chrome) | 解析选中的文件和 URL。阅读、编辑和网页使用各自工具，关闭预览不影响 Agent | 无新增数据库 |

这套结构复用现有 ACA TUI 和 Rex 客户端，无需另外维护图形前端、后台守护进程或一份 Agent 清单。

## 从命令行创建

本机试用版使用独立路径。启动 Rex 后，可以从任何终端调用。下面第一条创建受管 Agent，后面三条演示创建普通终端。两组示例可独立使用。

```sh
aca_bin="$HOME/.local/share/aca-rex/bin/aca"
"$aca_bin" new codex . --backend rex -g app

sid=$("$aca_bin" rex session new playground)
block=$("$aca_bin" rex block new --session "$sid")
"$aca_bin" rex block new --beside "$block" --json
```

`--backend rex` 只对本次启动生效。普通终端默认保留原来的焦点，分屏可以用 `--below` 改到下方。参见[创建命令](../../../docs/commands.zh-CN.md#在-rex-里创建会话和窗格)。

## 启动和关闭

Rex 用 `--shell=none` 直接执行 `aca ui` 或 `aca rex-run <id>`。运行进程从 ACA 的私有文件取出 Agent 的启动参数和环境，确认启动成功后通知创建方。换账号时沿用原进程和窗格。停止后再次进入会话时创建新窗格。

在总览里按 `d`、`y`，受管会话移入历史，普通终端只关闭选中的窗格。按 `D` 停止受管会话后，仍可在主列表中选中它继续。旧版留下的空闲登录 shell 会随手动关闭操作回收，正在运行其他程序的终端会保留。

## 一次往返

1. **唤起。** Lua 调用 `aca rex tui --from BLOCK --client CLIENT`。ACA 先检查来源，再以「ACA 状态目录 + Rex 本地服务地址」找到控制套接字。启动锁串行处理并发请求，TUI 用独立的常驻锁登记。首次打开独立的「ACA 总览」，后续复用同一实例。普通 `aca ui` 仍为临时界面。
2. **返回定位。** 命令把来源窗格作为焦点事件交给 TUI，将总览的分组、标签页和窗格 ID 返回给 Lua，由按键所在的 Rex 客户端显示。来源在筛选外、没有对应行或本来就在总览时，不清空筛选。按键打开的总览可立即接收输入。
3. **进入对话。** `Enter` 先核对运行位置和窗格，记录当前回复版本，再请求指定客户端切换到目标分组并聚焦目标窗格。其他设备也在看目标分组时，暂停自动切换。无分组的新任务进入常规 `aca` 分组，避免占用总览。
4. **确认已读。** 客户端只关联目标分组、标签页处于活动状态且目标窗格确实获得焦点时，才提交对应回执。切换期间新到的回复仍然未读。无法确认时保留未读，也不会自动粘贴待填内容。这是服务端可观测的显示信号，无法证明 macOS 窗口在最前。
5. **关闭和重建。** 关闭总览只结束界面。下一次唤起按记录的 ID 检查原分组，仍为空且名称未改变就复用。旧实例的客户端记录不能用于新实例。

**权限边界。** 从对话回总览使用按键本身的客户端上下文。反向的 `Enter` 是终端进程发起的跨分组请求，受 [Rex Remote Control](https://www.superlogical.com/rex/docs/reference/mac-settings) 限制。本次保留原设置。若客户端拒绝，可用 `⌘K` 手动进入项目，随后用 `Ctrl+Q` 返回。若每天都要重复手动选择，先解决这个问题再扩大试用。

**数据边界。** 使用原来的 ACA 数据目录。Rex 总览先隐藏已识别的其他后端和其他 Rex 服务器上的活跃对话。未修改已安装的 Tern 端 ACA，双向状态展示还需验证。当前适合新项目试用，已有对话留在原位置。

## 文档与网页

| 操作 | 本机结果 |
| --- | --- |
| `⌘P → o` 选择本地 `.md` 或 `.markdown` | 右侧 Glow 分屏，保留左侧输入焦点。切到右侧按 `q` 关闭 |
| `⌘P → e` | Neovim 浮窗编辑。需要图形化 Mermaid 时可以用 Typora |
| `⌘Y` | 调用系统快速预览。QLMarkdown 已注册，Rex 窗口里的渲染效果待验证 |
| `⌘P → u` 或 `⌘P → o` 选 HTML | 交给 Google Chrome。ACA 本机登录选单也只列 Chrome。支持 `BROWSER` 的新进程会继承试用版启动器 |
| Agent 验证页面 | [方案里的 Playwright CLI 示例](proposal.md#打开网页与验证页面) 显式选择 Chrome。未改全局浏览器或现有项目的测试配置 |

## 实测与待验收

| 范围 | 结果 |
| --- | --- |
| 当前工作区 | `cargo check --locked --offline -p aca` 通过 |
| Rust 定向测试 | 42 项后端和历史、56 项宿主与 TUI、21 项帮助和补全测试通过 |
| 独立 Rex 服务与模拟 Agent | 14 项端到端测试通过。覆盖直接启动、常驻总览按 `d` 删除和保留分屏、历史恢复、跨后端停止与重启、分组、换号及恢复记录 |
| 安装版启动 | 独立服务中使用持续运行的模拟 Agent。两版各预热一次，再交替测 5 次，`aca new` 耗时中位数从 491 ms 降至 144 ms。只计命令往返，未计入真实模型加载和 GUI 绘制 |
| 旧版升级 | 旧总览按 `Ctrl+L` 后能删除旧版启动的会话，恢复对话时直接启动运行进程 |
| 本机预览与配置 | 配置校验通过。Glow 分屏验证了含空格和中文的路径、原焦点与退出。QLMarkdown 生成 HTML 成功。Chrome 校验了应用标识与启动参数 |
| 仍需真实窗口 | Rex.app 的实际按键、跨组回车与权限拒绝、中文输入法、Chrome 打开后的窗口行为。未用真实账号执行登录或恢复 |

## 本机安装与回退

已打开的总览按 `Ctrl+L` 加载新版。也可连按两次 `q` 退出总览，再从项目窗格按 `Ctrl+Q`。上一个试用程序备份在 `~/.local/share/aca-rex/backup-20261220-031604/aca`。

试用程序位于 `~/.local/share/aca-rex/bin/aca`，以提交 `b62d090` 和本次改动单独构建，避免带入工作区其他开发中的改动。该目录只存程序、Lua 和配置备份。主 `aca` 命令、Tern 插件、共享的 `kopen` 和 macOS 默认浏览器保持原样。

`~/.config/rex/init.lua` 加载试用版 `aca.lua` 和原路径的 `~/workspace/fun/rex-hints/hints.lua`。旧 `rex-ag` 管理菜单暂停加载，保留其跨组移动标签快捷键和原有 Claude 恢复设置。默认 Rex 服务在部署时未运行，下次启动加载配置。

**回退时**，若试用后没有再编辑以下两个文件，可恢复备份。若有后续改动，先对比并只撤销本次修改。已启动的任务可以留在原窗格运行。

```sh
backup="$HOME/.local/share/aca-rex/backup-20261220-022828"
cp -p "$backup/init.lua" "$HOME/.config/rex/init.lua"
cp -p "$backup/hints.lua" "$HOME/workspace/fun/rex-hints/hints.lua"
```

Rex 正在运行时再执行 `rex config reload`，否则下次启动自动读取。仍有试用版启动的 Agent 时保留试用程序，供其调用。
