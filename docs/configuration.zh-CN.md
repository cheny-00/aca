# 配置

[English](configuration.md) | 简体中文

aca 的配置文件里能设置什么,以及每一部分的详细说明在哪里。

所有配置都是可选的。没有配置文件 aca 也能正常使用。

配置写在 `~/.config/aca/config.toml` 里,aca 会在用到时读取。Claude router 的模型和档位在下一班启动时生效。文件不是合法的 TOML 时,aca 会提示一次,
然后按空配置继续运行。一般不需要手动编辑:大多数设置都能在设置页(`Ctrl+S`)里修改,并自动写入这个文件;
在设置页按 `e` 会用编辑器打开它。

下面是最常改的几项:

```toml
[tools.claude]
account = "work"                          # aca new claude 没有指定账号时使用的账号
args = ["--model", "opus"]                # 每次启动都带上的参数(也可以在账号页按 p 修改)

[tools.codex]
hook_trust = "bypass"                     # 不再询问「Hooks need review」(见上手指南)

[trust]
folder = true                             # 替你回答「是否信任这个目录」

[idle]
stop_after = "3h"                         # 界面打开时,停止空闲超过这么久的普通会话(⏎ 重新启动并继续原来的对话);
                                          # 空闲的 agent 也会一直占用 CPU
history_after = "5d"                      # 已停止的会话超过这么久自动收进历史(默认 5d;写 "never" 不自动收;
                                          # 兼容旧键名 remove_after)。置顶、有便签或派出的子会话未停的除外

[router]                                  # Claude 的项目 router 和总台,以下是默认值
model = "sonnet"
effort = "high"                           # 可选 low、medium、high、xhigh、max
idle = "1h"                               # "never" 关闭空闲换班
compact_at = 50                           # 会话的上下文到了窗口的这个百分比,aca ls / show 里标「需压缩」,
                                          # router 交新活之前先压缩它。0 = 不标

[keys]
next = "M-n"                              # 「进入下一个待处理的会话」改用 Alt+N,而不是 Ctrl+Alt+N

[login]
browsers = ["Firefox", "Safari"]          # 登录链接可以用哪些浏览器打开(不写:列出已安装的浏览器)

[ui]
lang = "zh"                               # "en" 或 "zh"
menu = ["work", "personal"]               # n 菜单里哪些排在前面

[tools.aider]                             # 接入其他 agent:只需声明,不用写代码
resume = ["--session", "{conv}"]
busy = ['Working\.\.\.']
```

在 `[router]` 下写 `idle = "never"` 可以让空闲的 Claude router 一直运行。手动停止后再启动仍会开新对话。等你回答或有人连着时不会因空闲停止。写错的 router 设置会用默认值,设置页会提示。

`aca ls`、`aca show` 会写出每个 Claude、Codex 会话的上下文用量(「上下文 62%」)。Codex 的窗口是它自己报的;Claude 的照 Claude Code 自己的规矩,查它在账号配置目录里缓存的模型目录。查不到时只显示 token 数(「上下文 674k」),也不会标「需压缩」;想按自己定的窗口算,在那个工具的 `[tools.<名字>]` 下写 `context_window = <token 数>`。`compact_at`、`context_window` 写错时命令行会提示,并使用默认值。

全部的配置节,以及去哪里看详细说明:

| 配置节 | 用来做什么 | 详细说明 |
|---|---|---|
| `[accounts.claude]` `[accounts.codex]` | 额外的账号 | [账号](accounts.zh-CN.md) |
| `[tools.<名字>]` | 内置的 Claude、Codex、shell 的默认设置(账号、参数、环境变量、外层包装的启动命令);自己命名的变体;不用写代码就能接入的其他 agent | `aca help config` |
| `[trust]` | 替你回答「是否信任这个目录」 | [上手指南](onboarding.zh-CN.md#第一次会被问到的两个问题) |
| `[idle]` | 把空闲了一段时间的会话停掉 | `aca help stop` |
| `[context]` | 按后端向 Codex / Claude Code 注入 `SessionStart` 启动上下文 | [按后端注入启动上下文](#按后端注入启动上下文) |
| `[router]` | Claude router 每一班启动时使用的模型、档位。界面和投递来话时按它自己的时限判闲。会话的上下文多满时 router 先压缩它再交新活 | [router 换班](many-sessions.zh-CN.md#让一个会话替你分发) |
| `[inbox]` | 派出去的会话在哪些情况下通知派它的会话:完成、失败等 | `aca help msg` |
| `[keys]` | aca 绑定在 tmux 上、进入下一个待处理会话的键 | [按键](keys.zh-CN.md) |
| `[login]` | 登录链接可以用哪些浏览器打开;通过 SSH 连接时改为在其他设备上完成登录 | `aca help config` |
| `[ui]` | 语言;`n` 菜单的顺序,以及要隐藏的项 | `aca help config` |
| `[sandbox.<名字>]` | 经 ssh 进入的笼子,Mac 上的目录用同一个路径挂进去;绑定它的账号只在里面启动 | [账号](accounts.zh-CN.md#放在沙箱里的账号) |
| `[mcps.<名字>]` | 你的 MCP server 目录:用 `M` 挂到某个项目上,或者通过 gateway 插件提供给所有 agent | [docs/plugins.zh-CN.md](plugins.zh-CN.md) |
| `[theme]` `[ime]` `[new_group]` | 主题、自动切换输入法(只有 macOS)、新分组的默认目录 | 在设置页(`Ctrl+S`)里改 |

- `aca help config` 列出每一项配置并附有示例;`aca names` 列出现在能用的账号名和工具名。
- 插件的设置单独放在 `~/.config/aca/plugins.toml` 里,在插件页(`P`)里改。见 [docs/plugins.zh-CN.md](plugins.zh-CN.md)。
- 环境变量在当前终端里优先于配置文件:`ACA_LANG`(`en` / `zh`)、`ACA_THEME`、`ACA_IME`。
  `ACA_HOME` 把 aca 的所有文件放到另一个目录,适合用来测试。

## 按后端注入启动上下文

未配置 `[context]` 时 aca 不会注入任何内容。配置 `presets` 或按后端覆写文案后,aca 会在 Codex 和 Claude Code 的
`SessionStart` 钩子(`aca hook-context`)中返回对应后端的 `additionalContext`:

```toml
[context]
presets = ["mermaid"]            # 内置模板("mermaid":Tern 下引导用 `tern open` 侧栏渲染复杂图,非 Tern 引导基础语法/ASCII)
tools = ["codex", "claude"]      # 仅对指定工具生效(不写 = 所有支持的工具);enabled = false 可整体关闭
tern = "..."                     # 按后端覆写文案(支持 tern / tmux / rex / default 兜底;写 "" 可屏蔽该后端的内置模板)
extra = "..."                    # 追加到所有后端的额外文案
```

## Codex 沙箱可写目录与宿主 tmux 边界

- 非 bare 模式启动 Codex 时,aca 会保留用户原有的 `sandbox_workspace_write.writable_roots`,并加入 `<ACA_HOME>/state/inbox`(同时过滤 `CODEX_HOME`、`data/`、`cache/`、`state/hooks`、`state/run`、`state/peer-caps` 等敏感目录),便于沙箱内写收件箱并向宿主发起投递。仅在会话启用了可选插件 `aca.peer` 时,才会额外放行 `<ACA_HOME>/state/peer`。全部注入均走当次启动的临时 `-c` 参数,不修改 `~/.codex*` 或项目配置。
- 若环境中设置了有效的 `TMUX_TMPDIR`,aca 会将其传入启动环境并加入 `writable_roots`,使沙箱内程序可以连接该目录下的宿主 tmux socket(相当于能请求宿主执行投递命令);挂载副本 `.mcp.json` 的 `MCP_ENV` 仍仅包含 8 个 `ACA_*` 键,不包含 `TMUX_TMPDIR`。
- 对等协作状态沿用 SQLite v8:首次绑定时按需创建 `pair_bindings`(不创建空的 `session_caps` 表)。范围与默认轮次(`[plugins."aca.peer"]` 的 `agents` 与 `settings.max_rounds`)保存在 `plugins.toml`,详见[对等协作](plugins.zh-CN.md#对等协作acapeer)。
