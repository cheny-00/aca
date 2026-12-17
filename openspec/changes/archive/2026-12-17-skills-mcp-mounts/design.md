# 会话能力挂载与 MCP 多路复用 — 设计

## 事实来源

### 代码事实（已逐行核实）
- **插件目标、清单与注册表**：`crates/aca-core/src/plugin/manifest.rs:63-65,256-287,348-358,832-868,912-914`（`AGENTS = &["claude", "codex"]`、`MCP_AGENTS`、同时支持 `[agent].dir` 与旧 `[agents.<agent>].plugin_dir`）；`crates/aca-core/src/plugin/mod.rs:75-171,207,266-267,375,987-1017,1605`（`SCHEMA = 1`、`Entry.rest` 仅在顶层、`McpEntry` 无 `rest`、`registry()` 隐式触发 `user::refresh` 与 `mend`、`exec_mcp()` 强制切 cwd 到插件目录）；`crates/aca-core/src/plugin/first_party.rs:178-180`；`docs/plugins.md:552-571`（`api = 1` 仅允许附加可选字段，不重释旧字段）。
- **模块依赖现状**：`scripts/deps.py:18-40`；实跑 `python3 scripts/deps.py --edge aca-core plugin gateway` 确认 9 处引用（`plugin/health.rs:88,155,158`、`plugin/mount.rs:72,106,107,164`、`plugin/yours.rs:77-78`），`--edge aca-core gateway plugin` 确认 10 处引用（`gateway/connect.rs:38`、`gateway/mod.rs:39,53,120,139,154,200,202,207`、`gateway/serve.rs:267`）；当前无 `agent → plugin` 或 `gateway → session` 边。
- **挂载、启动事务与 Router**：`crates/aca-core/src/plugin/mount.rs:45-184,233-275,356-440`（`mcp: Vec<(String, Vec<String>)>` 写死 `aca` 二进制、`rebuilt()` 两次 rename 存空窗、`command_as_skill()` 丢弃 `disable-model-invocation`）；`crates/aca-core/src/launch.rs:28-135`（`plan` 与 `signature` 双重遍历、router 仅检 `!dirs.is_empty()` 与 `name == "aca"`、spawn 前写 `Run::mounts`）；`crates/aca-core/src/session.rs:605-755,1524-1666`（`rollback_start` 要求整份 `r == prepared`、`relaunch()` 在返回命令前已调 `started()`、`release()` 删除 runtime 文件、`move_all()` 经 `place()` 绕过 `move_to()`）；`crates/aca-core/src/rex_run.rs:117-155`、`tern_run.rs:193-239`、`relay.rs:563-566`（真正 `cmd.spawn()` 在 `relay.rs` 且恢复路径丢弃 `l.handoff`）；`crates/aca-core/src/runtime.rs:146-148,563-568`（`Run::mounts: String`）；`crates/aca-core/src/agent/codex.rs:77-110` 与 `crates/aca-harness/src/codex/launch.rs:96-104`（`-c` fallback 在 `prepare_start` 前渲染且缺 `ACA_BACKEND`）。
- **插件工具与 Router 确认**：`crates/aca-core/src/plugin/tools.rs:27-70,139-255,317-355`（单命令执行超时 280s 另加终止宽限与输出回收；direct 与 `gateway/connect.rs:31-42` 各有一条 flush 后 `note_listed()` 确认路径）；`crates/aca-core/src/backend/mod.rs:530-546`（进程级 `OnceLock`）；`crates/aca-core/src/paths.rs:31-51,175`（`write_as` 临时文件仅含 PID）。
- **Gateway 现状与缺陷**：`crates/aca-core/src/gateway/mod.rs:119-288`（`idle_minutes` 可配置默认 10m、E2E 置 1m；`catalog/available` 漏检 `McpEntry.targets`）；`crates/aca-core/src/gateway/serve.rs:38-48,112-175,252-311,371-384`（无版本 hello、`session_dir` 查不到退回 `HOME`、`serve.rs:290` 跳过 `seen_by()` 复核、`gone()` 释放 clients 锁后删下游、`Client::send` 锁写 socket、`list()` 并行拉起所有可见下游）；`crates/aca-core/src/gateway/connect.rs:18-91`（`proc::detach()` 继承首个会话完整环境）；`crates/aca-core/src/gateway/down.rs:26-31,119-160,204-348`（`start()` 仅删 `ACA_SESSION_ID`、先装 stdin/child 再增 `generation`、`pending.drain()` 在 `generation` 判定外、`progress` 未清理、`stop_child()` 无 KILL 期限）。
- **存储、回收站、工作树与接管**：`crates/aca-core/src/store.rs:42-49,154-160,208,276-328,466-633,1715-1747`（`VERSION = 6`，SQLite 列名 `sort_order` / Rust 字段 `order`，`group_claim()` 存在并发认领竞争，`group_remove()` 用 `LIKE`，现有测试断言版本 6 及 4/5 列）；`crates/aca-core/src/trash.rs:70-84,295-306`（`purge()` 为机会式而非定时）；`crates/aca-tui/src/groups.rs:172-230`、`ui/jobs.rs:205-223`、`ops.rs:509-562`、`undo.rs:17-32`（TUI 删除先 `group_drop` 后 `trash.add`，`Undo::Mcp` 修改 `.mcp.json` 与 `.git/info/exclude`）；`crates/aca-core/src/worktree.rs:26-46`（私有 `repo()` 返回 `(main, common, rel)` 而非 `--show-toplevel`）；`crates/aca-core/src/adopt.rs:318,439`（318 传入路径判断回调，439 为应用阶段）；`crates/aca-core/src/agent/{pi,omp,codex}.rs`（`pi`/`omp` 的 `live()` 当前忽略 `_ours`）。
- **TUI、Setup、CLI 与插件文案**：`crates/aca-tui/src/ui/overlays.rs:8-34`（先 `deck_target()` 且限 Claude/Codex）；`crates/aca-tui/src/mcp.rs:76-80,218,273-300`（重复解析 TOML 在 273-280、`entry_of` 在 296）；`crates/aca-tui/src/gwpage.rs:63-67,113,275-298`；`crates/aca-tui/src/setup.rs:142-232,608-678`（`aca setup` 由 `aca-tui` 实现、`Env::keep()` 普通写入忽略错误、固定临时名）；`crates/aca/src/{cli.rs:1574,1772,2055,help.rs:1403-1419,2196-2207,complete.rs:637-685}`（帮助总览有 62 行测试上限）；`plugins/delegate/claude/commands/delegate.md:1-59`（已含 `$ACA_SESSION_ID`、`ask_question`、`Antigravity async run_command` 及非 ACA 会话仅规划说明）；`crates/aca/tests/e2e.rs:2732,3004-3051,7204-7212`、`crates/aca-tui/src/ui/mod.rs:2399-2441`。
- **外部与本机核实**：`docs/agy.md:73-90` 记录 `--add-dir` 主目录接管现象（L85 注明按字母排序属推断）；Google Antigravity 官方发现文档确认 `~/.gemini/config/skills.json` 的 `inherits` 为对象数组 `[{"path": "..."}]`（可选 `include_only`/`exclude`），个人级发现对全部项目生效；本机 `agy 1.5.31` 实测 MCP schema 磁盘缓存位于 `<appDataDir>/mcp/<serverName>/<toolName>.json`；本机 `pi`/`omp` 命令行支持 `--skill` / `--skill=`（重复参数与手动调用限制需在 T3 实机验证）。

### 反证审查记录
- **第 1 轮独立只读反证审查（Codex `gpt-6.3-astra` · `xhigh`）**：报告存本地 `doc/spec/skills-mcp-mounts/counter-evidence-review.md`（gitignored），初版判定 **No-Go**（13 Blocker / 24 High / 29 Medium），据此重构六大契约与任务 DAG。
- **第 2 轮独立只读反证复审（Codex `gpt-6.3-astra` · `xhigh`）**：报告存本地 `doc/spec/skills-mcp-mounts/review-r2.md`（gitignored），确认架构方向与 DAG 主干成立且无新增非法依赖边，指出 4 项残留 Blocker（`B-R1`–`B-R4`）、9 项 High（`H-R1`–`H-R9`）、4 项 Medium、6 处 DAG 前后置微调与 3 处可复现性缺口。
- **第 3–5 轮独立只读反证终审（Codex `gpt-6.3-astra` · `xhigh`）**：报告存本地 `doc/spec/skills-mcp-mounts/review-r{3,4,5}.md`（gitignored）。逐轮闭环全部 9 处微调与 3 处源码核对项（含区分 `e2e.rs:4489-4497` 中未启动的 `--hold` 会话 `desk`/`worker` 走 v1 兼容与已于 L4396 启动的 `router` 及 `e2e.rs:2805,2821-2822` 走真实 v2 身份；补全 `launch.rs` 回滚字段 `Run.conv` 与 `clear_ask()` 全部 5 字段；明确 `plugins.toml` 键名 `agents` 与 `Want::reaches()` 方法），全部结构性 Blocker / High / Medium 均已闭合。

---

## 现状

1. **挂载链路**：`launch::launch()`（`launch.rs:60-70`）调用 `plugin::mount::plan()`，产出 `Mounts { dirs, mcp, codex_plugins }` 写入 `config::Tool` 的三个 `#[serde(skip)]` 字段（`config.rs:123,126,129`），再由 `agent/<tool>.rs` 各自渲染命令行/环境变量。
2. **MCP 路由**：开启 `aca.gateway` 后，非强制 direct 的插件 MCP 与 `plugins.toml` `aca.gateway.settings.servers` 中的用户 `[mcps.*]` 统一经单个 `aca` stdio relay（`aca plugin gateway connect`）连到按需拉起、无连接自动退出的 `aca plugin gateway serve`；强制 direct 的插件仍直挂，没有任何 gateway offer 时不挂 relay。
3. **Skills 现状**：仅支持来自 `aca-plugin.toml` `[agent].dir` 或旧 `[agents.<agent>].plugin_dir` 的插件目录，只投向 Claude（`--plugin-dir`）与 Codex（`CODEX_HOME/plugins/cache/aca` 软链 + `-c plugins.<p>@aca.enabled=true`）；无用户独立 skills 抽象，未覆盖 `pi`、`omp`、`agy`。
4. **分组与项目**：项目分组登记在 SQLite `groups` 表（`path`、`sort_order`、`default_path`、`router`、`rex_session`），CLI（直接删除上移）和 TUI（归档 + 删除 + 回收站撤销）各自维护分组生命周期。

---

## 约束

1. **分层硬约束**：必须通过 `scripts/deps.py --check` 且满足本变更全部禁止边（见 §1）；`aca-core` 下层绝不引用上层；本变更要求 `aca-harness` 新增/迁入的格式渲染与转换函数全部为纯函数无 IO，不依赖 `Store`、`Config`、`Run` 或插件注册表（单独验证）。
2. **低侵入与不违背厂商语义**：
   - 默认绝不修改用户项目仓库（不自动写 `.mcp.json`）；
   - 绝不在普通 `aca new` 时静默改写 `~/.gemini/config/`；agy 桥接仅由 `aca setup` 显式执行且支持无损还原；
   - 不替厂商重造审批/权限模型，审批、模型自动调用与沙箱边界交还 harness 自身。
3. **零常驻守护进程**：不新增后台 watcher / GC / 同步 daemon；gateway 维持按需拉起、按可配置 `idle_minutes` 无连接自退。
4. **向后兼容**：
   - 保持 `e2e.rs:2732`（sessionless `connect`）与 `e2e.rs:3004`（`gateway import --apply` / `drop`）测试契约；
   - 保持 `aca plugin gateway ...` 与内部协议入口（`serve` / `connect` / `plugin tools` / `plugin mcp`）及存量 `config.toml` / `plugins.toml` 行为；
   - `aca-core` 保持纯 Rust 同步线程，不引入 `tokio`。
5. **安全与规范**：密钥绝不进入 argv、共享缓存文件名、快照或明文日志；缓存、schema 与恢复记录使用 `0600` 私有权限；按 `AGENTS.md` 代码注释与 commit message 用英文，界面文案中英两份（`t!` / `tr!`）。

---

## 方案

### 1. 模块划分、下层类型归属与依赖拓扑

在 `crates/aca-core/src/` 新增顶层模块 `mount/`，纳入 `scripts/deps.py` 的 `plugins` 层：

```python
("plugins", ["event", "plugin", "mount", "gateway"]),
PAIRS = {("event", "plugin")}
```

单向依赖链：`launch / session / adopt` → `gateway` → `mount` → `plugin` → `config / store / runtime / agent / worktree` → `aca-harness`。

#### 禁止依赖边（除 `deps.py --check` 外的负向验收）

| 禁止边 | 保障方式 |
|---|---|
| `mount → gateway` | `Catalog.gateway_enabled` 由只读插件注册表中 `aca.gateway` 是否启用得出；relay 名称常量 `mount::RELAY_SERVER = "aca"` 归 `mount`；是否需要 relay 直接由本次 `Plan` 导出（存在 `Route::Gateway` 的 MCP 或非空 `Plan.tools`）；`mount` 绝不导入 `gateway` |
| `plugin → gateway` & `plugin → mount` | `plugin/mount.rs` 迁入 `mount/`；`plugin::safe()` 保留在 `plugin` 且算法不变；`plugin/yours.rs` 返回变更结果由上层通知 gateway；`plugin/health.rs` 拆为 `plugin::health::plugin_problems()`（不含 gateway）+ `gateway::health_problems()`，由上层聚合函数合并供 CLI、状态栏（`U/bar.rs`）与插件页（`U/plugins.rs`）消费 |
| `gateway → session` | gateway 仅通过 `Store`、`runtime`、`worktree`、`mount::resolve_mcps()` 与下层接口构建 `SessionContext`，绝不依赖 `session` |
| `store/config/runtime/agent → mount` | 下层持久化/配置类型归位各自所属下层（见下表）；`agent` 的 `adopt` 路径归属通过既有 `_ours: &dyn Fn(&str) -> bool` 回调传入 |
| `trash → mount` / `trash → gateway` / `mount → gateway` | 上层维护调度函数（`session`/`boot`/CLI/TUI）分别调用 `mount::gc(live_refs)` 与 `gateway::gc(live_keys)`，禁止模块间交叉触发；**通知边界同理**：`Store` 与 `plugin` 只返回结构化变更结果，绝不直接调用 `gateway` 或 `mount::sync_agy_global()`，统一由上层消费变更并派发通知 |

#### 类型归属与核心数据结构

| 模块（层） | 归属类型 | 说明 |
|---|---|---|
| `config` | `Via`（`Auto`/`Gateway`/`Direct`）、`Scope`（`Shared`/`Project`/`Session`）、`SkillConfig`、`McpConfig`、`LaunchBindings` | `LaunchBindings { plugin_dirs, skill_dirs, mcp: Vec<(String, Vec<String>)>, codex_plugins }` 挂在 `config::Tool`（`#[serde(skip)]`），替代原 3 个零散字段 |
| `store` | `GroupMounts { skills: BTreeSet<String>, mcps: BTreeSet<String> }`（带 `#[serde(default)]`） | SQLite `groups.mounts` 持久化结构 |
| `runtime` | `MountReceipt`、`MountState`、`CommittedMount`、`PendingMount`、`SessionMountRecord` | 独立版本化状态文件 `<state>/mounts/<session>.json` 承载（防止旧版无 `rest` 的 `Run` 写回抹掉新字段），`Run::mounts: String` 保持旧格式兼容，不反向引用 `mount` |
| `worktree` | `worktree_root(dir: &Path) -> Result<PathBuf, WorktreeErr>` | 只读下层 API，封装 `git rev-parse --show-toplevel` 与规范化，在构造 `ResolveCtx` 时完成 IO |
| `plugin` | `plugin::safe()`、`plugin::offer`（`for_role`/`reaches`/`targets`/`agent_tools`）、`read_registry_ro()`（可返回错误、绝不写盘） | 统一插件资格判断，修复 `gateway` 与 `direct` 对 `McpEntry.targets` 不一致 |
| `mount` | `Catalog`、`ResolveCtx`、`Plan`、`ResolvedMcp`、`SkillSource`、`mount::resolve()`、`mount::resolve_mcps()`、`mount::owns_path()`、`mount::stale()`、`mount::sync_agy_global()` | `resolve()` / `resolve_mcps()` 纯函数无 IO；`resolve_mcps()` 绝不扫描/物化 skills 或同步 agy |
| `launch` | `LaunchPlan { launch: agent::Launch, receipt: MountReceipt, notes: Vec<Diagnostic> }` | 包装 `agent::Launch` 而非在 `agent` 内引用 `mount` |
| `aca-harness` | `command_as_skill(src, dialect)`、`.claude-plugin/plugin.json` / `.codex-plugin/plugin.json` / `.mcp.json` / `agy-skills.json` 渲染 | 纯函数无 IO |

- **T1a 同步迁移调用方清单**：`launch.rs:60-67`、`gateway/mod.rs`、全部 5 个 MCP 适配器（`agent/{claude,codex,pi,omp,opencode}.rs`）、`plugin/{mod,service,timer,tools}.rs`、`adopt.rs:318`、`cli.rs:227,230,413-416`、`aca-tui/{plugins,bar,ui/run,mcp,gwpage}.rs`；批量工具授权（`yours`）中途失败时，已落盘部分仍返回变更标记并触发上层通知。

---

### 2. 配置真值表、Manifest API 契约与用户 Direct 执行

#### `config.toml` 能力定义与容错

```toml
[skills.engineering]
path = "~/dotfiles/skills/engineering"
global = true              # 默认 false（仅入目录，按项目绑定）
# agents = ["claude", "codex", "pi", "omp", "agy"]  # 可选，语法同 plugin/decl.rs reaches（工具名、tool:account、kind）

[mcps.github]
command = "github-mcp"
args = []
env = {}
via = "auto"               # auto(默认) | gateway | direct
scope = "shared"           # 保留 Option<Scope>：未显式指定 vs 显式 shared | project | session
lazy = false               # 默认 false；true 时命中 schema 缓存则 tools/list 零冷启动
# idle_minutes = 10        # 可选；默认按 scope：shared=10, project=5, session=0(不自动回收)
global = true              # Option<bool>：未写时可继承旧 settings.servers 语义
# agents = [...]           # 可选；非法条目仅产生诊断，不覆盖其他能力
```

- **解析与错误隔离**：新增可返回错误的只读加载 API（区分文件缺失、语法损坏与合法空集）；`[skills.*]` 与 `[mcps.*]` 采用局部解析隔离，单个坏配置项记录诊断并跳过（且禁止触发 agy 自动覆盖发布），**绝不导致整份 `config.toml` 回退默认值而误伤 `[accounts.*]` 或 `[tools.*]`**。
- **原生 `.mcp.json` 导出白名单（`U/mcp.rs:296` `entry_of()`）**：按 transport 结构化导出：stdio 仅导出 `type`、`command`、`args`、`env`、`cwd`；HTTP/SSE 仅导出 `type`、`url`、`headers`。原生 HTTP 在原生 `.mcp.json` 子入口保持可编辑，gateway 仅接管 stdio 并跳过 HTTP（保留 `e2e.rs:3004` 契约）。

#### 确定性三步求解规则（用户 `[mcps.<name>]`，无歧义、无空洞）

1. **Step 1 · 资格判断（是否被选中）**：
   - `global == Some(false)` 且未绑定当前 `group.mounts.mcps` → **未选中（STOP，永不挂载，不受 `via`/`lazy`/`scope`/`settings.servers` 影响）**；
   - `global == Some(true)` 或已绑定当前 `group.mounts.mcps` → **选中（`source = Explicit`）**；
   - `global == None` 且未绑定当前 `group.mounts.mcps`：
     - 属于旧 `aca.gateway.settings.servers` → **选中（`source = LegacyGatewayOnly`）**；
     - 否则 → **未选中（STOP）**。
2. **Step 2 · 配置合法性与作用域校验**：
   - 校验 `agents`（`reaches` 语法）、router 排除（普通用户 MCP 绝不投向 router）与 stdio 传输（HTTP 跳过管理挂载并给出原生提示）；
   - `via == Direct` 且（`lazy == true` 或 `scope == Some(Project)`）→ **配置互斥，拒绝/跳过 + 诊断（STOP）**；
   - `source == LegacyGatewayOnly` 且 `via == Direct` → **配置冲突（旧 `servers` 列表仅归 gateway），跳过 + 诊断（STOP）**。
3. **Step 3 · 路由选择**：
   - `source == LegacyGatewayOnly`：Gateway 开启 → `Route::Gateway`；Gateway 关闭 → **不挂载（保留旧行为）**；
   - `source == Explicit`：
     - `via == Direct` → `Route::Direct`；
     - `via == Gateway` → Gateway 开启则 `Route::Gateway`，关闭则 **跳过 + 诊断**；
     - `via == Auto`：若 `lazy == true` 或显式 `scope == Some(Project)`，Gateway 开启则 `Route::Gateway`、关闭则 **跳过 + 诊断（绝不静默降级直挂）**；否则 Gateway 开启走 `Route::Gateway`、关闭走 `Route::Direct`。

- **旧命令与 `import --apply` 冲突处理**：`aca plugin gateway add <name>` / `import --apply` 遇到显式 `global = false` 或 `via = direct` 时明确提示冲突来源而不假报生效；`aca plugin gateway drop <name>` 遇到显式 `global = true` 时明确告知由 `config.toml` `global = true` 托管，不静默吞掉无效操作。
- **阶段安全保护（从首次解析新字段起立即生效）**：无论是 T0a 首次接受插件 `[agent.mcp]` 的 `scope = "project"`/`lazy = true`，还是 T2a 接受用户 `[mcps.*]` 同类字段，在 T5b/T6 真正落地前均**立即**在 `plugin/mount.rs` 与 `gateway/mod.rs` / `mount/resolve.rs` 中拒绝/跳过并输出「暂未启用」诊断，绝不按 `shared` 或普通 direct 静默执行；同时记录兼容说明：旧版 `aca` 仍会按既有 `manifest.rs:860` 拒绝含 `scope = "project"` 的插件清单，内置插件在最低版本要求满足前不启用该字段。

#### 用户 Direct MCP 执行链路：`aca mcp exec <name> --digest <spec_digest>`

- 保持 `LaunchBindings.mcp: Vec<(String, Vec<String>)>` 兼容全部 5 个 MCP harness，无需逐个重写 harness 渲染器；
- 新增内部隐藏入口 `aca mcp exec <name> --digest <spec_digest>`（**`--digest` 必填**，仅限 ACA 会话托管调用，stdio 包装器，stdout 严格专用于 MCP JSON-RPC，所有诊断写 stderr）：
  1. **强制会话身份校验**：必须同时具备有效 `ACA_SESSION_ID`、`ACA_RUN_GEN`、`ACA_INSTANCE_TOKEN`（任一缺失、会话不存在、未匹配 `<state>/mounts/<session>.json` 的 `committed` 或活跃 `pending`、或已撤销，一律直接拒绝，绝不跳过验权）；
  2. 通过只读可错加载器读取 `[mcps.<name>]`（校验非 HTTP 且 `command` 非空），从 `Store` 构建校验型 `SessionContext` 并重新运行 `mount::resolve_mcps()`，核验**当前账号、角色、分组及最终路由仍为 `Route::Direct` 且定义摘要与 `--digest` 一致**；若已移组、解绑、撤销或配置漂移则立即拒绝执行并提示 `aca restart <id>`；
  3. 组装确定基础环境 + `[mcps.<name>].env`（禁止配置覆盖保留 `ACA_SESSION_ID`/`ACA_RUN_GEN`/`ACA_INSTANCE_TOKEN`/`ACA_BACKEND` 身份变量），在会话目录以 stdio 透传并转发信号启动目标命令；
  4. **密钥边界**：`env` 中的凭据仅在运行进程内存中读取，绝不写入启动 `argv`、共享 `.mcp.json`、缓存文件名、`SessionMountRecord` / `Run::mounts` 或诊断日志。

#### 插件 Manifest（`api = 1` 附加契约）与 `plugins.json`（`SCHEMA = 2`）

- 严格遵守 `docs/plugins.md:552-571`：保留 `[agent].for`（`claude`/`codex`）与 `[agents.<agent>].plugin_dir` 既有语义不变；以 `api = 1` 附加可选字段扩展：
  ```toml
  [agent.skills]
  for = ["pi", "omp", "agy"]   # 仅 skill 投放目标（SKILL_AGENTS = ["pi", "omp", "agy"]）
  [agent.skills.items]
  agy = ["delegate"]           # 校验硬约束：agy 必须显式给出非空 items 列表，且插件 role 必须为空（禁止 router/desk 全局导出）

  [agent.mcp]
  command = [...]
  via = "auto"                 # auto | direct | gateway
  scope = "project"            # 新增可选 project（原 shared | session 保持不变）
  lazy = false                 # 可选
  idle_minutes = 5             # 可选
  ```
- 同步更新 `AGENT_KEYS`、`MCP_KEYS` 与未知键白名单；`plugins/delegate/aca-plugin.toml` 标注 `agy` 仅导出 `["delegate"]`（不含 `spec`）；
- `plugins.json` 升至 `SCHEMA = 2`：新增派生字段（`skill_exports`、`mcp_ext`）放于 `Entry` **顶层**（旧版 `aca` 通过 `Entry.rest` 原样写回不丢失；若旧版重新推导写回 `schema = 1`，新版读取时自动 `mend()` 恢复），同时为 `McpEntry` 补加 `#[serde(flatten)] rest` 防未来字段丢失。

---

### 3. SQLite v7 迁移、分组生命周期与运行记录序列化

#### SQLite 正式 v7 迁移（`C/store.rs`）

- `VERSION` 由 `6` 升至 **`7`**；新库 `SCHEMA` 的 `groups` 表直接包含 `mounts text not null default '{}'`，并新增不可淘汰表 `v1_forbidden(session_id text primary key)`（记录曾分配 v2 令牌或被 `release()` 的会话 ID，永不淘汰，供 T5a 阻止旧 v1 重连）。
- 旧库迁移（`v < 7`）：在 `BEGIN IMMEDIATE` 事务内二次检查 `pragma user_version < 7`，通过 `pragma_table_info('groups')` 确认无 `mounts` 列后执行 `ALTER TABLE groups ADD COLUMN mounts TEXT NOT NULL DEFAULT '{}'`、`CREATE TABLE IF NOT EXISTS v1_forbidden(session_id TEXT PRIMARY KEY)` 并置 `pragma user_version = 7`；兼容缺少 `rex_session` 列的 v6 旧库（不干扰其既有按需加列逻辑）。
- `GroupMounts` 使用 `#[serde(default)]`（允许 `{}` 反序列化为空集）；若 `mounts` 列出现损坏 JSON，必须返回错误并阻止静默覆盖；
- **并发与事务修复**：
  - `group_claim()` 改为单一写事务，竞争失败时在事务内重新求解候选名称与 `default_path` 归属；
  - 分组挂载读写采用事务内增量增删（`bind`/`unbind`）或 revision 校验，避免 CLI 与 TUI 并发保存互相覆盖；
  - `group_rename()` 原行保留自身与所有子组 `mounts`；新增父组默认 `{}`，已有同名组绝不被重置；
  - `group_remove()` 将 `LIKE` 改为与 `group_drop()` 一致的精确 `/` 前缀边界并在单事务中完成。
- **既有测试冲突说明**：`store.rs:1324,1715-1747` 与 `e2e.rs:7204,7223,7232`（其中 `e2e.rs:7204` 为 `#[ignore]` 的旧二进制互操作测试）当前断言 `user_version == 6` 及 `groups` 表 4/5 列；升级 v7 与该断言直接冲突。实施方案中须固化 `v3`–`v6` 历史 SQL fixture（不再字符串拼接当前 `SCHEMA`），完整保留原有旧库与 `rex_session` 迁移覆盖，仅在说明冲突后将版本与列数期待值更新为 v7（+1 列），并补双进程并发首次打开旧库测试与 `ACA_V5_BIN` 独立验证说明。

#### 分组删除、回收站与撤销生命周期表

| 路径 | 事务/持久顺序 | 失败与恢复策略 |
|---|---|---|
| CLI `group_remove()` | 单 SQLite 事务：上移子会话 + 删除分组（精确 `/` 前缀），不进回收站；返回变更摘要由上层发 `gateway::changed` | DB 事务提交成功即生效，通知失败不回滚 DB |
| TUI `group_drop()` + 回收站 | 1) 获取回收站文件跨进程锁（升级 `C/trash.rs:248-269` 读改写为带锁原子替换）；2) 读取目标组及整个子树的精确快照与内容/revision 摘要，写前 `0600` 持久化带 `op_id` 的 `pending` 恢复记录（`GroupRec { ..., mounts }` 含 `#[serde(default)]`，**`pending` 项永不参与 `purge()` 普通过期清理**）；3) 归档组内会话；4) 在单 SQLite `BEGIN IMMEDIATE` 事务内执行 `group_drop_checked()`：**复验目标组及全部子组的 `mounts`/子树 revision 与步骤 2 快照一致**，不一致则中止删除（或刷新快照重来，绝不静默丢失并发新增的绑定！）；5) 标记回收站记录 `committed` | 归档部分失败时不丢弃快照，明确报告待处理状态；`group_drop_checked` 后标记 `committed` 前崩溃可在下次加载回收站时按 DB 状态自动对账；不再宣称跨存储「零双写」 |
| 回收站恢复（`^Z` / restore） | 为本次恢复分配 `restore_op_id`，按父→子顺序在**同一 SQLite 写事务内原子完成「建组 + 写入原 `mounts`」**，**全部组提交后再重启会话** | 同事务建组+写绑定消除中途崩溃窗口；记录已完成的 `restore_op_id` 区分崩溃重试（幂等续作）与用户独立重建的同名组（后者保留用户新 `mounts` 并报告冲突）；兼容旧无 `mounts` 记录 |
| TUI 撤销动作（`U/undo.rs`） | 新增 `Undo::GroupMounts` 与 `Undo::SessionMcpOff`（与新旧 CLI 共用锁内增量 `off/<session>.json` 接口，见 T2a） | 与既有 `Undo::Mcp`（修改 `.mcp.json` 与 `.git/info/exclude`）严格隔离，绝不经由新 M 页误触项目仓库文件 |

- **Group 与 Project 正交**：Group 决定「挂哪些能力」（第一版精确匹配，不做父组继承）；`scope = "project"` 的复用键取只读 `worktree::worktree_root(session.dir)`（`canonical(git --show-toplevel)`，非 git 本地存在目录则退回 `canonical(session.dir)`；路径缺失/不可访问/远端不可映射时不退回 `HOME`，而是标记该 `project` MCP 不可解析并报诊断）。

#### 运行记录与身份持久化（防旧版 `Run` 写回覆盖）

- `C/runtime.rs:42-44,549-555` 的既有 `Run` 结构体没有 `#[serde(flatten)] rest`，旧版 `aca` 更新运行时状态时会丢弃 `Run` 上新增的未知字段；
- 因此保留 `Run::mounts: String` 仅作向后兼容摘要，将本变更全部结构化状态存入**独立版本化文件 `<state>/mounts/<session>.json`**（`0600` 权限、独立锁、唯一临时文件原子替换），与 `Run` 物理隔离：
  ```rust
  pub struct SessionMountRecord {
      pub version: u32,
      pub committed: Option<CommittedMount>, // { run_gen, instance_token, backend_kind, backend_endpoint, receipt }
      pub pending: Option<PendingMount>,     // { attempt_id, run_gen, instance_token, backend_kind, backend_endpoint, receipt, pre_start_fields }
  }
  ```
- **持久化身份与不可淘汰的 v1 禁入标记**：
  - `CommittedMount` 长期保存当前已提交会话的 `(run_gen, instance_token, backend_kind, backend_endpoint)`（v2 校验直接要求匹配当前活跃令牌，任意旧令牌自动失效；仅额外在 `<state>/gateway/revoked.json` 记录尚未清理文件的活跃撤销令牌）；
  - 为防止 `v1` 无令牌重连绕过：在 SQLite（或不可淘汰持久化表，如 `v1_forbidden(session_id text primary key)`）记录**永不淘汰的 v1 禁入标记**——任一会话一旦获得过 v2 令牌或经历 `release()`，即永久写入该标记；`<state>/mounts/<session>.json` 缺失或损坏时绝不自动降级放行 v1，标记为 `Unknown`（GC 保守保留、下次重启重建）；`MountReceipt` 区分 `Legacy` / `Unknown` / `Unstarted` / `Adopted` / `Sandbox` / `Committed` 六态，记录精确产物引用 `artifacts: Vec<ArtifactRef>`，**不塞入 gateway 动态 MCP 列表**。

---

### 4. 跨 Backend 启动确认事务、Router 校验与启动矩阵

#### 启动确认状态机（覆盖 tmux / Rex / Tern / `relay.rs` 全 spawn 分支）

```text
Prepared (写入 SessionMountRecord.pending{attempt_id, run_gen, instance_token, pre_start_fields})
  ├─ 真正 spawn 确认 ──▶ Committed (committed = pending, 清空 pending)
  ├─ spawn 失败 / NoStart ──▶ RolledBack (仅清理匹配 attempt_id 的 pending，恢复 launch 拥有的 pre_start_fields，并拉黑该 token)
  ├─ 父进程等待超时 / 崩溃 ──▶ PendingUnconfirmed (不盲目回滚；迟到 Spawned 仍可提交，下次启动/状态检查按进程存活对账)
  └─ 已有更新 attempt_id/run_gen ──▶ Ignored (迟到回报绝不覆盖新状态)
```

- **绝不跨 `spawn()` 持有 runtime 或 mount 文件锁**，绝不再用整份 `r == prepared` 做回滚判定（保留早到 hook、runner PID 更新与 backend 标记）；
- **统一覆盖全部 spawn 分支与父进程等待**：
  - **tmux**：`backend/tmux` 接受启动命令并拿到目标 pane 后提交（创建失败则回滚）；
  - **Rex / Tern + `relay.rs`**：取消 `session::relaunch()` 在返回命令前提前调 `started()`；**同时覆盖 `relay.rs:563`（PTY 分支）与 `relay.rs:535-548`（`open_pty()` 失败时的无 PTY 分支——改 `cmd.status()` 为 `cmd.spawn()` → 触发统一确认回调 → wait）**；改造 `backend/again.rs:128-130` 与 `backend/rex/mod.rs:489-496` 等父进程等待协议，区分「runner 就绪」与「agent 子进程已 spawn」，等待有界超时后按 `PendingUnconfirmed` 规则对账；
  - **完整 launch 拥有状态回滚**：在 `PendingMount.pre_start_fields` 中完整捕获 `launch.rs:83-121` 修改前的全部启动期字段——`store.conv`（L83），以及 `Run` 上的 `conv`（`note_conv` 写入）、`convs`、`transcript`、`status`、`user_words`、`turn_via`、`bell_via`、`bell`、`router_input`、`opening_mail`、`tools_listed`、`shift`、`ask`/`ask_kind`/`ask_opts`/`ask_multi`/`ask_seq`（`clear_ask` 清空）、`error`/`error_kind`、`ps`、`compacting`、`bg`、`started_file`、`started_len`、`turn`、`done`、`peer`、`started`（L86-107 与 L114-119）；仅在 `attempt_id` 匹配且确认 `Failed` 时条件恢复这些字段（不干扰其他并发更新字段）；
  - **`submit_handoff()` 边界**：spawn 成功后的 handoff 发送失败**不回滚**已提交的 `CommittedMount`；把 `l.handoff` 透传到 Rex/Tern 恢复路径，并**明确保留 `e2e.rs:7272-7319` 既有语义**：等待 `tools_listed` 最多 15 秒，超时后仍发送开场消息并记录诊断。
- **Codex `ACA_RUN_GEN` / `ACA_INSTANCE_TOKEN` 二阶段渲染**：在生成需要具体值的 `-c` fallback 参数之前先分配 `(run_gen, instance_token)`；共享插件 `.mcp.json` 中 `env_vars` **仅写变量名**（`ACA_SESSION_ID`、`ACA_RUN_GEN`、`ACA_INSTANCE_TOKEN`、`ACA_BACKEND` 等），绝不把具体会话 ID/代次值写入共享缓存文件；`-c` fallback 路径同时补齐 `ACA_RUN_GEN`、`ACA_INSTANCE_TOKEN` 与 `ACA_BACKEND`。

#### Claude Router 来源校验与 `note_listed()` 契约

- 替换 `launch.rs:61-63` 的 `!dirs.is_empty()` / `name == "aca"` 弱校验，改为基于 `Plan` 与物化结果的来源校验：
  1. `aca.router` 插件目录已成功物化；
  2. 当前账号与角色（`RouterRole::Desk` vs `RouterRole::Project`，严格遵守 `DESK_ONLY`）允许的 router 工具集合非空；
  3. direct 或 relay 实际提供这些工具（未被 `tools` 开关或 `off` 清空）；
  4. 普通用户全局及分组能力（`[skills.*]`、`[mcps.*]`）**默认不挂载到 router 会话**。
- **`note_listed()` 双路确认**：保留 direct `plugin/tools.rs` 与 gateway relay `gateway/connect.rs` 两条确认路径，**必须严格在向 agent stdout 写入并 `flush()` 成功后**触发；确认时同时校验 `(session, shift, run_gen)`，仅获取 runtime 锁（绝不等待上层 shift 锁）；router 必需工具列表绝不被无关用户下游冷启动阻塞；router 预写字段（`shift`、`tools_listed`、`opening_mail`）纳入 `attempt_id` 失败恢复边界。

#### 完整启动矩阵

| 操作路径 | 是否求解/物化 | 是否分配新 `run_gen`/`instance_token` | `mount_receipt` 行为 | 失败保留 |
|---|---|---|---|---|
| `new`（正常） | 是 | 是 | `Prepared → Committed` | 失败回滚 `pending_mount` |
| `new --hold` | 否 | 否 | 记为 `Unstarted` | 无副作用 |
| `start`（已停止） | 是 | 是 | `Prepared → Committed` | 保留上次已提交记录 |
| `start`（已活动，无操作） | 否 | 否 | 绝不覆盖现有 `mount_receipt` | 原样保留 |
| `router shift` | 是（校验 router 来源） | 是 | `Prepared → Committed`，`note_listed` 校 `(session, shift, run_gen)` | 失败回滚本次 shift 暂存 |
| `restart` / `fresh` / `rehome` | 是（按新账号/配置重算） | 是 | 新代次提交；旧代次发 `gateway::revoke` | 失败保留旧已提交状态 |
| `fork` | 是（**不继承**父会话 `off/<parent>.json`） | 是 | 独立提交 | 失败清理子会话暂存 |
| CLI `restore` / 回收站恢复 | 先恢复 `groups.mounts` 再按会话求解 | 是 | 独立提交 | 恢复中断支持幂等重试 |
| `adopt` | 否（绝不注入/重启） | 否（无旧代次复用） | 记为 `Adopted`（外部启动），下次重启进正常挂载 | — |
| `sandbox`（bare/受限） | 否（跳过宿主机插件与 MCP） | 按沙箱启动 | 记为 `Sandbox`（绝不误标为正常已挂载） | — |

---

### 5. 多 Harness Skills 投影、缓存原子性与 agy 无损外部配置

| Harness | Skills 投影（含用户 `[skills.*]`） | MCP 投影 | `adopt` 剥离 |
|---|---|---|---|
| **Claude** | 插件原生目录走 `--plugin-dir`；用户纯 `skills/` 在 `<data_dir>/claude-plugins/user-<safe>/<hash>/` 合成不可变最小 `.claude-plugin/plugin.json` + `skills/` 走 `--plugin-dir`（不用 `--add-dir`） | `--mcp-config`（direct 走 `aca mcp exec`） | `not_carried()` 识别 `mount::owns_path()` |
| **Codex** | 保留 `CODEX_HOME/plugins/cache/aca` 根软链及 `<data_dir>/codex-plugins/<name>` 真实目录，既有插件 + **用户 `[skills.*]`**（`user-<safe>`）仅通过 `<name>/local` 原子软链切换至 `v-<hash>/` + `-c plugins.<name>@aca.enabled=true` | 延续单 `.mcp.json` 插件副本（`env_vars` 补 `ACA_RUN_GEN`/`ACA_INSTANCE_TOKEN`）及 `-c` fallback 同步补齐 | 扩展 `ours()` 识别 `user-` 前缀与 aca 插件命名 |
| **pi** | 标准 skill 与转换后插件命令统一经 `<data_dir>/skill-links/` 受管别名/不可变物化路径传 `--skill <managed_path>` | 沿用 `-e` + `ACA_PI_MCP` | `pi.rs` `live()` 接入 `_ours` 回调，仅剥离 aca 受管路径，保留用户手写同源 `--skill` |
| **omp** | 同 pi，传 `--skill=<managed_path>`（不用 `--plugin-dir` 避免误扫） | 沿用 `-e <omp-mcp-hash dir>` | `omp.rs` `live()` 接入 `_ours` 回调，覆盖 `--skill v` / `--skill=v` / 空格 / 软链 / `--` 后位置参数 |
| **opencode** | 预留能力位（默认 `Unsupported`） | 沿用 `OPENCODE_CONFIG_CONTENT` | 保持现有 |
| **agy** | 瘦身版方案 B（T3/T0b 完整同步就绪后公开）：`aca setup --agy-skills on` 在 `~/.gemini/config/skills.json` 手术式追加单条 `inherits` 指向 `<data_dir>/agy-skills.json`；仅导出 `global = true` 用户 skills + `role == ""` 且 `[agent.skills.items].agy` 显式列出的静态 skill（`aca.delegate` 仅导出 `delegate`） | **本阶段不接** | 保持现有 |

- **命令转换方言参数化（`H/command_as_skill`）**：按目标 harness 参数化转换器——`Codex` 保持现有行为与单测不变；`pi`/`omp`/`agy` 在插件 `auto` 关闭时保留 `disable-model-invocation`（或目标支持的手动调用限制），若目标不支持可靠限制则禁止默认导出手动限定命令；`plugins/delegate/claude/commands/delegate.md` 保留既有 `$ACA_SESSION_ID` / `ask_question` / `Antigravity async run_command` 及非 ACA 仅规划说明，不回退既有行为。
- **缓存原子性与安全（`mount/cache.rs`）**：
  - 缓存粒度为单个 skill/插件；键 = 来源 ID + 内容摘要（元数据 mtime/size 仅作快速跳过校验前提，缓存目录名与发布指针基于内容哈希）+ 转换器版本 + 目标方言 + 影响产物的设置；保留同级 `scripts/`、`references/`、`resources/`；
  - 自由路径使用不可变版本目录 `<artifact>/v-<hash>/` + 原子指针发布；
  - **Codex 旧目录兼容升级（保留 `e2e.rs:2610-2620` 根软链与 `<name>/local` 布局）**：严格保留 `CODEX_HOME/plugins/cache/aca → <data_dir>/codex-plugins` 根软链与 `<data_dir>/codex-plugins/<name>` 真实目录不变，**仅切换 `<name>/local`**；构建新内容到 `<name>/v-<hash>/`，在单插件构建锁内：① 若发现上次崩溃遗留的 `local.migrating.<nonce>` 且 `local` 缺失，先恢复或补建指向有效版本的软链再清理遗留；② 首次把旧版非空真实目录 `local` 迁为软链时执行「`rename(local, local.migrating.<nonce>)` → `symlink("v-<hash>", local)`（失败立即回滚 `rename(local.migrating.<nonce>, local)`）→ 成功后删 `local.migrating.<nonce>`」；③ 后续稳态更新全走零空窗原子软链替换（`symlink("v-<new>", local.tmp.<nonce>) + rename(local.tmp.<nonce>, local)`）；
  - 遍历与复制执行**软链边界校验**，拒绝指向源目录外部的越界软链以及 FIFO/socket/设备等特殊文件；
  - 构建期与待确认 `pending` 持有 GC 租约/锁，防止并发 GC 误删在建或待启动产物（在 T3 落地最小引用保护与 `mount::gc_sweep()` 原语，T7 接入上层调度）。
- **agy 外部配置无损契约与严格全局范围（`U/setup.rs`、`mount/agy.rs`）**：
  - 写入精确符合 Google Antigravity 发现格式：`{"inherits": [{"path": "<abs_data_dir>/agy-skills.json"}]}`；
  - 独立实现于 `U/setup.rs`（不复用忽略错误的 `Env::keep()`，参数解析保留在 `U/setup.rs`，`A/help.rs` 同步更新）；
  - 修改 `~/.gemini/config/skills.json` 前：获取目标文件锁 → 读取原字节与解析软链目标计算 `pre_sha256` → 以 `0600` 原子写入版本化恢复记录（状态 `pending`）至 `<state>/setup/agy-skills.json` → **写前二次复验目标文件当前摘要与软链目标仍等于 `pre_sha256`（抵御不遵守锁的外部编辑器并发修改，不一致即中止且零写入）** → 唯一临时文件（`pid + nonce`）原子替换并标记恢复记录 `committed`；
  - 边界规则：重复执行 `on` 已桥接时幂等返回成功且绝不覆盖原始备份；恢复记录落盘但目标替换失败时，下次 `on`/`off`/status 对比 `original_sha256` 与 `post_edit_sha256` 自动对账；父目录/文件缺失则创建并记录归属；文件含 JSONC 注释、非法 JSON、`inherits` 非数组或重复键时**拒绝写入并零修改**；已存在 `~/` 或绝对路径等价项时不重复注入也不认领所有权；相对路径不按当前 cwd 强行判等；同路径带 `include_only`/`exclude` 过滤项时不覆盖或扩权；多 `ACA_HOME` 共存时各自只管理自己的精确 `path` 条目；
  - `off`：若文件摘要仍等于 `post_edit_sha256` 且原本存在则字节级原样还原；若用户后续改过其他字段则仅手术式移除经验证的 ACA 节点；若用户改过 ACA 自身节点则报冲突拒删；若原文件不存在且移除 ACA 节点后为空对象/空数组则清理 ACA 创建的文件（及自建空目录）；
  - **严格全局范围过滤（禁止扩权）**：`mount::sync_agy_global(&catalog)` 仅导出无法产生会话/账号越权的来源——① 用户 `[skills.*]` 必须 `global == true` 且 `agents` 为空或包含**无账号限定的 `"agy"`**（拒绝 `agy:work` 或 `["claude"]` 等不匹配/带账号限定项并出诊断）；② 插件必须同时满足 `role == ""`、**`[agent.skills].for` 显式包含 `"agy"`**、`[agent.skills.items].agy` 非空，且 **`plugins.toml` 的 `agents` 字段（经 `Want::reaches()` 求值，`plugin/decl.rs:44,62-69`）为空或正向允许无账号限定的 `"agy"`**（拒绝 `agents = ["claude"]`、`agents = ["agy:work"]` 等仅限其他工具或带账号限制的配置）；严格区分三态：**配置损坏**（保留上次可用 `agy-skills.json` 并报错）、**合法空集合**（发布有效空清单，及时清空已停用/删除技能）、**桥接关闭**（不触碰 `~/.gemini/config/skills.json`）。

---

### 6. TUI 与 CLI 管理

- **TUI**：不新增顶层快捷键（`S` 已被工作区菜单占用）。将 `M` 升级为「挂载（MCP / Skills）」，在 `U/ui/overlays.rs` 先判断真实分组行再落到 `deck_target()`（排除普通 tmux 等虚拟组，处理空分组，同步更新 `U/acts.rs` 与快捷键提示），并放开 `pi`/`omp`/`opencode`：
  - **分组行 `M`**：勾选/取消本组绑定的用户 MCP 与 Skills，展示全局与插件来源（插件跳 `P`），Enter 在事务内增量保存并通知运行中的 gateway（可经 `Undo::GroupMounts` 撤销）；
  - **会话行 `M`**：展示本会话生效状态（`已挂载` / `共享中 · N 连接` / `已缓存 · 尚未启动` / `等待工具刷新` / `需重启会话` / `外部启动` / `沙箱受限` / `原生配置`），空格切换会话级 gateway MCP 开关（所有新旧 CLI `A/cli.rs:627-632`、TUI 与 Undo 共用锁内增量 `off/<session>.json` 接口，保留未知条目与统一规范名，可经 `Undo::SessionMcpOff` 撤销）；Claude `.mcp.json` 编辑与 Codex 原生只读视图收拢至明确标注的「原生项目配置」子入口（沿用 `Undo::Mcp`；T4a 说明 `U/ui/mod.rs:2399-2441` 入口变更后迁入该子入口并完整保留全部编辑与只读断言）；
  - **`P → m`**（`U/gwpage.rs`）：统一消费 `mount` + `gateway` 接口，按实例维度展示多实例状态（`shared` / `project(<dir>)` / `session(<id>)`）及独立操作；
  - **`aca setup`**（`U/setup.rs`）：T3/T0b 公开 agy skills 桥接交互项与 `--agy-skills on|off`；T4b 补齐 Codex 软链状态行。
- **CLI**：
  - 新增 `aca skill ls|bind|unbind|sync`、`aca mcp ls|bind|unbind|on|off|status|restart|log|stop`、`aca show <id> --mounts`、`aca setup --agy-skills on|off`；
  - `aca mcp restart|log|stop` 支持 `--session <id>` / `--project <path>` / `--all` 与稳定实例 ID，消除多实例同名歧义；
  - 保留 `aca plugin gateway ...` 全部兼容，不复用历史 `aca mounts`；同步更新双语 `A/help.rs`（重排总览确保满足 62 行上限测试）与 `A/complete.rs`。

---

### 7. Gateway 身份协议、并发隔离与省资源闭环

#### 7.1 版本化握手、四类连接与生命周期撤销

- **版本化握手（v2 hello）**：`{"aca_hello": 2, "session": ..., "run_gen": ..., "instance_token": ..., "pid": ..., "backend": ..., "backend_endpoint": ..., "router_shift": ...}`；新版 `connect` 校验 gateway 握手版本，遇到旧版常驻 gateway 时执行受控兼容或重连，不静默错配；
- **校验型 `SessionContext`**：从 `Store` 按完整 ID 精确读取 `session / group / dir / tool / kind / account / role`，结合 `<state>/mounts/<session>.json`（接受匹配 `committed` **或**活跃 `pending` 的 `(run_gen, instance_token)`，避免 spawn 后、父进程提交前的连接误拒）与 `<state>/gateway/revoked.json` 校验代次与撤销状态，按四类连接区分策略：

| 连接类别 | 校验与授权策略 |
|---|---|
| 真正 sessionless（`session == ""`） | 保留 `e2e.rs:2732` 契约：仅按 agent 过滤插件/全局能力；**绝不授予 router 工具，不继承分组或项目** |
| 旧版 v1 有 `session` 无 `gen`/`token` | 仅用于兼容未走 v2 启动且无禁入标记的旧连接（例如 `e2e.rs:4389-4395,4489-4497` 中以 `--hold` 创建且未启动的 `desk` 与 `worker` 保持原样通过）：**仅当**会话在 `Store` 存在、不在不可淘汰的 `v1_forbidden` 标记中、且 `<state>/mounts/<session>.json` 尚未记录任何 v2 `instance_token` 时放行（缺失或损坏文件绝不降级放行）；任一会话进入 v2 或被 `release` 后永久写入 `v1_forbidden`，即刻拒绝 v1 重连。既有已实际启动的会话测试 `e2e.rs:2805,2821-2822` 与 `e2e.rs:4396,4489-4490` 中的 `router` 在 T5a 说明冲突后切为传递真实 v2 身份并保留全部原工具/router 断言 |
| 新版 v2 `(session, run_gen, instance_token)` | 严格匹配 `Store` + `<state>/mounts/<session>.json`（`committed` 或活跃 `pending`）且不在撤销表；校验通过才允许进入 `project`/`session` 实例与 router 工具 |
| 非空但 `session` 不存在/已释放/代次或令牌失效 | **严格拒绝并断开**，绝不退化为 sessionless，绝不回退 `HOME` |

- **`release → adopt` 防碰撞与撤销同步**：
  - 每次启动分配随机 128-bit `instance_token`（即使 runtime 被删、`run_gen` 重置也不碰撞），持久化于 `SessionMountRecord.committed` 并写入不可淘汰的 `v1_forbidden`；
  - `release()` 在删除 runtime 与 `SessionMountRecord` 前先捕获旧 `(session, run_gen, instance_token)`，写入不可淘汰的 `v1_forbidden` 及撤销记录并发 `gateway::revoke(...)`；
  - gateway 永久拒绝旧 v2 令牌（不匹配新令牌）与已入 `v1_forbidden` 的旧 v1 连接（拒绝重绑到后续同名 `adopt` 会话），取消其排队/启动/执行中调用；`gone()` 中最后连接计数与实例引用释放置于同一锁边界；`archive(true)` 撤销运行中代次并保留 `off/<session>.json`，`archive(false)` 不撤销新连接；
  - **统一变更广播边界**：`Store` 与 `plugin` 不直接调 gateway；由上层在 `session::place()`（覆盖 CLI `move_all()` 与 `move_to()`）以及分组改名/删除/绑定修改/router 变更的 **DB 提交成功点**通过统一的事件派发辅助函数发射轻量幂等 `changed` / `revoke`（gateway 未跑则忽略不拉起；即使后续 Rex regroup 失败也已通知；通知失败不回滚 DB，gateway 下次 `list`/`call` 仍复核）。

#### 7.2 四层 `env_clear()` 与工作目录契约

| 进程类别 | 环境构建规则 | 工作目录 `cwd` |
|---|---|---|
| `gateway serve` | `env_clear()` + 稳定基础环境（`HOME`、`ACA_HOME`、启动时捕获的清洗 `PATH`、`LANG`/`LC_*`、`TMPDIR`） | 确定中性目录（`<state>` 或 `HOME`，绝不继承首个调用方仓库） |
| `shared` / `project` 下游 | `env_clear()` + 稳定基础环境 + 显式 `[mcps.*].env`；绝不继承首个调用方 `ACA_SESSION_ID` / 账号凭据 / 仓库 env | `shared` 为中性目录；`project` 为 `worktree_root`（同时用于 `roots/list`） |
| `session` 下游 | 稳定基础环境 + 显式 `env` + 经校验会话身份与后端端点；显式定义保留变量覆盖顺序，**禁止用户 `env` 伪造 `ACA_*` 身份变量** | 经校验的 `session.dir` |
| 插件 MCP（`exec_mcp()`） | 保留插件环境生成逻辑，新增显式资源根环境变量（`ACA_PLUGIN_DIR`），与进程 `cwd` 解耦 | `project` 保持 `worktree_root`（不再被插件包装器强行覆盖回插件目录） |

#### 7.3 进程池、按代并发、取消表与进程内 `PluginTools`

- **进程实例键 vs Schema 缓存键分离**：
  - `InstanceKey { server_id, scope: Shared | Project(PathBuf) | Session { id, run_gen, instance_token }, spec_digest }`（控制进程复用与隔离）；
  - `SchemaCacheKey { provider_id, effective_cmd_digest, plugin_version, settings_digest, env_digest, scope_kind, effective_canonical_cwd, context_digest, protocol_version, cache_format_version }`（不含 `run_gen`，跨重启复用热缓存；**`effective_canonical_cwd` 同时覆盖 `project`（`worktree_root`）与 `session`（`canonical(session.dir)`）**；含影响 schema 的稳定上下文摘要与协商协议版本；定义 TTL/失效/损坏恢复策略；凭据仅参与哈希绝不明文入文件名或日志）。
- **三阶段重名防护**：区分 `logical_id`、`display_name`、`transport_name`、`cache_path`，保留命名空间 `tools` / `aca` / `mcp-` / `user-`；在 **Catalog、物化、Schema 合并**三阶段分别检查冲突，冲突工具拒绝注册并报来源诊断，不按遍历顺序覆盖。
- **按代 `DownGen` 状态、无阻塞下游写入与取消表**：
  - 将 `(gen_id, child, stdin_tx, pending, progress, reader, writer)` 封装在单代 `DownGen` 中：下游 `stdin` 改为独立有界写入队列 + 专属 writer 线程 + 写入超时（彻底消除 `down.rs:196-200,239-245,260-271` 阻塞写卡死调用或关闭流程的问题）；换代或写超时即关闭管道并升级 `SIGTERM → 限时等待 → SIGKILL → wait`，旧代独立为全部 waiter 返回唯一终结结果，每个回调校验 `gen_id`，正常回包清除 `progress`；
  - 建立独立 in-flight 请求表 keyed by `(conn_id, req_id)` 指向实际 `(gen_id / executor_handle, cancel_token)`（T5a 先落最小撤销取消、T5b 完成完整取消表与队列），连接读循环不阻塞于 `ensure()` 或执行，取消覆盖等待启动、等待执行槽与已运行子进程；
  - 每个 client 连接配独立有界出站队列（条数+字节数上限）与 writer 线程；队列满时**关闭慢客户端并完整清理**（绝不静默丢弃 JSON-RPC 回包）；限制请求/响应/输出体积与跨实例并发启动上限（附排队超时）。
- **进程内 `PluginTools`（`gateway/executor.rs`）**：
  - 去掉 gateway 下常驻 `aca plugin tools` 子进程，改为有界线程池（全局上限 + 每会话上限 + 短命令预留槽 + 取消经 `run_fed` 杀进程组）；
  - 显式传入携带后端类型与连接端点（如具体 tmux socket 路径）的 `BackendHandle`，禁止按请求修改 gateway 全局 env；尚未脱离进程全局状态的操作保留独立子进程回退；
  - 保留 `_meta`、router 参数清理、输入抓取、使用记录与错误格式；`plugins.json` 使用跨进程读改写锁（与单插件物化锁分离），`first_party::refresh_one()` 后重新验证工具存在与授权；修复 `paths::write_as()` 为 `pid + atomic_seq` 唯一临时名；保留独立 `aca plugin tools` 供 direct 与 E2E 外部测试使用。

#### 7.4 `lazy = true`、每次调用复核、客户端刷新三态与空闲回收

- **双状态机**：`ProcessState { Stopped, Starting, Ready, Draining, Failed }` 与 `SchemaState { Missing, Valid, Stale }` 分离；
  - `tools/list`：`Ready` → 实时 schema；`lazy = true` 且 `<state>/gateway/schemas/` 缓存有效 → **零下游启动**返回缓存；否则同实例 single-flight 拉起一次（受跨实例并发上限约束）并原子写缓存（`0600`）；分页设上限并检测重复 `nextCursor` 防死循环，**严禁把错误或残缺分页写成合法空缓存**；
  - `tools/call`：**每次调用（无论 `Stopped` 还是 `Ready`）**都在入口处复核当前身份、授权（修复 `serve.rs:290` 绕过 `seen_by()`）与 `ToolRoute { provider_id, server_id, tool_name, spec_digest, schema_digest, instance_scope_key }`，且在**排队结束、`ensure()` 启动完成或 `first_party::refresh_one()` 刷新完成后、真正派发前二次复核**（T5b 即与 `project` 开放同步落地该派发前复核）；若新拉起下游协商出的 MCP `protocolVersion` 与缓存键不一致，立即使旧缓存失效、按新协议版本刷新缓存、发 `list_changed` 并拒绝该次旧调用；发生任何 schema 漂移或换实现同样立即拒绝旧调用（不转发、不重试有副作用调用），更新缓存并发 `list_changed`，错误消息附可操作的 `aca restart <id>` 提示；找不到工具不再触发全量 `list()`。
- **三态客户端变更通知与交付确认**：
  - `gateway/connect.rs` 在向 agent stdout 写完并 `flush()` `tools/list` 回包后，随 post-flush 回调回传轻量交付确认 `aca_listed_ack { list_seq, list_digest }`；`ClientView` 独立追踪 `delivered_digest`（已确认 flush 至 agent）、`sent_digest` 与 `current_digest`（未收到确认前保守按未刷新处理）；
  1. 静态挂载变化（skills/插件/direct MCP/relay 从无到有或移除）→ `mount::stale()` 标「需重启会话」；
  2. 支持刷新的在线客户端（Claude / pi / omp / opencode）已收 `list_changed` 且 `delivered_digest != current_digest` → Gateway `ClientView` 标「等待工具刷新」（仅收到新列表 `aca_listed_ack` 后清除）；
  3. 不支持刷新的客户端（Codex）、持续发送旧 schema 的客户端或已断线 relay → 在 `M`、`P`、`aca mcp status`、`aca show --mounts` 及所有变更 CLI 命令输出中明确标「需重启会话」。
- **三档单下游空闲回收与全局 idle 优先级**：
  - 每个下游维护 `in_flight_leases`、`attached_conns`、`last_call_finished_at`、`unreferenced_since`；仅首次发现与真实 `tools/call` 刷新计时器（`tools/list` / `ping` / 查状态不续命）；
  - **`in_flight_leases > 0` 时绝不空闲回收**（显式 revoke/stop 先取消再回收）；
  - 优先级顺序（从高到低）：① 活跃租约保护（`in_flight_leases > 0` 不触发任何空闲回收）；② **Gateway 整体可配置 `idle_minutes`**（默认 10m、E2E 配置 1m；仅当 `total_attached_conns == 0 && total_in_flight_leases == 0` 计时，到期时优先终止所有残余无引用下游并退出，覆盖更长的 2m 单下游保温期）；③ 单下游无引用保温（`attached_conns == 0` 时，`shared`/`project` 取 `min(2m, idle_minutes)`，`idle_minutes == 0` 仍按 `2m` 无引用回收；`session` 在最后连接断开且 `in_flight_leases == 0` 立即回收）；④ 单下游常规空闲（`attached_conns > 0` 时，`shared` 默认 10m、`project` 默认 5m、`session` 默认 0 不自动回收）；
  - `stop_child()` 升级为有界 `SIGTERM → 限时等待 → SIGKILL → wait`。
- **机会式磁盘 GC**：由上层维护调度器按持久化节流文件 `<state>/gc.stamp`（每日最多一次，带跨进程互斥锁，覆盖 TUI 与纯 CLI 使用者）分别调度 `mount::gc()` 与 `gateway::gc()`：保留当前计划、所有运行中/暂存会话 `MountReceipt` 产物引用、以及 agy 索引引用的副本，清理超过 30 天未引用缓存与失效 schema；`session::remove()` 与 `session::release()` 立即清理对应 `off/<session>.json`（归档保留）。

---

## 取舍

1. **项目绑定放 SQLite `groups.mounts` 而不放 `config.toml`**：牺牲「项目绑定随单一 TOML 跨机同步」，换取与 SQLite 分组改名、CLI 删除与 TUI 回收站的自然联动（能力定义本身仍在 `config.toml` 随 dotfiles 同步）；针对 SQLite 与文件回收站的跨存储边界，通过写前持久化恢复快照 + 对账兜底控制丢失风险，而非虚称零双写。
2. **`lazy = true` Schema 缓存优先于元工具模式**：首次无缓存时仍需拉起一次发现真实工具定义，但保留了所有 harness 原生工具名与按工具审批体验，避免把读写操作折叠进单一元工具。
3. **用户 direct MCP 采用 `aca mcp exec <name>` 包装而非改写 5 套 harness 渲染器**：多了一层极轻 stdio 进程，换取统一会话校验、零密钥泄漏进 argv/共享 `.mcp.json`、以及全 harness 零渲染分叉。
4. **`agy` 仅做 `skills.json` 桥接，暂不做全局 MCP 桥接**：遵守低侵入原则，规避裸 `agy` 多起空进程与多会话共享 `<appDataDir>/mcp/aca/` 缓存冲突。
5. **保留 `aca.gateway` 可选插件 + 同步线程 UDS**：不引入 `tokio` 和常驻守护进程，保持 `aca` 轻量单二进制特性。

---

## 风险与回滚

| 风险 | 缓解措施 | 回滚方式 |
|---|---|---|
| `agy` 全局 `skills.json` 编辑损坏用户原文件 | 目标文件锁 + 先持久化版本化恢复记录再唯一临时文件原子替换；遇 JSONC/冲突零写入 | 运行 `aca setup --agy-skills off` 或从 `<state>/setup/agy-skills.json` 恢复原字节 |
| 拆出 `mount/` 破坏分层或 `e2e.rs` 契约 | 每任务跑 `scripts/deps.py --check` + `cargo test`；自 T1a 解环完成起每任务加跑 6 条负向 `--edge` 空输出断言 | 按小步任务粒度 `git revert` |
| SQLite v7 迁移并发或旧库缺 `rex_session` | `BEGIN IMMEDIATE` + 事务内重检版本 + 固化 v3–v6 fixture + 双进程并发测试 | `mounts` 列为非空带默认值列（`NOT NULL DEFAULT '{}'`），回退二进制时旧版读不到该列不影响既有数据 |
| `lazy` schema 缓存过期或 Codex 不刷新导致工具调用失败 | 每次 `tools/call` 核对 `ToolRoute` 与 schema；漂移即拒并提示 `aca restart <id>`；三态视图明确标「需重启会话」 | 设为 `lazy = false`（或清理 `<state>/gateway/schemas/`）关闭缓存；对不主动刷新的已运行 Codex 会话执行 `aca restart <id>` 重新加载工具列表 |
| `scope = "project"` 误共享或 `PluginTools` 进程内串后端 | 按只读 `worktree_root()`（`--show-toplevel`）隔离；`BackendHandle` 显式带端点且不安全操作回退子进程 | 改为 `scope = "session"` 保留 gateway 按会话隔离；改 `via = "direct"`（非 lazy/project）切直挂；关闭 `aca.gateway` 时旧仅归 `settings.servers` 的服务停止挂载 |
| 同名能力在 `plugin::safe()` 或工具拼接后碰撞 | Catalog、物化、Schema 合并三阶段检测 + 保留命名空间（`tools`/`aca`/`mcp-`/`user-`），冲突拒注并报来源 | 修改冲突方名称后重试 |
