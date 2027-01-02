# CHANGELOG — lac 迭代记录

版本单一来源为 `Cargo.toml.package.version`；每行括号内为当时的 `cargo test` 数量，均为 clippy 零警告、mock 端到端与回归通过。

| 版本 | 日期 | 变更摘要 |
|---|---|---|
| 1.0.1 | 2026-12-30 | 主体成型：多 Provider 流式对话、工具与 MCP、三级审批、TUI、JSONL 会话与压缩、`install/update/uninstall/skill/doctor/init/help`、渐进式技能及索引超预算兜底（55 tests） |
| 1.0.2 | 2026-12-30 | 性能优化：`approx_tokens` 零分配、schema 与技能索引缓存、入参一次序列化、`LineBuffer` 修多字节撕裂、`read_file` 单遍取窗、`exec_command` 边读边截断、MCP 并行、TUI 脏标记合批（65 tests） |
| 1.0.3 | 2026-12-30 | 上下文工程：静态 prompt 缓存、只读工具 `join_all` 并行、`ToolEnd` 输出 move、fs 阻塞 I/O 下沉、Anthropic cache 断点、结构化摘要、`read_file` 主动分页（72 tests） |
| 1.0.4 | 2026-12-30 | `src/log.rs` JSONL 操作/错误日志 + `lac logs` 命令、`log_*` 配置与 `LAC_LOG*` 环境变量、`doctor` 展示日志目录（80 tests） |
| 1.0.5 | 2026-12-30 | 接入本地 Magpie 网关：`provider=magpie`、网关地址自动发现、调用方标识头、`doctor --net` 探测（82 tests） |
| 1.0.6 | 2026-12-30 | 会话亲和头（`session_id` 等）命中上游 prompt 缓存；项目指令字符预算与头尾裁剪；25% 软折叠（1.0.8 改为 80% 硬阈值）；精简工具描述（86 tests） |
| 1.0.7 | 2026-12-30 | `package.sh` 统一打包并白名单校验，排除 `AGENTS.md` 与 `skills/` 避免白耗 system token |
| 1.0.8 | 2026-12-30 | 思考过程输出（`DeltaKind` / `ThinkingDelta`）；缓存优先（`cached_tokens`、80% 硬阈值前不改前缀）；工具 10 → 6（`list_files`+`grep` 合并为 `search`，删 git 专用工具）；`--instance` 多实例与 `create_new` 防碰撞；包内只留 `lac` 与配置模板（91 tests） |
| 1.0.9 | 2026-12-30 | 版本单一来源 `Cargo.toml` + 打包名带版本；删除 `lac update` 自更新与遗留兼容别名（`grep`/`list` 模式、`--yolo`、未文档化取值）；清理死代码（87 tests） |
| 1.0.10 | 2026-12-30 | 文件布局统一到 `~/.lac`（config / sessions / log），启动自动迁移旧系统目录，`uninstall` 适配与 `--keep-*`（90 tests） |
| 1.0.11 | 2026-12-30 | 让模型少走一步：截断/报错/拒绝给出下一步、`write`/`edit` 回执带行号片段、预算尾部提示 `append_tail_note`、估算计入 schema、`search context`、环境快照、跨进程会话锁（97 tests） |
| 1.0.12 | 2026-12-30 | 思考侧信道彻底隔离（不进 `text` / 历史 / 会话）；非 TTY stdout 只输出答案，副作用信息全走 stderr；`ui.rs` 重构为 `Lanes` 双通道（100 tests） |
| 1.0.13 | 2026-12-30 | `--no-session` ephemeral 模式（不落盘不加锁）；清理冒烟脚本未隔离 `HOME` 造成的会话污染并归档 56 个测试会话（101 tests） |
| 1.0.14 | 2026-12-30 | 九项优化：流式/响应 `error` 与 `stop_reason` 上抛（截断发 `Notice`）、瞬时故障重试 `send_with_retry`、Anthropic 滚动缓存断点、`search` 相对路径 glob 与 `.gitignore` 目录忽略、`edit_file` CRLF 适配、`read_file` 超长行指引、流空闲超时替代总超时、`exec_command` 非零退出 `is_error`、`search context` 去重与 `literal`、最后一轮收尾提示；全仓清理命名残留（112 tests） |
| 1.0.15 | 2026-12-30 | `AGENTS.md` 压缩重构（49KB → 24KB）：迭代记录由逐条长段落压成单行摘要；不变量 30 条合并去重为 23 条（TUI 两条合一、性能/内存/会话/子进程四条合一、安装两条合一、管理命令与 CLI 两条合一、LLM 调用与失败重试合一），修正编号乱序为连续；代码地图去掉实现细节与重复说明，删除过时测试计数与重复段落；章节顺序调整为不变量前置，使 4000 字符注入预算的头段落在规则上（112 tests） |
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
| 1.0.26 | 2027-01-01 | AI 视角评审九项落地：① 一次性尾部提示加 transient 标记（`TRANSIENT_NOTE_MARKER`），落盘前与恢复旧会话时剥离（修会话污染）；② 空回答（无文本/无工具/非截断）发 Notice + 记 `llm.empty_response` 并发一次无工具收尾请求，仍空则输出兜底说明；③ `LlmProvider::scoped` 给子智能体派生 Magpie 亲和作用域，`llm.response` 补 `cache_hit_percent`/估算与 `llm.cache_drop` 归因；④ `llm.error` 在最新消息尾部留 transient 交接提示；⑤ 折叠标记附来源工具名与参数并提示重新获取；⑥ 轮次用尽经 `complete` 生成无工具交接总结（`turn.handoff`）；⑦ 同批相同只读调用只执行一次（`tool.dedup`）并按 id 回填；⑧ 子智能体汇总附「涉及」工具/路径摘要，日志带 `scope`；⑨ `TokenCalibration` 按 provider/model 学习 `prompt_tokens/估算` 比值（≥2 样本生效），阈值与 `/context stats` 用 `ContextManager::with_scale` 校准。新增对应单测（169 tests） |
| 1.0.27 | 2027-01-01 | 可配置上下文压缩：新增 `[compact]` 配置规则（`enabled` 当前对话自动压缩开关 + 3 个压缩比 `soft_ratio` 默认 0.65 / `hard_ratio` 默认 0.80 / `keep_ratio` 默认 0.50，加载时校验合法性并报错）；`ContextManager::with_settings` 与 `ContextStats` 携带 `CompactConfig`，阈值/软提醒/摘要保留尾部/`/context stats`/TUI 配色全部读取配置，关闭时标题栏追加「压缩:关」；`enabled=false` 跳过自动折叠、摘要与软提醒（手动 `/compact` 仍可用）；新增 `/compact on\|off\|status` 仅对当前对话生效（不写回配置文件、日志 `compact.toggle`、Tab 补全）；修正 `config.example.toml` 中 `[mcp.example]` 位置；同步 init 模板/help/README；AGENTS.md 明确回归按改动范围执行、未改动模块不复测（175 tests） |
| 1.0.28 | 2027-01-01 | 检查问题与性能压榨：P0 修复 TUI 超长会话 u16 行号/滚动截断（改 usize 可视窗口切片）、空回答收尾请求接入 Ctrl-C 取消、TUI 头栏百分比与配色口径统一为 `used()/window`、`merge_partial` 拒绝非法 provider/approval/context_window、删除重复死分支并修正折叠字符数统计；P1 缓存 system prompt token/工具 schema token/逐消息 `approx_tokens`（带代际与失效），门控 debug 日志重算，工具调用复用 `args_brief`/减少只读批去重与输出克隆，子智能体共享 reqwest Client 与技能索引，TUI 按 item 缓存渲染行并去掉二次 wrap，OpenAI SSE 借用式解析；P2 会话列表轻量头部扫描、日志 BufWriter 缓冲与单次时间戳、grep 正则缓存/单遍扫描/edit_file 早停、ToolCall 参数解析缓存、Markdown 流式事件解析（180 tests） |
| 1.0.29 | 2027-01-01 | `AGENTS.md` 重构：23 条冗长不变量合并为 13 条主题规则，并压至 3997 字符以在默认 4000 字符注入预算内全量注入零截断（此前 22888 字符只注头尾，中段规则不可见）；迭代史移至 `CHANGELOG.md`，代码地图/扩展指南/风格约定移至 `DEVELOPMENT.md`；修正 1.0.28 迭代行落在表格外的问题（180 tests） |
