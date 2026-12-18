# 会话能力挂载与 MCP 多路复用

> 日期：2026-12-16
> 状态：Verified（2026-12-17）
> 范围：In：`aca-core` 独立 `mount/` 模块（单向 `gateway → mount → plugin`）、用户 `[skills.*]`/`[mcps.*]` 目录与 SQLite v7 `groups.mounts` 按项目绑定、用户 direct MCP 执行入口 `aca mcp exec`、跨 backend 启动确认事务、多 harness 轻量 Skills 挂载（Claude/Codex/pi/omp/agy 方案 B）、`aca setup --agy-skills` 可逆桥接、TUI `M` 页升级与 `aca skill`/`aca mcp` 命令、Gateway 身份协议与多路复用省资源升级（`project` scope、`lazy` schema 缓存、单下游空闲回收、进程内 `PluginTools`、环境清洗与并发隔离） / Out：多层权限/RBAC 授权系统、自动扫描接管各 harness 原生配置、agy 全局 MCP 桥接、HTTP 上下游传输与元工具模式、独立常驻后台守护进程

## 一句话目标

把 `aca` 的 Skills 与 MCP 投放抽成低侵入、按项目分组划分的独立 `mount/` 模块，并升级现有 `aca.gateway` 多路复用进程池（`shared` / `project` / `session` + `lazy` 缓存 + 空闲回收），让多个 harness 获得一致的快速挂载体验并显著降低并发会话的 MCP 内存与进程占用。

## Why

1. **挂载逻辑散落且只覆盖少量 harness**：`crates/aca-core/src/plugin/manifest.rs:63-65,348-357` 仅通过 `AGENTS = &["claude", "codex"]`、`[agent].dir` 与旧 `[agents.<agent>].plugin_dir` 表达插件目录；`crates/aca-core/src/plugin/mount.rs:45-130` 把 Claude/Codex 路径写死在 `Mounts` 和 `codex_home: Option<&Path>` 里，导致 `pi`、`omp` 与 `agy` 的 skills 未接入，用户跨 harness 共用自定义 skills 也无一等入口。
2. **Direct 与 Gateway 策略分叉，且存在模块循环依赖**：直接挂载检查 `McpEntry.targets`（`crates/aca-core/src/plugin/mount.rs:91`），而 `crates/aca-core/src/gateway/mod.rs:136-211` 漏检 `targets`；`scripts/deps.py --edge` 实核确认 `plugin → gateway` 有 9 处引用、`gateway → plugin` 有 10 处引用（`scripts/deps.py:30-31` 当前靠 `PAIRS` 豁免）；`crates/aca-tui/src/mcp.rs:273-280` 与 `crates/aca-tui/src/gwpage.rs:63-67` 各自重复解析 `config.toml`；`crates/aca-tui/src/ui/overlays.rs:8-13` 仍把 `M` 页硬限在 Claude / Codex。
3. **Direct 与 `scope = "session"` MCP 每会话独立启动，且缺少按工作树复用与按需冷启动**：现有 `gateway` 只有 `shared` 和 `session` 两档（`crates/aca-core/src/gateway/serve.rs:45-48`），需要目录上下文的 MCP 只能每会话独立启动而无法按工作树复用；`crates/aca-core/src/gateway/serve.rs:252-263` 首次 `tools/list` 就并行拉起所有可见下游且无单下游空闲回收；此外还有 `crates/aca-core/src/plugin/tools.rs:27-50` 同步串行阻塞（单命令执行超时 280s）、`crates/aca-core/src/gateway/connect.rs:61-91` 与 `crates/aca-core/src/gateway/down.rs:119-135` 首个会话环境污染共享下游、`crates/aca-core/src/gateway/serve.rs:38-42` 同步写 client 阻塞共享读取线程等稳定性隐患。
4. **启动期挂载记录不准确且与动态工具列表混杂**：`crates/aca-core/src/launch.rs:60-70` 分别调用一次 `plan` 和一次 `signature` 并在确认 spawn 前提前写 `Run::mounts`，`crates/aca-core/src/session.rs:697-704` 的 `relaunch()` 更是在 Rex/Tern 实际 `spawn()` 前就标记 `started()`；`crates/aca-core/src/plugin/mount.rs:136-168` 把走 gateway 的插件 MCP 也编入静态签名，既未区分在线动态刷新与不可刷新客户端（Codex），也无法为磁盘 GC 提供精确产物引用。

## What Changes

1. **架构分层与启动事务**：
   - 在 `aca-core` 新增与 `plugin`、`gateway` 同层的独立模块 `mount/`，确立单向无环依赖 **`gateway → mount → plugin`**（彻底消除 `plugin → gateway` 与 `mount → gateway` 边，禁止 `gateway → session` 及下层反向引用 `mount`）；下层通用类型归位 `config` / `store` / `runtime`，纯文本渲染下沉 `aca-harness`；
   - 建立跨 tmux / Rex / Tern / `relay.rs`（含 PTY 与无 PTY 分支）的启动确认协议（`Prepared → Committed | RolledBack | PendingUnconfirmed | Ignored`），以独立版本化 `<state>/mounts/<session>.json` 分离静态 `MountReceipt`/持久化身份与动态 `ClientView`，并以来源身份严格校验 Claude router 挂载与两条 post-flush `note_listed()` 路径。
2. **极简配置、用户 direct 执行与按项目绑定**：
   - `config.toml` 新增 `[skills.<name>]`（`path`、`global`、`agents`）并扩充 `[mcps.<name>]`（`via`、`scope`、`lazy`、`idle_minutes`、`global`、`agents`），采用无歧义三步求解规则保留既有 `aca.gateway.settings.servers` 语义（关闭 gateway 时不静默直起旧列表项），并隔离能力表解析错误避免误伤账号/工具配置；
   - 新增内部 stdio 包装入口 `aca mcp exec <name> --digest <spec_digest>` 承载用户 direct MCP 执行（执行前复核身份、当前授权与最终 `Route::Direct`），密钥绝不进入启动参数、共享缓存或日志；
   - SQLite 正式升级至 **v7**，在 `groups` 表新增 `mounts TEXT NOT NULL DEFAULT '{}'`，以写事务修复 `group_claim()` 并发竞争、`group_remove()` 前缀边界及 TUI 删除前子树 revision 复验 + 同事务原子建组/恢复，区分分组绑定撤销与原生 `.mcp.json` 撤销；明确区分 **Group 决定挂什么** 与 **规范化 git worktree 根决定 `scope = "project"` 怎么复用进程**。
3. **多 Harness 低侵入 Skills 投放**：
   - **Claude**：插件原生目录走 `--plugin-dir`；用户纯 `skills/` 目录在 `<data_dir>/claude-plugins/user-<safe>/<hash>/` 自动合成不可变最小插件外壳走 `--plugin-dir`（不走 `--add-dir`）；
   - **Codex**：保留 `CODEX_HOME/plugins/cache/aca` 根软链及 `<name>` 真实目录布局，既有插件与新增用户 `[skills.*]`（`user-<safe>`）均仅通过 `<name>/local` 原子软链切换至不可变版本目录，补齐 `ACA_RUN_GEN` / `ACA_INSTANCE_TOKEN`（含 `-c` 降级路径）；
   - **pi / omp**：通过 `<data_dir>` 下受管别名/物化路径注入 `--skill` / `--skill=`（保留厂商支持的手动调用限制），并在 `adopt` 中通过 `_ours` 精确剥离 aca 注入项、保留用户手写参数；
   - **agy（瘦身版方案 B）**：待统一同步链就绪后开放 `aca setup --agy-skills on|off`（位于 `aca-tui/src/setup.rs`），按目标文件锁先持久化版本化恢复记录再手术式维护 `~/.gemini/config/skills.json` 的单条 `inherits` 对象指向 `<data_dir>/agy-skills.json`，仅导出显式允许的全局静态 skills（含 `aca.delegate` 仅 `delegate` 项）。
4. **管理界面与 CLI 收敛**：
   - 不新增顶层 TUI 快捷键，将 `M` 升级为「挂载（MCP / Skills）」，先按真实分组行 / 会话行分流（排除虚拟组）并放开 `pi`/`omp`/`opencode`：分组行管项目默认绑定，会话行看实际生效状态（含不可刷新客户端「需重启会话」提示）与会话级 gateway 开关；Claude `.mcp.json` 编辑收拢至「原生项目配置」子入口；`P → m` 升级支持多实例展示与操作；
   - 新增 `aca skill ls|bind|unbind|sync`、`aca mcp ls|bind|unbind|on|off|status|restart|log|stop`（支持 `--session`/`--project`/`--all`）、`aca show <id> --mounts`、`aca setup --agy-skills on|off`（同步更新帮助总览与补全；旧 `aca plugin gateway ...` 全部兼容）。
5. **Gateway 身份协议与省资源多路复用加固**：
   - 升级版本化握手（v2 hello）与四类连接校验（保留 sessionless 与旧版测试兼容、拒绝失效会话），引入不随 `release()` 删除 runtime 而重置的单调/持久实例令牌防止 `release → adopt` 代次复用，在 `place()` 与分组变更的 DB 提交边界发送 `changed`/`revoke`；
   - 新增 `scope = "project"`（按只读 `worktree_root()` 返回的 `--show-toplevel` 复用，分离插件资源目录与工作目录）、四层 `env_clear()` 清洗策略、进程内有界并发 `PluginTools`（显式注入带端点的后端句柄 + 跨进程注册表锁 + 唯一临时文件名）、按代隔离的 `DownGen` 状态、独立 `(conn_id, req_id)` 取消表与每连接有界出站队列；
   - 新增可选 `lazy = true`（分离进程实例键与 Schema 缓存键，`<state>/gateway/schemas/` 缓存工具定义，每次 `tools/call` 均做身份/授权/路由/schema 校验）、三档带活跃调用租约的单下游空闲回收（保留 gateway 整体可配置 `idle_minutes`）、以及上层统一调度的机会式 `mount::gc()` + `gateway::gc()`。

## Impact

- **代码范围**：`crates/aca-core/src/{lib,config,store,trash,launch,session,adopt,runtime,paths,worktree,rex_run,tern_run,relay}.rs`、`crates/aca-core/src/backend/`、`crates/aca-core/src/mount/`（新增）、`crates/aca-core/src/plugin/`、`crates/aca-core/src/gateway/`、`crates/aca-core/src/agent/{claude,codex,pi,omp,opencode,agy}.rs`、`crates/aca-harness/`、`crates/aca-tui/src/{mcp,gwpage,plugins,bar,setup,ops,groups,undo,acts,ui/{mod,run,jobs,overlays}}.rs`、`crates/aca/src/{cli,help,complete}.rs`、`plugins/delegate/`、`scripts/deps.py`、`docs/`。
- **数据与兼容性**：
  - SQLite 升级至 v7（`groups.mounts TEXT NOT NULL DEFAULT '{}'`），兼容缺失 `rex_session` 的 v6 旧库；现有明确断言版本 6 与 4/5 列的单测（`store.rs:1324,1715-1747`、`e2e.rs:7204,7223,7232`）将先在任务中说明冲突后同步更新期待值并保留完整旧库迁移覆盖；
  - `config.toml` 新增可选字段与 `[skills.*]`，存量 `[mcps.*]` 与 `aca.gateway.settings.servers` 保持原语义；`plugins.json` 升至 `SCHEMA = 2` 且新增派生字段置于 `Entry` 顶层确保旧版 `aca` 写回不丢字段；
  - `Run::mounts` 保留字符串字段兼容旧版 JSON，改以独立版本化文件 `<state>/mounts/<session>.json` 承载静态产物引用与持久化身份令牌（防止旧版无 `rest` 的 `Run` 写回覆盖）；既有 `e2e.rs:2732`（sessionless）与 `e2e.rs:3004`（`gateway import`）契约保持通过；
  - 外部配置零静默修改：仅 `aca setup --agy-skills on` 经用户显式触发后修改 `~/.gemini/config/skills.json`，且可通过恢复记录无损还原。

## Non-goals

- 不做复杂的多层授权体系、双重白名单、工具级权限拦截代理或安全沙箱边界（审批、自动调用、沙箱语义交还各 harness 厂商）。
- 不做跨 harness 插件市场/包管理器，不自动扫描接管或删除各 harness 原生 skills / MCP 配置。
- 本阶段不做 `agy` 全局 MCP 桥接（避免裸 `agy` 多挂空进程及多会话共享 `<appDataDir>/mcp/aca/` 磁盘缓存冲突；待 agy 提供原生按启动挂载能力后再接入）。
- 不引入 `tokio` 重写 gateway，不做 HTTP 上下游原生传输、虚拟多 server 或 `search/describe/call` 元工具模式。
- 不新增常驻后台协调器或文件监听守护进程。
