# lac

一个用 Rust 写的终端编码代理（CLI Coding Agent）：多 Provider 流式对话 + 工具调用（文件 / 搜索 / Shell / MCP）+ 分级权限审批 + 会话存档，自带 ratatui 全屏 TUI 与行内（inline）两种界面。

> 当前版本：1.0.29（与 `Cargo.toml` / `lac --version` / 发行包名一致，打包由 `package.sh` 自动读取版本号）

- **单二进制、单 crate**：`cargo build --release` 即得 `lac`
- **四种模型接入**：任意 OpenAI 兼容端点、Anthropic、Ollama 本地模型、Magpie 本地网关（自动发现地址，用量归属 `lac`）
- **6 个核心内置工具 + 只读研究子智能体 + MCP 动态扩展**：`read_file` / `write_file` / `edit_file`、`search`（列文件 + 正则搜索）、`exec_command`（Shell 与 git 等命令）、`skill`，另含只读编排工具 `subagent`（并行隔离调查，不改文件、不可递归），并可挂载 MCP 工具
- **思考过程可见且与回答隔离**：流式识别 OpenAI 兼容的 `reasoning_content` / `reasoning`、Anthropic 的 `thinking_delta`、Ollama 的 `thinking`，存入独立的 `thinking` 侧信道（参考 pi 的 typed thinking block），inline 以暗色「✎ 思考」输出，TUI 独立展示并可折叠（思考正文统一蓝色斜体 Markdown，代码块保留语法高亮，与默认颜色的回答正文清晰区分）；思考不拼入回答文本、不回传模型、不落盘（不占后续 token，也不破坏缓存前缀）；stdout 非 TTY（重定向 / 管道 / 被其他代理调用）时 stdout 只输出最终回答文本，思考与工具轨迹走 stderr
- **缓存优先与多实例**：lac 负责高效（小请求体、稳定前缀、会话亲和），模型负责准确率；历史在低于自动压缩阈值时保持 append-only 不重写前缀，统计并显示缓存命中；上下文压缩的开关与 3 个压缩比可配置（`[compact]`），`--instance <name>`（或 `LAC_INSTANCE`）区分多开的实例
- **技能系统（渐进式披露）**：系统提示只放一行索引，任务匹配时用 `skill` 工具按需加载正文，兼顾能力与 token 损耗；内置 6 个技能，支持全局 / 项目 / 自定义目录覆盖
- **人在回路的安全模型**：只读自动放行；写/执行按 `prompt / auto / strict` 审批，审批弹窗直接展示 diff 或写入内容预览
- **TUI**：Markdown 渲染、代码块语法高亮、思考过程蓝色斜体独立配色（代码块保留高亮）与回答区分、长内容按可视行滚动（`PgUp` / `PgDn` / 鼠标滚轮，标题显示当前范围/总行数）、顶部实时显示上下文用量与占比、工具调用默认折叠可展开、`Tab` / `Shift+Tab` 在所有工具调用与思考项间循环跳转、流式输出、权限弹窗、会话恢复回显
- **稳健的会话与上下文**：中断/报错不丢进度、历史自动修复、会话 JSONL 持久化与续聊、上下文折叠与结构化摘要压缩
- **性能与资源上限**：同一轮连续的只读工具调用并行执行（结果仍按序回填，文件 I/O 下沉阻塞线程池）、系统提示静态部分只渲染一次（项目指令不重复读盘）、Anthropic prompt cache 断点复用稳定前缀、流式解析按行增量（跨 chunk 多字节字符安全）、请求体借用序列化一次成型、工具 schema 与技能索引缓存、TUI 仅状态变化时重绘、会话批量缓冲追加、`exec_command` 边读边截断不无界占内存
- **操作与错误日志**：每个操作（启动、模型请求、工具调用、审批、技能、MCP、会话、斜杠命令、管理命令）与所有报错都写入按天轮转的 JSONL 日志，带会话关联；`lac logs` 可按会话/错误筛选查看；默认开启，可用配置或 `LAC_LOG=off` 关闭
- **模型配置弹窗**：`lac -cm`（`--config-model`）在终端打开弹窗，选择 OpenAI / Anthropic / Ollama / Magpie 并配置对应模型、Endpoint、API Key（掩码显示）与上下文窗口（默认按当前模型自动推断，可手改为 `128k` / `1m` 等覆盖值），仅写回全局配置的模型相关键并保留其它配置与注释
- **自管理命令**：`lac install` 安装到 PATH（已有 lac 直接替换）、`lac uninstall` 卸载、`lac skill` 技能管理、`lac logs` 查看日志、`lac doctor` 环境自检、`lac init` 生成配置模板、`lac help [主题]` 内置文档

## 目录

- [安装与构建](#安装与构建)
- [快速开始](#快速开始)
- [命令行参数](#命令行参数)
- [管理命令](#管理命令)
- [界面与快捷键](#界面与快捷键)
- [斜杠命令](#斜杠命令)
- [内置工具](#内置工具)
- [技能系统](#技能系统)
- [权限与安全模型](#权限与安全模型)
- [配置](#配置)
- [MCP 扩展](#mcp-扩展)
- [会话与上下文管理](#会话与上下文管理)
- [项目指令文件](#项目指令文件)
- [架构说明](#架构说明)
- [开发与测试](#开发与测试)
- [已知限制](#已知限制)

## 安装与构建

需要 Rust 工具链（`cargo`）。

```bash
git clone <repo> lac && cd lac
cargo build --release          # 产物：target/release/lac
./target/release/lac install   # 安装到 PATH（~/.local/bin/lac）；已安装过则直接替换
./package.sh                   # 生成 dist/lac-<版本>-<target>.tar.gz 与 .sha256
```

`package.sh` 仅打包 `lac` 与 `config.example.toml`（白名单校验，任何多余文件都会导致打包失败）：不包含 `AGENTS.md` 等会被自动注入的项目指令文件（避免解压目录中的开发文档被当成项目指令消耗 token），也不包含已通过 `include_str!` 编译进二进制的 `skills/` 与 `README.md`（运行时文档见内置 `lac help`）。

Release 配置（`Cargo.toml`）：`opt-level = 3`、fat LTO（`lto = true`）、`codegen-units = 1`、`panic = "abort"`、`strip = true`；依赖按需裁剪特性（`syntect` 使用纯 Rust 正则后端，不引入 onig / plist / YAML；`tokio` 仅启用实际用到的特性；`futures` 不启用 executor），以减小二进制与发行包体积并降低启动开销。

`lac install` 的目标解析顺序：

1. `--to <DIR|FILE>` 指定的位置；
2. `PATH` 中第一个 `lac`（`lac --version` 输出以 `lac ` 开头才认作 lac）——**原位替换**，不会产生第二份副本；
3. `~/.local/bin`（若它不在 PATH 但 `~/.cargo/bin` 在 PATH，则用后者）。

安装后会执行一次新二进制的 `--version` 自检，并检查 PATH：目标目录不在 PATH 时给出 `export PATH=...` 提示；PATH 中仍有更靠前的 `lac` 或其他副本时会提醒（其他副本不会自动删除）。也可沿用 `cargo install --path .`，之后同样可用 `lac install` 替换。

## 快速开始

```bash
# 打开模型配置弹窗：选择 Provider，配置模型 / 端点 / API Key / 上下文窗口（保存到全局配置）
lac -cm

# 交互式 TUI（默认：交互终端自动进入 TUI）
export OPENAI_API_KEY=sk-...
lac

# 单次任务（行内渲染，适合脚本 / CI）
lac --approval auto "检查 src/tools/fs.rs 的路径安全并修复问题"

# 管道输入：把日志和问题一起交给它
cat error.log | lac "分析这个报错的原因"

# 任意 OpenAI 兼容端点（DeepSeek / 通义 / OpenRouter / vLLM / llama.cpp …）
lac --base-url https://api.deepseek.com/v1 --model deepseek-chat

# 纯本地模型
lac --provider ollama --model qwen2.5-coder:7b --approval auto

# Anthropic
ANTHROPIC_API_KEY=sk-ant-... lac --provider anthropic

# Magpie 本地网关（模型路由 / 配额 / 免费模型组，默认模型 group/freeauto）
lac --provider magpie "分析这个仓库的目录结构"

# 列出 / 恢复历史会话
lac --sessions
lac --resume            # 恢复最近一次会话
lac --resume 20261230   # 支持会话 ID 前缀

# 配置与自检
lac init --project      # 生成全局配置 + 项目 .lac/config.toml 与 AGENTS.md
lac doctor              # 检查配置、凭据、目录、工具、技能与模型端点
lac help tools          # 主题帮助（tools keys slash config security mcp sessions skills logs install uninstall doctor init）

# 技能：内置 6 个（commit / review / debug / test / plan / docs），按需加载
lac skill                       # 列出全部技能与索引大小
lac skill new deploy-check      # 生成项目技能模板 .lac/skills/deploy-check/SKILL.md
lac skill show commit           # 查看技能正文
```

> 设置了自定义 `--base-url` 时可以不提供 API Key（本地服务通常不校验，lac 会使用占位值）。

## 接入 Magpie

[Magpie](https://usemagpie.ai) 是本地模型路由网关（OpenAI 兼容，`127.0.0.1:3425`）。`lac` 内置 `magpie` provider，可直接享受 Magpie 的模型路由、免费模型组、配额与用量统计：

```bash
lac --provider magpie "..."                    # 默认模型 group/freeauto
lac --provider magpie --model siliconflow/deepseek-ai/DeepSeek-V4.1-Flash
lac --provider magpie --model magpie/group/freeauto   # magpie/ 前缀自动去掉
# 或在配置里固定：provider = "magpie"
```

- **地址发现**：`--base-url` / 配置 `base_url` > 环境变量 `MAGPIE_ADDR` > `~/.config/magpie/gateway.json` 的 `addr` > `http://127.0.0.1:3425`；`host:port` 会自动补 `http://` 与 `/v1`。
- **密钥**：本地回环调用无需密钥（占位 `magpie`）；共享 / 局域网网关可用 `MAGPIE_API_KEY`、`--api-key` 或配置 `api_key`（作为 Bearer 发送）。
- **用量归属**：请求带 `User-Agent: lac/<版本>` 与 `x-magpie-caller-agent: lac`，`magpie usage` 中记为 `lac`。
- **会话亲和与缓存**：Magpie 请求携带当前会话 ID（`session_id`、`x-client-request-id`、`x-session-affinity`），让同一会话固定在同一上游通道并复用 prompt 缓存，避免每轮重新计费整个前缀（与 pi 的做法一致）；设置实例名时附带 `x-lac-instance`，用量归属仍保持 `lac`。
- **自检**：`lac doctor` 显示 Magpie 网关地址与来源，`lac doctor --net` 探测 `GET /v1/models`。
- **模型列表**：`lac` 不主动拉取模型，模型名由 `--model` / `/model` 指定（可用 `curl http://127.0.0.1:3425/v1/models` 查看网关提供的 id）。

## 命令行参数

| 参数 | 说明 |
|---|---|
| `[PROMPT]...` | 任务提示词；省略且 stdin 为终端时进入交互界面；非终端 stdin 会与提示词拼接 |
| `-cm` / `--config-model` | 打开模型配置弹窗：选择 Provider，配置模型、Base URL、API Key、上下文窗口并保存到全局配置（需交互终端） |
| `--provider <openai\|anthropic\|ollama\|magpie>` | 模型提供方 |
| `--model <NAME>` | 模型名，缺省用各 Provider 默认值 |
| `--api-key <KEY>` | API Key（建议用环境变量） |
| `--base-url <URL>` | 覆盖 API 端点 |
| `--approval <prompt\|auto\|strict>` | 审批策略 |
| `--max-turns <N>` | 单次任务最大推理轮次（默认 24） |
| `--resume [<ID>]` | 恢复会话，缺省 `latest`；与提示词同用会把本轮追加到该会话；会话被其他进程占用（`<id>.lock`）时报错 |
| `--sessions` | 列出历史会话并退出 |
| `--workdir <DIR>` | 指定工作目录（默认当前目录） |
| `--ui <auto\|tui\|inline>` | 界面模式；`auto` 在交互终端进 TUI，管道/脚本走 inline |
| `--instance <NAME>`（别名 `--name`） | 实例名，用于多开时区分界面、JSONL 日志与请求头 `x-lac-instance`；也可用环境变量 `LAC_INSTANCE` |
| `--no-session` | 不保存会话（ephemeral）：不写 `~/.lac/sessions`、不建锁文件；可配合 `--resume` 只读回放既有会话。适合脚本、测试与一次性探针（参考 pi 的 `--no-session`） |

> 提示词请整体加引号；若提示词以 `install`、`uninstall`、`doctor`、`init`、`skill`、`help` 等命令词开头，必须加引号或用 `--` 分隔（例如 `lac -- fix the docs`），否则会被当作管理命令。

## 管理命令

`lac <命令>` 提供不依赖模型与 API Key 的自管理能力，配置损坏时 `install / help / uninstall / init / skill / logs` 仍可用。

### `lac install` — 安装到 PATH（已安装则替换）

```bash
lac install                      # 替换 PATH 中已有的 lac；没有则装到 ~/.local/bin/lac
lac install --to ~/bin           # 安装目录（自动追加 lac）
lac install --to /usr/local/bin/lac   # 或完整文件路径
lac install --yes                # 跳过确认（脚本 / 非交互环境必须）
```

- 读取**当前正在运行**的可执行文件，先写目标目录内的临时文件再原子替换，运行中替换也安全；
- 校验文件头是 ELF / Mach-O / PE；无写权限时保存到临时目录并打印可直接执行的 `sudo mv` 命令；
- 安装后运行新二进制 `--version` 自检，并提示目标目录是否在 PATH、是否存在更靠前或重复的 `lac`。

### `lac uninstall` — 卸载与清理

```bash
lac uninstall                    # 展示删除计划并确认
lac uninstall --dry-run          # 只列出将删除的内容
lac uninstall --yes              # 跳过确认（非交互环境必须）
lac uninstall --keep-config      # 保留配置（~/.lac/config）
lac uninstall --keep-sessions    # 保留会话与日志（~/.lac/sessions、~/.lac/log）
```

删除范围：当前可执行文件、PATH 中指向它的 `lac` 符号链接，以及 `~/.lac` 目录（`config/` 配置、`sessions/` 会话、`log/` 日志一次清理）。删除顺序为先数据/配置与符号链接、最后删二进制；中途失败会保留二进制以便重跑。仅递归删除通过校验的 lac 所属目录（`~/.lac` 及其 `config` / `sessions` / `log` 子目录）；`--keep-config` 与 `--keep-sessions` 可分别保留配置或会话与日志。PATH 中其他位置的 lac 副本只提示、不自动删除。

### `lac doctor` — 环境自检

```bash
lac doctor          # 输出检查报告
lac doctor --net    # 额外 GET 一次模型端点（OpenAI 兼容 / Magpie /models、Ollama /api/tags，不消耗 token）
```

检查项：版本与目标平台、可执行文件位置（识别 cargo target 开发构建并建议 `lac install`）、工作目录可写性、全局/项目配置与项目指令文件、配置能否解析、Provider/模型/端点/Magpie 网关/API Key 来源、审批策略、会话目录及大小、日志目录及大小、`sh`、`git`、内置工具数量、技能数量与索引大小、MCP 配置。存在需要处理的问题时退出码为 `1`，仅提示时为 `0`。

### `lac skill` — 技能管理

```bash
lac skill                        # 列出技能：名称、来源、字数、描述（别名 lac skills）
lac skill show commit            # 查看某个技能的正文与来源
lac skill new deploy-check       # 生成项目技能模板：.lac/skills/deploy-check/SKILL.md
lac skill new my-flow --global   # 生成全局技能模板
lac skill new my-flow --force    # 覆盖已有模板
```

详见 [技能系统](#技能系统)。

### `lac logs` — 操作与错误日志

```bash
lac logs                     # 最近 40 条日志（人类可读）
lac logs --limit 200         # 最近 200 条（--limit 0 显示全部）
lac logs --errors            # 只看 warn / error（报错）
lac logs --session <id>      # 只看某个会话
lac logs --json              # 输出原始 JSON 行（便于管道处理）
lac logs --path              # 只显示日志目录与文件列表/大小
lac logs --clear [--yes]     # 删除所有日志文件（默认需确认）
```

日志默认写到 `~/.lac/log/lac-YYYY-MM-DD.jsonl`，目录与级别可用 `log_dir` / `log_level` / `log_enabled` 或 `LAC_LOG_DIR` / `LAC_LOG_LEVEL` / `LAC_LOG` 控制。每行一个 JSON：`ts`、`level`、`event`、`session`、`data`；覆盖启动、配置加载、模型请求/响应/报错、工具调用/失败原因、审批结果、技能、MCP、会话、上下文压缩、斜杠命令与管理命令。单文件超过 8 MB 轮转为 `.1.jsonl`（每天最多保留当前文件 + 1 份备份），启动时清理 14 天前的日志；日志绝不记录 API Key，写入失败静默忽略、不影响正常操作。

### `lac init` — 初始化模板

```bash
lac init             # 生成全局配置（已存在跳过）
lac init --project   # 同时生成项目 .lac/config.toml 与 AGENTS.md
lac init --force     # 覆盖已存在文件
```

### `lac help [主题]` — 内置文档

```bash
lac help             # 总览：命令、快速上手、主题列表
lac help tools       # 主题：tools keys slash config security mcp sessions skills logs install uninstall doctor init
```

帮助文本内置在二进制中，离线可用；会话内 `/help` 也指向这些主题。`lac --help` 仍显示 clap 生成的全部选项。

## 界面与快捷键

### 模型配置弹窗（`lac -cm`）

在交互终端运行 `lac -cm`（等价 `lac --config-model`，在 `--` 之前生效；非终端环境会直接报错并提示）。弹窗为居中圆角面板，包含：

- **类型**：`OpenAI` / `Anthropic` / `Ollama` / `Magpie`，每个 Provider 独立保留草稿（模型、Base URL、API Key），切换类型不会丢失输入；
- **模型名称**（必填）与当前 Provider 的默认模型提示；
- **Base URL**（可选，留空使用默认端点）与默认端点提示；
- **API Key**（可选，输入仅以圆点掩码显示，`Ctrl+U` 清空）；
- **上下文窗口**（默认按当前 Provider / 模型自动推断，切换类型或模型时自动跟随；支持 `128000`、`128k`、`1m` 写法，手动修改后作为显式覆盖写入 `context_window`）；
- 底部显示保存目标与覆盖提示（当前项目存在 `.lac/config.toml` 时提醒项目配置会覆盖全局）。

| 按键 | 作用 |
|---|---|
| `↑` / `↓` / `←` / `→`（类型行） | 切换 Provider（循环）；数字 `1`–`4` 直接选择 |
| `Tab` / `↓` / `Enter` | 下一字段；在「上下文窗口」按 `Enter` 保存 |
| `Shift+Tab` / `↑` | 上一字段（类型行 `Shift+Tab` 跳到上下文窗口） |
| `←` / `→` / `Home` / `End` | 移动文本光标 |
| `Ctrl+U` | 清空当前字段（API Key 可直接清空） |
| `Ctrl+S` | 校验并保存 |
| `Esc` | 未修改直接取消；有未保存修改时第一次提示、再次 `Esc` 放弃 |
| `Ctrl+C` | 取消（不保存） |

**保存行为**：只写全局配置 `~/.lac/config/config.toml`，通过 `toml_edit` 仅更新 `provider`、`model`、`base_url`、`api_key`、`context_window`，保留其它配置项、表与注释；上下文窗口与当前模型推断值一致时不写入/移除 `context_window`（保持后续切换模型自动推断），手改值则写为显式覆盖；写入前校验 TOML，再以同目录临时文件 + 原子重命名落盘（Unix 权限 `0600`）。API Key 仅掩码显示，日志只记录是否设置（`api_key_set`），绝不记录明文。优先级仍遵循「全局配置 < 项目 `.lac/config.toml` < 环境变量 < 命令行参数」，若当前工作目录存在项目配置覆盖，弹窗底部会提示。保存成功后回到终端并显示写入路径与摘要，之后启动 `lac`（或再次运行 `lac -cm`）即可使用新配置。

### TUI（`--ui tui` 或默认交互模式）

```
 lac · openai/gpt-4o · 上下文:12k/128k (9.4%) · 固定3.2k · 权限:prompt · 会话:20261230-101500-ab12 · 就绪
 ─────────────────────────────────────────────────────────────────────
 ❯ 帮我给 config.rs 加一个字段
 ● lac
 ## 修改计划          ← Markdown 标题 / 列表 / 表格 / 引用 / 行内代码
 ```rust              ← syntect 语法高亮
 ▸ edit_file(path=src/config.rs)  [完成] · Enter 展开
 • 1 轮 · 1 次工具调用（1 项折叠）· 812 tokens
 ─────────────────────────────────────────────────────────────────────
 │ ❯ 输入…                                                          │
 / + Tab 补全命令 · Tab 进入消息区并跳转工具/思考项 · Enter 发送 · PgUp/PgDn/滚轮 滚动 · Ctrl+T 全折叠 · Ctrl+U 清空 · Ctrl+C 中断 · Esc 退出 · /help
```

| 按键 | 作用 |
|---|---|
| `Enter` | 发送输入；消息区获得焦点时展开/折叠选中的工具调用或思考项 |
| `Tab` | 输入框以 `/` 开头时补全并循环切换斜杠命令（子命令/取值同样可补全）；否则进入消息区并选中最近的工具/思考项；消息区中跳转到下一个可展开项（循环，跳过用户/助手正文与提示） |
| 消息区 `Shift+Tab` | 跳转到上一个可展开项（循环） |
| 消息区 `↑` / `↓` | 移动选中项（自动滚动到可见） |
| 消息区 `Enter` / `Space` | 展开/折叠选中工具或思考项 |
| `Ctrl+T` | 全部折叠 / 全部展开 |
| `PgUp` / `PgDn` / 鼠标滚轮 | 按换行后的可视行滚动消息（标题显示 `当前范围/总行数`，流式中手动滚动不被拉回；滚到底部自动恢复跟随） |
| `Ctrl+C` | 生成或执行中：中断当前任务；空闲时：退出 |
| `Ctrl+U` | 清空输入框 |
| `Esc` | 输入框：退出；消息区：返回输入框（再按 `Esc` 退出） |
| `Ctrl+Q` | 直接退出（退出时恢复终端） |
| 输入框 `↑` / `↓` | 浏览输入历史 |

**权限审批弹窗**：写文件/执行命令时弹出，显示权限级别与内容预览（`write_file` 展示写入内容前几行；`edit_file` 以 `-`/`+` 展示变更；`exec_command` 展示完整命令）。`y`/`Enter` 允许、`a` 本会话全部允许、`n`/`Esc`/`Ctrl+C` 拒绝。

**思考过程**：模型流式返回 reasoning / thinking 时，TUI 以蓝色斜体「✎ 思考 (N 字)」独立展示，正文按 Markdown 渲染、代码块保留语法高亮，回答正文保持默认颜色以方便区分；支持 Enter/Space 折叠、Ctrl+T 全部折叠、`PgUp`/`PgDn`/鼠标滚轮长内容滚动；思考走独立侧信道，只用于展示，不拼入回答文本、不进入会话历史。

**恢复回显**：`--resume` 或 `/resume` 后，历史对话与工具调用会以折叠形式回显在消息区（思考内容不落盘，不参与回显）。

**上下文状态栏**：TUI 顶部标题栏实时显示 `上下文:对话/窗口 (占比) · 固定XX`（例如 `上下文:12k/128k (9.4%) · 固定3.2k`），其中「对话」只统计消息历史，系统提示 + 工具 schema 作为固定开销单列，因此 `/context clear` 后显示 `上下文:0/... (0.0%) · 固定3.2k` 而不会误以为清空失败；窗口默认按当前模型自动推断，在用户提交、模型流式输出、工具结果、上下文压缩/清空/导出、恢复会话等时更新；总占比达到 `soft_ratio` 变黄（默认 65%）、达到 `hard_ratio` 变红（默认 80%）；`/compact off` 关闭自动压缩后标题栏追加「压缩:关」。

**其他**：支持括号粘贴（多行文本自动压成单行）；中文输入按显示宽度对齐光标；`Ctrl+C` 中断后会修复历史并保存已完成进度，可直接继续提问。

### inline 模式（`--ui inline`、单次任务、管道）

逐段打印流式文本（思考内容以暗色 `✎ 思考: …` 单独一行输出后恢复正文颜色），工具调用以 `⏺ name(args)` 与 `[name 完成/失败]` 加前 8 行输出摘要展示；审批在终端内以 `y/a/n` 交互。非交互 stdin（管道）下写操作默认**拒绝**以保证安全。输入 `/` 后按 `Tab` 可自动补全并循环切换斜杠命令。

**标准输出契约（参考 pi print 模式）**：当 stdout 不是交互式终端（重定向到文件、管道、被脚本或其他代理调用）时，stdout **只输出最终回答文本**；思考、工具调用轨迹、提示、恢复信息与运行统计一律走 stderr（仅在对应流为 TTY 时着色）。因此 `lac "任务" > answer.txt` 或把 lac 作为子进程调用的调用方不会收到思考与中间过程文本。

## 斜杠命令

TUI 与 inline REPL 共用。输入 `/` 后按 `Tab` 自动补全并循环切换命令；`/skills`、`/provider`、`/approval`、`/resume` 还会补全子命令/取值（命令已完整或无匹配时 TUI 的 `Tab` 仍切换焦点）：

| 命令 | 说明 |
|---|---|
| `/help` | 显示帮助 |
| `/new`、`/clear` | 开始新会话（清空当前上下文与会话 ID，重置技能加载） |
| `/context` | 上下文统计：窗口大小（如 `1m`，按模型推断或显式覆盖）、对话消息占比、固定开销（系统提示 / 工具 schema）与合计剩余量、阈值状态 |
| `/context clear` | 清空上下文，后续对话不再依赖之前的消息（效果同 `/new`） |
| `/context compact` | 压缩上下文，后续对话使用压缩后的摘要/折叠结果（效果同 `/compact`） |
| `/context export [path]` | 导出当前上下文为 Markdown（默认 `.lac/context.md`，受工作区边界约束），后续对话中让模型参考该文件即可 |
| `/compact` | 手动强制压缩上下文（立即压缩，不等自动压缩阈值；输出压缩前后 tokens 占比） |
| `/compact on\|off` | 开启 / 关闭当前对话的自动上下文压缩（不写回配置文件；关闭后不自动折叠/摘要也不发软提醒，手动 `/compact` 仍可用） |
| `/compact status` | 查看当前对话的自动压缩开关与 3 个压缩比 |
| `/model [name]` | 查看 / 切换模型（即时生效） |
| `/provider [name]` | 查看 / 切换 `openai` / `anthropic` / `ollama` / `magpie` |
| `/approval [mode]` | 查看 / 切换 `prompt` / `auto` / `strict` |
| `/tools` | 列出已注册工具（含 `subagent` 与 MCP 工具） |
| `/skills [list\|on\|off\|reload]` | 查看技能与索引大小、开关技能索引、重新扫描技能目录 |
| `/sessions` | 列出历史会话 |
| `/resume [id\|latest]` | 恢复历史会话（TUI 中同步回显） |
| `/delete <id\|前缀>` | 删除指定会话 |
| `/exit`、`/quit` | 退出 |

## 内置工具

工具返回值统一回传给模型；出错时以 `Error: ...` 文本回传，模型可自行修正而不是中断整个任务。为减少模型「再试一轮」，结果与错误都带可操作的下一步：输出截断会说明如何续读（`exec_command` 建议重定向后用 `read_file` 分页、`search` 建议缩小范围或提高 `max_results`）；未知工具错误会列出可用工具并提示 `search`；`exec_command` 超时会回传超时前的 stdout/stderr 片段并提示调大 `timeout_secs` 或重定向排查；审批拒绝区分 `strict` 策略拒绝（不要重试）与用户临时拒绝（换方案或询问）；`write_file` / `edit_file` 回执附带带行号的结果片段（`write_file` 区分「已创建」与「已覆盖（原 N 行 → 新 M 行）」），通常无需再 `read_file` 复核。同一轮里**连续的 `read` 权限工具调用**（如多个 `read_file` / `search`）会并行执行，结果按调用顺序回填；`write` / `execute` 类工具仍逐个审批、逐个执行。

内置工具刻意收紧到 6 个核心工具（原先 10 个工具）：`list_files` 与 `grep` 合并为 `search`，`git_status` / `git_diff` / `git_log` 移除（直接用 `exec_command` 执行 `git status` / `git diff` / `git log`），以降低每轮固定工具 schema 的 token 开销（约 4.1KB → 约 2.7KB）。在核心 6 工具之外，启动时另注册 1 个只读编排工具 `subagent`（含其 schema 总字节仍 < 4KB）；核心 6 工具的 schema 预算守卫不变。

| 工具 | 权限 | 说明 |
|---|---|---|
| `read_file` | read | 带行号读取文本，`offset`/`limit` 分页（默认 400 行、最大 2000 行）；在全局输出上限内主动分页并保证页脚不被截断（`共 N 行，已显示第 a–b 行；继续请用 offset=…`）；`offset` 越界返回带有效范围的可操作错误；单行超长时改为 `cut`/`dd` 字节级截取指引（分页无效）；识别目录、二进制与超大文件（>16MB） |
| `write_file` | write | 创建或覆盖文件，自动建父目录；回执区分「已创建」与「已覆盖（原 N 行 → 新 M 行）」并附前 5 行带行号预览 |
| `edit_file` | write | 精确字符串替换，默认要求 `old_string` 唯一，可 `replace_all`；未命中时指出首行所在行号与建议重读的行范围；CRLF 文件自动适配 LF 片段并保持原换行风格 |
| `search` | read | `mode="content"`（默认）按正则搜内容，输出 `文件:行:内容`；`literal=true` 切字面量（搜 `foo[0]`、`->` 等无需转义）；`glob` 同时按文件名与相对路径过滤（如 `*.rs`、`src/**/*.rs`）；`context`（0–3）附带命中前后各 N 行（上下文行写作 `文件:行-内容`，相邻命中按 文件+行号 去重）；`mode="files"` 按 glob 列文件。跳过 `.git`/`target`/`node_modules`/`.lac`/`dist`/`.venv`/`build`/`out`/`.next`/`__pycache__`/`vendor`/`coverage` 等构建目录，以及搜索根 `.gitignore` 中的目录级规则；跳过二进制与大文件，单行超过 300 字符记 `…`；`max_results` 默认 content 100 / files 200，上限按命中行数计（上下文行不占用配额） |
| `exec_command` | execute | `sh -c` 执行，可选 `cwd` 与 `timeout_secs`（不超过 `shell_timeout_secs`）；独立进程组，超时/中断会终止整棵进程树；stdout/stderr 共享同一输出字节预算（小流先保完整，避免 stderr 被二次截断），超时回传超时前输出片段；非零退出在界面与日志中标为失败（回传文本仍含退出码/stdout/stderr）；git 操作也走这里 |
| `skill` | read | 按名称加载技能正文（先看系统提示中的技能索引；同一技能只加载一次，重复调用只返回一句提示）；`{"action":"list"}`（可加 `query`）列出全部技能名，作为索引超预算时的自查兜底 |
| `subagent` | read | 只读研究子智能体编排：`tasks` 接受 1–4 个独立调查任务并行执行，各自隔离消息上下文与技能加载状态，只可调用只读子集（`read_file`/`search`/`skill`，不修改文件、不可递归）；子智能体轮次 ≤ min(`max_turns`, 8)，全局并发上限 4；结果汇总每个任务的标题、轮次、工具调用、tokens、结论与「涉及」工具/路径摘要，按 `max_tool_output_bytes` 公平截断；子智能体模型请求使用派生的 Magpie 亲和作用域，日志带 `scope`；全部失败时以 `Error:` 回传并标为失败。适合多模块排查、大范围定位与多方案调研，避免原始输出撑满主上下文 |
| `mcp__<server>__<tool>` | execute | 来自 stdio MCP server 的远程工具 |

> `subagent` 内部子智能体的 token 用量单独统计在结果行中，不计入父会话的 `Usage` / 上下文占比；子智能体消息不写入会话文件。父任务被中断（Ctrl+C）时子任务随异步 future 一并取消。

## 技能系统

技能是**按需加载的指令包**（Markdown + 可选 frontmatter），核心目标是在不常驻 token 的前提下让模型掌握专门工作流。

### 渐进式披露：token 花在刀刃上

| 层级 | 内容 | 何时消耗 token |
|---|---|---|
| L1 索引 | 系统提示中的一行：`- 名称 — 描述（触发：关键词）` | 每次请求，约 25–40 tokens/技能；详细条目的预算上限为 32 个 / 1800 字符；超出部分先追加仅列名称的瘦身清单（额外 ≤300 字符），再放不下则在索引末尾提示模型用 `skill {"action":"list"}` 自查 |
| L2 正文 | 技能完整步骤 | 模型判断任务匹配后调用 `skill` 工具加载，只进入会话历史一次；重复调用仅返回「已加载」短句 |
| L3 资源 | 目录型技能附带的参考文件 / 脚本 | 正文给出资源目录，模型需要时用 `read_file` 读取 |

工程上的几个取舍：

- 技能正文作为**工具结果**返回，而不是拼进 system prompt——保持 system prompt 稳定（利于 Provider 的 prompt cache），也让「是否加载」完全由模型按需决定。
- 加载结果以一句执行优先级说明开头（`[skill:<name>]` 后紧跟「按此技能执行当前任务；与用户要求冲突时以用户为准」），减少模型只读不照做或把技能内容当成用户输入的情况。
- 系统提示的静态部分（工作规则、可用工具名、项目指令）只渲染一次，技能索引按轮动态追加；Anthropic 请求对 system 与最后一个 tool 打 `ephemeral` 缓存断点，多轮会话复用同一前缀。
- 已加载的技能结果带 `[skill:<name>]` 标记，上下文折叠旧工具输出时**不会折叠技能正文**；只有历史被摘要压缩（内容真的消失）时才重置加载状态，允许重新加载。
- 技能索引超预算时有三层兜底：详细条目（32 条 / 1800 字符）→ 仅列名称的剩余技能（额外 ≤300 字符）→ 仍放不下则提示模型调用 `skill {"action":"list"}` 列出全部技能名（可按 `query` 过滤，单次最多 50 条），保证技能再多也不会对模型不可见。
- 内置技能编译进二进制（`skills/*.md` 经 `include_str!`），不依赖磁盘；用户同名技能可覆盖内置版本。
- skill 工具本身 schema 极小、权限为 `read` 自动放行，不触发审批弹窗。

### 内置技能

| 名称 | 何时使用（索引中展示的触发提示） |
|---|---|
| `commit` | 提交代码 / 写提交信息：检查 diff → 精确暂存 → 规范提交 → 输出摘要 |
| `review` | 代码审查：按优先级检查正确性、错误处理、安全、并发、兼容性、测试缺失 |
| `debug` | 报错 / 失败 / 修复 bug：复现 → 定位 → 最小修复 → 验证 → 汇报 |
| `test` | 写测试：先看项目风格，覆盖正常 / 边界 / 错误路径，运行验证 |
| `plan` | 多文件或复杂任务：勘察 → 拆成 3–7 个可验证步骤 → 逐步执行 |
| `docs` | 编写或更新 README 与使用文档：先对齐现有风格，只写已验证行为 |

### 自定义技能

**位置与优先级**（同名时后者覆盖前者）：

1. 内置（二进制内）
2. 全局：`~/.lac/config/skills/`
3. 自定义目录：配置项 `skill_dirs`（支持 `~` 前缀）
4. 项目：从工作目录逐级向上查找 `.lac/skills/`（越靠近工作目录优先级越高）

每个技能可以是单文件 `<dir>/<name>.md`，也可以是目录 `<dir>/<name>/SKILL.md`（目录形态可附带资源文件，加载后模型会看到资源目录路径）。

**文件格式**：

```markdown
---
name: deploy-check            # 可省略：默认取文件名；仅允许小写字母、数字、- 与 _
description: 发布前的检查清单   # 进入索引，建议 ≤ 40 字，直接写“什么时候用”
when: 发布 / release / 上线    # 进入索引，可省略
---

# 发布前检查

1. 运行完整测试并确认全部通过。
2. 检查 CHANGELOG 与版本号是否一致。
3. 确认没有未提交的调试代码或密钥。
```

没有 frontmatter 时：名称取文件名，描述取正文第一行标题。正文加载时上限 8000 字符（确保不超过默认工具输出预算），超出会截断并提示。解析失败或无正文的技能会被跳过并在启动/`lac skill list` 时以警告显示。

### 管理

- CLI：`lac skill [list]`、`lac skill show <name>`、`lac skill new <name> [--global] [--force]`
- 会话内：`/skills`、`/skills on|off`（临时关闭索引与 skill 工具）、`/skills reload`（重新扫描目录，无需重启）
- 关闭方式：配置 `skills_enabled = false`，或会话内 `/skills off`

### 编写省 token 的技能

- `description` 直接写「什么时候用」，模型才能准确命中索引；正文第一步再展开怎么做。
- 正文只写步骤、约束和输出要求，不重复项目里已有的通用知识或大段示例。
- 大段参考资料、脚本放进技能目录，正文只给入口，让模型按需 `read_file`。
- 一个技能聚焦一类任务；把多个互不相关的流程塞进一个技能会导致加载后大部分正文被浪费。

## 权限与安全模型

**三个等级**：`read`（自动放行）< `write`（文件修改）< `execute`（命令执行 / MCP 工具）。

**判定顺序**（`Registry::check_permission`）：

1. `read` → 直接放行
2. `exec_command` 且命令命中 `allowed_commands` → 放行
3. 审批模式：`auto` → 放行；`strict` → 拒绝；`prompt` → 进入下一步
4. 本会话已选择「全部允许」→ 放行
5. 询问 Approver（TUI 弹窗或 CLI 的 `y/a/n`）；非交互环境默认拒绝

**命令白名单不是简单前缀匹配**：命令必须等于某个前缀，或前缀后紧跟空白；且命令中不得包含 `; & | \` $ < > ( )` 或换行。因此 `cargo test --lib` 放行，而 `cargo test && rm -rf /`、`git status | sh`、`cargo test $(...)` 都会被拒绝。

**工作区边界**：`workspace_only = true`（默认）时，所有文件类工具通过 `resolve_path` 解析路径：拒绝 `..` 成分、解析符号链接后必须位于工作目录内；新文件按最近存在的祖先目录解析。

**需要知道的边界**：

- 审批弹窗展示的是**将要发生的事**：`write_file`/`edit_file` 显示内容或 diff 预览（最多各 8 行，更长的会标注剩余行数），请据此判断。
- `strict` 模式下 `allowed_commands` 仍然生效（设计如此，便于只放行测试/构建类命令）。
- Shell 命令本身可以做任何事（包括访问工作区之外的路径），`workspace_only` 只约束文件工具——这是所有同类工具的共性，请结合 `prompt`/`strict` 模式使用。
- `subagent` 为只读编排工具，无需审批，但会按任务发起额外的模型调用并消耗 token；子智能体只拿到只读工具子集且不写父上下文，结果受 `max_tool_output_bytes` 限制。
- 通过管道等非交互方式运行时，`prompt` 模式下的写/执行操作会默认拒绝；请改用交互终端，或显式指定 `--approval auto` / `strict`。

## 配置

**分层与优先级**（低 → 高）：全局配置 → 项目 `.lac/config.toml` → `LAC_*` 环境变量 → 命令行参数。

**模型配置弹窗**：运行 `lac -cm`（或 `lac --config-model`）可在交互终端直接选择 Provider 并编辑模型 / Base URL / API Key / 上下文窗口；上下文窗口默认按当前模型自动推断并随模型切换更新，手改后作为显式覆盖保存；保存时原子更新全局 `~/.lac/config/config.toml` 的模型相关键（自动推断值不写入/移除 `context_window`），其它配置项、MCP 表与注释保持不变；API Key 输入仅掩码显示且不写入日志。非交互终端请改用 `lac init` / 编辑配置文件或命令行参数。

**文件布局**：lac 产生的全部文件都集中在 `~/.lac` 下，按类型分类：

| 路径 | 内容 |
|---|---|
| `~/.lac/config/config.toml` | 全局配置 |
| `~/.lac/config/skills/` | 全局技能 |
| `~/.lac/sessions/` | 会话 JSONL |
| `~/.lac/log/` | 操作与错误日志（按天 JSONL） |

旧版本的系统目录布局（macOS `~/Library/Application Support/lac`，Linux `~/.config/lac` 与 `~/.local/share/lac`）会在首次启动时自动迁移到 `~/.lac`：已有同名文件不覆盖，空的旧目录自动移除。

- 全局配置路径：`~/.lac/config/config.toml`
- 项目配置：`<workdir>/.lac/config.toml`（随仓库走，不受 `~/.lac` 迁移影响）
- 完整模板与注释见 [`config.example.toml`](config.example.toml)

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `provider` | `openai` | `openai` / `anthropic` / `ollama` / `magpie` |
| `model` | 空 | 留空用 Provider 默认（`gpt-4o` / `claude-sonnet-4-20250514` / `qwen2.5-coder:7b` / `group/freeauto`） |
| `api_key` | 空 | 建议改用环境变量 `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `MAGPIE_API_KEY` |
| `base_url` | Provider 默认 | 自定义端点 |
| `max_turns` | `24` | 单次任务最大推理轮次 |
| `context_window` | 按模型自动推断 | 可选显式覆盖；留空/注释时按当前 `provider/model` 推断（`gpt-4o` 128k、Claude 200k、`qwen2.5-coder` 32k、`group/freeauto` 1m，未识别模型保守 32k）；低于 `hard_ratio`（默认 80%）时保持历史前缀稳定（提高 prompt 缓存命中），超过才折叠旧工具输出并按需摘要压缩 |
| `[compact] enabled` | `true` | 当前对话是否自动压缩上下文；`false` 时跳过自动折叠/摘要与软提醒（手动 `/compact` 仍可用）；会话内可用 `/compact on\|off` 临时切换 |
| `[compact] soft_ratio` | `0.65` | 压缩比 1：软提醒阈值（占 `context_window` 比例，范围 `(0, 1]`，需 `<= hard_ratio`） |
| `[compact] hard_ratio` | `0.80` | 压缩比 2：自动折叠/摘要阈值（占 `context_window` 比例，范围 `(0, 1]`） |
| `[compact] keep_ratio` | `0.50` | 压缩比 3：摘要后原样保留最近消息的比例（范围 `(0, 1)`；`0.50` 即保留最新一半）；比例非法时启动报错 |
| `instructions_max_chars` | `4000` | 单个项目指令文件最多注入的字符数（0 表示不注入） |
| `instructions_total_max_chars` | `6000` | 所有项目指令文件合计注入上限 |
| `max_output_tokens` | `8192` | 单次回复上限 |
| `temperature` | 未设置 | 采样温度 |
| `approval` | `prompt` | `prompt` / `auto` / `strict` |
| `workspace_only` | `true` | 文件工具限制在工作目录内 |
| `allowed_commands` | `[]` | 免审批命令前缀白名单 |
| `shell_timeout_secs` | `120` | Shell 默认超时上限 |
| `stream_idle_timeout_secs` | `120` | 流式响应两次数据之间的最大静默秒数（不再使用覆盖整个响应的总超时）；可用 `LAC_STREAM_IDLE_TIMEOUT` 覆盖 |
| `max_tool_output_bytes` | `32768` | 单个工具结果回传上限 |
| `system_prompt` | 未设置 | 追加到 system prompt |
| `skills_enabled` | `true` | 是否注入技能索引并启用 `skill` 工具 |
| `skill_dirs` | `[]` | 额外技能目录（支持 `~` 前缀，优先级低于项目 `.lac/skills`） |
| `log_enabled` | `true` | 是否记录操作与错误日志（JSONL） |
| `log_level` | `"info"` | `debug`（含完整工具参数） / `info` / `warn` / `error` |
| `log_dir` | `~/.lac/log` | 日志目录（支持 `~` 前缀） |
| `[mcp.<name>]` | — | MCP server：`command`、`args`、`env` |

**环境变量**：`LAC_PROVIDER`、`LAC_MODEL`、`LAC_API_KEY`、`LAC_BASE_URL`、`LAC_APPROVAL`、`LAC_MAX_TURNS`、`LAC_INSTANCE`、`LAC_LOG`（`off` 关闭日志）、`LAC_LOG_LEVEL`、`LAC_LOG_DIR`、`LAC_STREAM_IDLE_TIMEOUT`（流空闲超时秒数）；另有 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`OLLAMA_HOST`（默认 `http://127.0.0.1:11434`）、`MAGPIE_ADDR`（Magpie 网关地址，覆盖 `gateway.json`）、`MAGPIE_API_KEY`。

## MCP 扩展

在配置文件中声明 stdio MCP server，启动时自动 `initialize` + `tools/list`，把远程工具注册为 `mcp__<server>__<tool>`，权限为 `execute`（受审批控制）：

```toml
[mcp.fs]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
env = { SOME_KEY = "value" }
```

启动提示（连接成功数量或失败原因）会在开启时以通知形式显示；失败的 server 不影响其余工具。

## 会话与上下文管理

**会话存储**：`~/.lac/sessions/<id>.jsonl`。每条记录为一行 JSON：首行是 `meta`（id、创建时间、工作目录、模型），之后是逐条 `message`。

- 系统提示词**不落盘**：静态部分启动时生成并缓存，每轮只按当前技能开关追加索引。
- 模型报错、用户中断的轮次同样会保存已完成的消息，下次可无缝续聊。
- 一次性尾部提示（剩余轮次、上下文提醒、最后一轮、失败交接、空回答收尾）带 transient 标记，**落盘前剥离**；旧版会话里已写入的这类提示在恢复时一并剥离，不会当作你说过的话回放。
- 历史在每次调用模型前自动修复（补齐缺失的工具结果、丢弃孤儿结果），中断后的会话不会因 API 校验失败而报废。

**上下文压缩与缓存策略**（`engine/context.rs`，每次推理前检查；开关与 3 个压缩比由 `[compact]` 配置，默认 软提醒 65% / 自动压缩 80% / 摘要保留 50%）：

- **当前对话开关**：`[compact] enabled`（默认 `true`）或会话内 `/compact on|off` 控制当前对话是否自动压缩；关闭后不发软提醒、不折叠、不摘要（`/context stats` 显示「自动压缩：关闭」，TUI 标题栏追加「压缩:关」），手动 `/compact` 仍可立即压缩。
- **前缀稳定优先**：低于 `hard_ratio`（默认 80%）窗口时完全不改写旧消息，保持 append-only 的 system / tools / 历史前缀，让同一会话的上游 KV / prompt 缓存每轮持续命中；lac 负责高效（小请求、稳定前缀、缓存命中），模型负责准确率。
- 上下文超过 `context_window` 的 `hard_ratio` 才触发压缩：
  1. 折叠较早的工具输出（保留首尾，中间标注折叠字符数）；已加载的技能正文不折叠；
  2. 仍超限时按 `keep_ratio`（默认 50%）保留最新的消息，调用模型把更早的对话压成结构化检查点（目标 / 约束与偏好 / 已完成 / 关键决策与发现 / 涉及文件 / 待办与下一步 / 关键上下文），以 `[历史对话摘要]` 放回历史；摘要请求本身也会把被摘要的长工具结果截断到上限，保留的尾部用 `split_off` 移动不克隆；
  3. 切分点保证落在 `user` 消息上，不会拆散 `tool_calls` 与工具结果（保留比例落在非 user 位置时自动对齐到相邻 user 边界）。
- 每轮统计并展示缓存命中（`cached_tokens` / `prompt_tokens`），`llm.response` 记录 `cache_hit_percent`、本地估算 `estimated_prompt_tokens` 与 `estimate_ratio`；命中骤降时记 `llm.cache_drop` 并给出可能原因（前缀被改写 / 压缩 / 子智能体切换通道 / 上游通道变化）；read_file 输出分页等稳定内容不包含时间戳，避免前缀无谓变化。
- **估算自校准**：按 `provider/model` 学习 `prompt_tokens / 本地估算` 的指数滑动均值（至少 2 个样本才生效，系数限制在 0.5–2.0），软提醒/自动压缩阈值与 `/context stats` 都用校准后的估算，避免高估提前压缩（缓存失效）或低估顶到窗口。
- 折叠旧工具输出时标记会写明来源工具与参数（如 `read_file path=src/main.rs`）并提示「需要时用 read_file/search 重新获取」；子智能体的每次模型/工具调用日志带 `scope: subagent:<call>:<index>`，且使用独立的 Magpie 亲和作用域（`<父会话>-sub<call>-<index>`），不会和父会话抢同一条上游缓存通道。
- 模型返回空内容（无文本、无工具调用、非截断）时发 `Notice`、记 `llm.empty_response`，并自动发起一次不带工具的收尾请求；仍为空则把可操作的兜底说明作为回答输出。
- 轮次用尽（`limit_reached`）且没有最终文本时，用非流式 `complete` 生成一次交接总结（已完成 / 未完成与下一步 / 涉及文件与命令 / 风险），记 `turn.handoff`。
- 同批只读调用里工具名与参数完全相同的项只执行一次（`tool.dedup`），每条 call id 仍各自回填同一结果。

`/context stats`（或直接 `/context`）查看当前窗口（按当前模型推断或显式 `context_window` 配置，例如 `1000000` 显示为 `1m`）、对话消息占比、固定开销（系统提示 + 工具 schema）与合计剩余量、自动压缩开关与 3 个压缩比、阈值状态；`/compact` 或 `/context compact` 手动强制压缩（低于自动压缩阈值、甚至关闭自动压缩时也会立即执行，后续对话直接使用压缩后的摘要/折叠上下文）；`/compact on|off|status` 会话内切换开关或查看压缩比（不写回配置文件，日志记 `compact.toggle`）；`/context clear` 清空上下文与会话，后续对话不再依赖旧消息（头部对话用量归零，固定开销仍单列显示）；`/context export [path]` 将上下文导出为 Markdown（默认 `.lac/context.md`），后续对话中让模型参考该文件即可。

### 多实例并行

可以同时开多个 lac（多个终端/TUI、脚本单次任务或后台任务）：

- 每个进程默认创建独立会话（会话 ID 用 `create_new` 原子创建，避免同秒碰撞）；日志统一追加到按天的 JSONL，并带各自的 `instance` 与 `session` 字段。
- 建议用 `--instance worker-1`（或 `LAC_INSTANCE=worker-1`）命名：TUI 标题、inline banner、日志与 Magpie 请求头 `x-lac-instance` 都会带上，便于区分与排查。
- 各实例默认各自独占一个会话文件；`--resume` / `/resume` 会对会话加进程级排他锁（`~/.lac/sessions/<id>.lock` 的 `flock`），第二个进程打开同一会话会被明确拒绝，`/new`、删除当前会话或进程退出时释放。不同会话可放心并行。
- 需要并行改同一仓库时，请为实例分配不同工作目录（如 git worktree）或在提示/技能中明确文件范围，避免写冲突；只读调研可以共享同一目录。

## 项目指令文件

启动时从工作目录向上查找以下文件，找到后注入 system prompt（**只在启动时读取一次**，会话中途修改文件需重启 lac 生效）：

`AGENTS.md` → `AGENTS.md` → `CLAUDE.md` → `LAC.md`（每种文件名取最近目录的一个，全部附加）

**注入预算**：默认单个文件最多 4000 字符、全部合计 6000 字符（`instructions_max_chars` / `instructions_total_max_chars`）。超限时保留前 2/3 与后 1/3，并插入截断标记与完整文件路径，模型需要时可用 `read_file` 分段读取；超出总预算的文件只保留路径提示。这样仓库里存在数百 KB 的 `AGENTS.md` 时也不会把每次请求撑到数万 token。

前提是这些文件确实用于项目协作；发行包只携带二进制与配置模板（不包含 `AGENTS.md` 与 `README.md`），因此从压缩包解压后直接运行不会误注入开发指令。

本仓库自带的协作约定见 [`AGENTS.md`](AGENTS.md)（含项目迭代版本号与变更记录）。

## 架构说明

```
package.sh          发行打包（仅含 lac 与 config.example.toml，白名单校验；排除 AGENTS.md 等项目指令、README 与已编译的 skills/）
build.rs            注入 LAC_TARGET（Cargo target triple），供 install / doctor / help 使用
skills/             6 个内置技能源文件（经 include_str! 编译进二进制，不随发行包分发）
src/
├── main.rs          CLI（含 --instance）、子命令分发、启动流程、inline REPL、run_turn（缓存命中统计）、会话辅助、共享斜杠命令 handle_slash（日志埋点、上下文统计/清空/压缩/导出）
├── config.rs        分层配置、Provider 元数据与默认端点、ModelSettings 模型配置保留式保存（toml_edit 原子写回）、命令白名单、实例名（--instance / LAC_INSTANCE）、项目指令发现、技能开关与目录、日志配置、~/.lac 文件布局辅助与旧目录迁移
├── error.rs         ApprovalDecision / Permission
├── log.rs           结构化 JSONL 日志：按天文件 + 8MB 轮转 + 14 天清理、会话与实例关联、级别过滤、容错写入
├── skills.rs        技能发现/解析/优先级覆盖、索引渲染与预算、按需加载与去重、SkillTool
├── manage/
│   ├── mod.rs       子命令枚举与分发、颜色/尺寸/对齐/确认辅助
│   ├── install.rs   lac install（目标解析、PATH 检测、替换）与共享原子安装原语
│   ├── skill.rs     lac skill list / show / new 模板
│   ├── logs.rs      lac logs 查看/筛选/清空日志
│   ├── uninstall.rs 卸载：计划、大小统计、符号链接、安全删除
│   ├── doctor.rs    环境自检与 --net 端点探测
│   ├── init.rs      全局/项目配置与 AGENTS.md 模板
│   └── help.rs      内置主题帮助
├── engine/
│   ├── mod.rs       Agent（静态 system prompt 缓存 + 日期/git 分支快照、ReAct 循环、只读工具并行批、尾部预算提示、取消、repair_history、思考流事件）
│   └── context.rs   缓存友好的上下文压缩（纯算术 token 估算；配置的自动压缩阈值前不改写前缀，之后折叠旧输出/结构化摘要、按 keep_ratio 保留尾部、保护技能正文）
├── llm/
│   ├── mod.rs       Message/ToolCall/ToolSchema/Usage（含 cached_tokens）/LlmProvider、DeltaKind（Text/Thinking）、LineBuffer（UTF-8 安全按行解码）、借用式请求负载、Magpie provider 构建与共享 HTTP 客户端（User-Agent `lac/<版本>`）
│   ├── openai.rs    OpenAI 兼容（SSE，兼容非流式回退，借用结构一次序列化；解析 reasoning_content/reasoning；Magpie 复用并附加调用方标识头、会话亲和头与 x-lac-instance）
│   ├── anthropic.rs Anthropic Messages（SSE，tool_use 增量，thinking_delta，边构造边合并同角色，prompt cache 断点）
│   └── ollama.rs    Ollama /api/chat（NDJSON）
├── tools/
│   ├── mod.rs       Tool/Approver trait、Registry（schema 缓存、is_read_only、read_only_subset、原地截断输出）、权限判定、路径边界、args_brief/describe_call
│   ├── approval.rs  CliApprover / AutoApprover / StrictApprover
│   ├── fs.rs        文件读写编辑、search（mode=content 正则搜索 / mode=files glob 列文件；阻塞 I/O 走 spawn_blocking；分页页脚不被截断；编辑未命中定位提示）
│   ├── shell.rs     exec_command（进程组、超时、边读边截断；git 命令也由它执行）
│   ├── subagent.rs  只读研究子智能体编排（独立上下文并行调查、防递归、子轮次上限与全局并发、公平截断、全失败错误回传）
│   └── mcp.rs       stdio MCP 客户端（并行连接）
├── session.rs       JSONL 会话存储（借用序列化 + 批量追加 + 复用缓冲解析 + create_new 原子创建防多实例碰撞）
├── ui.rs            inline 渲染（`Lanes` 双通道：TTY 下思考暗色 inline；非 TTY stdout 仅答案、思考/工具/统计走 stderr）、banner（含实例名）、会话列表
└── tui/
    ├── mod.rs       TUI 事件循环（脏标记 + 合批重绘）、按可视行预折行与滚动（PgUp/PgDn/滚轮）、思考/工具折叠、懒渲染、审批弹窗、恢复回显、实例名标题、终端保护
    ├── model_config.rs  `lac -cm` 模型配置弹窗（Provider 切换与草稿、字段编辑、掩码 API Key、校验、保存/取消确认）
    └── markdown.rs  Markdown → ratatui 行，syntect 代码高亮，思考正文统一着色
```

性能要点：请求热路径不重复序列化整段历史（`approx_tokens` 纯算术、ASCII 约 4 字节/token、非 ASCII 按 1 token/字保守估算，并把工具 schema 计入窗口判断）；system prompt 静态部分只渲染一次（含启动时的日期与 git 分支快照、项目指令只在启动时读一次并受字符预算裁剪，不在每轮重读），每轮仅追加动态技能索引；轮次与上下文预算提示（剩余 ≤3 轮、软提醒）只追加在最新消息尾部，不改写前缀；Magpie 请求带会话亲和头固定上游通道以命中 prompt 缓存，并在低于 `hard_ratio`（默认 80%）时保持历史 append-only 不破坏缓存前缀；思考走独立 `thinking` 侧信道（`AssistantResponse.thinking`）只流式展示、不拼入回答、不进入历史；非 TTY 时 stdout 仅输出答案文本；内置工具缩减为 6 个核心工具（schema 约 2.7KB）并在进程内缓存一次；流式响应按完整行增量解析，不在 chunk 上做有损解码、不逐行搬移缓冲；同轮只读工具并发执行且文件 I/O 不占用异步任务线程；工具输出原地截断、审批预览只为写/执行类构建；TUI 空闲零重绘、流式输出按 tick 合批、工具结果按 `id` 匹配并 move 进界面项；长输出工具只保留上限内字节，溢出部分读出即丢，不常驻内存。日志只在操作/报错节点写入（流式 token 不写日志），禁用时一次原子读即返回，`debug` 级工具参数仅在开启 debug 时才构造。

**一次用户输入的流程**：`repair_history` → 注入/刷新 system prompt → 压缩检查 → Provider 流式请求 → 若返回 `tool_calls`：连续只读调用并行执行、写/执行调用逐个审批与执行（`ToolStart`/`ToolEnd` 事件带 `id`、错误文本化回传）→ 回到模型，直到输出最终回答、达到 `max_turns`、或用户中断。UI 只消费统一事件流（`TextDelta` / `ThinkingDelta` / `ToolStart` / `ToolEnd` / `Notice`），TUI 与 inline 共用同一套引擎与会话逻辑。

## 开发与测试

```bash
cargo test                        # 180 个单元测试（引擎修复/并行只读批/提示缓存/指令预算、上下文缓存前缀稳定与结构化摘要、上下文统计占比（含 1m 窗口）/对话与固定开销分离/手动强制压缩/清空判定/导出格式、模型按 provider/model 推断上下文窗口与显式覆盖、模型配置弹窗字段/Provider 草稿/上下文窗口自动跟随与手改覆盖/校验/掩码/脏确认/渲染与 toml_edit 保留式保存、`-cm` 别名解析、消息区 Tab/Shift+Tab 在工具与思考项间循环跳转、思考 Markdown 着色与代码高亮保留、消息区按显示宽度折行与样式保持、子智能体只读子集与防递归/独立上下文/并行/失败聚合/轮次上限/公平截断/schema 预算、TUI 顶部上下文对话用量/固定开销/占比与阈值配色、实时 ContextStats 事件、环境快照与尾部预算提示、流式解析/思考侧信道隔离与 UTF-8、inline 双通道输出（非 TTY 仅答案 / TTY 保留思考）、会话亲和头与实例头、工具 search 合并/上下文行与 schema 预算、工具分页与写改回执（创建/覆盖区分）、未知工具与越界 offset 可操作错误、exec_command 超时保留部分输出与双流共享预算、截断与拒绝提示、斜杠命令 Tab 补全与循环切换、配置白名单、~/.lac 布局与旧目录迁移、日志格式/级别/轮转/清理、技能解析与索引、Markdown 渲染、会话并发创建、跨进程锁与 ephemeral 不落盘、版本一致性、管理命令等）
cargo clippy --all-targets        # 零警告
cargo build
```

无真实模型时的端到端验证：启动本地 HTTP 服务模拟 OpenAI SSE（`POST /v1/chat/completions`，流式返回 `data: {...}\n\n`），用 `lac --base-url http://127.0.0.1:PORT/v1` 驱动——可验证技能索引在 system prompt 中、正文只在 `skill` 工具调用后出现、重复加载只返回短确认，以及同轮连续只读工具调用并行执行且结果按调用顺序回填、写操作在只读批之后才执行；日志链路可验证操作与报错事件写入 JSONL（含工具失败、审批、模型连接失败、CLI 参数错误）、`lac logs --errors/--session/--json/--path/--clear`、`LAC_LOG=off` 不写日志、`LAC_LOG_DIR` 自定义目录；管理命令用本地 mock 二进制、并在临时 `HOME`/工作目录下验证 `install`（替换已有 lac、`--to`、非交互拒绝、忽略同名非 lac 程序）、`uninstall`（`--dry-run`、`--keep-*`、PATH 符号链接、非交互拒绝）、`doctor`（`--net`、缺 Key、配置损坏、技能计数、日志目录）、`init` 与 `help`；交互界面可用 Python 的 `pty` 模块发送按键验证（含 `/skills` 系列命令与 `lac -cm` 模型配置弹窗的字段编辑、校验、保存/取消，临时 `HOME` 下确认全局配置仅被保留式更新且日志无明文 API Key）。开发约定与扩展指南见 [`AGENTS.md`](AGENTS.md)。

## 已知限制

- 输入框为单行（粘贴的多行文本会合并为空格），不支持多行编辑。
- 模型配置弹窗需要在交互终端运行（stdin/stdout 为 TTY），且只写全局 `~/.lac/config/config.toml`，不直接修改项目 `.lac/config.toml`；项目配置或环境变量/命令行参数优先级更高，可能覆盖弹窗保存的值（弹窗会在存在项目配置时提示）。
- 思考过程（reasoning / thinking）走独立侧信道仅实时展示，不拼入回答文本、不写入会话文件、不回传模型；`--resume` 不会回显旧思考。非交互（stdout 非 TTY）时 stdout 只有最终回答文本，思考与工具轨迹在 stderr。思考是否返回取决于模型与 Provider（如 DeepSeek reasoning 模型、Anthropic thinking_delta、Ollama thinking）；Anthropic 若需 thinking 需由服务端/模型配置开启。
- 多个实例共享日志文件但各自创建独立会话；同一会话同一时间只允许一个进程写入（`<id>.lock` 排他锁，第二个 `--resume` 会被拒绝）。
- 同一轮中连续的只读工具调用并行执行；写 / 执行类工具与 MCP 工具仍逐个审批、逐个运行。
- `subagent` 仅做只读研究，不能修改文件、执行命令或继续派生子智能体；子智能体轮次上限为 `min(max_turns, 8)`、全局并发 4，其内部模型调用与 token 消耗独立统计，过大的任务结果会被公平截断。
- 项目指令文件（`AGENTS.md` 等）只在启动时读取一次，修改后需重启会话生效。
- token 估算为近似值（ASCII 约 4 字节/token、非 ASCII 按 1 token/字保守估算，并把固定工具 schema 计入），非精确分词。
- `exec_command` 依赖 `sh -c` 与 Unix 进程组，面向 macOS / Linux。
- 会话文件不会自动清理，可用 `/delete`、`lac --sessions` 管理，或在卸载时整体清除。脚本/自动化调用请加 `--no-session`（或设置临时 `HOME`），否则每次运行也会在 `~/.lac/sessions` 留下一个会话记录。
- 上下文摘要与工具输出截断不可逆，需要精确内容时请让模型重新读取。
- 技能索引有预算（详细条目 32 个 / 1800 字符，仅名称兜底额外 300 字符），技能极多时超出部分只能靠 `skill {"action":"list"}` 逐页/按关键词查询，描述过长会被截断。
- 已加载的技能正文存在会话历史中，若历史被摘要压缩则需要重新加载；技能资源文件需模型主动用 `read_file` 读取。
- Prompt cache：Anthropic 显式开启（system + 工具前缀）；OpenAI 兼容端点由服务端自动缓存（lac 保持稳定前缀并统计 `cached_tokens`），Ollama 无缓存。
- 日志为明文 JSONL：记录路径、命令、错误文本与（仅 `log_level = "debug"` 时）工具参数片段；不记录 API Key，但共享日志文件前请注意其中可能含业务内容。
- 日志不随会话删除而清理；可用 `lac logs --clear` 清空，旧文件在启动时按 14 天自动清理，单文件超过 8 MB 轮转并只保留 1 份备份。
- 管理命令（`install` / `uninstall` 等）在加载配置前运行，日志写入 `LAC_LOG_DIR` 或默认日志目录，不受项目 `log_dir` 配置影响；`lac logs` 与 `lac doctor` 会读取配置里的 `log_dir`。自定义到 `~/.lac` 之外的日志目录不会被 `lac uninstall` 删除。
- `lac logs` 单次显示条数由 `--limit` 控制（默认 40，0 为全部）；日志量大时建议配合 `--errors` / `--session` / `--limit` 或先用 `--json` 过滤。
- Magpie 集成通过本地网关（OpenAI 兼容）完成：Magpie 的 Agents 页面与 `/model` 选择列表由 Magpie 内置支持，无法登记未内置的 `lac`，因此模型由 lac 侧通过 `--model` / `/model` 指定；用量通过请求头归属为 `lac`。`MAGPIE_ADDR` 与 `gateway.json` 地址若指向未运行的网关，请求会直接连接失败。

