# 开发

[English](development.md) | 简体中文

怎样在这个仓库的代码上编译、测试和发布 aca。

```sh
cargo test                               # 单元测试和端到端测试(需要 tmux;测试会自己启动一个隔离的 tmux 服务)
cargo clippy --all-targets               # 静态检查;别对整个仓库跑 cargo fmt,代码还没统一格式化过
./install.sh                             # 编译当前这份代码并安装
```

代码分成四个 crate,每个只依赖排在它前面的:`crates/aca-core`(会话后端,是一个库)、
`crates/aca-records`(读各家 agent 自己写下的记录:对话记录、用量和计费、配额、会话实际在哪个目录干活;不画界面)、
`crates/aca-tui`(界面)、`crates/aca`(命令行,也是界面的入口)。
`aca-core` 里的模块分了层,各层写在 `crates/aca-core/src/lib.rs` 开头,一个模块不引用比它高的层。
自带的插件在 `plugins/` 下,会被编译进程序里。
每条命令的用法和帮助文字都写在 `crates/aca/src/help.rs` 的一张表里;
界面的按键说明在 `crates/aca-tui/src/keys.txt` 和 `keys.en.txt` 里。

### 多种工具的历史检索

命令行和界面共用 `aca-records` 的检索规则。接入一种新工具时，先在 `transcript.rs` 校验账号、项目和对话 ID，
在 `dialog.rs` 把记录解析成对话轮次，再在 `history/card.rs` 启用对应的卡片读取。用合成记录验证同名、跨账号、
文件替换和损坏的情况。工具有固定记录路径时可直接定位，需要遍历目录时再扩展 `transcript/locator.rs`。

- 每次查询或刷新共用一个 `RecordLocator`。它按工具和账号根目录缓存候选路径，目录变化后重新发现文件。
  读取仍需通过归属校验。任务和备注只加入当前调用者的内存快照。
- `history/score.rs` 定义分词、字段和权重。`history/index.rs` 在首次输入时建立可复用的搜索文本。
  只有新条件包含所有旧条件时才能缩小候选集。这个集合包含界面因去重、筛选或分页而隐藏的命中项。
- `history/search.rs` 负责命令行查询。正文每个词最多得一分，低于所有卡片字段，因此可以先算出命中时的确切分数。
  `--full -n K` 按此顺序派发读取，命中 K 条后等待已派发的任务结束，再按原顺序取前 K 条。
  修改权重时，用不限量结果的前 K 条核对排序、摘要和轮次。
- `aca-tui/src/history/loader.rs` 先发送预览，再合并同一轮刷新的更新。`history/finder.rs` 按会话 ID 合并来源。
  运行中优先显示实时记录，停止后优先显示历史卡片。身份或可见范围变化时丢弃索引和旧请求。

### 手动测试与发布

**手动测试时请做好隔离。** 设置 `ACA_HOME=<一个临时目录>`,配置、会话数据库和状态就都放在那里,不会碰到你真实的数据;
设置 `ACA_TMUX_SOCKET=<一个名字>` 则使用一个单独的 tmux 服务。
`aca ui --snapshot 100x30 [按键]` 可以把界面的一帧画成文字输出,不会真的执行任何操作。
如果你在某个 agent 会话里手动启动测试用的 agent,请先清除外层会话的环境变量(所有以 `CLAUDE` 开头的):
tmux 服务会把自己启动时的环境变量传给每一个会话,其中 `CLAUDE_SECURESTORAGE_CONFIG_DIR`
会让里面启动的 Claude 使用外层账号的登录。aca 自己启动 agent 时会去掉这些变量,但手写的测试脚本不会。

发布新版本:推送一个形如 `v0.1.0` 的 tag。`.github/workflows/release.yml` 里的流程会编译出安装脚本要下载的那些文件。
