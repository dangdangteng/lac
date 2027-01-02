# AGENTS.md — lac 不变量
**当前版本：1.0.29** · 注入 system prompt（4000 字符），全量零截断；新规则并入已有条目，迭代史见 `CHANGELOG.md`。

**定位**：纯 Rust 单 crate 终端编码代理（多 Provider、6 工具 + `subagent`、技能、三级审批、JSONL 会话、TUI/inline）。lac 负责小请求体与高缓存命中；模型负责准确率。

**版本**：每次迭代 `Cargo.toml.package.version` 末位 +1（单一来源）；收尾同步 README、追加 `CHANGELOG.md`、打包安装与探针。`cargo check --all-targets` / `cargo test` / `cargo clippy --all-targets -- -D warnings` 必跑；mock/pty/回归用临时 `HOME` + 临时目录（或 `--no-session`），禁碰真实 `~/.lac`，只跑覆盖改动模块及调用链的脚本，未改动模块不复测。

## 不变量

1. **历史/取消/持久化**：调用前 `repair_history` 补 tool result、弃孤儿，取消/出错补齐悬空 `tool_calls`；Chat 与工具与 `cancel` 做 `select!`，工具 drop 靠 `GroupGuard`/`kill_on_drop` 杀组。`system` 不落盘（base prompt + 技能索引缓存），失败轮也追加已完成消息，`before` 在修复后算；`append_tail_note`（`TRANSIENT_NOTE_MARKER`）仅本请求有效，落盘/恢复剥离，只追加最新 user/tool 尾部。
2. **错误与可操作性**：工具错误以 `Error: ...` 回传自修正，仅 provider/IO 故障使 `run` 返 `Err`；文案给可执行下一步、不含已删工具名；`write`/`edit` 回执附行号片段，`read_file` 超长行给 `cut`/`dd` 指引；环境快照仅构造 `Agent` 时读一次。
3. **权限与路径**：`Read` 放行；`Write`/`Execute` 经 `allowed_commands`（拒 shell 控制符）→ `ApprovalMode` → `session_allow`，`describe_call` 展示内容或 diff。文件工具必走 `ToolContext::resolve_path`（拒 `..` 与越界含符号链接）。
4. **压缩与上下文**：`[compact]`（`enabled`/`soft_ratio=0.65`/`hard_ratio=0.80`/`keep_ratio=0.50`，加载校验报错）；`/compact on|off|status` 仅切当前对话不写配置（记 `compact.toggle`），关闭跳过自动压缩但手动 `/compact` 仍强制。低于 `hard_ratio` 不改旧消息保缓存前缀；摘要仅切 user 边界、按 `keep_ratio` 留尾、跳 `[skill:`、仅 `summarized==true` 才重置技能、缺 system 留空占位、折叠附来源/字符数/续取提示、无摘要也返 `CompactReport`、`split_off` 禁克隆。阈值计入 `schema_tokens` 并用 `TokenCalibration`，`/context stats`/TUI 配色读 `CompactConfig`；窗口统一 `effective_context_window()`；API Key 掩码不入日志。
5. **LLM 与轮次**：Anthropic 合并同角色、≤4 个 `cache_control: ephemeral`，`complete` 不写缓存；自定义 `base_url` 可省 key。流/响应 `error` 转 `Err`、报 `stop_reason`；截断/空回答/轮次用尽发 `Notice`（`llm.truncated`/`llm.empty_response`，空回答并发无工具收尾接入 `cancel`，末轮无文本经 `complete` 生成 `turn.handoff`），禁 rc=0 + 空 stdout；记估算/缓存命中与 `llm.cache_drop`。瞬时故障走 `send_with_retry`（有界退避、仅无输出重放流）；禁总超时，用 `connect_timeout(15s)` + `stream_idle_timeout_secs`。
6. **思考与 stdout**：思考仅走 `DeltaKind::Thinking` → `AgentEvent::ThinkingDelta`，禁入 `text`/`Message`/会话/回传模型、不参与压缩与估算。非 TTY stdout 只出最终答案，其余走 stderr（`Lanes`）；TUI `render_thinking` 蓝色斜体 Markdown；新输出归 answer/side 禁直接 `println!`（管理命令除外）。
7. **预算与亲和**：项目指令单文件 4000 / 合计 6000 字符，超限留头尾+标记+路径记 `instructions.truncated`；核心 schema <3200B、含 `subagent` <4000B。Magpie 三亲和头在会话变更/provider 重建后重绑或清空；`subagent` 经 `scoped` 派 `<父会话>-sub<call>-<index>` 并记 `scope`；`--instance` 注入日志/UI/`x-lac-instance`，会话 `create_new` 防碰撞。
8. **布局/日志/锁**：产出集中 `~/.lac`（路径经 `config.rs`），禁写旧系统目录；`init_early` 前 `migrate_legacy_layout`。日志结构化 append（`error_anyhow`/`excerpt`），禁记凭据，失败静默、零开销，禁每 token/每帧写，debug 先 `is_enabled(Debug)`；按天轮转清理。`--resume` 经 `lock_session` 持 `<id>.lock`，失败不写会话，`/new`/删当前/退出释放；`--no-session` ephemeral 不建文件与锁。
9. **技能**：system 只注 `Skills::index_prompt()`（≤1800 字符），正文仅经 `skill` 工具（`[skill:<name>]`）；禁用不注入且拒绝。发现内置 < 全局 < `skill_dirs` < 项目；超预算补名称列表并提示 `skill({"action":"list"})`，`list` 不注入 `[skill:` 标记。
10. **只读并行批/subagent**：连续只读调用 `join_all` 并发、按序与 `id` 回填，写/执行逐个审批，中断补齐错误结果，同批相同调用只执行一次（`tool.dedup`）。`subagent` 1–4 任务、子轮次 ≤ `min(parent max_turns, 8)`、全局并发 4、只读子集排除自身、独立历史与技能、公平截断、全失败 `Error:` 回传、父取消随 drop 取消。
11. **TUI**：共享 `Arc<Agent>` 禁 `get_mut`；脏标记重绘、delta 合批；`LineCache` 按 `(width,selected,dirty)` 缓存，`draw` 只克隆可视切片（行号/滚动/`item_starts` 用 `usize`）；`ToolStart`/`ToolEnd` 必带 `id`、`ToolEnd` 输出 move 禁 clone；手动滚动不被拉回；头栏按 `CompactConfig` 配色、关闭加「压缩:关」，与 `used()/window` 同口径；退出经 `TermGuard`。
12. **热路径**：纯算术 `approx_tokens` + 缓存（就地改须失效）；缓存 `parsed_args`、schema/system token（按 `skills_generation()` 失效）与技能索引；借用式 `Serialize`、SSE `Cow` 解析、`LineBuffer` 完整行解码、原地截断；会话/日志 `BufWriter` + 退出 `flush()`，会话列表头部扫描；子进程 `kill_on_drop`/`read_capped`，`fs` I/O 经 `blocking()`，正则缓存/单遍 grep。禁整段序列化/深拷贝/无界缓冲，缓存须失效。
13. **管理/安装/打包**：管理命令在 `Config::load` 前分发，无 Key/配置损坏也须可用；安装验魔数 + 原子改名、失败不损现有二进制、非交互须 `--yes`；卸载仅删 `is_lac_owned_dir` 目录、先数据后二进制；打包走 `package.sh` 白名单仅 `lac` 与 `config.example.toml`，版本取自 `lac --version`。
