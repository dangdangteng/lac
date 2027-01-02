//! `lac help [topic]` — built-in topic documentation that works without a config or API key.

use anyhow::{anyhow, Result};

use super::{bold, dim, green, TARGET, VERSION};

const TOPICS: &[&str] = &[
    "tools",
    "keys",
    "slash",
    "config",
    "security",
    "mcp",
    "sessions",
    "skills",
    "logs",
    "install",
    "uninstall",
    "doctor",
    "init",
];

pub fn run(topic: Option<&str>) -> Result<()> {
    match topic.map(str::trim).filter(|t| !t.is_empty()) {
        None => {
            println!("{}", overview());
            Ok(())
        }
        Some(raw) => {
            let key = raw.to_ascii_lowercase();
            match topic_body(&key) {
                Some((title, body)) => {
                    println!("{}", bold(&format!("{title}（lac help {key}）")));
                    println!("{}\n", dim(&"─".repeat(44)));
                    println!("{}", body.trim_end());
                    Ok(())
                }
                None => Err(anyhow!(
                    "未知帮助主题 '{raw}'。可用主题：{}（运行 `lac help` 查看总览）",
                    TOPICS.join(" / ")
                )),
            }
        }
    }
}

fn overview() -> String {
    [
        format!(
            "lac {VERSION} — 终端编码代理（CLI coding agent）· {}",
            TARGET
        ),
        dim(&"─".repeat(44)).to_string(),
        bold("用法"),
        "  lac [选项] [提示词...]        交互对话或单次任务（自动选择 TUI / inline）".into(),
        "  lac <命令> [选项]            自管理命令".into(),
        "  lac --help                   查看全部选项".into(),
        "  （提示词建议整体加引号；若以 install / help 等命令词开头，用引号或 -- 分隔）".into(),
        String::new(),
        bold("管理命令"),
        "  install     把当前 lac 安装到 PATH；已有 lac 会被替换".into(),
        "  skill       技能管理：列出、查看、新建模板（别名 skills）".into(),
        "  logs        查看操作与错误日志（--errors / --session / --path / --clear）".into(),
        "  uninstall   卸载：删除二进制、配置与会话数据".into(),
        "  doctor      环境自检：配置、凭据、目录、工具、模型端点".into(),
        "  init        生成全局配置，或项目级 .lac/config.toml 与 AGENTS.md".into(),
        "  help [主题] 查看总体帮助或主题文档".into(),
        String::new(),
        bold("快速上手"),
        "  lac                                  交互式 TUI（非终端自动 inline）".into(),
        "  lac -cm                              打开模型配置弹窗（选 Provider，配置模型/端点/Key/窗口）".into(),
        "  lac \"修复 src/main.rs 的编译错误\"     单次任务".into(),
        "  cat error.log | lac \"分析这个报错\"     管道分析".into(),
        "  lac --resume latest                  继续上次会话".into(),
        "  lac doctor --net                     检查环境与模型端点连通性".into(),
        String::new(),
        bold("帮助主题"),
        "  tools keys slash config security mcp sessions skills".into(),
        "  logs install uninstall doctor init".into(),
        String::new(),
        format!(
            "用 {} 查看详情，例如：{}",
            bold("lac help <主题>"),
            green("lac help tools")
        ),
    ]
    .join("\n")
}

fn topic_body(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "tools" | "tool" => ("内置工具", TOOLS),
        "keys" | "key" | "shortcuts" => ("TUI 快捷键", KEYS),
        "slash" | "commands" => ("斜杠命令", SLASH),
        "config" | "configuration" => ("配置", CONFIG),
        "security" | "permissions" => ("权限与安全模型", SECURITY),
        "mcp" => ("MCP 扩展", MCP),
        "sessions" | "session" => ("会话与上下文", SESSIONS),
        "skills" | "skill" => ("技能系统", SKILLS),
        "logs" | "log" => ("操作与错误日志", LOGS),
        "install" => ("安装到 PATH", INSTALL),
        "uninstall" | "remove" => ("卸载", UNINSTALL),
        "doctor" | "check" => ("环境自检", DOCTOR),
        "init" => ("初始化模板", INIT),
        _ => return None,
    })
}

const TOOLS: &str = r#"工具返回值会回传给模型；出错时以 "Error: ..." 文本回传，模型可自行修正。

  read_file       [read]     带行号读取，offset / limit 分页（默认 400 行），在输出上限内主动分页并给出下一页 offset；
                            offset 越界返回带有效范围的可操作错误；
                            单行过长时改给 cut / dd 字节级截取指引（分页无效）
  write_file      [write]    创建或覆盖文件，自动建父目录；回执区分「已创建」与「已覆盖（原 N 行 → 新 M 行）」并附前 5 行预览
  edit_file       [write]    精确字符串替换，默认要求唯一匹配，可 replace_all；未命中时提示首行位置；
                            成功回执附带改动处前后 2 行（带行号）；CRLF 文件自动适配 LF 片段
  search          [read]     mode=content（默认）正则搜内容输出 文件:行:内容，literal=true 切字面量；
                            glob 可按文件名或相对路径过滤（*.rs / src/**/*.rs）；
                            context=0..3 附带命中前后行（上下文行写作 文件:行-内容，按行号去重）；
                            max_results 按命中行数计（上下文行不占配额）；
                            mode=files 按 glob 列文件；跳过常见构建目录与 .gitignore 的目录级规则
  exec_command    [execute]  sh -c 执行，可选 cwd 与 timeout_secs；独立进程组，超时/中断整组终止；
                            stdout/stderr 共享输出预算（避免 stderr 被二次截断），超时回传超时前输出片段；
                            非零退出标为失败（文本仍含 exit code / stdout / stderr）；git status / diff / log 也走它
  skill           [read]     按名称加载技能正文；action="list" 列出全部技能名（可加 query 过滤）
  subagent        [read]     只读研究子智能体编排：tasks 1-4 项并行、独立上下文、不改文件、不可递归；
                            子智能体仅可用 read_file / search / skill，轮次 ≤ min(max_turns, 8)，
                            全局并发 4；按任务公平截断汇总标题/轮次/工具调用/tokens/结论；全部失败以 Error: 回传
  mcp__<server>__<tool> [execute]  来自 stdio MCP server 的远程工具

共 6 个核心内置工具（list_files/grep 已合并为 search，git 工具改由 exec_command 执行），以压低每轮固定 schema 的 token；
启动时另注册 1 个只读编排工具 subagent（含其 schema 总字节仍 < 4KB）。
同轮连续的 read 权限工具调用会并行执行，结果仍按调用顺序回填（同名同参的重复调用只执行一次）；write / execute 逐个审批与执行。
子智能体使用独立的 Magpie 亲和作用域，汇总附「涉及」工具/路径摘要便于复核。
截断输出、工具错误与审批拒绝都带可操作的下一步提示（strict 拒绝与用户拒绝区分开）。
Provider 的流内错误、停止原因与瞬时故障重试（429 / 5xx / 断流）都会记为日志并在必要时提示，不会静默返回空答案；
空回答会发提示并自动补一次无工具收尾请求；轮次用尽且没有最终文本时用非流式请求生成交接总结；
一次性尾注（轮次/上下文提醒、最后一轮、失败交接）不会落盘，恢复会话不会当成你说过的话。
查看当前注册的工具：在会话中输入 /tools，或运行 `lac doctor` 看内置工具数量。"#;

const KEYS: &str = r#"TUI（默认交互模式，或 --ui tui）

  顶部状态栏         实时显示 上下文:对话/窗口 (占比) · 固定开销；清空对话后显示 0，固定开销单列；按 [compact] 的 soft/hard 比例变色（默认 65% 黄 / 80% 红）；/compact off 关闭自动压缩时追加「压缩:关」
  消息区             思考正文为蓝色斜体 Markdown（代码块保留语法高亮），回答正文保持默认颜色；标题显示 当前范围/总行数

  Enter              输入框：发送；消息区：展开/折叠选中的工具调用或思考项
  Tab                输入框以 / 开头：补全并循环切换斜杠命令；否则进入消息区并选中最近工具/思考项；
                     消息区：跳转到下一个可展开项（循环，跳过用户/助手正文与提示）
  Shift+Tab          消息区：跳转到上一个可展开项（循环）
  消息区 ↑ / ↓       移动选中项（自动滚动到可见）
  消息区 Space       展开 / 折叠选中的工具调用或思考项
  Ctrl+T             全部折叠 / 全部展开
  PgUp / PgDn / 滚轮 按换行后的可视行滚动消息（流式中手动滚动不被拉回，滚到底部恢复跟随）
  Ctrl+U             清空输入框
  Ctrl+C             生成或执行中：中断当前任务；空闲时：退出
  Esc                输入框：退出；消息区：返回输入框（再按 Esc 退出；退出路径都会恢复终端）
  Ctrl+Q             直接退出（恢复终端）
  输入框 ↑ / ↓       浏览输入历史

模型配置弹窗（lac -cm / lac --config-model）
  ↑ / ↓ / ← / →      类型行：切换 OpenAI / Anthropic / Ollama / Magpie（数字 1-4 直接选）
  Tab / ↓ / Enter    下一字段（在「上下文窗口」按 Enter 保存；类型行 Tab 跳到模型）
  Shift+Tab / ↑      上一字段（类型行 Shift+Tab 跳到上下文窗口）
  ← / → / Home / End 移动文本光标
  Ctrl+U             清空当前字段（API Key 可一键清空）
  Ctrl+S             校验并保存到 ~/.lac/config/config.toml
  Esc                未修改直接取消；有修改时第一次提示、再次 Esc 放弃
  Ctrl+C             取消（不保存）
  每个 Provider 独立保留草稿；API Key 仅圆点掩码显示；上下文窗口按当前模型自动推断（切类型/模型跟随），支持 128k / 1m 手改覆盖

权限审批弹窗（写文件 / 执行命令时弹出）
  y / Enter          允许本次
  a                  本会话全部允许
  n / Esc / Ctrl+C   拒绝（拒绝结果会回传给模型）

inline 模式（--ui inline、单次任务、管道）
  逐段打印流式文本；模型思考过程以暗色「✎ 思考: …」输出（仅展示，不写入历史、
  不拼入回答、不回传模型）；
  工具调用显示 ⏺ name(args) 与前 8 行输出摘要；审批以 y/a/n 交互；
  非交互 stdin 下写操作默认拒绝。
  stdout 非终端（重定向 / 管道 / 被其他程序调用）时，stdout 只输出最终回答文本；
  思考、工具轨迹、提示与运行统计改走 stderr。"#;

const SLASH: &str = r#"TUI 与 inline REPL 共用（输入 / 后按 Tab 自动补全并循环切换，子命令/取值同样可补全）：

  /help                  显示命令列表（更多文档：lac help <主题>）
  /new  /clear           开始新会话（清空当前上下文与会话 ID，重置技能加载）
  /context               上下文统计：窗口（如 1m）、对话消息占比、固定开销（系统提示/工具 schema）、合计与阈值状态
  /context clear         清空上下文，后续对话不再依赖之前消息（同 /new）
  /context compact       压缩上下文，后续对话使用压缩后的摘要/折叠结果（同 /compact）
  /context export [path] 导出上下文为 Markdown（默认 .lac/context.md），后续 AI 对话可引用该文件
  /compact               手动强制压缩上下文（立即压缩，不等待自动压缩阈值）
  /compact on|off        开启 / 关闭当前对话的自动上下文压缩（不写回配置文件）
  /compact status        查看当前对话的自动压缩开关与 3 个压缩比
  /model [name]          查看或切换模型（即时生效）
  /provider [name]       查看或切换 openai / anthropic / ollama / magpie
  /approval [mode]       查看或切换 prompt / auto / strict
  /tools                 列出已注册工具（含 subagent 与 MCP）
  /skills [list|on|off|reload] 查看技能、开关索引或重新扫描
  /sessions              列出历史会话
  /resume [id|latest]    恢复历史会话（TUI 中同步回显）
  /delete <id|前缀>      删除指定会话
  /exit  /quit           退出"#;

const CONFIG: &str = r#"优先级（低 → 高）：全局配置 < 项目 .lac/config.toml < LAC_* 环境变量 < 命令行参数

路径（lac 产生的文件全部集中在 ~/.lac 下，按类型分类）
  ~/.lac/config/config.toml   全局配置
  ~/.lac/config/skills/       全局技能
  ~/.lac/sessions/            会话存储
  ~/.lac/log/                 操作与错误日志
  <workdir>/.lac/config.toml  项目配置（仅对当前项目生效）
  示例模板                    仓库内 config.example.toml；或运行 `lac init` 生成全局配置
  模型配置弹窗                lac -cm（--config-model）选择 Provider 并编辑模型 / Base URL /
                              API Key / 上下文窗口，仅原子更新全局配置的模型键，
                              保留其它配置项、MCP 表与注释；上下文窗口默认按模型推断（不固定写入
                              context_window），手改后写入显式覆盖；API Key 掩码显示且不写入日志。
                              优先级仍为 全局 < 项目配置 < 环境变量 < 命令行参数；
                              当前项目存在 .lac/config.toml 时弹窗会提示覆盖关系。

主要配置项
  provider              openai（任意 OpenAI 兼容端点）| anthropic | ollama | magpie
  model                 留空用默认：gpt-4o / claude-sonnet-4-20250514 / qwen2.5-coder:7b / group/freeauto
  magpie                本地 Magpie 网关：自动读取 ~/.config/magpie/gateway.json 的 addr，
                        可用 MAGPIE_ADDR 覆盖地址、MAGPIE_API_KEY 提供网关密钥；
                        请求带 x-magpie-caller-agent: lac，用量在 magpie 中归属 lac；
                        并携带当前会话 ID（session_id / x-client-request-id /
                        x-session-affinity）固定上游通道、复用 prompt 缓存；
                        设置实例名时额外带 x-lac-instance
  api_key               建议改用环境变量；设置自定义 base_url 时可省略
  base_url              自定义端点（DeepSeek / 通义 / OpenRouter / vLLM / llama.cpp …）
  approval              prompt（默认）| auto | strict
  workspace_only        默认 true：文件工具限制在工作目录内
  allowed_commands      免审批命令前缀白名单（如 ["cargo test", "git status"]）
  shell_timeout_secs    默认 120
  stream_idle_timeout_secs 默认 120：流式响应两次数据间最大静默秒数（无总请求超时，连接超时 15s）
  max_tool_output_bytes 默认 32768
  max_turns             默认 24
  context_window        默认按模型自动推断（gpt-4o 128k / claude 200k / qwen2.5-coder 32k / group/freeauto 1m，未知 32k）；可显式覆盖；低于 hard_ratio（默认 80%）保持历史 append-only 以命中 prompt 缓存，超过才压缩
  [compact]             当前对话的上下文压缩规则：enabled（默认 true，关闭后不自动折叠/摘要也不发软提醒，手动 /compact 仍可用）、soft_ratio（软提醒阈值，默认 0.65）、hard_ratio（自动折叠/摘要阈值，默认 0.80，需 >= soft_ratio）、keep_ratio（摘要后原样保留最近消息的比例，默认 0.50）；比例范围 (0,1)（hard_ratio 可为 1.0），非法值启动报错；会话内可用 /compact on|off|status 临时切换/查看
  max_output_tokens     默认 8192
  temperature           未设置
  system_prompt         追加到 system prompt
  instructions_max_chars        项目指令单文件注入上限，默认 4000 字符
  instructions_total_max_chars  项目指令合计注入上限，默认 6000 字符
                        （超限时保留头尾并提示完整文件路径，可用 read_file 按需读取）
  skills_enabled        默认 true：是否注入技能索引并启用 skill 工具
  skill_dirs            额外技能目录列表（支持 ~ 前缀）
  log_enabled           默认 true：把操作与错误写入 JSONL 日志
  log_level             debug | info（默认）| warn | error
  log_dir               日志目录（默认 ~/.lac/log，支持 ~ 前缀）
  [mcp.<name>]          command / args / env

环境变量
  LAC_PROVIDER  LAC_MODEL  LAC_API_KEY  LAC_BASE_URL  LAC_APPROVAL  LAC_MAX_TURNS  LAC_INSTANCE
  LAC_LOG（off/on）  LAC_LOG_LEVEL  LAC_LOG_DIR  LAC_STREAM_IDLE_TIMEOUT
  OPENAI_API_KEY  ANTHROPIC_API_KEY  OLLAMA_HOST

多实例
  lac --instance worker-1 ...（别名 --name；或 LAC_INSTANCE=worker-1）
  每个进程创建独立会话；实例名写入日志、界面标题与 x-lac-instance 请求头。
  同一会话同一时间只允许一个进程写入：--resume / /resume 会占用 ~/.lac/sessions/<id>.lock
  排他锁，第二个进程会被明确拒绝；不同会话可并行。

项目指令文件（自动注入 system prompt，仅在启动时读取一次）
  从工作目录向上查找：AGENT.md → AGENTS.md → CLAUDE.md → LAC.md（每种取最近一个）"#;

const SECURITY: &str = r#"三个权限等级：read（自动放行）< write（文件修改）< execute（命令 / MCP 工具）

判定顺序（Registry::check_permission）
  1. read → 直接放行
  2. exec_command 且命令命中 allowed_commands → 放行
  3. 审批模式：auto 放行；strict 拒绝；prompt 继续下一步
  4. 本会话已选「全部允许」→ 放行
  5. 询问 Approver（TUI 弹窗 / CLI y-a-n）；非交互环境默认拒绝

命令白名单
  命令必须等于前缀，或前缀后紧跟空白；含 ; & | ` $ < > ( ) 或换行的命令一律不命中。
  例：`cargo test --lib` 命中 `cargo test`；`cargo test && rm -rf /` 不命中。

工作区边界
  workspace_only = true 时，文件工具通过 resolve_path 解析路径：拒绝 ".."、解析符号链接后
  必须位于工作目录内；新文件按最近存在的祖先目录解析。

需要知道的边界
  - 审批弹窗展示将要发生的事：write_file 显示写入内容预览，edit_file 显示 +/- diff，
    exec_command 显示完整命令。
  - strict 模式下 allowed_commands 仍然生效。
  - Shell 命令本身可以访问工作区之外的路径；workspace_only 只约束文件工具。
  - subagent 为只读编排（自动放行、无需审批），但会按任务发起额外模型调用并消耗 token；
    子智能体只拿到只读工具子集、不写父上下文，结果受 max_tool_output_bytes 限制。
  - 非交互运行（管道、CI）时 prompt 模式下的写/执行默认拒绝，请改用交互终端或显式指定
    --approval auto / strict。"#;

const MCP: &str = r#"在配置文件中声明 stdio MCP server，启动时自动 initialize + tools/list，
远程工具注册为 mcp__<server>__<tool>，权限为 execute（受审批控制）：

  [mcp.fs]
  command = "npx"
  args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
  env = { SOME_KEY = "value" }

启动时以通知显示连接结果；单个 server 失败不影响其他工具与内置工具。
在会话中用 /tools 查看实际注册的 MCP 工具。"#;

const SESSIONS: &str = r#"存储位置
  ~/.lac/sessions/<id>.jsonl
  ~/.lac/sessions/<id>.lock    恢复该会话时持有的进程排他锁（flock）

每条记录一行 JSON：首行 meta（id、创建时间、工作目录、模型），之后逐条 message。
  - system 提示词静态部分启动时生成一次，每轮只追加技能索引，不落盘
  - 失败或中断的轮次也会保存已完成的消息
  - 每次调用模型前自动修复历史（补齐缺失工具结果、丢弃孤儿结果）

使用
  lac --sessions               列出历史会话
  lac --resume [id|前缀]       恢复会话（缺省 latest）
  lac --no-session "一次性任务" 不保存会话（ephemeral，不写 ~/.lac/sessions、不建锁；
                               可配合 --resume 只读回放）；脚本/测试/探针建议使用
  会话中 /resume、/delete 管理

上下文压缩与缓存（每次推理前检查，阈值计入工具 schema 开销；由 [compact] 配置）
  - enabled=false 时跳过以下自动压缩与软提醒（手动 /compact 仍可压缩）；会话内 /compact on|off 可切换，/compact status 查看压缩比
  - 低于 hard_ratio（默认 80%）时不改写旧消息，保持 append-only 前缀以持续命中 prompt 缓存
  - 超过 soft_ratio（默认 65%）时在最新消息尾部追加一次软提醒；剩余轮次 ≤3 时提示模型收尾（不改写前缀）
  - 超过 hard_ratio（默认 80%）时折叠较早的工具输出（保留首尾；已加载的技能正文不折叠）
  - 仍超限时按 keep_ratio（默认 50%）保留最新的消息，把更早的对话压成结构化检查点（目标 / 约束 / 已完成 / 决策 / 文件 / 待办 / 上下文），
    切分点落在 user 消息上；摘要输入会截断过长的工具结果
  - 每轮统计 cached_tokens 并显示缓存命中；/compact 或 /context compact 可手动强制压缩（下一轮直接使用压缩后的上下文）；
    /context 查看统计与占比（含开关与压缩比），/context clear 清空，/context export 导出上下文文件；
    TUI 顶部标题栏实时显示 上下文:对话/窗口 (占比) · 固定XX（清空对话后对话为 0；按 soft/hard 比例变色，默认 65% 黄色 / 80% 红色）。"#;

const UNINSTALL: &str = r#"用法
  lac uninstall              列出计划并确认后删除
  lac uninstall --dry-run    只列出将删除的内容
  lac uninstall --yes        跳过确认（脚本用；非交互环境必须显式传入）
  lac uninstall --keep-config    保留配置（~/.lac/config）
  lac uninstall --keep-sessions  保留会话与日志（~/.lac/sessions、~/.lac/log）

删除范围
  - 当前可执行文件（lac 本身）
  - PATH 中指向该二进制的 lac 符号链接（如 /usr/local/bin/lac）
  - ~/.lac 目录（config/ 配置、sessions/ 会话、log/ 日志一次清理；
    --keep-* 可分别保留其中一类）

行为说明
  - 删除前显示每一项的路径与大小，并需要确认
  - 先删配置/数据与符号链接，最后删可执行文件；中途失败会保留二进制方便重跑
  - PATH 中其他位置的 lac 副本只提示，不自动删除
  - 拒绝递归删除非 lac 所属目录
  - cargo target 目录中的开发构建只删二进制，不影响源码
  - 需要运行 `lac uninstall` 的可执行文件本身可被删除（Unix 允许）"#;

const DOCTOR: &str = r#"用法
  lac doctor         输出环境检查报告
  lac doctor --net   额外发送一次轻量 GET 探测模型端点（不消耗 token）

检查项
  基本信息   版本、目标平台、可执行文件路径、工作目录是否可写
  配置       全局/项目配置文件是否存在、项目指令文件、配置能否解析
  模型       Provider、模型、端点、API Key 来源、审批策略、上下文参数
  环境       会话目录与大小、sh、git、内置工具数量（6 核心 + subagent 编排）、技能数量与索引大小、MCP 配置
  端点探测   OpenAI 兼容 GET /models；Ollama GET /api/tags（--net 时）

退出码
  0  可用（可能带提示）
  1  存在需要处理的问题（如缺少 API Key、配置解析失败、端点不可达）"#;

const INIT: &str = r#"用法
  lac init             生成全局配置（已存在则跳过）
  lac init --project   同时生成项目级 .lac/config.toml 与 AGENT.md
  lac init --force     覆盖已存在的文件

生成文件
  全局配置   ~/.lac/config/config.toml
  项目配置   <workdir>/.lac/config.toml（项目覆盖与 MCP 示例）
  项目指令   <workdir>/AGENT.md（lac 会自动注入 system prompt）

生成后建议依次执行：
  lac -cm              打开模型配置弹窗（选择 Provider 并填写模型 / Key / 上下文窗口）
  或 export OPENAI_API_KEY=...
  lac doctor
  lac"#;

const SKILLS: &str = r#"技能 = 按需加载的指令包（Markdown + 可选 frontmatter），用渐进式披露控制 token：

  1. 系统提示只注入一行索引：名称 — 描述（触发：关键词）
  2. 任务匹配时模型调用 skill 工具加载完整正文（同一会话只加载一次，重复调用只回一句提示）
  3. 目录型技能可附带资源文件，正文末尾会给出资源目录，需要时再用 read_file 读取
  4. 上下文压缩折叠旧工具输出时不会折叠技能正文；若历史被摘要压缩，允许重新加载
  5. 索引超预算时的兜底：超出部分以“仅列名称”追加（额外 ≤300 字符）；仍放不下则提示
     模型用 skill action="list"（可加 query）自查全部技能名，不会让技能对模型不可见

技能位置与优先级（同名后者覆盖前者）
  内置      6 个：commit review debug test plan docs（编译进二进制，不依赖磁盘）
  全局      ~/.lac/config/skills/<name>.md 或 <name>/SKILL.md
  自定义    config skill_dirs 列出的目录（支持 ~）
  项目      从工作目录逐级向上查找 .lac/skills/（越靠近工作目录优先级越高）

文件格式
  ---
  name: my-flow                 # 小写字母、数字、- 与 _；缺省取文件名
  description: 一句话说明用途     # 进入索引，建议不超过 40 字
  when: 触发关键词 / 场景        # 进入索引，可省略
  ---
  # 正文（步骤、约束、输出要求）
  没有 frontmatter 时：名称取文件名，描述取第一行标题。

管理
  lac skill                   列出全部技能、来源、字数与描述
  lac skill show <name>       查看正文与来源路径
  lac skill new <name>        生成项目技能模板 .lac/skills/<name>/SKILL.md
  lac skill new <name> --global  生成全局技能模板
  会话内：/skills [list|on|off|reload]

省 token 建议
  - description 直接写“什么时候用”，模型才能准确命中索引
  - 正文只写步骤与约束，不抄项目里已有的通用知识
  - 大段参考资料放技能目录，正文只给入口，让模型按需 read_file
  - config 中 skills_enabled = false 可完全关闭索引与 skill 工具"#;

const LOGS: &str = r#"日志以 JSONL 逐行记录每个操作与报错，默认开启。

位置
  ~/.lac/log/lac-YYYY-MM-DD.jsonl
  单文件超过 8MB 轮转为 lac-YYYY-MM-DD.1.jsonl；启动时清理 14 天前的日志。

记录内容（每条含 ts / level / event / session / instance / data）
  app.start / app.error       启动参数、顶层错误
  config.loaded / config.load_failed  配置加载
  agent.run.start / end / error       一轮 ReAct 任务汇总（轮次、耗时、token、工具次数）
  llm.request / response / error / cancelled  每次模型调用（耗时、token、工具调用数）
  tool.start / end / error / cancelled        每次工具调用（id、参数摘要、耗时、失败原因）
  approval.result            审批结果（allowed_commands / auto / strict / session / prompt）
  session.create / resume / delete / append_error  会话操作
  context.compact / summarize / summary_failed 上下文压缩与摘要；context.stats / clear / export 统计、清空与导出
  config.model_saved          模型配置弹窗保存（仅记录 provider / model / context_window / context_window_auto / api_key_set）
  config_model.open / saved / cancelled  模型配置弹窗打开、保存与取消（不含 API Key 明文）
  skill.tool / skill.error   技能加载或 list；mcp.connected / mcp.error
  slash.command / slash.error、turn.*、manage.start / end / error

查看与管理
  lac logs                     最近 40 条
  lac logs --limit 200         最近 200 条（0 = 全部）
  lac logs --errors            只看 warn / error（报错）
  lac logs --session <id>      只看某个会话
  lac logs --json              输出原始 JSON 行
  lac logs --path              查看日志目录与文件大小
  lac logs --clear [--yes]     清空日志文件（默认需确认）

配置与开关
  log_enabled（默认 true） | log_level（debug/info/warn/error） | log_dir（支持 ~）
  环境变量 LAC_LOG=off 关闭；LAC_LOG_LEVEL=debug 记录完整工具参数等调试信息
  日志绝不记录 API Key；写入失败会静默忽略，不影响正常操作。"#;

const INSTALL: &str = r#"用法
  lac install                  安装到 PATH；PATH 中已有 lac 时原位替换
  lac install --to <DIR|FILE>  指定安装目录（自动追加 lac）或完整文件路径
  lac install -y / --yes       跳过确认（脚本用）

目标解析顺序
  1. --to 指定的路径
  2. PATH 中第一个 lac（必须 `--version` 输出以 "lac " 开头才认作 lac）
  3. ~/.local/bin（若它不在 PATH 而 ~/.cargo/bin 在 PATH，则用 ~/.cargo/bin）

行为
  - 读取当前运行的可执行文件，先写同目录临时文件再原子替换（运行中替换安全）
  - 校验是 ELF / Mach-O / PE；目录不可写时保存到临时目录并给出 sudo 命令
  - 安装后执行新二进制的 --version 自检
  - 检查 PATH：目录不在 PATH 时给出 export 提示；PATH 中仍有更靠前的 lac 或其他副本时提醒
  - 其他位置的 lac 副本不会自动删除，需要时手动清理"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_and_alias_resolves() {
        for topic in TOPICS {
            assert!(topic_body(topic).is_some(), "missing topic {topic}");
        }
        for alias in ["shortcuts", "permissions", "commands", "remove", "check"] {
            assert!(topic_body(alias).is_some(), "missing alias {alias}");
        }
        assert!(topic_body("nope").is_none());
    }

    #[test]
    fn overview_lists_all_topics() {
        let text = overview();
        for topic in TOPICS {
            assert!(text.contains(topic), "overview misses {topic}");
        }
        assert!(text.contains("uninstall"));
        assert!(text.contains("doctor"));
    }
}
