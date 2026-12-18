# 会话能力挂载与 MCP 多路复用 — 任务

## 执行顺序与依赖图

```text
T0a  Manifest 附加契约、纯格式转换与 agy setup 无损编辑器（暂不公开 --agy-skills）
 │
 ▼
T1a  独立 mount/ 解环、下层类型归位、只读 Catalog 与 11+ 调用方迁移
 ├── T1b  跨 backend 启动确认事务、Run::mounts 兼容、Codex fallback 与 Router 校验
 └── T2a  配置兼容真值表、SQLite v7 迁移、group_claim 与回收站/撤销改造
      │
      ▼（需 T1b 与 T2a 均完成）
     T2b  完整 resolve()、aca mcp exec 用户 direct 执行与阶段安全诊断
      ├── T3   多 Harness Skills 投影（含 Codex 用户 skills）+ T0b agy 全生命周期上线
      ├── T4a  静态绑定管理（TUI 分组/会话 M 页静态部分 + 原生子入口 + 静态 CLI）
      └── T5a  Gateway v2 握手、四类连接校验、instance_token 与 DB 边界撤销
           │
           ▼
          T5b  project 进程池、四层 env_clear、进程内 PluginTools 与按代并发/取消表
           │
           ▼
          T6   每次调用路由复核、lazy Schema 缓存、三档空闲回收与三态刷新通知
           │
           ▼（需 T3、T4a 与 T6 均完成）
          T4b  动态管理视图（M / P→m 实时状态、多实例 CLI、aca skill sync、帮助 62 行预算与补全）
           │
           ▼（需 T4b 完成）
          T7   上层调度 GC、旧版互操作核验、文档更新与 12 会话可复现基准验收
```

> 说明：`T1b` 与 `T2a` 在 `T1a` 冻结编译接口后可并行；`T3`、`T4a` 与 `T5a` 在 `T2b` 冻结上层事件/通知派发接口后可并行（明确共享 `A/cli.rs` 由 `T4a` 承担主分派集成）；所有实现分支的构建、依赖检查与测试均串行验证。

## 通用边界
- 遵守 `AGENTS.md`：Rust/脚本/TOML/YAML 注释与 commit message 用英文；界面文案中英两份（`t!` / `tr!`）。
- 不修改 `openspec/changes/skills-mcp-mounts/` 或 `openspec/specs/`；不削弱、跳过或删除既有测试（遇需求直接冲突的既有断言，须按对应任务显式说明冲突后再调整期待值并保留全部覆盖）。
- 凡改动 `crates/aca-core` 模块引用，必须通过 `python3 scripts/deps.py --check`；自 **T1a 解环完成起**须同步通过 6 条负向 `--edge` 空输出断言（T0a 暂不动分层）；不引入 `tokio` 或常驻后台守护进程。
- 不静默修改用户项目仓库（不默认写 `.mcp.json`），不在普通 `aca new` 中静默改写 `~/.gemini/config/`；密钥不进入 argv、缓存文件名、快照或明文日志。
- 仅交付任务范围内文件，不留临时探针或构建垃圾。

---

## T0a. 外部契约冻结、纯格式转换与 agy setup 无损编辑器
- [x] 做什么：
  - 在 `crates/aca-core/src/plugin/manifest.rs` 与 `plugin/mod.rs` 冻结 `api = 1` 附加可选字段：`[agent.skills]`（`for` 限定 `SKILL_AGENTS = ["pi", "omp", "agy"]`、`items` 要求 `agy` 显式非空列表且 `role == ""`）、`[agent.mcp]` 新增可选 `scope = "project"`、`lazy`、`idle_minutes`；保持 `[agent].for` 与 `[agents.<agent>].plugin_dir` 语义不变；**同时在 `plugin/mount.rs` 与 `gateway/mod.rs` 加上首阶段安全保护**：对尚未实现的插件 `scope = "project"`/`lazy = true` 立即跳过并输出诊断（绝不误按 `shared` 或 direct 执行），记录旧版 `aca` 拒绝新 scope 的兼容边界；`plugins.json` 升至 `SCHEMA = 2`，新派生字段置于 `Entry` 顶层并为 `McpEntry` 增加 `#[serde(flatten)] rest`；在 `plugins/delegate/aca-plugin.toml` 标注 `agy` 仅导出 `["delegate"]`（保留 `delegate.md` 既有 `$ACA_SESSION_ID`、多 harness 与非 ACA 仅规划行为）；
  - 在 `crates/aca-harness` 实现纯函数无 IO 渲染器：参数化方言的 `command_as_skill(src, dialect)`（Codex 保留既有行为；pi/omp/agy 保留手动调用限制，目标不支持时拒绝默认导出）、最小 `.claude-plugin/plugin.json` / `.codex-plugin/plugin.json` / `.mcp.json` / `agy-skills.json`；
  - 在 `crates/aca-tui/src/setup.rs` 实现独立的 agy `skills.json` 无损手术式编辑器与版本化恢复记录（目标文件锁、写前 `0600` 持久化 `pending` 恢复记录到 `<state>/setup/agy-skills.json`、**替换前二次复验原文件摘要与软链目标抵御外部编辑器并发修改**、唯一临时文件原子替换、精确 `{"inherits": [{"path": "..."}]}` 结构、完整覆盖重复 `on` 幂等、写前记录成功但目标替换失败对账、目录/文件缺失、JSONC 零写入拒绝、`~/` 等价不认领、相对路径不强判等、带 `include_only`/`exclude` 不扩权、用户后续修改冲突检测、软链与权限保留、多 `ACA_HOME` 并发），**本任务暂不公开 CLI `--agy-skills on` 开关**（留待 T3/T0b 接入完整同步链后再开放）。
- 方式：delegate
- 验收：
  - `cargo test -p aca-harness -p aca-core -p aca-tui` 全绿；
  - 单测覆盖：`plugins.json` 旧版读 → 新版 `mend` → 旧版保存 → 新版重读不丢字段；插件 `scope = "project"`/`lazy = true` 在过渡期被安全跳过不误当 `shared`；`command_as_skill` 各方言（保留既有 Codex 单测）；`agy` 无显式 `items` 或非空 `role` 校验报错；`skills.json` 全部边界用例（缺失、JSONC、等价 `~/`、带过滤项、外部并发修改拒绝、重复 `on` 幂等、写前记录落盘后替换失败对账、用户后续修改、坏恢复记录、软链、字节级 `off` 还原）。
- 边界：不公开 `--agy-skills on`；不提前改动 `scripts/deps.py`；不接入 agy MCP。

## T1a. 独立 `aca-core/src/mount/` 模块、解环与调用方迁移
- [x] 做什么：
  - 在 `crates/aca-core/src/` 新建 `mount/`（`mod.rs`、`catalog.rs`、`resolve.rs`、`cache.rs`、`stale.rs`），迁出 `plugin/mount.rs` 并在 `lib.rs` 导出 `pub mod mount`；更新 `scripts/deps.py`：`plugins` 层加入 `mount`，`PAIRS` 收紧为 `{("event", "plugin")}`；
  - 下层类型归位：`config.rs` 新增 `Via`/`Scope`/`LaunchBindings`（替换 `Tool` 上 3 个分散字段）；`store.rs` 定义 `GroupMounts`（供下层使用）；`runtime.rs` 定义 `SessionMountRecord`/`CommittedMount`/`PendingMount`/`MountReceipt`/`MountState`；`worktree.rs` 新增只读 `worktree_root()`（返回规范化 `--show-toplevel`）；
  - 在 `plugin/offer.rs` 封装统一资格判断（`for_role`/`reaches`/`targets`/`agent_tools`），新增可返回错误的只读 `read_registry_ro()`（不触发 `user::refresh` 或 `mend` 写盘），修复 `gateway` 与 `direct` 对 `McpEntry.targets` 不一致；保留 `plugin::safe()` 原名称与算法；
  - 彻底消除 `plugin → gateway` 与 `mount → gateway`：`Catalog` 携带 `gateway_enabled`，`mount::RELAY_SERVER = "aca"` 归 `mount`，relay 需求直接由 `Plan` 推导；`plugin/yours.rs` 返回变更结果由上层通知 gateway（批量中途失败也通知已落盘部分），明确 `Store` 与 `plugin` 绝不直接调 `gateway` 或 `mount`；`plugin/health.rs` 拆出 `plugin_problems()`，新增上层健康聚合函数合并 `gateway::health_problems()`；
  - 同步迁移全部调用方与适配器：`launch.rs:60-67`、`gateway/mod.rs`、5 个 MCP 适配器（`agent/{claude,codex,pi,omp,opencode}.rs`）、`plugin/{mod,service,timer,tools}.rs`、`adopt.rs:318`、`cli.rs:227,230,413-416`、`aca-tui/{plugins,bar,ui/run,mcp,gwpage}.rs`。
- 方式：delegate
- 验收：
  - `python3 scripts/deps.py --check` 输出 `aca-core: layers hold` 且 `PAIRS` 不含 `("gateway", "plugin")`；
  - 6 条负向检查均须**断言输出为空**（因 `deps.py --edge` 找到引用也返回 exit 0）：`--edge aca-core mount gateway`、`--edge aca-core plugin mount`、`--edge aca-core plugin gateway`、`--edge aca-core gateway session`、`--edge aca-core trash mount`、`--edge aca-core trash gateway`；
  - `cargo test --workspace` 全绿，单测覆盖 `direct` vs `gateway` `targets` 一致性、`resolve_mcps()` 无文件副作用、状态栏/插件页/CLI 不漏报停止重试的 gateway MCP、`yours` 部分失败仍触发通知。
- 边界：不改 SQLite 表结构；不改 `config.toml` 新能力表；不改 gateway 进程池内部逻辑。

## T1b. 跨 Backend 启动确认事务、独立状态文件与 Router 校验
- [x] 做什么：
  - 在 `crates/aca-core/src/runtime.rs` 实现独立版本化 `<state>/mounts/<session>.json`（`0600` 原子写，与 `Run` 物理隔离防旧版 `aca` 写回抹掉新字段），保存 `CommittedMount`（含持久化的 `run_gen`、`instance_token`、`backend_kind`、`backend_endpoint`、`MountReceipt` 产物引用）与 `PendingMount`（含 `attempt_id`、`pre_start_fields`），保留 `Run::mounts: String` 向后兼容，规定缺失/损坏回退 `Unknown` 并保守保护 GC；
  - 改造 `launch.rs`、`session.rs`（含 `relaunch()`）、`rex_run.rs`、`tern_run.rs`、`relay.rs`（**同时覆盖 L563 PTY 分支与 L535-548 无 PTY 分支——改 `cmd.status()` 为 `cmd.spawn()` + 确认回调 + wait**）及 `backend/{again,tmux,rex,tern}/mod.rs`：实现 `Prepared → Committed | RolledBack | PendingUnconfirmed | Ignored` 启动确认协议（区分 runner 就绪与 agent spawn、父进程有界等待与崩溃对账、按 `(attempt_id, run_gen, instance_token)` 条件提交/回滚且**完整恢复 `launch.rs:83-121` 全部预写字段**：`store.conv` 及 `Run` 的 `conv`/`convs`/`transcript`/`status`/`user_words`/`turn_via`/`bell_via`/`bell`/`router_input`/`opening_mail`/`tools_listed`/`shift`/`ask`/`ask_kind`/`ask_opts`/`ask_multi`/`ask_seq`/`error`/`error_kind`/`ps`/`compacting`/`bg`/`started_file`/`started_len`/`turn`/`done`/`peer`/`started`、不跨 `spawn()` 持锁、透传 `l.handoff` 到 Rex/Tern 恢复路径、保留 `e2e.rs:7272-7319` 15s 超时后仍发开场消息语义且不回滚已启动挂载）；
  - 修复 Codex `ACA_RUN_GEN` / `ACA_INSTANCE_TOKEN` 渲染时序：在渲染 `-c` fallback 前分配代次与随机 128-bit 令牌并补入 `ACA_BACKEND`；共享 `.mcp.json` 仅存变量名；
  - 升级 Claude router 校验（`launch.rs`）：检查物化 `aca.router` 目录、账号/角色工具集合（Desk vs Project）与 direct/relay 可达性，禁止普通用户全局/分组能力进入 router；验证两条 post-flush `note_listed()` 路径（`plugin/tools.rs` 与 `gateway/connect.rs`）校验 `(session, shift, run_gen)` 且不等待 shift 锁。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 单测/集成测试覆盖：新写 `<state>/mounts/<session>.json` → 旧版 `Run` 修改写回 → 新版重读零字段丢失；旧无侧车文件记录识别为 `Legacy`/`Unknown`；PTY 与无 PTY 分支 spawn 失败均完整回滚 `pending` 及 `launch.rs:83-121` 全部预写字段（含 `Run.conv`/`convs`/`transcript`/`status`/计数/`ask`/`ask_kind`/`ask_opts`/`ask_multi`/`ask_seq`/错误状态）且保留早到 hook 与原 `committed`；父进程超时 `PendingUnconfirmed` 迟到确认与存活对账；`--hold` / 活动会话无操作 `start` / `sandbox` / `fork` 启动矩阵；Codex 正常插件与 `-c` fallback 均携带 `ACA_RUN_GEN`/`ACA_INSTANCE_TOKEN`；Claude router 假阳性拒绝、迟到旧代 `note_listed` 忽略与 `e2e.rs:7272-7319` 保持通过。
- 边界：不修改 SQLite 与 gateway 进程池。

## T2a. 确定性三步配置求解、SQLite v7 迁移、回收站与锁内增量 `off`
- [x] 做什么：
  - 在 `crates/aca-core/src/config.rs` 与 `mount/catalog.rs` 解析 `[skills.<name>]` 与 `[mcps.<name>]`（`global: Option<bool>`、`scope: Option<Scope>`、`via`、`lazy`、`idle_minutes`、`agents` 复用 `reaches` 语法），实现确定性三步求解规则（资格 → 合法性 → 路由，零重叠零空洞；旧 `settings.servers` 关闭 gateway 时不自动直挂；旧 `gateway add/drop` 与 `import --apply` 遇显式配置冲突明确提示；**本任务首次接受用户 `scope = "project"`/`lazy = true` 时立即执行阶段安全拒绝/跳过并输出诊断，不等 T2b**），实现能力表局部容错不污染 `[accounts.*]`/`[tools.*]`；
  - 在 `crates/aca-core/src/gateway/mod.rs`（或公共层）提前提供锁内增量 `off/<session>.json` 读写接口并同步迁移既有 `A/cli.rs:627-632`，保留未知条目与统一规范名（消除 T2a 撤销与 T4a 的隐藏依赖）；
  - 修复 `crates/aca-tui/src/mcp.rs:296` `entry_of()` 为 stdio / HTTP 结构化白名单；
  - 在 `crates/aca-core/src/store.rs` 实施正式 **SQLite v7 迁移**（`BEGIN IMMEDIATE` + 事务内重检版本 + `groups.mounts` + 不可淘汰表 `v1_forbidden(session_id TEXT PRIMARY KEY)` 及 `forbid_v1`/`is_v1_forbidden` API 供 T5a 消费 + 兼容缺 `rex_session` 的 v6 旧库 + 固化 v3–v6 fixture + `GroupMounts` 损坏 JSON 拒绝覆盖）；事务化修复 `group_claim()` 并发竞争、增量/revision 挂载更新、`group_remove()` 精确 `/` 前缀边界；新增 `group_drop_checked()`（单写事务复验目标组与子树 revision 一致才删）与 `group_restore_atomic()`（单写事务原子建组+写 `mounts` + `restore_op_id` 幂等）；
  - 在 `crates/aca-core/src/trash.rs` 与 `crates/aca-tui/src/{groups,ops,undo,ui/jobs}.rs` 为 `C/trash.rs:248-269` 加跨进程文件锁，为 `GroupRec` 补齐向后兼容 `mounts`，实现 TUI 删除前 `pending` 写前快照（`purge()` 永不清理 `pending` 项）+ `group_drop_checked` 防并发丢绑定 + 对账，以及独立 `Undo::GroupMounts` / `Undo::SessionMcpOff`（消费锁内增量 `off` 接口，与原生 `Undo::Mcp` 隔离）；
  - **测试冲突说明**：向审阅方明确披露 `store.rs:1324,1715-1747` 与 `e2e.rs:7204,7223,7232` 断言 `VERSION == 6` 与 4/5 列与 v7 需求直接冲突，先固化历史 fixture 保留全部迁移覆盖，再更新版本与列数期待值为 v7（+1 列）；明确 `e2e.rs:7204` 为 `#[ignore]` 需 `ACA_V5_BIN` 单独运行。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 单测覆盖：三步规则全分支（含 `global=false+via=gateway`/`lazy=true`、`global=None` 非旧列表未绑定）、**用户 `scope = "project"`/`lazy = true` 在本阶段即被安全拒绝/跳过且带诊断**、`import --apply` 与显式配置冲突、坏能力项不破坏 `[accounts.*]`、`entry_of()` 白名单（含原生 HTTP 保留）、v3–v6→v7 迁移、双进程并发首次打开旧库、`group_claim()` 并发不串组、`group_remove()` 含 `_`/`%` 组名、TUI 并发新增绑定时 `group_drop_checked` 拒绝静默丢失、同事务建组+写绑定崩溃重试 vs 同名重建区分、`pending` 项不被 `purge()` 误删、新旧 `off` 增量写不丢未知项、新撤销绝不触碰 `.mcp.json`。
- 边界：暂不改 TUI `M` 页视图与新 CLI 命令。

## T2b. 完整 `resolve()`、用户 Direct 强制验权 `aca mcp exec` 与上层通知接口冻结
- [x] 做什么：
  - 在 `mount/resolve.rs` 接入「全局 + 精确分组绑定」求解与预解析的 `worktree_root()`（非仓库退回规范 `session.dir`，缺失/远端不退回 `HOME`），实现 Catalog 与物化阶段的重名/保留命名空间检测；
  - 在 `crates/aca/src/cli.rs` 与 `aca-core` 新增内部 stdio 包装入口 `aca mcp exec <name> --digest <spec_digest>`（`--digest` 必填）：**无条件要求有效 `ACA_SESSION_ID`/`ACA_RUN_GEN`/`ACA_INSTANCE_TOKEN`**（缺失、不匹配或已撤销一律拒绝，不跳过验权），重跑 `mount::resolve_mcps()` 确认当前账号/角色/分组及最终路由仍为 `Route::Direct` 且匹配 `--digest`，协议纯净 stdout、不泄漏密钥进 argv/缓存/日志；
  - 冻结上层变更结果与事件派发接口（供 T3 插件同步、T4a 绑定变更、T5a gateway `changed`/`revoke` 共享，防止 Store/plugin 反向调用与并发合入冲突）；保持 T2a 对用户 `scope = "project"` / `lazy = true` 的过渡拒绝策略。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 集成测试覆盖：配置用户 `[mcps.demo] via = "direct"` 并真实拉起 `aca mcp exec demo --digest <d>` 完成 stdio `initialize` + `tools/list` + `tools/call`（核验凭据未出现在 `ps`/argv/快照/日志）；**剥离 `ACA_SESSION_ID`/`ACA_RUN_GEN`/`ACA_INSTANCE_TOKEN` 任一环境变量或移组/解绑/撤销/配置变更后调用 `aca mcp exec` 均必须被拒绝**；重名冲突（含 `plugin::safe()` 碰撞与保留名 `tools`/`aca`/`mcp-`/`user-`）被显式拒绝。
- 边界：不提前改写 gateway 进程池；不开放 agy `--agy-skills on`。

## T3. 多 Harness Skills 投影、缓存原子化（含 GC 原语）与 T0b agy 全生命周期上线
- [x] 做什么：
  - 升级 `mount/cache.rs`：不可变版本目录 `<artifact>/v-<hash>/` + 原子发布指针、**Codex 保留 `CODEX_HOME/plugins/cache/aca` 根软链及 `<name>` 真实目录，仅切换 `<name>/local` 软链（首次迁移 `local → local.migrating.<nonce>` + 崩溃恢复与失败回滚，保留 `e2e.rs:2610-2620` 布局；稳态零空窗原子软链替换）**、遍历/复制软链越界与特殊文件拒绝、内容哈希校验、GC 租约保护 staging 与 pending receipt，并提前实现最小 `mount::gc_sweep(live_refs)` 清理原语（供本任务三方并发测试，T7 接入上层调度）；
  - `mount/claude.rs`：用户纯 `skills/` 合成 `<data_dir>/claude-plugins/user-<safe>/v-<hash>/` 经 `--plugin-dir` 挂载（保留同级 `scripts/`、`references/`、`resources/`）；
  - `mount/codex.rs` 与 `agent/codex.rs`：补齐**用户 `[skills.*]`** 合成插件（`user-<safe>`）+ `<name>/local` 原子软链 + `-c plugins.user-<safe>@aca.enabled=true` + `ours()` `user-` 识别 + 软链失败诊断；
  - `mount/skills.rs`、`agent/mod.rs`（升级 `carry()` 按已知值参数解析，防止含空格手写 `--skill` 参数被丢弃）、`agent/pi.rs`、`agent/omp.rs`：标准 skill 与方言转换后插件命令经 `<data_dir>/skill-links/` 受管路径注入 `--skill` / `--skill=`；`pi.rs` 与 `omp.rs` `live()` 接入 `_ours` 精确剥离 aca 注入路径，保留用户手写同源与含空格参数，验证 `--` 后不重放开场消息；
  - **T0b（agy 全生命周期上线）**：在 `mount/agy.rs` 实现 `sync_agy_global(&catalog)`（**严格正向全局过滤**：用户项仅允许 `global = true` 且 `agents` 为空或含无账号限定 `agy`；插件项必须同时满足 `role == ""`、`[agent.skills].for` 含 `agy`、`items.agy` 非空且 `plugins.toml` 的 `agents` 字段（经 `Want::reaches()` 求值）为空或正向允许无账号限定 `agy`；区分配置损坏保留旧文件 vs 合法空集写空清单 vs 桥接关闭），接入 T2b 冻结的上层插件变动事件、`aca plugin sync`、以及启动 `agy` 前指纹检查，并正式公开 `aca setup --agy-skills on|off`（含 `U/setup.rs` 交互项）。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 单测覆盖：Claude 与 Codex 用户 skills 目录布局/同级资源/多账号共存/禁用后 stale；Codex 保持 `cache/aca` 根软链及 `<name>` 真实目录、旧非空 `local` 目录首次迁移崩溃恢复/失败回滚/并发更新；`pi`/`omp` 启动 argv、手动调用限制保留（不支持时拒绝默认导出）、带空格与软链路径、`--skill v`/`--skill=v`/`--` 后位置参数与同源手写参数共存时的 `adopt` 剥离；启动+重建+`gc_sweep` 三方并发与软链越界拒绝；agy 拒绝用户或 `plugins.toml` 中 `agents = ["claude"]` / `agents = ["agy:work"]`、插件停用/删除后清单即时清空、坏配置保留旧文件；
  - 沙箱 `HOME` + `ACA_HOME` 实测 `aca setup --agy-skills on|off` 字节级 diff，并实机验证本机 `pi`/`omp` `--skill` 加载与手动调用限制。
- 边界：不接入 opencode skills；不接入 agy MCP；不向 omp 传整套 Claude `--plugin-dir`。

## T4a. 静态绑定管理（TUI 统一 `M` 页静态部分、原生子入口与静态 CLI）
- [x] 做什么：
  - 改造 `crates/aca-tui/src/ui/overlays.rs` 与 `acts.rs`：先判断真实分组行再走 `deck_target()`（排除普通 tmux 等虚拟组，处理空分组），放开 `pi`/`omp`/`opencode` 打开 `M` 页；
  - 升级 `crates/aca-tui/src/mcp.rs` 消费 `aca_core::mount` 统一接口（删除页面内重复 TOML 解析）：分组行 `M` 编辑 `groups.mounts`（MCP + Skills，插件项只读指路 `P`，接 `Undo::GroupMounts`）；会话行 `M` 展示静态挂载/外部启动/沙箱状态并调用 T2a 锁内增量 `off/<session>.json` 接口（接 `Undo::SessionMcpOff`）；将 Claude `.mcp.json` 编辑与 Codex 原生只读视图收拢至「原生项目配置」子入口（沿用 `Undo::Mcp`）；
  - 在 `crates/aca/src/cli.rs` 新增静态命令 `aca skill ls|bind|unbind`、`aca mcp ls|bind|unbind|on|off`、`aca show <id> --mounts`（承担 `A/cli.rs` 主分派集成，调用 T2b 冻结事件派发与 T2a 增量 `off` 接口）；
  - **测试冲突说明**：说明 `crates/aca-tui/src/ui/mod.rs:2399-2441` 入口已迁入「原生项目配置」子入口，迁移测试导航步骤并完整保留全部编辑与只读断言。
- 方式：delegate
- 验收：
  - `cargo test -p aca-tui -p aca` 全绿（含分组行/会话行 `M` 页、虚拟组排除、`pi`/`omp`/`opencode` 入口、原生子入口编辑与只读、并发 `off` 不丢未知项、CLI 静态命令测试）。
- 边界：不占用 `S` 快捷键，不复用历史 `aca mounts`；动态在线状态留待 T4b。

## T5a. Gateway 版本化身份协议、四类连接、最小撤销与基础复核
- [x] 做什么：
  - 在 `crates/aca-core/src/gateway/{connect,serve,mod}.rs` 实现版本化 v2 hello（含 `session`、`run_gen`、`instance_token`、`backend`、`backend_endpoint`、`router_shift`）与新版 `connect` 对旧版常驻 gateway 的握手版本校验及受控处理；
  - 实现基于 `Store` 精确 ID 查询 + `<state>/mounts/<session>.json`（同时准入 `committed` 与活跃 `pending` 令牌）+ **SQLite 不可淘汰的 `v1_forbidden` 禁入标记**（与活跃撤销表）的 `SessionContext`，落实四类连接策略（保留 `e2e.rs:2732` sessionless；v1 仅对无 v2 令牌且未入 `v1_forbidden` 的会话放行，侧车缺失/损坏绝不降级放行；任一会话进入 v2 或 `release` 即永久写入 `v1_forbidden` 拒绝 v1 重连；非空失效会话严禁退化为 sessionless 或回退 `HOME`）；
  - 在 `serve.rs` 提前落地**基础每次 `tools/call` 身份/授权/路由复核**（修复 `serve.rs:290` 绕过 `seen_by()`）与**最小执行中调用撤销取消**（供 `release()`/撤销立即可用，为 T5b 开放 `project` 与完整取消表铺路）；
  - 实现 `release()` 删除状态前捕获旧身份写入不可淘汰 `v1_forbidden` 与撤销表并发 `gateway::revoke`、`gone()` 锁内同步最后连接计数与实例释放；接入 T2b 冻结的上层事件派发，在 `session::place()`（覆盖 CLI `move_all()` 与 `move_to()`）与分组改名/删除/绑定/router 变更的 DB 提交边界发射轻量幂等 `changed` / `revoke`（gateway 未跑则忽略不拉起）；
  - **测试冲突说明**：`e2e.rs:2805,2821-2822` 与 `e2e.rs:4396,4489-4490` 中的 `router` 均为已实际启动的会话，在新契约下持有 v2 令牌并永久进入 `v1_forbidden`，在说明冲突后将其 `GwConn` 升级为传递真实 v2 身份（保留全部原有工具与 router 断言不变）；同一测试（`e2e.rs:4390,4392,4489-4497`）中以 `--hold` 创建且未启动的 `desk` 与 `worker` 按 v1 兼容规则原样保留通过，并额外补测已启动会话用旧 v1 重连被拒的反例。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿（`e2e.rs:2732`、`e2e.rs:3004` 及未启动的 `desk`/`worker` 原样通过，`e2e.rs:2821-2822` 与已启动的 `e2e.rs:4489-4490` `router` 使用真实 v2 身份通过）；
  - 集成测试覆盖：新旧握手兼容、真实 v2 客户端连接与 `pending` 期间准入、sessionless 无 router/分组越权、失效会话与侧车缺失时拒绝降级、v2 会话或 `release → adopt` 同名会话永久拒绝旧 v1/旧 token 连接复用、撤销立即中止执行中调用、`aca move`（`move_all`）与 Rex regroup 失败后仍广播变更、移组/禁用工具后旧调用被拒、归档保留 `off` 且解归档不误撤新连接。
- 边界：暂不开放 `project` 进程池与 `lazy` schema 缓存。

## T5b. Gateway 多路复用核心加固：`project` 进程池、环境清洗、按代无阻塞并发与进程内 `PluginTools`
- [x] 做什么：
  - 在 `crates/aca-core/src/gateway/pool.rs` 升级 `InstanceKey { server_id, scope: Shared | Project(PathBuf) | Session { id, run_gen, instance_token }, spec_digest }`，启用 `scope = "project"`（解除 T0a/T2a 过渡禁用），按 `worktree_root()` 复用进程并设相同规范根为 `cwd` 与 `roots/list`；**同步前移排队及 `ensure()`/`refresh_one()` 完成后的派发前身份/授权/路由二次复核**，确保开放 `project` 当天即完整防护；
  - 落实四层 `env_clear()` 与 `cwd` 契约，解耦插件 `exec_mcp()` 资源目录（`ACA_PLUGIN_DIR`）与工作目录，禁止配置伪造保留 `ACA_*` 变量；
  - 新增 `crates/aca-core/src/gateway/executor.rs` 将内置 `PluginTools` 迁为进程内有界线程池（全局/每会话上限 + 短命令预留槽 + 进程组取消），注入带连接端点的 `BackendHandle`（不安全操作回退子进程，禁止改全局 env），保留 `_meta`/router 参数清理/输入抓取/使用记录，新增跨进程 `plugins.json` 读改写锁、`first_party::refresh_one()` 后二次验权与唯一临时名 `paths::write_as()`；保留独立 `aca plugin tools`；
  - 重构 `gateway/down.rs` 为按代 `DownGen` 原子切换，将下游 `stdin` 升级为独立有界写入队列 + 写入超时（消除阻塞写卡死关闭流程，超时/关闭走有界 `SIGTERM → 等待 → SIGKILL → wait` 并为所有 waiter 提供唯一终结结果），完善 `(conn_id, req_id)` 独立 in-flight 取消表（读循环不阻塞于 `ensure()`/执行）、每客户端有界出站队列（满则断开清理慢客户端，不丢回包）、跨实例并发启动上限与排队超时、日志脱敏与输出体限流。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 并发与隔离测试（可控阻塞进程 + 可捕获通知的测试客户端，显式确认 `tmux` 可用而非静默跳过）：同工作树 2 会话共享 1 份 `project` 进程且不同 worktree 独立、排队/`ensure()`/`refresh_one()` 后派发前二次复核拒绝失效调用、插件 `project` MCP 保持工作树 `cwd`、非系统 PATH 与双 `ACA_HOME`、双不同 tmux socket 隔离、并发刷新两插件不损 `plugins.json`、长耗时 `PluginTools` 不阻塞其他会话短调用、下游 stdin 阻塞写超时触发清理且 waiter 唯一终结、慢客户端断连不拖死其他连接、等待 `ensure()` 期间取消生效、换代旧 reader 不清理新代状态。
- 边界：暂不实现 `lazy` schema 缓存与空闲回收；不引入 `tokio`。

## T6. Gateway 省资源闭环：`lazy` Schema 缓存、协议漂移失效、三档空闲回收与交付确认视图
- [x] 做什么：
  - 在 `crates/aca-core/src/gateway/schema.rs` 拆分 `ProcessState`、`SchemaState` 与独立 `SchemaCacheKey`（含真实插件命令/版本/设置摘要、环境摘要、**`project` 与 `session` 有效规范 `cwd`**、稳定上下文摘要、协商协议版本、格式版本、TTL 与损坏恢复，不含 `run_gen`，密钥哈希不入明文，`<state>/gateway/schemas/` `0600` 原子发布，分页上限与重复 `nextCursor` 防死循环，拒绝缓存错误/残缺列表）；
  - 升级 `serve.rs` `list()` 与 `call()`：解除 T0a/T2a 对 `lazy = true` 的过渡禁用；`lazy = true` 命中有效缓存时 `tools/list` 零冷启动；Schema 合并阶段检查工具重名冲突；在 T5b 派发前复核基础上叠加 `ToolRoute` schema 摘要与**协商 MCP `protocolVersion` 核验（协议版本漂移立即使旧缓存失效、按新版本刷新缓存、发 `list_changed` 并拒绝旧调用）**；漂移即拒旧调用、更新缓存、发 `list_changed` 并返回含 `aca restart <id>` 的错误；
  - 实现带 `in_flight_leases` 与 `attached_conns` 的三档单下游空闲回收及与**全局可配置 `idle_minutes` 的明确优先级**（仅首次发现与真实 `tools/call` 续命；活跃调用期绝不误杀；全局 idle 到期优先清理无引用下游并退出；有界 `SIGTERM→等待→SIGKILL→wait`）；
  - 在 `gateway/connect.rs` 与 `serve.rs` 增加 post-flush 交付确认 `aca_listed_ack`，完善 `ClientView`（区分 `delivered_digest` / `sent_digest` / `current_digest`）与三态刷新/重启通知契约（`mount::stale()`、在线等待刷新、Codex 等不可刷新/持续旧调用/断线 relay 明确标「需重启会话」）。
- 方式：delegate
- 验收：
  - `cargo test --workspace` 全绿；
  - 测试覆盖（可控时钟 + 可控下游）：热缓存 `tools/list` 零下游启动、`tools/call` 单下游按需拉起、不同目录两 `session` 下游不误共享 schema 缓存、**协商 `protocolVersion` 漂移使旧缓存失效并拒绝旧调用**、`Ready` 态漂移 / 客户端 A 重启后客户端 B 旧调用拒绝、不自动转发同名替换实现、`tools/list`/`ping` 不续命、长调用期间不被空闲回收、空闲到期单下游退出而 gateway 存活、无关联会话保温到期回收、**新增自然超时退出测试验证全局 `idle_minutes`（含 1m 优先于 2m 无引用保温且不杀活跃调用）**、`aca_listed_ack` 未确认前不清除「等待工具刷新」、Codex 不可刷新提示「需重启会话」且调用报错含 `aca restart <id>`。
- 边界：不引入元工具模式；`lazy` 默认 `false`。

## T4b. 动态管理视图、多实例 CLI 操作与完整帮助/补全
- [x] 做什么：
  - 升级 `U/mcp.rs` 与 `U/gwpage.rs`（删除剩余重复 TOML 解析）：接入 `ClientView`（已确认交付态）与三态通知，展示 `已缓存 · 尚未启动`、`等待工具刷新`、`需重启会话`、`共享中 · N 连接` 与多实例列表及单实例操作；
  - 在 `crates/aca-tui/src/setup.rs` 补齐 Codex 软链状态行；
  - 在 `crates/aca/src/cli.rs` 补齐 `aca skill sync` 与动态命令 `aca mcp status|restart|log|stop`（支持 `--session <id>` / `--project <path>` / `--all` 与稳定实例 ID），并确保 `aca show <id> --mounts` 及所有变更命令输出受影响需重启会话提示，保留 `aca plugin gateway ...` 全部兼容；
  - 更新 `crates/aca/src/help.rs`（重排总览并通过现有 62 行上限测试，补全中英文子命令帮助，含 `--agy-skills`）与 `crates/aca/src/complete.rs` 补全项。
- 方式：delegate
- 验收：
  - `cargo test -p aca-tui -p aca` 全绿（含帮助 62 行上限测试、补全测试、多实例 CLI 选择器测试、`aca show --mounts` 及所有变更命令的 Codex 重启提示测试）；
  - 本地沙箱实跑 `aca skill ls`、`aca mcp ls`、`aca mcp status`、`aca show <id> --mounts` 核验中英文输出。
- 边界：不破坏既有 `aca plugin gateway` 命令与脚本兼容性。

## T7. 上层调度磁盘 GC、旧版互操作核验、文档与 12 会话可复现基准验收
- [x] 做什么：
  - 在上层维护调度器实现持久化节流（`<state>/gc.stamp` 每日最多一次 + 跨进程互斥锁，覆盖 TUI 与纯 CLI 路径），分别调用 T3 落地的 `mount::gc_sweep(live_refs)` 与 `gateway::gc(live_keys)`（保持无非法模块边）：受 GC 租约保护，保留当前计划、运行中/暂存 `SessionMountRecord` 产物引用（含 `Unknown` 保守策略）与 agy 索引引用，清理超 30 天未引用缓存、失败暂存目录与过期 schema；确认 `session::remove()` 与 `session::release()` 立即删 `off/<session>.json` 而归档保留；
  - 更新文档：`docs/configuration.md`、`docs/plugins.md`、`docs/plugins.zh-CN.md`（逐项记录 `[skills.*]`/`[mcps.*]`、三步规则、`api = 1` 附加 manifest、`SCHEMA = 2`、SQLite v7 迁移、多客户端刷新/Codex 重启、agy `setup` 撤销与回滚手册）；
  - 运行可复现多会话资源基准验收并记录至本地 `doc/spec/skills-mcp-mounts/verify.md`：
    - **固定测试夹具与负载**：在 `crates/aca/tests/` 新增确定性测试 stdio MCP 辅助程序（固定 10 个静态工具、单次 `tools/call` 固定 50ms、启动时写入并常驻固定 `16 MiB` 已触页内存块以提供稳定可比 RSS 基线）；12 个会话分布在 3 个独立 git worktree（每组 4 个会话），全部启用该测试 MCP，使用同步屏障并发触发首次发现以验证 single-flight；
    - **冷暖初始化与采样步骤**：Phase A 冷启动（清空 `<state>/gateway/schemas/` → 12 会话屏障并发 `tools/list` 建缓存）；Phase B 热缓存（`aca mcp stop --all` 停止所有下游 → 12 会话屏障并发 `tools/list` 验证 0 新启动 → 仅向 worktree-1 发起 `tools/call` 验证仅拉起 1 份）；在屏障完成后及空闲到期后分别用 `ps -o pid,ppid,rss,comm` 采样，分项统计 gateway 本体、relay、真实下游 MCP 与插件命令的进程数与 RSS：

| 场景 | 预期下游 MCP 进程数 |
|---|---:|
| `direct`（`aca mcp exec`） | 12 |
| `gateway` · `scope = "session"` | 12 |
| `gateway` · `scope = "project"` | 3 |
| `gateway` · `scope = "shared"` | 1 |
| `lazy = true` 热缓存，12 会话并发 `tools/list` | 0（零新启动） |
| `lazy = true` 热缓存，仅 1 个 worktree 首次 `tools/call` | 1 |
| `shared`/`project` 调用完成并超 `idle_minutes` | 按策略回收到 0 |
| `session`（默认 `idle_minutes = 0`）保持连接 → 断开/`stop`/`revoke` | 保持存活 → 断连/撤销后回收到 0 |

- 方式：delegate
- 验收：
  - `cargo test --workspace`、`python3 scripts/deps.py --check` 及全部 6 条负向 `--edge` 空输出断言全绿；**显式确认本机 `tmux` 可用（禁止 `e2e.rs:65-69` 提前返回伪装通过）**并记录 E2E 实际执行测试数；
  - 若提供旧二进制，运行 `ACA_V5_BIN=<path> cargo test -p aca --test e2e -- --ignored` 并核验实际执行通过（无 `ACA_V5_BIN` 或缺 `tmux` 时在报告中明确列为未执行项，绝不假报通过）；
  - 单测覆盖：GC 不误删在用/暂存/`Unknown`/agy 引用副本与归档 `off` 文件、超 30 天未引用精确回收、崩溃恢复与旧 `Run`/旧 `plugins.json` 互操作；
  - `doc/spec/skills-mcp-mounts/verify.md` 完整记录 12 会话 × 3 worktree 基准（含冷暖初始化、single-flight 屏障验证及分项进程数/RSS 数据）。
- 边界：只清理 `<data_dir>` / `<state>` 下 aca 自有文件，绝不触碰用户目录或 harness 原生缓存。
