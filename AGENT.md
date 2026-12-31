# AGENT.md — 给在本仓库工作的 AI / 开发者

本文件会被 `lac` 自动注入 system prompt（受 `instructions_max_chars` 预算约束，超出只保留头尾），因此保持精简：**新规则先并入已有条目，不写背景故事与重复推导。**

## 项目定位

`lac` 是纯 Rust、单二进制、单 crate 的终端编码代理：多 Provider 流式对话（OpenAI 兼容 / Anthropic / Ollama / 本地 Magpie 网关）+ 6 个核心工具（`read_file` / `write_file` / `edit_file` / `search` / `exec_command` / `skill`）+ 只读研究子智能体编排工具 `subagent` + stdio MCP + 渐进式披露技能 + 三级权限审批 + JSONL 会话 + ratatui 全屏 TUI 与 inline 两种界面 + `install / uninstall / skill / doctor / init / logs / help` 自管理命令。

**分工**：`lac` 负责高效（小请求体、稳定前缀、高 prompt 缓存命中、简洁工具面），模型负责准确率。不要在 lac 侧堆提示词、常驻文档或更多工具。

## 版本规则

**当前版本：1.0.25**

- 每次迭代（评审 / 功能 / 修复 / 优化 / 文档结构调整）`Cargo.toml.package.version` 末位 +1，不跳号不回退。版本单一来源：`--version`、`help`、`doctor`、日志、`package.sh` 产物名 `dist/lac-<版本>-<target>.tar.gz` 全部自动读取，禁止硬编码。
- 收尾必须：① 同步 `Cargo.toml` 与本文件“当前版本”（单测 `crate_version_matches_project_docs` 守卫）；② 迭代记录追加一行；③ 同步 `README.md`、`help` 主题与测试数量；④ `./package.sh` 并安装；⑤ 交付说明写出新版本号。
- 历史行只增不改；一次迭代的多项改动合并为一条记录。

## 常用命令

```bash
cargo check --all-targets
cargo test                                # 单元测试
cargo clippy --all-targets -- -D warnings # 必须零警告
cargo build                               # 产出 target/debug/lac
./package.sh                              # 白名单打包发行包
```

无真实 API Key 时用本地 mock 验证：对话走 mock OpenAI SSE（`--base-url http://127.0.0.1:PORT/v1`）；技能断言 system 只含索引、正文仅经 `skill` 工具进入；会话锁用临时 `HOME` 下两个并发进程；管理命令用临时 `HOME` + 临时 `PATH`；交互界面用 Python `pty`。**测试必须使用临时 `HOME` 与临时工作目录**（或 `lac --no-session`），绝不触碰真实 `~/.lac`。

## 必须保持的不变量

1. **历史一致性**：每次调用模型前 `repair_history` 补齐缺失的 tool result、丢弃孤儿 tool 消息；任何取消/出错路径都不得留下悬空的 `tool_calls`（中断时给当前及后续调用补错误结果）。
2. **取消语义**：Chat 与工具执行都要与取消信号 `select!`；工具 future 被 drop 时必须依靠 `GroupGuard` / `kill_on_drop` 终止整个子进程组。
3. **持久化**：`system` 消息永不落盘（每轮由缓存的静态 base prompt + 当前技能索引组装）；失败/中断轮次也要追加已完成的消息；追加起点 `before` 必须在 `repair_history` 之后计算。
4. **错误即文本**：工具错误以 `Error: ...` 作为 tool result 回传给模型自修正；只有 provider/IO 级故障才让 `run` 返回 `Err`。
5. **权限模型**：`Read` 自动放行；`Write` / `Execute` 依次经过 `allowed_commands`（仅 `exec_command`，且校验无 shell 控制符）→ `ApprovalMode`（auto / strict 拒绝 / prompt 交 Approver）→ 会话级 `session_allow`；审批描述来自 `describe_call`，写/改文件必须展示内容或 diff 预览。
6. **工作区边界**：`ToolContext::resolve_path` 统一解析路径并拒绝 `..` 与越界（含符号链接）；新增文件类工具必须走它，不得自行拼接路径。
7. **上下文压缩**：摘要切分点只能落在 `role == "user"` 的消息上（不拆 assistant `tool_calls` 与其 tool 结果）；硬折叠不得折叠 `[skill:` 开头的结果；仅当 `CompactReport.summarized == true` 才 `skills.reset_loaded()`；历史缺 system 消息时在索引 0 保留空占位 system（下次 `run()` 替换为真实 prompt 而不覆盖摘要）；折叠发生但无法摘要也要返回 `CompactReport`（`summarized=false`），不得静默丢失提示；摘要用结构化模板（目标/约束/已完成/决策/涉及文件/待办/关键上下文），长工具结果截断到上限，替换历史用 `split_off` 移动尾部（禁止整段克隆）。**自动压缩**低于 80% 窗口不得改写任何旧消息（保持 append-only 前缀命中缓存），超过才硬折叠/摘要（摘要不可逆，视为一次缓存失效）；显式 `/compact` / `/context compact` 为手动强制压缩，可低于阈值执行并立即改写为压缩结果；阈值判断必须计入固定工具 schema 开销（`tools::schema_tokens`）；轮次/上下文提示（65% 软提醒、剩余 ≤3 轮）不得改写 system 或旧消息，只能经 `append_tail_note` 追加在最新 user/tool 消息尾部。`/context stats` 展示窗口占比与组成（区分对话消息与固定系统提示/工具 schema 开销），`/context clear`（同 `/new`）清空消息/会话并重置技能加载状态，`/context export [path]` 默认写 `.lac/context.md`（经 `resolve_path` 边界校验）供后续对话引用。上下文窗口不得硬编码固定默认：`context_window` 配置为空时按当前 provider/model 推断（`infer_context_window`，如 gpt-4o 128k、Claude 200k、qwen2.5-coder 32k、Magpie freeauto 1m，未识别模型保守 32k），显式配置值优先；所有窗口判断、统计、压缩、头部显示与 doctor 统一走 `effective_context_window()`。`lac -cm`（`--config-model`）在交互终端打开模型配置弹窗，选择 Provider 并编辑模型/端点/API Key/上下文窗口（默认跟随模型自动推断，手改才显式覆盖；与推断值一致时不写入 `context_window`），仅原子写回 `~/.lac/config/config.toml` 的模型相关键（保留其它配置与注释）；API Key 仅掩码显示且绝不写入日志。
8. **max_turns 用尽不是错误**：发 `Notice`、置 `RunStats.limit_reached` 后正常返回，保留历史与进度。
9. **LLM 调用契约**：Anthropic 合并连续同角色消息并跳过空 assistant；OpenAI 兼容端点自定义 `base_url` 时可省略 API key；Anthropic `chat` 给 system、最后一个 tool、最新消息最后一个 block 打 `cache_control: {"type":"ephemeral"}`（合计在 4 个上限内），一次性 `complete` 不写缓存。流内/响应内 `error` 必须转 `Err`（不得静默返回空答案）并上报 `stop_reason`；截断（`length` / `max_tokens`）由引擎发可操作 `Notice` 并记 `llm.truncated`。瞬时故障（连接/读超时、408/425/429/5xx）统一由 `send_with_retry` 处理：有界指数退避、尊重 `Retry-After`、日志 `llm.retry`；流式重放仅在该轮尚无任何输出时允许（`retry_stream_after`）。HTTP 客户端禁止用覆盖整个响应体的总超时误杀长推理，只允许 `connect_timeout(15s)` + 可配 `stream_idle_timeout_secs` 流空闲超时。
10. **思考侧信道与 stdout 契约**：思考只走 `DeltaKind::Thinking` → `AgentEvent::ThinkingDelta` / `AssistantResponse.thinking`，禁止拼入 `text`、写入 `Message` / 会话 JSONL / 回传模型，也不参与上下文压缩与 token 估算。stdout 非 TTY 时只允许输出最终答案；思考（`✎ 思考:`）、工具轨迹、`Notice`、恢复与状态提示、统计走 stderr（`InlineState::detect` / `status_note` / `status_line`），颜色仅目标流为 TTY 时输出；TTY 下 inline 保持思考与工具轨迹在 stdout 暗色展示；TUI 思考区用 `render_thinking` 渲染 Markdown（正文统一蓝色斜体，代码块保留 syntect 语法高亮与 `CODE_BG`），回答正文保持默认前景色以区分。新增输出类型必须归入 answer 或 side 通道，禁止直接 `println!` 绕过（管理命令与 `--sessions` 等纯文本命令除外）。
11. **请求体量与 token 效率**：项目指令注入必须有字符预算（默认单文件 4000 / 合计 6000，`instructions_max_chars` / `instructions_total_max_chars`），超限保留头尾 + 截断标记 + 完整路径，超总预算的文件只留路径提示，记 `instructions.truncated`；禁止无上限注入巨型 `AGENTS.md`。Magpie 请求必须带当前会话 ID 的三个亲和头（`session_id` / `x-client-request-id` / `x-session-affinity`，仅 Magpie 启用），会话创建/恢复/`/new`/`/delete`/`/resume` 与 `/model`/`/provider` 重建 Provider 后重新绑定或清空。内置工具固定 6 个核心工具且 schema 总字节 < 3200（单测守卫），新增参数不得堆叠长文案；另有 1 个只读研究编排工具 `subagent`（权限 `Read`、独立上下文并行调查、单次 1–4 个任务、子 registry 仅含只读子集且排除 `subagent` 防递归、子轮次 ≤ min(parent `max_turns`, 8)、全局并发信号量、按任务公平截断、全部失败以 `Error:` 回传并置 `is_error`），含其 schema 总字节 < 4000（单测守卫）；`search` 合并列文件与搜内容，git 操作走 `exec_command`。`Usage.cached_tokens` 必须解析并在日志/结束统计体现；压缩阈值前请求前缀（system/tools/历史）保持稳定。多实例统一用 `--instance` / `LAC_INSTANCE` 注入日志、界面与 `x-lac-instance`，会话 ID 用 `create_new` 原子防碰撞。
12. **文件布局（`~/.lac`）**：所有产出集中在 `~/.lac`：全局配置 `config/config.toml`、全局技能 `config/skills/`、会话 `sessions/`、日志 `log/`；禁止在 `~/.config/lac`、`~/.local/share/lac`、`~/Library/Application Support/lac` 下新增全局文件（项目级 `.lac/config.toml`、`.lac/skills/` 随仓库）。路径必须经 `config.rs`（`lac_root_dir` / `global_config_dir` / `global_config_path` / `sessions_dir`）与 `log::default_data_log_dir` 推导，不得硬编码。首次启动（`log::init_early` 之前）必须调用 `migrate_legacy_layout`：不覆盖已有文件、仅移除空旧目录、失败不阻塞启动。`LAC_LOG_DIR` / `log_dir` 仍可覆盖日志目录。
13. **日志契约**：操作与报错都留结构化记录（事件名 + JSON；错误 error 级、`data.error` 写完整 anyhow 链、工具失败用 `excerpt` 限长），可带 `session` / `instance`，单行 append。绝不记录 API Key 等凭据；`log::init_early()` 必须在解析参数/加载配置前调用，配置加载后必须 `configure_from_config`（`log_enabled=false` 后不再写）；写入失败静默吞掉；未初始化时不写任何内容（零开销）；禁止每个 token / 每帧写日志；`debug` 大负载先判断 `is_enabled(Level::Debug)`。文件按天 `lac-YYYY-MM-DD.jsonl`、8MB 轮转保留 1 份、启动清理 14 天前日志；`lac logs --clear` 后必须 `reset_writer()` 再记录清除事件。
14. **跨进程会话锁与 ephemeral**：同一会话同时只允许一个进程写入。`--resume` / `/resume` 先经 `SessionStore::lock_session` 获取 `<id>.lock` 排他锁，失败必须报错退出且不写会话；`/new`、删除当前会话、进程退出时释放锁；锁文件不得被 `list`/`info` 当作会话读取。`--no-session`（`SessionStore::new_ephemeral`）下 `create` 返回 `"ephemeral"`、不建会话文件与锁文件、`append_messages` 为空操作，但 `--sessions` / `--resume` 仍可读既有会话。
15. **技能渐进式披露**：system 只允许注入 `Skills::index_prompt()` 索引（详细条目 ≤32 条、≤1800 字符，描述/触发词截断），绝不可把正文拼进 system；正文只能经 `skill` 工具结果（前缀 `[skill:<name>]`）进入会话，首次加载回正文与可选资源目录，重复加载只回短确认；禁用（`skills_enabled=false` 或 `/skills off`）时索引不注入且工具拒绝。发现优先级固定为内置 < 全局 < `skill_dirs` < 项目（逐级向上、越近越高），同名覆盖。超预算兜底不得退化为“模型看不见”：详细条目放不下的先追加仅名称列表（额外 ≤300 字符），仍放不下必须在索引末尾提示 `skill({"action":"list"})`；`action=list`（可带 `query`，按名称/描述/触发词 AND 过滤，单次 ≤50 条）不得注入 `[skill:` 标记；任何索引/list 路径都受字符预算约束。
16. **模型可操作性提示**：工具错误、截断与审批拒绝文案必须给出可执行下一步（不含已删除工具名）；`truncate_output` 的续读提示按工具区分（`exec_command` 建议重定向后 `read_file` 分页，`search` 建议缩小范围/提高上限）；`write_file` / `edit_file` 回执必须附带行号的结果片段（CRLF 文件自动适配 LF 片段）；`read_file` 超长单行改给 `cut` / `dd` 字节级截取指引。环境快照（日期 + git 分支，直读 `.git/HEAD`）只在 `Agent` 构造时读取一次，不得每轮刷新。
17. **只读并行批**：连续且 `Registry::is_read_only` 为真的 `tool_calls` 用 `join_all` 并发执行，结果与 `ToolEnd` 按调用顺序回填并按各自 `id` 对应；批内中断要给批内及后续所有调用补齐错误 tool result。写/执行类工具不得进入并行批，必须逐个审批执行；批次历史结构仍为「先 assistant 消息、后按序 tool 结果」。`subagent` 也是只读批成员：子智能体只拿到只读工具子集、独立消息历史与独立技能加载状态，不写父历史、不向父 UI 流式子事件，父取消时随 future drop 取消。
18. **TUI**：`Agent` 通过克隆共享 `Arc`，禁止对 `Arc<Agent>` 做 `get_mut`；只在状态变化时重绘、每 50ms tick 最多一帧、空闲零重绘、连续 delta 先合批；新增显示项按 `dirty` 懒渲染并支持折叠；`ToolStart` / `ToolEnd` 必须携带 tool-call `id`（只读并行后同名工具可能交错完成，禁止按名称匹配）；`ToolStart` 只携带预计算 `args_brief`，`ToolEnd` 的输出必须 move 进 `DisplayItem::Tool` 不得 clone，`build_lines` 内不重复计算 brief；思考项正文用 `render_thinking`（蓝色斜体 Markdown，代码块保留语法高亮），回答正文保持默认颜色；`build_lines` 必须按消息区宽度预折行（`push_wrapped_line`，按显示宽度拆 span 并保留样式），滚动范围、`item_starts` 与选中揭示统一使用可视行坐标，标题显示 `当前范围/总行数`；手动滚动（PgUp/PgDn、鼠标滚轮）设置 `stick_bottom=false` 且清除 `reveal_selected`，不得被当前选中项自动拉回，`reveal_selected` 仅在 Tab/↑↓/展开折叠后一次性揭示选中项，流式新内容仅在 `stick_bottom` 时跟随到底部；Tab 在消息区沿可展开项（Tool / Thinking，跳过 User / Assistant / Notice）循环跳转（Shift+Tab 反向），进入消息区时若当前选中项不可展开则回退到最近可展开项，Esc 在消息区返回输入框、在输入框退出；顶部标题栏实时显示 `上下文:对话/窗口 (占比) · 固定XX`（对话只算消息历史，清空后为 0；系统提示+工具 schema 固定开销单列；65% 黄色、80% 红色，与软提醒/自动压缩阈值一致），由 `AgentEvent::ContextStats` 在每轮请求前后/回复/工具结果/结束及斜杠命令后刷新，流式文本增量即时估算，不额外持锁；任何退出路径都要经 `TermGuard` 恢复终端（含关闭鼠标捕获 `DisableMouseCapture`）。
19. **性能与内存契约**：`Message::approx_tokens` 纯算术（禁止序列化整条消息）；工具 schema 只在 `Registry::schemas()` 首次构建（`register` 必须使缓存失效）；技能索引缓存于 `Skills`（`set_enabled` 清缓存，`/skills reload` 整体替换）；静态 system prompt 在 `Agent::new` 渲染一次（项目指令只读一次，禁止每轮读盘/重拼），每轮只追加技能索引；OpenAI / Ollama 请求体用借用式 `Serialize` 一次序列化（禁止先建 `Value` 树）；流式响应用 `LineBuffer` 按完整行解码（禁止逐 chunk `from_utf8_lossy` 或逐行 `drain` 的 O(n²)）；`truncate_output` 原地截断（未超限零拷贝）；只读工具不构建审批预览。会话写入用 `RecordRef` + `append_messages`（一次打开、`BufWriter` 批量写），读取用复用缓冲 `read_until`。所有启子进程的工具必须 `kill_on_drop`；`exec_command` 用 `read_capped` 边读边丢弃超限数据（禁止 `wait_with_output` 无界缓冲）；`read_file` 只保留请求窗口并保证页脚（含下一 `offset`）不被全局截断吃掉。`fs` 工具的同步 I/O 必须经 `blocking()`（`spawn_blocking`）。
20. **管理命令与 CLI 契约**：`install / uninstall / doctor / init / skill / logs / help` 在 `Config::load` 之前分发（`main::run_manage`），无 API Key 或配置损坏时也必须可用（`manage/skill.rs`、`manage/logs.rs` 配置失败退回默认/env），`doctor` 负责报告配置错误。管理命令 ANSI 只在自身 stdout 为 TTY 时输出（`manage::paint`），非终端纯文本。clap 启用 `subcommand_precedence_over_arg`；提示词以 `install`/`uninstall`/`skill`/`help` 等词开头时必须加引号或用 `--` 分隔，文档与帮助保留该提示。管理子命令错误由 `main::run_manage` 统一打印并以非零退出。
21. **安装安全与替换语义**：安装原语必须先用可执行魔数（ELF / Mach-O / PE）校验负载，先写同目录临时文件再原子改名，目标目录不可写时保存到临时目录并打印 `sudo mv`，任何失败路径都不得破坏现有二进制；`install_bytes` / `looks_like_executable` / `probe_version` 为共享原语，其他命令直接复用。未指定 `--to` 时优先原位替换 PATH 中第一个可用 `lac`（须 `--version` 输出 `lac ` 前缀校验，不得误替换同名无关程序），否则回落 `~/.local/bin`（或已在 PATH 的 `~/.cargo/bin`）；安装后自检版本并提示 PATH 阴影/重复副本；非交互环境必须显式 `--yes`。
22. **卸载安全**：只递归删除通过 `is_lac_owned_dir` 校验的 lac 所属目录（`~/.lac` 及其 `config` / `sessions` / `log`）；先删配置/数据与 PATH 符号链接、最后删可执行文件，中途失败保留二进制以便重跑；非交互必须显式 `--yes`；`--dry-run` 不得改动任何文件。
23. **发行打包**：必须走 `package.sh`，白名单仅允许 `lac` 与 `config.example.toml`；禁止打包 `AGENT.md` / `AGENTS.md` / `CLAUDE.md` / `LAC.md`、`skills/`、`README.md`，脚本自检不符即失败；版本号取自 `lac --version`，脚本不得硬编码。

## 代码地图

| 路径 | 职责 |
|---|---|
| `build.rs` | 注入 `LAC_TARGET`（`install` / `doctor` / 打包命名用） |
| `skills/` | 6 个内置技能 Markdown，`include_str!` 进二进制 |
| `src/main.rs` | CLI 分发（管理命令先于配置加载）、启动、inline REPL、`run_turn`、`handle_slash`；顶层错误记录 |
| `src/config.rs` | 分层配置（全局 < 项目 `.lac/config.toml` < `LAC_*` < CLI）、指令预算、Magpie 网关解析、`~/.lac` 路径助手与旧布局迁移 |
| `src/error.rs` | `ApprovalDecision`、`Permission`（Read < Write < Execute） |
| `src/log.rs` | JSONL 日志：`OnceLock<Logger>`（未初始化零开销）、按天 + 8MB 轮转 + 14 天清理、分级、`session` / `instance` 标签、`excerpt` / `error_anyhow` / `reset_writer` |
| `src/skills.rs` | 技能发现（内置 < 全局 < `skill_dirs` < 项目）、索引预算与超预算兜底、按需加载与去重、`SkillTool` |
| `src/engine/mod.rs` | `Agent`（静态 prompt 缓存、环境快照）、`AgentEvent`、ReAct 循环、只读并行批、`append_tail_note`、`repair_history`、埋点 |
| `src/engine/context.rs` | token 估算、`compact`、硬折叠、结构化摘要、`CompactReport` |
| `src/llm/` | 共享类型与 `LlmProvider`、`LineBuffer`、`send_with_retry` / `retry_stream_after`、`openai.rs` / `anthropic.rs` / `ollama.rs` 流式实现（`magpie` 复用 `openai.rs`） |
| `src/tools/mod.rs` | `Tool` / `Approver` trait、`Registry`（含 `read_only_subset`）、权限判定、`resolve_path`、`truncate_output`、`schema_tokens`、`ToolContext` |
| `src/tools/subagent.rs` | 只读研究子智能体编排：`subagent` 工具（独立上下文、并行任务、防递归、公平截断、日志埋点） |
| `src/tools/fs.rs` | `read_file` / `write_file` / `edit_file` / `search` |
| `src/tools/shell.rs` | `exec_command`（独立进程组、超时整组终止、`read_capped`） |
| `src/tools/approval.rs` | CLI 交互 / Auto / Strict 三种 Approver |
| `src/tools/mcp.rs` | stdio MCP 客户端，工具名 `mcp__<server>__<tool>` |
| `src/manage/*` | `mod`（子命令枚举与分发/共享辅助）、`logs`、`install`、`skill`、`uninstall`、`doctor`、`init`、`help` |
| `src/session.rs` | JSONL 会话存储、`create_new` 原子创建、`<id>.lock` 排他锁、ephemeral 模式 |
| `src/tui/` | `mod.rs` 全屏 TUI（脏标记合批重绘、思考项、按 `id` 匹配、审批弹窗、`TermGuard`）；`model_config.rs` `lac -cm` 模型配置弹窗；`markdown.rs` 高亮 |
| `src/ui.rs` | inline 渲染：`InlineState::detect`、`Lanes` 双通道（answer / side）、`status_note` / `status_line`、banner、会话列表 |

## 迭代记录

| 版本 | 日期 | 变更摘要 |
|---|---|---|
| 1.0.1 | 2026-12-30 | 主体成型：多 Provider 流式对话、工具与 MCP、三级审批、TUI、JSONL 会话与压缩、`install/update/uninstall/skill/doctor/init/help`、渐进式技能及索引超预算兜底（55 tests） |
| 1.0.2 | 2026-12-30 | 性能优化：`approx_tokens` 零分配、schema 与技能索引缓存、入参一次序列化、`LineBuffer` 修多字节撕裂、`read_file` 单遍取窗、`exec_command` 边读边截断、MCP 并行、TUI 脏标记合批（65 tests） |
| 1.0.3 | 2026-12-30 | 上下文工程：静态 prompt 缓存、只读工具 `join_all` 并行、`ToolEnd` 输出 move、fs 阻塞 I/O 下沉、Anthropic cache 断点、结构化摘要、`read_file` 主动分页（72 tests） |
| 1.0.4 | 2026-12-30 | `src/log.rs` JSONL 操作/错误日志 + `lac logs` 命令、`log_*` 配置与 `LAC_LOG*` 环境变量、`doctor` 展示日志目录（80 tests） |
| 1.0.5 | 2026-12-30 | 接入本地 Magpie 网关：`provider=magpie`、网关地址自动发现、调用方标识头、`doctor --net` 探测（82 tests） |
| 1.0.6 | 2026-12-30 | 会话亲和头（`session_id` 等）命中上游 prompt 缓存；项目指令字符预算与头尾裁剪；25% 软折叠（1.0.8 改为 80% 硬阈值）；精简工具描述（86 tests） |
| 1.0.7 | 2026-12-30 | `package.sh` 统一打包并白名单校验，排除 `AGENT.md` 与 `skills/` 避免白耗 system token |
| 1.0.8 | 2026-12-30 | 思考过程输出（`DeltaKind` / `ThinkingDelta`）；缓存优先（`cached_tokens`、80% 硬阈值前不改前缀）；工具 10 → 6（`list_files`+`grep` 合并为 `search`，删 git 专用工具）；`--instance` 多实例与 `create_new` 防碰撞；包内只留 `lac` 与配置模板（91 tests） |
| 1.0.9 | 2026-12-30 | 版本单一来源 `Cargo.toml` + 打包名带版本；删除 `lac update` 自更新与遗留兼容别名（`grep`/`list` 模式、`--yolo`、未文档化取值）；清理死代码（87 tests） |
| 1.0.10 | 2026-12-30 | 文件布局统一到 `~/.lac`（config / sessions / log），启动自动迁移旧系统目录，`uninstall` 适配与 `--keep-*`（90 tests） |
| 1.0.11 | 2026-12-30 | 让模型少走一步：截断/报错/拒绝给出下一步、`write`/`edit` 回执带行号片段、预算尾部提示 `append_tail_note`、估算计入 schema、`search context`、环境快照、跨进程会话锁（97 tests） |
| 1.0.12 | 2026-12-30 | 思考侧信道彻底隔离（不进 `text` / 历史 / 会话）；非 TTY stdout 只输出答案，副作用信息全走 stderr；`ui.rs` 重构为 `Lanes` 双通道（100 tests） |
| 1.0.13 | 2026-12-30 | `--no-session` ephemeral 模式（不落盘不加锁）；清理冒烟脚本未隔离 `HOME` 造成的会话污染并归档 56 个测试会话（101 tests） |
| 1.0.14 | 2026-12-30 | 九项优化：流式/响应 `error` 与 `stop_reason` 上抛（截断发 `Notice`）、瞬时故障重试 `send_with_retry`、Anthropic 滚动缓存断点、`search` 相对路径 glob 与 `.gitignore` 目录忽略、`edit_file` CRLF 适配、`read_file` 超长行指引、流空闲超时替代总超时、`exec_command` 非零退出 `is_error`、`search context` 去重与 `literal`、最后一轮收尾提示；全仓清理命名残留（112 tests） |
| 1.0.15 | 2026-12-30 | `AGENT.md` 压缩重构（49KB → 24KB）：迭代记录由逐条长段落压成单行摘要；不变量 30 条合并去重为 23 条（TUI 两条合一、性能/内存/会话/子进程四条合一、安装两条合一、管理命令与 CLI 两条合一、LLM 调用与失败重试合一），修正编号乱序为连续；代码地图去掉实现细节与重复说明，删除过时测试计数与重复段落；章节顺序调整为不变量前置，使 4000 字符注入预算的头段落在规则上（112 tests） |
| 1.0.16 | 2026-12-30 | 模型侧体验优化：内置技能清除已删工具名（grep/list_files → search）、未知工具错误列可用工具并提示 search、`exec_command` 超时保留超时前输出且 stdout/stderr 共享输出预算避免截断 stderr、`search` 上限按命中行计而非上下文行、`write_file` 回执区分创建/覆盖并给出原行数、`read_file` 越界 offset 改为带有效范围的可操作错误、工具参数 JSON 解析错误指明工具名（119 tests） |
| 1.0.17 | 2026-12-30 | 性能与部署体积：release 启用 fat LTO；裁剪依赖特性（syntect 去 onig/plist/yaml 改纯 Rust `regex-fancy`、tokio 去 `full` 只留所需、futures 去 executor/async-await、chrono 去 oldtime/wasm、rustyline 去 custom-bindings/文件历史），依赖树减少约三分之一；TUI 语法高亮资源改为首次代码块渲染时懒加载；`read_file`/`search` 合法 UTF-8 零拷贝；`search` 无命中文件跳过行收集（先扫命中行号再组装输出）（119 tests） |
| 1.0.18 | 2026-12-30 | 斜杠命令 Tab 自动补全：输入 / 后按 Tab 匹配并循环切换命令，`/skills`、`/provider`、`/approval`、`/resume` 同时补全子命令/取值；TUI 与 inline REPL 共用同一补全逻辑，TUI 底部提示显示当前项与说明；无匹配或命令已完整时 Tab 仍切换焦点（124 tests） |
| 1.0.19 | 2026-12-30 | 上下文管理：`/context stats` 展示窗口（支持 1m）/已用占比/系统提示+工具 schema+消息组成/剩余与阈值状态；`/context clear` 清空消息与会话并重置技能加载，后续对话不再依赖旧上下文；`/compact` 与 `/context compact` 改为手动强制压缩（不受 80% 阈值限制，输出压缩前后 tokens 占比）；`/context export [path]` 导出 Markdown 上下文（默认 `.lac/context.md`，经工作区边界校验）供后续对话引用（130 tests） |
| 1.0.20 | 2026-12-30 | 模型配置弹窗：`lac -cm`（`--config-model`）打开 ratatui 弹窗，选择 OpenAI / Anthropic / Ollama / Magpie 并配置对应模型、Base URL、API Key（掩码）与上下文窗口（支持 128k / 1m）；逐 Provider 草稿与校验、Esc 脏确认、跨平台保存；`toml_edit` 原子写回全局 `config.toml` 仅更新模型键并保留其它配置/注释；`-cm` 在 `--` 前预处理为长参数（143 tests） |
| 1.0.21 | 2026-12-30 | TUI 工具/思考项跳转：消息区 `Tab` / `Shift+Tab` 在所有可展开项（工具调用、思考项）间循环跳转并自动滚动到可见，`Esc` 从消息区返回输入框；空状态与底部提示同步，补充跳转单测（145 tests） |
| 1.0.22 | 2026-12-30 | TUI 顶部实时上下文占比：标题栏显示 `上下文:已用/窗口 (百分比)`，按 65% / 80% 阈值变色；`Agent::context_stats` 统一统计，`AgentEvent::ContextStats` 在请求前后、回复、工具结果与流式文本增量时刷新，斜杠命令/清空/恢复后同步；新增头部标签与统计事件单测（147 tests） |
| 1.0.23 | 2026-12-30 | 上下文窗口按模型推断与清空显示修正：`Config.context_window` 改为可选显式覆盖，新增 `infer_context_window` 按 provider/model 推断（gpt-4o 128k、Claude 200k、qwen2.5-coder 32k、group/freeauto 1m、未知 32k），`effective_context_window()` 统一用于引擎阈值/统计/压缩/doctor/TUI；弹窗上下文窗口随模型自动跟随、手改才写显式值；TUI 头部改为 `上下文:对话/窗口 (占比) · 固定XX`，`/context stats` 分列对话消息与固定系统提示/工具 schema，`/context clear` 后对话显示 0（150 tests） |
| 1.0.24 | 2026-12-30 | TUI 长内容滚动与思考渲染增强：思考过程改用 Markdown 渲染并统一蓝色斜体（代码块保留 syntect 语法高亮与底色），回答正文保持默认颜色区分；消息区按显示宽度预折行，滚动范围/选中偏移/标题 `当前范围/总行数` 均按可视行计算，修复长内容无法滚动到底及选中项自动拉回；新增鼠标滚轮捕获与 `TermGuard` 关闭捕获，流式输出时手动滚动不被拉回；补充思考着色/代码高亮与折行单测（152 tests） |
| 1.0.25 | 2026-12-31 | 子智能体调度（只读研究型）：新增 `subagent` 工具（`Permission::Read`），可并行调度 1–4 个独立调查任务；子智能体使用独立消息历史/技能加载状态与只读工具子集（`read_file`/`search`/`skill`，排除 `subagent` 防递归），子轮次上限 `min(parent max_turns, 8)`、全局并发 4；子 system prompt 自动切换为只读研究规则；按任务公平截断并汇总标题/轮次/工具调用/tokens/结论/失败，全部失败以 `Error:` 回传并置 `is_error`；补充独立上下文、并行、防递归、失败聚合、轮次上限、公平截断与 schema 预算单测（160 tests） |

（每行括号内为当时的 `cargo test` 数量，均为 clippy 零警告、mock 端到端与回归通过。）

## 扩展指南

- **新增工具**：在 `src/tools/` 实现 `Tool` 并在 `register_builtin_tools` 注册；写/执行类需在 `describe_call` 补审批预览；`Read` 工具会与相邻只读调用并发，必须线程安全且不改共享状态（阻塞 I/O 走 `blocking()`）；补单测。`subagent` 例外：由 `main.rs::build_agent` 在 MCP 连接后单独注册，保持 `register_builtin_tools` 固定 6 个核心工具。
- **新增 Provider**：实现 `LlmProvider::chat`（按 `DeltaKind::Text` / `Thinking` 回调、累积 `ToolCallAccumulator`、独立 `thinking`、解析 `Usage.cached_tokens` 与 `stop_reason`）与 `complete`，在 `ProviderKind`、`build_provider`、`config.rs` 的 `FromStr` / `effective_*` 接线；复用 `send_with_retry` 与 `http_client`。
- **新增斜杠命令**：改 `main.rs::handle_slash` 与 `help_lines`，并同步 `SLASH_COMMANDS` / `SLASH_SUBCOMMANDS`（Tab 补全）；刷新 TUI 显示时在 `tui/mod.rs::submit` 处理（参考 `/resume`、`/new`）。
- **新增 TUI 快捷键**：`tui/mod.rs::handle_key`，并在底部提示栏补说明。
- **新增管理子命令**：在 `manage/mod.rs` 的 `Command` 加变体与 `run` 分支，实现 `manage/<name>.rs`；新主题同步 `manage/help.rs` 的 `TOPICS` / `topic_body` / 总览与测试。
- **新增内置技能**：在 `skills/` 新增精简 Markdown（建议正文 ≤400 字），在 `src/skills.rs::BUILTINS` 登记并 `include_str!`；索引预算有限，不写营销式长描述；新字段同步 `parse_skill_text` 与帮助。用户/项目技能无需改代码。
- **改动技能加载或折叠**：保持 `MARKER` 前缀与 `context.rs` 跳过逻辑一致；任何丢弃历史消息的压缩路径都要重置已加载集合。
- **新增行为/报错路径**：用 `crate::log` 记录（普通 `info`、拒绝 `warn`、失败 `error_anyhow`，长文本 `excerpt`），遵守不变量 13；返回 `Err` 前先记录，避免只靠顶层 `app.error` 丢细节。
- **改流式解析**：OpenAI / Ollama 以 `\n` 分行（`trim_cr`），Anthropic 以空行分事件；全部走 `LineBuffer`，并在流结束时补发换行刷新最后一行/事件。
- **改行为**：同步 `README.md`、`config.example.toml`、`manage/help.rs` 与本文件，并按顶部规则 +1 版本号与追加记录。
- **改性能相关代码**：遵守不变量 18–19；热路径（每轮 `run` / 每帧 `draw` / 每个 chunk / 每条消息 / 每次工具调用）禁止新增整段序列化、深拷贝、无界缓冲或逐行重排；改动后跑 `cargo test`、`cargo clippy --all-targets` 与既有回归脚本（隔离 `HOME`）。

## 风格约定

- 错误信息、提示、帮助文本用简体中文；标识符与注释用英文。
- 优先 `anyhow::Result` + `with_context`；避免 `unwrap()`（测试可用）。
- 对模型可见的输出控制长度并给可继续操作的提示。
- 提交前必须通过 `cargo test` 与 `cargo clippy --all-targets -- -D warnings`（零警告）。
