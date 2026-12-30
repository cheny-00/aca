# 用命令和脚本驱动会话

[English](scripting.md) | 简体中文

界面能做的事都有对应的命令。shell 脚本、定时任务或者另一个 agent 都可以启动会话、给它派任务、等它完成、
替它回答问题、读它的回复。这一页讲有哪些命令,以及怎样把它们组合起来。

## 基本命令

会话 id 只写开头几位就行,也可以直接写会话的标题。

| 命令 | 作用 |
|---|---|
| `aca new <工具[:账号]> [目录] [-t 标题] [-g 分组] [--say 话]` | 启动一个会话。打印它的 id,这是标准输出里唯一的一行。`--say` 是第一句话。`-w <分支>` 在 git worktree 里启动 |
| `aca send <id> -m <话>` | 在它的输入框里输入这句话并回车。`--wait <秒>` 先等它空闲 |
| `aca wait <id>…` | 等它完成这一轮、提出问题、出错或退出。退出码说明是哪一种 |
| `aca output <id>` | 它最后的回复。`--turns 轮数`:最近这么多轮双方说的话;`--file`:整段对话的文字版写成文件,打印路径。第一行都是它现在的状态、目录和分支 |
| `aca screen <id> [-n 行数]` | 它窗格里现在的屏幕,纯文字(不带颜色和光标控制):最后这么多行,默认 40 行,末尾的空行不算。会话未在运行时退出码为 1,说明写在 stderr |
| `aca answer <id>` | 查看它在问什么:问题和带编号的选项,或者它想执行的命令 |
| `aca answer <id> <选项号 \| yes \| no>` | 替它回答:选那个选项,或者允许 / 拒绝权限请求 |
| `aca interrupt <id>` | 方向不对时:中断它正在运行的这一轮(相当于按 `Esc`) |
| `aca msg <id> <话>` | 把话放进它的收件箱,在它方便时送达(见[下文](#等合适的时机再送达的消息)) |
| `aca ls [-g 分组]` | 列出会话。用 `-g` 只列直接在这个分组的会话。文字行附未完成的单号和 router 标记。加 `--json` 得到筛选后的数组 |
| `aca show <id>` | 某个会话的全部信息 |
| `aca rm <id>…` | 删除会话，保留 Git 工作树、文件和分支。删除前一次确定所有目标。名称有歧义、重复指定或找不到目标时，命令以非零状态退出，其他有效目标仍会删除 |

例如，两个会话都叫 `review` 时，`aca rm <第一个会话的 ID> review` 只删除第一个会话，并报告标题有歧义。第二个会话仍在。清理保留的目录前，先用 `git worktree list` 核对路径，并检查被 Git 忽略的文件。

会话在等待确认时,`aca send` 不会输入,因为回车可能会选中默认选项。这时用 `aca answer`。

### `aca wait` 的退出码

| 退出码 | 含义 |
|---|---|
| `0` | 完成了一轮 |
| `2` | 在等待确认或选择 |
| `3` | 这一轮出错 |
| `4` | 已退出或被停止 |
| `124` | `--timeout <秒>` 先到了 |

给了多个 id 时,等全部会话,返回第一个不是 `0` 的退出码;加 `--any` 则只要有一个有结果就返回。

## 一个完整的脚本

```sh
#!/bin/sh
# 把一个 bug 交给 Claude,等它查完,再让它补测试。
id=$(aca new claude ~/code/app -t fix-500 --say '登录页返回 500,查一下原因')

aca wait "$id"
case $? in
  0) aca output "$id" ;;          # 完成了一轮:打印它的回复
  2) aca answer "$id"; exit 2 ;;  # 它在提问:显示问的是什么,交给你处理
  *) aca show "$id"; exit 1 ;;    # 出错或退出了
esac

aca send "$id" -m '再给它补一个测试'
aca wait "$id" && aca output "$id"
```

脚本运行时,这个会话和其他会话一样出现在列表里:可以按 `z` 看,也可以进去。
`aca wait` 以退出码 `2` 返回时,`aca answer` 会打印类似这样的内容:

```
3f2a9c1d 正在询问:Use pytest or unittest for the new tests?
  1 pytest
  2 unittest
回答:aca answer 3f2a9c1d <选项号>
```

## 给程序读的输出

输出到终端时会排版并着色;通过管道传给其他程序时是纯文本,id 写全。给程序用的:

- `aca ls`、`aca show`、`aca new`、`aca adopt`、`aca group ls` 加 `--json`。例如找出所有等待回应的会话的 id:
  `aca ls --json | jq -r '.[] | select(.state == "ask") | .id'`
- `aca group ls --json`:每个分组的 `path`、`order`、`default_path`,指定了 router 的还有 `router`。随手问那组
  (不属于项目的会话在这里开,由 `[scratch] dir` 定)另有 `"scratch": true`,别的分组没有这个字段。它的 router
  就是 `aca msg desk` 送到的总台。
- `aca inbox <id> --json`:它收到的消息,是一个 JSON 数组,每条带发件人、内容、`stage`(是否已送达),有诊断记录时附带 `last_attempt` 字段。
  标为 `unconfirmed` 的消息可能已进入终端,请先用 `aca screen <id>` 核对。aca 不会自动重发。
  收件箱保留完整正文,事件和终端预览可能缩短。
- `aca inbox <id> --id <消息 id>` 按消息 ID 只读筛选单条消息;`aca inbox <id> --diag` 查看投递诊断记录(可组合 `--id <消息 id>` 与 `--json`,输出包含 `latest` 与 `events` 的结构化诊断)。
- 投递诊断保存在 `<ACA_HOME>/state/inbox/<id>.diag.jsonl`,已去敏不含消息正文与原始 stderr,超过 2,000 条时自动修剪。
- `aca note ls --json`、`aca note show <笔记 id> --json`:分组的笔记(一个分组一本,你和组里的会话都能往里写),
  每条带全文 `text`、谁写的(`by`:会话 id,空 = 你)、是否置顶 `pinned`。在会话里运行时,就是那个会话的分组;
  `aca note add '…'` 写一条并打印它的 id。
- `aca task ls --json`、`aca task show <单号> --json`:任务单(一件交给一个会话做的事),每张带 `state`(todo / doing / done)、
  做它的会话 `session`、完成标准 `criteria`、结果 `result` 和布尔值 `watch`(盯单)。`aca task add -g <分组> -t <名字>` 新建并打印单号(`#9`),
  `aca task give <单号> <id>` 交给会话(它会收到这张单),`aca task done <单号> '结果'` 标成完成。新建、交给只有你和
  router 可以;标成完成只有你和做它的会话可以;谁等谁由 router 决定,aca 不排(`aca help task`)。
- `aca task add`、`aca task give`、`aca task set`、`aca new <工具> --task <单号>` 都可用 `--watch` 或 `--no-watch` 开关盯单。不写就沿用原设置,新单默认不盯。盯着的单,做它的会话一轮结束、等回答、出错、退出或标成完成时,分组 router 收到通知,没有 router 就通知交单的会话。
- `aca group router <分组>`:这个分组的 router(替你把这个分组的事分给会话的那个会话)的 id,没有就什么都不打印、
  退出码 1。`aca group router <分组> <id>` 指定(必须是这个分组里的会话),`''` 取消。
- `aca events -f`:会话发生的一切(一轮开始、结束、出错,提出问题、被回答……)以 JSON 行实时输出。
  有哪些事件、各有什么字段,见[事件](plugins.zh-CN.md#事件)。

## 等合适的时机再送达的消息

两个命令都会在输入前检查目标。草稿、无法识别的输入框、忙碌或等待确认都会阻止输入。
没有已知提示符的工具也会拒绝输入。agy 使用单一输入框判定规则,接受空 `>` 或带样式的模式提示(含窄窗折行与边框卡片),
同时拦截草稿、弹窗、登录页与忙碌界面。按回车后 5 秒内若没有回合 hook,对同一窗格的下一次输入投递会延后重试。

`aca send` 成功只表示按键已发出。`aca msg` 先保存消息。粘贴后即使回车成功仍是 `unconfirmed`。
连上门铃的 Claude 还可以主动取件。Codex 需要由 SessionStart 核实的窗格和对话。
排队时会附上含消息 ID 的唯一批次标记。只有同一对话的 UserPromptSubmit 完整匹配才确认该批次。
排队失败时保留未确认状态,不会自动重试或改用粘贴。旧版没有标记的队列记录需要人工核对。
已有回执标记时丢失状态文件会停止取件,请先恢复状态文件。

当投递因草稿或忙碌等暂时受阻时,aca 对每个会话仅维护唯一一把重试锁(`<ACA_HOME>/state/inbox/retry/<id>.lock`),
按 5 秒起指数退避至 60 秒封顶,最长重试 30 分钟(到期记录 `retry_ttl_expired`),并在窗格退出或执行
`start`、`stop`、`rm`、`release` 时主动停止清理。忙碌暂存会与回合结束 hook 双轨协作,通过同一把单锁保底重试链续投;若 30 分钟上限到期后仍有未送达消息,`aca inbox` 会显示告警。标为 `unconfirmed` 的消息绝不会自动重发。

```sh
aca msg 3f2a 'API 文档改了,看 docs/api.md'
aca msg --in 1h30m 3f2a '看看 CI 过了没有'   # 过一段时间再送(最长 7 天)
aca inbox 3f2a                              # 收到了什么,送达了没有
aca inbox 3f2a --id m1234567                # 按消息 ID 查看单条消息
aca inbox 3f2a --diag --id m1234567 --json  # 查看去敏后的投递诊断记录
```

定时的消息在 `aca inbox` 里显示为 `[定时 12:27]`,在列表里标题后面显示 `◷ 12:27`;送达之前,
普通会话不会因为空闲被自动停止。Claude router 可以先停,到点由消息唤醒。

`aca start <id>` 和 `aca restart <id>` 对 Claude router 都开新对话。用 `aca msg` 给停着的 Claude router 发话会启动它,待送的话进交接。即使界面没开,投递时也会检查这班是否已经闲满时限。`aca stop --idle 3h` 对 Claude router 用 `[router] idle` 的时限。Codex router 空闲时不停,停着时来话暂存,启动时继续原对话。

替你把别处的话转进来的脚本(聊天软件的机器人、邮件……)不用知道该交给哪个会话:发给 `desk` 就是交给总台
(随手问那个分组的 router,见[会话多了以后](many-sessions.zh-CN.md)),由它分发;`--via` 写上是从哪来的,
界面里总台的往来上那一行右端会写出来。还没有总台时这条命令报错,退出码 3(别的错误是 1)。

```sh
aca msg desk --via Discord '帮我看下周去成都的机票'
```

## 一个 agent 把任务交给另一个

运行在 aca 会话里的 agent 也能用这些命令。它用 `aca new` 启动的会话就是它的子会话:在列表里挂在它下面,
而且只有它(或者你)能对子会话 `answer`、`interrupt`。在子会话里,`aca msg parent '…'` 发给启动它的那个会话。

两个自带插件让这件事更省事。用 `aca plugin install aca.core` 和 `aca plugin install aca.delegate` 安装,
或者按 `P`,在「可安装」里选:

- **`aca.core`** 给 Claude 和 Codex 一组调用这些命令的工具:`sessions`、`dispatch`、`message`、
  `wait`(每次最多等 240 秒)、`answer`、`interrupt` 和 `wakeup`(给自己定一条消息)。
  `aca plugin allow aca.core` 列出它们。
- **`aca.delegate`** 给你的 agent 一个 `/aca:delegate`(Claude 里是斜杠命令,Codex 里是 skill):
  它规划任务,通过 aca 派出 worker,检查它们做的结果,再向你汇报。派给谁:你交代时说了就用你说的,
  没说就弹选单让你挑,排第一的是设置 `aca plugin setting aca.delegate worker codex:work`(默认 `codex`)。worker 的一轮因为限流或过载失败时,
  插件会隔一会儿替你让它继续,最多几次。

### 父会话怎样知道子会话做完了

要么它自己等,用 `aca wait <子会话>`;要么要求被通知。要通知,启动子会话时加 `--notify`,
或者在 `config.toml` 里给所有子会话统一设置:

```sh
aca new codex . -t worker --notify done,failed --say '…'
```

```toml
[inbox]
notify = ["done", "failed"]    # 还有 "exited"、"waiting";"all" 表示全部
```

这样子会话完成一轮、出错、退出或等待确认时,它自己的 hook 会往父会话的收件箱里放一条消息并唤醒父会话:
是谁、发生了什么、回复内容(不超过 4 KiB 直接内联;非 cage 会话超过 4 KiB 的当轮回复会以 `0600` 写入宿主受控目录
`<ACA_HOME>/state/inbox/notices/<父会话id>/<消息id>.txt`,附带 `sha256`,单文件 1 MiB 封顶,每个父会话最多保留 64 份并保护未结案通知快照,
不污染工作树),以及查看全文的 `aca output <id>`。cage 远端/容器沙箱会话不生成全文快照,保持短通知。盯单通知另按单上的设置。
父会话已经用 `aca wait` 等过的子会话,它的消息会标为已送达,不会再唤醒一次。如需在配对的 `claude`、`codex`、`agy` 会话间使用零控制面四窄动词协作,
可安装 `aca.peer` 并使用 `aca plugin peer bind|reset|list`(见[对等协作](plugins.zh-CN.md#对等协作acapeer))。

## 本机版本任务

参与会话使用同一分组和组目录。来源 router 用完整会话 ID 在待办单上运行
`aca task ref publish N 1 WORKER REVIEWER < selection.txt`，只发布选中的正文，收件箱只收到短编号。
首次发布先提交任务，再返回 `delivery`，失败原因见 `delivery_error`。
`wake=stored` 表示已记录消息 ID。接单与审核另行确认。若投递失败，先用 `mine` 查待办。
启动时及收到通知后执行 `aca task ref mine`，即使通知丢失也能找到自己负责的 `phase` 与 `next_action`。
用 `aca task ref get N REV` 读取指定版本并核对包含空白在内的 SHA-256。

| 阶段 | 负责人 | 下一步 |
|---|---|---|
| assigned | 执行者 | `aca task ref accept N REV SHA`，只在 `first_accept=true` 时开始执行 |
| accepted | 执行者 | `aca task ref submit N REV SHA < result.txt` |
| submitted | 审查者 | `aca task ref review N REV SHA RESULT_SHA pass`，退件时把 `pass` 换成 `redo` |
| redo 或 revoked | 来源 router | 指定执行者和审查者发布下一版 |
| approved | 无 | 工单已完成 |

提交前来源 router 可用 `aca task ref revoke N REV SHA` 撤销。撤销阻止旧版提交，无法停止外部程序，交接前须核实已产生的影响。
旧工单的执行者若已消失，仍须明确撤销。来源消失时原审查者可查到恢复待办。
遇到 `restore_router`，须由操作人通过 `aca group router GROUP ID` 明确任命该会话，才能撤销或发布新版。

### 恢复旧库的项目目录

如果旧库的分组默认目录被清空或改错，请先备份登记库，独立核实原项目。在 ACA 会话外执行
`aca group dir 分组 原目录`。原目录必须存在，与组内每个版本固定的目录一致，且未被其他组占用。
历史冲突或完整性校验失败时应暂停并核对。自动建组不会恢复历史。恢复后请从有权限的会话用
`aca task ref get 单号 版本` 逐版查证。组名和不可变清单保持原样。

## 更多

- [常用命令](commands.zh-CN.md):每条命令的说明
- [配置](configuration.zh-CN.md):`[inbox]` 以及 `config.toml` 的其他内容
- [插件](plugins.zh-CN.md#第一方插件):`aca.core`、`aca.delegate` 和其他自带插件
- `aca help`,再看 `aca help <命令>`:`new`、`send`、`wait`、`answer`、`interrupt`、`msg`、`inbox`
