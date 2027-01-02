# DEVELOPMENT.md — 开发参考

硬不变量以 `AGENTS.md` 为准（会全量注入 system prompt，因此只保留精简规则）；迭代史见 `CHANGELOG.md`。本文件放不进注入预算的代码地图、扩展接线与风格约定，改代码时按需读取。

## 代码地图

| 路径 | 职责 |
|---|---|
| `build.rs` | 注入 `LAC_TARGET`（`install` / `doctor` / 打包命名用） |
| `skills/` | 6 个内置技能 Markdown，`include_str!` 进二进制 |
| `src/main.rs` | CLI 分发（管理命令先于配置加载）、启动、inline REPL、`run_turn`、`handle_slash`；顶层错误记录 |
| `src/config.rs` | 分层配置（全局 < 项目 `.lac/config.toml` < `LAC_*` < CLI）、指令预算、Magpie 网关解析、`~/.lac` 路径助手与旧布局迁移 |
| `src/error.rs` | `ApprovalDecision`、`Permission`（Read < Write < Execute） |
| `src/log.rs` | JSONL 日志：`OnceLock<Logger>`、按天 + 8MB 轮转 + 14 天清理、分级、`session`/`instance` 标签、`excerpt`/`error_anyhow`/`reset_writer`/`flush` |
| `src/skills.rs` | 技能发现（内置 < 全局 < `skill_dirs` < 项目）、索引预算与超预算兜底、按需加载与去重、`SkillTool` |
| `src/engine/mod.rs` | `Agent`（静态 prompt 缓存、环境快照）、`AgentEvent`、ReAct 循环、只读并行批、`append_tail_note`、`repair_history`、埋点 |
| `src/engine/context.rs` | token 估算、`compact`、硬折叠、结构化摘要、`CompactReport` |
| `src/llm/` | 共享类型与 `LlmProvider`、`LineBuffer`、`send_with_retry`/`retry_stream_after`、`openai.rs`/`anthropic.rs`/`ollama.rs` 流式实现（`magpie` 复用 `openai.rs`） |
| `src/tools/mod.rs` | `Tool`/`Approver` trait、`Registry`（含 `read_only_subset`）、权限判定、`resolve_path`、`truncate_output`、`schema_tokens`、`ToolContext` |
| `src/tools/subagent.rs` | 只读研究子智能体编排：`subagent` 工具（独立上下文、并行任务、防递归、公平截断、日志埋点） |
| `src/tools/fs.rs` | `read_file` / `write_file` / `edit_file` / `search` |
| `src/tools/shell.rs` | `exec_command`（独立进程组、超时整组终止、`read_capped`） |
| `src/tools/approval.rs` | CLI 交互 / Auto / Strict 三种 Approver |
| `src/tools/mcp.rs` | stdio MCP 客户端，工具名 `mcp__<server>__<tool>` |
| `src/manage/*` | `mod`（子命令枚举与分发/共享辅助）、`logs`、`install`、`skill`、`uninstall`、`doctor`、`init`、`help` |
| `src/session.rs` | JSONL 会话存储、`create_new` 原子创建、`<id>.lock` 排他锁、ephemeral 模式、`info/list` 轻量头部扫描 |
| `src/tui/` | `mod.rs` 全屏 TUI（脏标记合批重绘、行缓存、思考项、按 `id` 匹配、审批弹窗、`TermGuard`）；`model_config.rs` `lac -cm` 模型配置弹窗；`markdown.rs` 高亮 |
| `src/ui.rs` | inline 渲染：`InlineState::detect`、`Lanes` 双通道（answer / side）、`status_note`/`status_line`、banner、会话列表 |

## 扩展指南

- **新增工具**：在 `src/tools/` 实现 `Tool` 并在 `register_builtin_tools` 注册；写/执行类需在 `describe_call` 补审批预览；`Read` 工具会与相邻只读调用并发，必须线程安全且不改共享状态（阻塞 I/O 走 `blocking()`）；补单测。`subagent` 例外：由 `main.rs::build_agent` 在 MCP 连接后单独注册，保持 `register_builtin_tools` 固定 6 个核心工具。
- **新增 Provider**：实现 `LlmProvider::chat`（按 `DeltaKind::Text`/`Thinking` 回调、累积 `ToolCallAccumulator`、独立 `thinking`、解析 `Usage.cached_tokens` 与 `stop_reason`）与 `complete`，在 `ProviderKind`、`build_provider`、`config.rs` 的 `FromStr`/`effective_*` 接线；复用 `send_with_retry` 与 `http_client`。
- **新增斜杠命令**：改 `main.rs::handle_slash` 与 `help_lines`，并同步 `SLASH_COMMANDS`/`SLASH_SUBCOMMANDS`（Tab 补全）；刷新 TUI 显示时在 `tui/mod.rs::submit` 处理（参考 `/resume`、`/new`）。
- **新增 TUI 快捷键**：`tui/mod.rs::handle_key`，并在底部提示栏补说明。
- **新增管理子命令**：在 `manage/mod.rs` 的 `Command` 加变体与 `run` 分支，实现 `manage/<name>.rs`；新主题同步 `manage/help.rs` 的 `TOPICS`/`topic_body`/总览与测试。
- **新增内置技能**：在 `skills/` 新增精简 Markdown（建议正文 ≤400 字），在 `src/skills.rs::BUILTINS` 登记并 `include_str!`；索引预算有限，不写营销式长描述；新字段同步 `parse_skill_text` 与帮助。用户/项目技能无需改代码。
- **改动技能加载或折叠**：保持 `MARKER` 前缀与 `context.rs` 跳过逻辑一致；任何丢弃历史消息的压缩路径都要重置已加载集合。
- **新增行为/报错路径**：用 `crate::log` 记录（普通 `info`、拒绝 `warn`、失败 `error_anyhow`，长文本 `excerpt`），返回 `Err` 前先记录，避免只靠顶层 `app.error` 丢细节。
- **改流式解析**：OpenAI / Ollama 以 `\n` 分行（`trim_cr`），Anthropic 以空行分事件；全部走 `LineBuffer`，并在流结束时补发换行刷新最后一行/事件。
- **改性能相关代码**：热路径（每轮 `run` / 每帧 `draw` / 每个 chunk / 每条消息 / 每次工具调用）禁止新增整段序列化、深拷贝、无界缓冲或逐行重排；改动后跑 `cargo test`、`cargo clippy --all-targets`，并只复跑覆盖改动模块的回归脚本（隔离 `HOME`），未改动模块不复测。

## 风格约定

- 错误信息、提示、帮助文本用简体中文；标识符与注释用英文。
- 优先 `anyhow::Result` + `with_context`；避免 `unwrap()`（测试可用）。
- 对模型可见的输出控制长度并给可继续操作的提示。
- 提交前必须通过 `cargo test` 与 `cargo clippy --all-targets -- -D warnings`（零警告）。
