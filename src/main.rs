mod config;
mod engine;
mod error;
mod llm;
mod log;
mod manage;
mod session;
mod skills;
mod tools;
mod tui;
mod ui;

use std::ffi::OsString;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, ValueEnum};
use config::{ApprovalMode, Config, ConfigOverrides, ProviderKind};
use engine::context::{format_ratio_percent, format_token_count, ContextManager, ContextStats};
use engine::{Agent, AgentEvent};
use llm::Message;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{Context as ReadlineContext, Editor, Helper};
use serde_json::json;
use session::SessionStore;
use tokio::sync::{mpsc, Mutex};
use tools::{approval, mcp, register_builtin_tools, Approver, Registry, ToolContext};
use tui::TuiApprover;

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum UiMode {
    #[default]
    Auto,
    Tui,
    Inline,
}

#[derive(Debug, Parser)]
#[command(
    name = "lac",
    version,
    about = "A Rust CLI coding agent",
    disable_help_subcommand = true,
    subcommand_precedence_over_arg = true,
    override_usage = "lac [OPTIONS] [PROMPT]...\n       lac <COMMAND> [OPTIONS]\n       lac -cm"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<manage::Command>,

    /// 任务提示词；省略时进入交互界面（也支持从 stdin 管道读取）
    prompt: Vec<String>,

    #[arg(long, value_enum)]
    provider: Option<ProviderKind>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    api_key: Option<String>,
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long, value_enum)]
    approval: Option<ApprovalMode>,
    #[arg(long)]
    max_turns: Option<usize>,
    #[arg(long, num_args = 0..=1, default_missing_value = "latest")]
    resume: Option<String>,
    #[arg(long, help = "列出历史会话并退出")]
    sessions: bool,
    #[arg(long, help = "指定工作目录，默认当前目录")]
    workdir: Option<PathBuf>,
    #[arg(
        long = "config-model",
        help = "打开模型配置弹窗：选择 Provider 并配置模型、端点、API Key、上下文窗口（简写 -cm）"
    )]
    config_model: bool,
    #[arg(
        long,
        value_enum,
        default_value = "auto",
        help = "界面模式：auto（默认，交互终端用 TUI）/ tui / inline"
    )]
    ui: UiMode,
    #[arg(
        long,
        alias = "name",
        help = "实例名（多开 lac 时用于日志、界面与请求标识；也可用 LAC_INSTANCE）"
    )]
    instance: Option<String>,
    #[arg(
        long,
        help = "不保存会话（ephemeral：不写 ~/.lac/sessions、不建锁文件；参考 pi 的 --no-session）"
    )]
    no_session: bool,
}

/// Maps the multi-character shorthand `-cm` to `--config-model` before clap
/// parses argv (clap's short flags are single characters only). Arguments
/// after `--` are left untouched so a literal `-cm` prompt still works.
fn normalize_cli_args() -> Vec<OsString> {
    normalize_cli_args_from(std::env::args_os())
}

fn normalize_cli_args_from<I>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = OsString>,
{
    let mut after_separator = false;
    args.into_iter()
        .map(|arg| {
            if after_separator {
                return arg;
            }
            if arg == "--" {
                after_separator = true;
                return arg;
            }
            if arg == "-cm" {
                return OsString::from("--config-model");
            }
            arg
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    // Move data from the legacy platform-specific directories into ~/.lac
    // before the logger and config loader look at the new layout.
    config::migrate_legacy_layout();
    // Logging is initialised before argument parsing and config loading so
    // CLI errors and config failures are recorded too.
    log::init_early();
    let result = run_app().await;
    if let Err(err) = &result {
        log::error_anyhow("app.error", err, json!({}));
    }
    log::flush();
    result
}

async fn run_app() -> Result<()> {
    let mut cli = match Cli::try_parse_from(normalize_cli_args()) {
        Ok(cli) => cli,
        Err(err) => {
            if err.use_stderr() {
                log::error("cli.error", json!({ "error": err.to_string().trim_end() }));
            }
            err.exit();
        }
    };
    let workdir = match &cli.workdir {
        Some(p) => p
            .canonicalize()
            .with_context(|| format!("工作目录不存在：{}", p.display()))?,
        None => std::env::current_dir()?,
    };

    if cli.config_model {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Err(anyhow!(
                "模型配置弹窗需要交互式终端；请直接在终端运行 `lac -cm`（或 `lac --config-model`）"
            ));
        }
        log::info(
            "config_model.open",
            json!({ "workdir": workdir.display().to_string() }),
        );
        match tui::model_config::run_model_config(&workdir)? {
            tui::model_config::ModelConfigOutcome::Saved(saved) => {
                let saved_window = saved.settings.effective_context_window();
                log::info(
                    "config_model.saved",
                    json!({
                        "path": saved.path.display().to_string(),
                        "provider": saved.settings.provider.as_str(),
                        "model": saved.settings.model,
                        "context_window": saved_window,
                        "context_window_auto": saved
                            .settings
                            .context_window
                            .is_none_or(|window| window == saved.settings.inferred_context_window()),
                        "api_key_set": saved.settings.api_key.is_some(),
                    }),
                );
                ui::status_note(&format!(
                    "已保存模型配置：{}/{}（上下文窗口 {}）",
                    saved.settings.provider.as_str(),
                    saved.settings.model,
                    format_token_count(saved_window)
                ));
                ui::status_note(&format!("配置文件：{}", saved.path.display()));
                ui::status_note("运行 lac 开始对话；再次运行 lac -cm 可修改模型配置");
            }
            tui::model_config::ModelConfigOutcome::Cancelled => {
                log::info("config_model.cancelled", json!({}));
                ui::status_line("已取消模型配置，未修改配置。");
            }
        }
        return Ok(());
    }

    if let Some(cmd) = cli.command.take() {
        return run_manage(cmd, &workdir).await;
    }

    let overrides = ConfigOverrides {
        provider: cli.provider,
        model: cli.model,
        api_key: cli.api_key,
        base_url: cli.base_url,
        approval: cli.approval,
        max_turns: cli.max_turns,
        instance: cli.instance,
    };
    let mut config = Arc::new(Config::load(&workdir, overrides)?);
    log::configure_from_config(&config);
    log::set_instance(config.instance.as_deref().unwrap_or(""));
    let ui_name = match cli.ui {
        UiMode::Auto => "auto",
        UiMode::Tui => "tui",
        UiMode::Inline => "inline",
    };
    log::info(
        "app.start",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "workdir": workdir.display().to_string(),
            "provider": config.provider_name(),
            "model": config.effective_model(),
            "approval": config.approval.as_str(),
            "skills_enabled": config.skills_enabled,
            "mcp_servers": config.mcp.len(),
            "ui": ui_name,
            "instance": config.instance,
            "no_session": cli.no_session,
        }),
    );
    let store = Arc::new(if cli.no_session {
        SessionStore::new_ephemeral()?
    } else {
        SessionStore::new()?
    });

    if cli.sessions {
        ui::print_sessions(&store.list()?);
        return Ok(());
    }

    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let use_tui = match cli.ui {
        UiMode::Tui => true,
        UiMode::Inline => false,
        UiMode::Auto => tty && cli.prompt.is_empty(),
    };
    if use_tui && !tty {
        return Err(anyhow!(
            "TUI 需要交互式终端；管道或重定向环境请使用 --ui inline"
        ));
    }

    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<tui::UiEvent>();
    let approver: Arc<dyn Approver> = if use_tui {
        Arc::new(TuiApprover::new(ui_tx.clone()))
    } else {
        approval::make_approver(config.approval)
    };
    let (mut agent, notes) = build_agent(&config, approver).await?;
    if !use_tui {
        for note in &notes {
            ui::status_note(note);
        }
    }

    let mut messages: Vec<Message> = Vec::new();
    let mut session_id: Option<String> = None;
    if let Some(target) = cli.resume {
        let (id, restored) = resume_session(&store, &target)?;
        messages = restored;
        session_id = Some(id.clone());
        agent.provider.set_session(&id);
        if !use_tui {
            ui::status_line(&format!("已恢复会话 {id}（{} 条消息）", messages.len()));
        }
    }

    let piped = if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Some(buf)
    } else {
        None
    };
    let inline = if cli.prompt.is_empty() {
        None
    } else {
        Some(cli.prompt.join(" "))
    };
    let task = match (inline, piped) {
        (Some(p), Some(s)) if !s.trim().is_empty() => Some(format!("{s}\n\n{p}")),
        (Some(p), _) => Some(p),
        (None, Some(s)) if !s.trim().is_empty() => Some(s),
        _ => None,
    };

    if use_tui {
        let shared_messages = Arc::new(Mutex::new(messages));
        let initial_prompt = if matches!(cli.ui, UiMode::Tui) {
            task
        } else {
            None
        };
        return tui::run(
            config,
            agent,
            shared_messages,
            store,
            session_id,
            ui_tx,
            ui_rx,
            notes,
            initial_prompt,
        )
        .await;
    }

    if let Some(text) = task {
        // One-shot task with `--resume` must append to the restored session
        // instead of creating a new one (the restored id is already locked).
        let id = match session_id {
            Some(id) => id,
            None => {
                let id = new_session(&store, &config)?;
                agent.provider.set_session(&id);
                id
            }
        };
        run_turn(&agent, &mut messages, &store, &id, &text).await?;
        return Ok(());
    }

    ui::banner(&config);
    let mut editor: Editor<SlashHelper, DefaultHistory> = Editor::new()?;
    editor.set_helper(Some(SlashHelper));
    loop {
        let line = match editor.readline("lac> ") {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.into()),
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(&line);
        if line.starts_with('/') {
            match handle_slash(
                &line,
                &mut config,
                &mut agent,
                &mut messages,
                &store,
                &mut session_id,
            )
            .await?
            {
                Some(output) => {
                    for l in output {
                        println!("{l}");
                    }
                }
                None => break,
            }
            continue;
        }
        if session_id.is_none() {
            let id = new_session(&store, &config)?;
            agent.provider.set_session(&id);
            session_id = Some(id);
        }
        if let Err(e) = run_turn(
            &agent,
            &mut messages,
            &store,
            session_id.as_deref().unwrap(),
            &line,
        )
        .await
        {
            ui::print_error(&e);
        }
    }
    Ok(())
}

async fn run_manage(cmd: manage::Command, workdir: &Path) -> Result<()> {
    let name = cmd.name();
    let started = Instant::now();
    log::info(
        "manage.start",
        json!({ "command": name, "workdir": workdir.display().to_string() }),
    );
    match manage::run(cmd, workdir).await {
        Ok(()) => {
            log::info(
                "manage.end",
                json!({
                    "command": name,
                    "duration_ms": started.elapsed().as_millis() as u64,
                }),
            );
            Ok(())
        }
        Err(err) => {
            log::error_anyhow(
                "manage.error",
                &err,
                json!({
                    "command": name,
                    "duration_ms": started.elapsed().as_millis() as u64,
                }),
            );
            eprintln!("\x1b[31m错误:\x1b[0m {err:#}");
            std::process::exit(1);
        }
    }
}

/// Creates a session and tags subsequent log records with its id.
pub(crate) fn new_session(store: &SessionStore, config: &Config) -> Result<String> {
    match store.create(&config.workdir, config.effective_model()) {
        Ok(id) => {
            // Lock the fresh session (also releases the previous one when /new
            // or a new session replaces it).
            store.lock_session(&id)?;
            if id == "ephemeral" {
                log::info(
                    "session.ephemeral",
                    json!({
                        "model": config.effective_model(),
                        "workdir": config.workdir.display().to_string(),
                    }),
                );
            } else {
                log::info(
                    "session.create",
                    json!({
                        "session_id": id,
                        "model": config.effective_model(),
                        "workdir": config.workdir.display().to_string(),
                    }),
                );
            }
            log::set_session(&id);
            Ok(id)
        }
        Err(err) => {
            log::error_anyhow(
                "session.create_error",
                &err,
                json!({ "workdir": config.workdir.display().to_string() }),
            );
            Err(err)
        }
    }
}

/// Resolves and loads a session for `--resume` / `/resume`, logging either way.
fn resume_session(store: &SessionStore, target: &str) -> Result<(String, Vec<Message>)> {
    let id = match store.resolve(target) {
        Ok(id) => id,
        Err(err) => {
            log::error_anyhow("session.resume_error", &err, json!({ "target": target }));
            return Err(err);
        }
    };
    if let Err(err) = store.lock_session(&id) {
        log::error_anyhow(
            "session.lock_error",
            &err,
            json!({ "session_id": id, "target": target }),
        );
        return Err(err);
    }
    match store.load_messages(&id) {
        Ok(messages) => {
            log::set_session(&id);
            log::info(
                "session.resume",
                json!({
                    "session_id": id,
                    "target": target,
                    "messages": messages.len(),
                }),
            );
            Ok((id, messages))
        }
        Err(err) => {
            log::error_anyhow(
                "session.resume_error",
                &err,
                json!({ "session_id": id, "target": target }),
            );
            Err(err)
        }
    }
}

async fn build_agent(
    config: &Arc<Config>,
    approver: Arc<dyn Approver>,
) -> Result<(Agent, Vec<String>)> {
    let provider: Arc<dyn llm::LlmProvider> = Arc::from(llm::build_provider(config)?);
    let mut registry = Registry::new();
    register_builtin_tools(&mut registry);
    let tool_ctx = ToolContext::new(config.clone(), approver);
    let mut notes = mcp::connect_all(&config.mcp, &mut registry).await;
    tools::subagent::register(&mut registry, provider.clone());
    for warning in tool_ctx.skills.warnings() {
        log::warn("skills.warning", json!({ "message": warning }));
    }
    notes.extend(tool_ctx.skills.warnings().iter().cloned());
    log::info(
        "agent.ready",
        json!({
            "tools": registry.names(),
            "skills": tool_ctx.skills.list().len(),
            "skills_enabled": tool_ctx.skills.is_enabled(),
            "notes": notes.len(),
        }),
    );
    Ok((
        Agent::new_shared(provider, Arc::new(registry), tool_ctx, config.clone()),
        notes,
    ))
}

async fn run_turn(
    agent: &Agent,
    messages: &mut Vec<Message>,
    store: &SessionStore,
    session_id: &str,
    input: &str,
) -> Result<()> {
    crate::engine::repair_history(messages);
    let before = messages.len();
    messages.push(Message::user(input));
    log::set_session(session_id);
    log::info(
        "turn.start",
        json!({
            "session_id": session_id,
            "input_chars": input.chars().count(),
            "source": "inline",
        }),
    );

    let mut printed = ui::InlineState::detect();
    let result = agent
        .run(messages, &mut |ev: AgentEvent| {
            ui::handle_event(&ev, &mut printed)
        })
        .await;
    ui::finish_text(&mut printed);
    if let Err(err) = &result {
        log::error_anyhow("turn.error", err, json!({ "session_id": session_id }));
    }

    // Persist whatever progress was made, including interrupted or failed turns;
    // system prompts are recomputed on every run and never stored. One-shot
    // tail hints (budget notes, warnings, failure hand-offs) are stripped so a
    // resumed session never replays them as user/tool text.
    let start = before.min(messages.len());
    let persistable = crate::llm::persistable_messages(&messages[start..]);
    if let Err(err) = store.append_messages(session_id, persistable.iter()) {
        log::error_anyhow(
            "session.append_error",
            &err,
            json!({ "session_id": session_id }),
        );
        return Err(err);
    }

    let stats = result?;
    log::info(
        "turn.end",
        json!({
            "session_id": session_id,
            "turns": stats.turns,
            "tool_calls": stats.tool_calls,
            "tokens": stats.usage.total_tokens(),
            "prompt_tokens": stats.usage.prompt_tokens,
            "cached_tokens": stats.usage.cached_tokens,
            "cache_hit_percent": stats.usage.cache_hit_percent(),
            "interrupted": stats.interrupted,
            "limit_reached": stats.limit_reached,
        }),
    );
    let cache = if stats.usage.cached_tokens > 0 {
        format!(
            " · 缓存命中 {}/{}",
            stats.usage.cached_tokens, stats.usage.prompt_tokens
        )
    } else {
        String::new()
    };
    ui::status_line(&format!(
        "[{} 轮 · {} 次工具调用 · {} tokens{}{}{}]",
        stats.turns,
        stats.tool_calls,
        stats.usage.total_tokens(),
        cache,
        if stats.interrupted {
            " · 已中断"
        } else {
            ""
        },
        if stats.limit_reached {
            " · 达到轮次上限"
        } else {
            ""
        },
    ));
    Ok(())
}

/// Shared slash command handler. Returns `Some(output_lines)` to continue or `None` to exit.
/// Logs the command and any error before propagating it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_slash(
    line: &str,
    config: &mut Arc<Config>,
    agent: &mut Agent,
    messages: &mut Vec<Message>,
    store: &SessionStore,
    session_id: &mut Option<String>,
) -> Result<Option<Vec<String>>> {
    let command = line.split_whitespace().next().unwrap_or("").to_string();
    log::info(
        "slash.command",
        json!({ "command": command, "line": log::excerpt(line, 300) }),
    );
    let result = handle_slash_inner(line, config, agent, messages, store, session_id).await;
    if let Err(err) = &result {
        log::error_anyhow("slash.error", err, json!({ "command": command }));
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_inner(
    line: &str,
    config: &mut Arc<Config>,
    agent: &mut Agent,
    messages: &mut Vec<Message>,
    store: &SessionStore,
    session_id: &mut Option<String>,
) -> Result<Option<Vec<String>>> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let mut out = Vec::new();
    match parts[0] {
        "/help" => return Ok(Some(help_lines())),
        "/exit" | "/quit" => return Ok(None),
        "/new" | "/clear" => {
            clear_context_state(agent, messages, store, session_id);
            out.push("已清空当前上下文，下条消息将开启新会话（不再依赖之前的上下文）。".into());
        }
        "/context" => {
            let sub = parts.get(1).copied().unwrap_or("stats");
            match sub {
                "stats" | "status" => {
                    for line in context_stats_report(config, agent, messages) {
                        out.push(line);
                    }
                }
                "clear" | "reset" => {
                    clear_context_state(agent, messages, store, session_id);
                    out.push(
                        "已清空上下文：后续对话不再依赖之前的消息，下条消息将开启新会话。".into(),
                    );
                }
                "compact" => return Ok(Some(compact_context(config, agent, messages).await?)),
                "export" => {
                    let target = if parts.len() > 2 {
                        parts[2..].join(" ")
                    } else {
                        ".lac/context.md".to_string()
                    };
                    out.extend(export_context(
                        config,
                        agent,
                        messages,
                        session_id.as_deref(),
                        &target,
                    )?);
                }
                other => {
                    return Err(anyhow!(
                        "未知子命令 '/context {other}'；用法：/context [stats|clear|compact|export [path]]"
                    ))
                }
            }
        }
        "/compact" => match parts.get(1).copied() {
            None => return Ok(Some(compact_context(config, agent, messages).await?)),
            Some("on") | Some("off") => {
                let enabled = parts[1] == "on";
                let mut next = (**config).clone();
                next.compact.enabled = enabled;
                *config = Arc::new(next);
                sync_agent_config(agent, config);
                log::info("compact.toggle", json!({ "enabled": enabled }));
                let c = config.compact;
                out.push(if enabled {
                    format!(
                        "已开启当前对话的自动上下文压缩：软提醒 {} / 自动压缩 {} / 摘要保留 {}。",
                        format_ratio_percent(c.soft_ratio),
                        format_ratio_percent(c.hard_ratio),
                        format_ratio_percent(c.keep_ratio)
                    )
                } else {
                    "已关闭当前对话的自动上下文压缩：达到阈值不再折叠旧工具输出或摘要早期对话（/compact 仍可手动压缩，/compact on 恢复）。".to_string()
                });
            }
            Some("status") => {
                let c = config.compact;
                out.push(format!(
                    "自动上下文压缩：{}（软提醒 {} / 自动压缩 {} / 摘要保留 {}）",
                    if c.enabled { "开启" } else { "关闭" },
                    format_ratio_percent(c.soft_ratio),
                    format_ratio_percent(c.hard_ratio),
                    format_ratio_percent(c.keep_ratio)
                ));
            }
            Some(other) => {
                return Err(anyhow!(
                    "未知子命令 '/compact {other}'；用法：/compact（立即压缩）| /compact on|off | /compact status"
                ))
            }
        },
        "/model" => match parts.get(1) {
            Some(name) => {
                let mut next = (**config).clone();
                next.model = (*name).to_string();
                agent.provider = Arc::from(llm::build_provider(&next)?);
                *config = Arc::new(next);
                sync_agent_config(agent, config);
                agent
                    .provider
                    .set_session(session_id.as_deref().unwrap_or(""));
                log::info(
                    "model.switch",
                    json!({ "provider": config.provider_name(), "model": config.effective_model() }),
                );
                out.push(format!("模型已切换为 {}", config.effective_model()));
            }
            None => out.push(format!("当前模型：{}", config.effective_model())),
        },
        "/provider" => match parts.get(1) {
            Some(name) => {
                let provider: ProviderKind = name.parse()?;
                let mut next = (**config).clone();
                next.provider = provider;
                next.model.clear();
                agent.provider = Arc::from(llm::build_provider(&next)?);
                *config = Arc::new(next);
                sync_agent_config(agent, config);
                agent
                    .provider
                    .set_session(session_id.as_deref().unwrap_or(""));
                log::info(
                    "provider.switch",
                    json!({ "provider": config.provider_name(), "model": config.effective_model() }),
                );
                out.push(format!(
                    "Provider 已切换为 {}，模型 {}",
                    config.provider.to_possible_value().unwrap().get_name(),
                    config.effective_model()
                ));
            }
            None => out.push(format!(
                "当前 Provider：{}",
                config.provider.to_possible_value().unwrap().get_name()
            )),
        },
        "/approval" => match parts.get(1) {
            Some(name) => {
                let mode: ApprovalMode = name.parse()?;
                let mut next = (**config).clone();
                next.approval = mode;
                *config = Arc::new(next);
                sync_agent_config(agent, config);
                log::info("approval.switch", json!({ "mode": mode.as_str() }));
                out.push(format!(
                    "审批策略已切换为 {}",
                    mode.to_possible_value().unwrap().get_name()
                ));
            }
            None => out.push(format!(
                "当前审批策略：{}",
                config.approval.to_possible_value().unwrap().get_name()
            )),
        },
        "/tools" => {
            for name in agent.registry.names() {
                out.push(format!("  {name}"));
            }
        }
        "/skills" => {
            let sub = parts.get(1).copied().unwrap_or("list");
            match sub {
                "list" => {
                    let book = &agent.tool_ctx.skills;
                    out.push(format!(
                        "技能（{} 个，索引已{}，索引约 {} 字符）",
                        book.list().len(),
                        if book.is_enabled() {
                            "启用"
                        } else {
                            "禁用"
                        },
                        book.index_chars()
                    ));
                    for s in book.list() {
                        let loaded = if book.is_loaded(&s.name) {
                            " · 已加载"
                        } else {
                            ""
                        };
                        let when = s
                            .when
                            .as_deref()
                            .map(|w| format!("（触发：{w}）"))
                            .unwrap_or_default();
                        out.push(format!(
                            "  {:<14} {:<4} {:>5} 字  {} {when}{loaded}",
                            s.name,
                            s.source,
                            s.body_chars(),
                            s.description
                        ));
                    }
                    out.push(
                        "  /skills on|off 切换 · /skills reload 重新扫描 · lac skill show <name> 查看正文"
                            .into(),
                    );
                }
                "on" | "off" => {
                    let on = sub == "on";
                    agent.tool_ctx.skills.set_enabled(on);
                    log::info("skills.toggle", json!({ "enabled": on }));
                    out.push(if on {
                        "已启用技能索引（下一轮对话生效）。".into()
                    } else {
                        "已禁用技能与索引；执行 /skills on 可恢复。".to_string()
                    });
                }
                "reload" => {
                    let fresh = Arc::new(skills::Skills::discover(config.as_ref()));
                    fresh.set_enabled(agent.tool_ctx.skills.is_enabled());
                    for w in fresh.warnings() {
                        log::warn("skills.warning", json!({ "message": w }));
                        out.push(format!("! {w}"));
                    }
                    log::info(
                        "skills.reload",
                        json!({
                            "count": fresh.list().len(),
                            "index_chars": fresh.index_chars(),
                            "warnings": fresh.warnings().len(),
                        }),
                    );
                    out.push(format!(
                        "已重新扫描技能：共 {} 个（索引约 {} 字符）。",
                        fresh.list().len(),
                        fresh.index_chars()
                    ));
                    agent.tool_ctx.skills = fresh;
                }
                other => {
                    return Err(anyhow!(
                        "未知子命令 '/skills {other}'；用法：/skills [list|on|off|reload]"
                    ))
                }
            }
        }
        "/sessions" => {
            for s in store.list()? {
                out.push(format!(
                    "{}  {}  {}  {}  {}",
                    s.id, s.created_at, s.model, s.message_count, s.preview
                ));
            }
            if out.is_empty() {
                out.push("(暂无会话)".into());
            }
        }
        "/resume" => {
            let target = parts.get(1).copied().unwrap_or("latest");
            let (id, restored) = resume_session(store, target)?;
            *messages = restored;
            *session_id = Some(id.clone());
            agent.provider.set_session(&id);
            out.push(format!("已恢复会话 {id}（{} 条消息）", messages.len()));
        }
        "/delete" => match parts.get(1) {
            Some(id) => {
                store.delete(id)?;
                if session_id.as_deref() == Some(*id) {
                    *session_id = None;
                    store.release_session_lock();
                    agent.provider.set_session("");
                    log::clear_session();
                }
                log::info("session.delete", json!({ "session_id": id }));
                out.push(format!("已删除会话 {id}"));
            }
            None => return Err(anyhow!("用法：/delete <id|前缀|latest>")),
        },
        other => return Err(anyhow!("未知命令 '{other}'，输入 /help 查看帮助")),
    }
    Ok(Some(out))
}

fn build_context_stats(agent: &Agent, config: &Config, messages: &[Message]) -> ContextStats {
    let mut stats = agent.context_stats(messages);
    stats.window = config.effective_context_window();
    stats
}

fn context_stats_report(config: &Config, agent: &Agent, messages: &[Message]) -> Vec<String> {
    let stats = build_context_stats(agent, config, messages);
    let model = format!("{}/{}", config.provider_name(), config.effective_model());
    log::info(
        "context.stats",
        json!({
            "window": stats.window,
            "used": stats.used(),
            "percent": stats.percent(),
            "messages": stats.message_count,
        }),
    );
    stats.report_lines(&model)
}

fn clear_context_state(
    agent: &mut Agent,
    messages: &mut Vec<Message>,
    store: &SessionStore,
    session_id: &mut Option<String>,
) {
    messages.clear();
    *session_id = None;
    store.release_session_lock();
    agent.provider.set_session("");
    agent.tool_ctx.skills.reset_loaded();
    log::clear_session();
    log::info("context.clear", json!({}));
}

async fn compact_context(
    config: &Config,
    agent: &mut Agent,
    messages: &mut Vec<Message>,
) -> Result<Vec<String>> {
    let cm = ContextManager::with_settings(config.effective_context_window(), 1.0, config.compact);
    let tools_tokens = crate::tools::schema_tokens(agent.registry.schemas());
    let before = build_context_stats(agent, config, messages);
    let report = cm
        .compact_manual(messages, agent.provider.as_ref(), tools_tokens)
        .await?;
    let mut out = Vec::new();
    match report {
        Some(report) => {
            if report.summarized {
                agent.tool_ctx.skills.reset_loaded();
            }
            let after = build_context_stats(agent, config, messages);
            log::info(
                "context.compact_manual",
                json!({
                    "summarized": report.summarized,
                    "messages": messages.len(),
                    "note": report.note,
                    "before_tokens": before.used(),
                    "after_tokens": after.used(),
                }),
            );
            out.push(format!("• {}", report.note));
            out.push(format!(
                "  上下文：{} → {} tokens（占窗口 {:.1}% → {:.1}%）",
                format_token_count(before.used()),
                format_token_count(after.used()),
                before.percent(),
                after.percent()
            ));
        }
        None => {
            log::info("context.compact_manual", json!({ "result": "not_needed" }));
            out.push("当前上下文无需压缩。".into());
        }
    }
    Ok(out)
}

fn export_context(
    config: &Config,
    agent: &Agent,
    messages: &[Message],
    session_id: Option<&str>,
    target: &str,
) -> Result<Vec<String>> {
    let stats = build_context_stats(agent, config, messages);
    if stats.message_count == 0 {
        return Ok(vec![
            "当前上下文为空（0 条消息），无可导出内容；先对话几轮后再执行 /context export".into(),
        ]);
    }
    let path = agent.tool_ctx.resolve_path(target)?;
    let content = format_context_export(
        messages,
        &format!("{}/{}", config.provider_name(), config.effective_model()),
        &config.workdir,
        session_id,
        &stats,
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建导出目录失败：{}", parent.display()))?;
    }
    std::fs::write(&path, content.as_bytes())
        .with_context(|| format!("写入上下文导出文件失败：{}", path.display()))?;
    log::info(
        "context.export",
        json!({
            "path": path.display().to_string(),
            "bytes": content.len(),
            "messages": stats.message_count,
            "approx_tokens": stats.used(),
        }),
    );
    let shown = path
        .strip_prefix(&config.workdir)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    Ok(vec![
        format!(
            "已导出上下文到 {shown}（{} 条消息，约 {} tokens）",
            stats.message_count,
            format_token_count(stats.used())
        ),
        format!(
            "后续对话可直接引用：在提示词中让模型参考 {shown}（模型可用 read_file 读取该文件）"
        ),
    ])
}

fn format_context_export(
    messages: &[Message],
    model: &str,
    workdir: &Path,
    session_id: Option<&str>,
    stats: &ContextStats,
) -> String {
    let mut out = String::new();
    out.push_str("# lac 上下文导出\n\n");
    out.push_str(&format!("- 模型：{model}\n"));
    out.push_str(&format!("- 工作目录：{}\n", workdir.display()));
    out.push_str(&format!("- 会话：{}\n", session_id.unwrap_or("未开始")));
    out.push_str(&format!(
        "- 导出时间：{}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
    out.push_str(&format!(
        "- 统计：已用 {} / {} tokens（{:.1}%），对话消息 {} 条\n\n---\n\n",
        format_token_count(stats.used()),
        format_token_count(stats.window),
        stats.percent(),
        stats.message_count
    ));
    let skip_leading_system = messages.first().is_some_and(|m| {
        m.role == "system"
            && !m
                .content
                .as_deref()
                .unwrap_or("")
                .trim_start()
                .starts_with("[历史对话摘要]")
    });
    for msg in messages.iter().skip(usize::from(skip_leading_system)) {
        let content = msg.content.as_deref().unwrap_or("").trim_end();
        match msg.role.as_str() {
            "user" => {
                out.push_str("## 用户\n\n");
                out.push_str(content);
                out.push_str("\n\n");
            }
            "assistant" => {
                out.push_str("## 助手\n\n");
                if !content.is_empty() {
                    out.push_str(content);
                    out.push_str("\n\n");
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        out.push_str(&format!(
                            "工具调用：{}（id={}）\n参数：{}\n\n",
                            call.function.name, call.id, call.function.arguments
                        ));
                    }
                }
            }
            "tool" => {
                let label = msg
                    .name
                    .as_deref()
                    .or(msg.tool_call_id.as_deref())
                    .unwrap_or("tool");
                out.push_str(&format!("## 工具结果：{label}\n\n"));
                out.push_str(content);
                out.push_str("\n\n");
            }
            "system" => {
                out.push_str("## 历史摘要\n\n");
                out.push_str(content.trim_start_matches("[历史对话摘要]").trim());
                out.push_str("\n\n");
            }
            other => {
                out.push_str(&format!("## {other}\n\n"));
                out.push_str(content);
                out.push_str("\n\n");
            }
        }
    }
    out.trim_end().to_string() + "\n"
}

/// True for slash commands that clear the conversation context (`/new`,
/// `/clear`, `/context clear`) so the TUI resets its visible transcript.
pub(crate) fn slash_clears_context(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    match parts.next() {
        Some("/new") | Some("/clear") => true,
        Some("/context") => matches!(parts.next(), Some("clear") | Some("reset")),
        _ => false,
    }
}

fn help_lines() -> Vec<String> {
    [
        "/help                  显示帮助",
        "/new | /clear         开始新会话（清空上下文与会话）",
        "/context [stats|clear|compact|export [path]] 上下文统计 / 清空 / 压缩 / 导出",
        "/compact on|off|status 开关当前对话的自动上下文压缩 / 查看压缩比",
        "/compact               手动立即压缩上下文（不等自动压缩阈值）",
        "/model <name>          查看或切换模型",
        "/provider <name>       查看或切换 openai / anthropic / ollama / magpie",
        "/approval <mode>       查看或切换 prompt / auto / strict",
        "/tools                 列出已注册工具",
        "/skills [list|on|off|reload] 查看或开关技能索引",
        "/sessions              列出历史会话",
        "/resume <id|latest>    恢复历史会话",
        "/delete <id>           删除指定会话",
        "/exit | /quit          退出",
        "提示：输入 / 后按 Tab 自动补全并循环切换斜杠命令",
        "操作与错误日志：lac logs（--errors 只看报错，--path 查看文件位置）",
        "—— 主题文档：lac help <tools|keys|slash|config|security|mcp|sessions|skills|logs|install|uninstall|doctor|init>",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Built-in slash commands in help order: (command, short description).
pub(crate) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "显示帮助"),
    ("/new", "开始新会话"),
    ("/clear", "开始新会话（同 /new）"),
    ("/context", "上下文统计/清空/压缩/导出"),
    ("/compact", "手动压缩 / 开关自动压缩"),
    ("/model", "查看或切换模型"),
    ("/provider", "查看或切换 Provider"),
    ("/approval", "查看或切换审批策略"),
    ("/tools", "列出已注册工具"),
    ("/skills", "查看或开关技能索引"),
    ("/sessions", "列出历史会话"),
    ("/resume", "恢复历史会话"),
    ("/delete", "删除指定会话"),
    ("/exit", "退出"),
    ("/quit", "退出（同 /exit）"),
];

const SLASH_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("/context", &["stats", "clear", "compact", "export"]),
    ("/compact", &["on", "off", "status"]),
    ("/skills", &["list", "on", "off", "reload"]),
    ("/provider", &["openai", "anthropic", "ollama", "magpie"]),
    ("/approval", &["prompt", "auto", "strict"]),
    ("/resume", &["latest"]),
];

pub(crate) fn slash_candidate_desc(name: &str) -> &'static str {
    SLASH_COMMANDS
        .iter()
        .find(|(cmd, _)| *cmd == name)
        .map(|(_, desc)| *desc)
        .unwrap_or("")
}

/// Candidates matching the slash token at byte `pos`, as
/// `(token_start, token_end, candidates)`. `token_end` covers the whole token
/// so replacing `start..end` keeps any trailing arguments intact.
pub(crate) fn slash_completion_token(
    line: &str,
    pos: usize,
) -> Option<(usize, usize, Vec<&'static str>)> {
    if pos > line.len() || !line.is_char_boundary(pos) {
        return None;
    }
    let before = &line[..pos];
    let token_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let token_end = line[token_start..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, _)| token_start + i)
        .unwrap_or(line.len());
    let token = &line[token_start..pos];
    let prefix = line[..token_start].trim();
    let candidates: Vec<&'static str> = if prefix.is_empty() {
        if !token.starts_with('/') {
            return None;
        }
        SLASH_COMMANDS
            .iter()
            .map(|(cmd, _)| *cmd)
            .filter(|cmd| cmd.starts_with(token))
            .collect()
    } else {
        if token.starts_with('/') || prefix.split_whitespace().count() != 1 {
            return None;
        }
        let cmd = prefix.split_whitespace().next()?;
        let (_, options) = SLASH_SUBCOMMANDS.iter().find(|(name, _)| *name == cmd)?;
        options
            .iter()
            .copied()
            .filter(|opt| opt.starts_with(token))
            .collect()
    };
    if candidates.is_empty() {
        None
    } else {
        Some((token_start, token_end, candidates))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlashCompletionState {
    pub start: usize,
    pub candidates: Vec<&'static str>,
    pub index: usize,
}

fn common_prefix(candidates: &[&str]) -> String {
    let mut prefix = candidates.first().copied().unwrap_or("").to_string();
    for candidate in candidates.iter().skip(1) {
        let shared = prefix
            .chars()
            .zip(candidate.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let bytes = prefix
            .char_indices()
            .nth(shared)
            .map(|(i, _)| i)
            .unwrap_or(prefix.len());
        prefix.truncate(bytes);
    }
    prefix
}

/// Applies one Tab press to the slash token at `cursor` (char index). Returns
/// the new input, cursor and cycling state; `None` means no completion applies
/// and Tab should keep its default behavior.
pub(crate) fn slash_tab_complete(
    input: &str,
    cursor: usize,
    state: Option<&SlashCompletionState>,
) -> Option<(String, usize, Option<SlashCompletionState>)> {
    let pos = input
        .char_indices()
        .nth(cursor)
        .map(|(b, _)| b)
        .unwrap_or(input.len());
    if let Some(state) = state {
        let end = pos;
        let applied = input.get(state.start..end)?;
        let expected = *state.candidates.get(state.index)?;
        if applied == expected && !state.candidates.is_empty() {
            let index = (state.index + 1) % state.candidates.len();
            let mut next = input.to_string();
            next.replace_range(state.start..end, state.candidates[index]);
            let cursor =
                input[..state.start].chars().count() + state.candidates[index].chars().count();
            return Some((
                next,
                cursor,
                Some(SlashCompletionState {
                    start: state.start,
                    candidates: state.candidates.clone(),
                    index,
                }),
            ));
        }
    }
    let (start, end, candidates) = slash_completion_token(input, pos)?;
    let token = &input[start..pos];
    if candidates.len() == 1 && token == candidates[0] && end == pos {
        return None;
    }
    let replace_with = if candidates.len() == 1 {
        candidates[0].to_string()
    } else {
        let lcp = common_prefix(&candidates);
        if lcp.len() > token.len() {
            lcp
        } else {
            let pick = candidates[0];
            let mut next = input.to_string();
            next.replace_range(start..end, pick);
            let cursor = input[..start].chars().count() + pick.chars().count();
            return Some((
                next,
                cursor,
                Some(SlashCompletionState {
                    start,
                    candidates,
                    index: 0,
                }),
            ));
        }
    };
    let mut next = input.to_string();
    next.replace_range(start..end, &replace_with);
    let cursor = input[..start].chars().count() + replace_with.chars().count();
    Some((next, cursor, None))
}

struct SlashHelper;

impl Completer for SlashHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &ReadlineContext<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        Ok(match slash_completion_token(line, pos) {
            Some((start, _, candidates)) => (
                start,
                candidates
                    .into_iter()
                    .map(|c| Pair {
                        display: c.to_string(),
                        replacement: c.to_string(),
                    })
                    .collect(),
            ),
            None => (0, Vec::new()),
        })
    }
}

impl Highlighter for SlashHelper {}
impl Hinter for SlashHelper {
    type Hint = String;
}
impl Validator for SlashHelper {}
impl Helper for SlashHelper {}

fn sync_agent_config(agent: &mut Agent, config: &Arc<Config>) {
    agent.config = config.clone();
    agent.tool_ctx.config = config.clone();
    agent.tool_ctx.workdir = config.workdir.clone();
}

#[cfg(test)]
mod version_tests {
    /// The iteration version in AGENTS.md and the crate version (which drives
    /// `lac --version`, help, doctor and package.sh naming) must stay in sync.
    #[test]
    fn crate_version_matches_project_docs() {
        let version = env!("CARGO_PKG_VERSION");
        let agent = include_str!("../AGENTS.md");
        let marker = format!("**当前版本：{version}**");
        assert!(
            agent.contains(&marker),
            "AGENTS.md 缺少 {marker}：Cargo.toml 版本与项目文档版本不一致"
        );
        let readme = include_str!("../README.md");
        let readme_marker = format!("当前版本：{version}");
        assert!(
            readme.contains(&readme_marker),
            "README.md 缺少 {readme_marker}：Cargo.toml 版本与项目文档版本不一致"
        );
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn config_model_shorthand_maps_to_long_flag() {
        let args = normalize_cli_args_from([
            OsString::from("lac"),
            OsString::from("-cm"),
            OsString::from("--workdir"),
            OsString::from("/tmp"),
        ]);
        assert_eq!(args[1], OsString::from("--config-model"));
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.config_model);
        assert_eq!(cli.workdir, Some(PathBuf::from("/tmp")));
    }

    #[test]
    fn config_model_flag_keeps_prompt_after_separator() {
        let args = normalize_cli_args_from([
            OsString::from("lac"),
            OsString::from("--"),
            OsString::from("-cm"),
        ]);
        assert_eq!(args[2], OsString::from("-cm"));
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(!cli.config_model);
        assert_eq!(cli.prompt, vec!["-cm".to_string()]);
    }
}

#[cfg(test)]
mod slash_completion_tests {
    use super::*;

    fn candidates(line: &str) -> Option<Vec<&'static str>> {
        slash_completion_token(line, line.len()).map(|(_, _, c)| c)
    }

    #[test]
    fn prefix_matches_commands_and_subcommands() {
        assert_eq!(candidates("/").unwrap().len(), SLASH_COMMANDS.len());
        assert_eq!(candidates("/he").unwrap(), vec!["/help"]);
        assert_eq!(
            candidates("/c").unwrap(),
            vec!["/clear", "/context", "/compact"]
        );
        assert_eq!(
            candidates("/context ").unwrap(),
            vec!["stats", "clear", "compact", "export"]
        );
        assert_eq!(candidates("/context ex").unwrap(), vec!["export"]);
        assert_eq!(
            candidates("/compact ").unwrap(),
            vec!["on", "off", "status"]
        );
        assert_eq!(candidates("/compact o").unwrap(), vec!["on", "off"]);
        assert_eq!(candidates("/skills o").unwrap(), vec!["on", "off"]);
        assert_eq!(
            candidates("/skills ").unwrap(),
            vec!["list", "on", "off", "reload"]
        );
        assert_eq!(candidates("/provider an").unwrap(), vec!["anthropic"]);
        assert_eq!(candidates("/approval s").unwrap(), vec!["strict"]);
        assert_eq!(candidates("/resume l").unwrap(), vec!["latest"]);
        assert!(candidates("/zzz").is_none());
        assert!(candidates("/model ").is_none());
        assert!(candidates("hello").is_none());
        assert!(candidates("hello /he").is_none());
        assert!(candidates("/skills a /b").is_none());
    }

    #[test]
    fn tab_completion_replaces_and_cycles_matches() {
        let (line, cursor, state) = slash_tab_complete("/he", 3, None).unwrap();
        assert_eq!(line, "/help");
        assert_eq!(cursor, 5);
        assert!(state.is_none());

        let (line, cursor, state) = slash_tab_complete("/c", 2, None).unwrap();
        assert_eq!(line, "/clear");
        let state = state.expect("cycling state");
        assert_eq!(state.index, 0);
        let (line, cursor, state) = slash_tab_complete(&line, cursor, Some(&state)).unwrap();
        assert_eq!(line, "/context");
        let state = state.expect("cycling state");
        assert_eq!(state.index, 1);
        let (line, cursor, state) = slash_tab_complete(&line, cursor, Some(&state)).unwrap();
        assert_eq!(line, "/compact");
        let state = state.expect("cycling state");
        assert_eq!(state.index, 2);
        let (line, _, state) = slash_tab_complete(&line, cursor, Some(&state)).unwrap();
        assert_eq!(line, "/clear");
        assert_eq!(state.unwrap().index, 0);

        let (mut line, mut cursor, state) = slash_tab_complete("/skills ", 8, None).unwrap();
        assert_eq!(line, "/skills list");
        let mut state = Some(state.expect("subcommand state"));
        for want in [
            "/skills on",
            "/skills off",
            "/skills reload",
            "/skills list",
        ] {
            let (next_line, next_cursor, next_state) =
                slash_tab_complete(&line, cursor, state.as_ref()).unwrap();
            assert_eq!(next_line, want);
            line = next_line;
            cursor = next_cursor;
            state = next_state;
        }
    }

    #[test]
    fn slash_clears_context_matches_clear_commands() {
        assert!(slash_clears_context("/new"));
        assert!(slash_clears_context("/clear"));
        assert!(slash_clears_context("/context clear"));
        assert!(slash_clears_context("/context reset"));
        assert!(!slash_clears_context("/context"));
        assert!(!slash_clears_context("/context compact"));
        assert!(!slash_clears_context("/compact"));
    }

    #[test]
    fn context_export_formats_transcript_and_skips_base_system_prompt() {
        use crate::llm::{FunctionCall, ToolCall};
        let messages = vec![
            Message::system("BASE SYSTEM PROMPT SHOULD BE SKIPPED"),
            Message::system("[历史对话摘要]\n目标是修 bug"),
            Message::user("修复 build"),
            Message::assistant(
                "先读文件",
                Some(vec![ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: "read_file".into(),
                        arguments: r#"{"path":"src/main.rs"}"#.into(),
                    },
                    parsed_args: Default::default(),
                }]),
            ),
            Message::tool_result("c1", "fn main() {}"),
        ];
        let stats = ContextStats {
            window: 1_000_000,
            system_tokens: 100,
            tools_tokens: 20,
            message_tokens: 80,
            message_count: messages.len() - 1,
            compact: Default::default(),
        };
        let text = format_context_export(
            &messages,
            "openai/gpt-4o",
            Path::new("/tmp/work"),
            Some("sess-1"),
            &stats,
        );
        assert!(!text.contains("BASE SYSTEM PROMPT"));
        assert!(text.contains("窗口") || text.contains("1m"));
        assert!(text.contains("## 历史摘要"));
        assert!(text.contains("目标是修 bug"));
        assert!(text.contains("## 用户\n\n修复 build"));
        assert!(text.contains("工具调用：read_file（id=c1）"));
        assert!(text.contains("参数：{\"path\":\"src/main.rs\"}"));
        assert!(text.contains("## 工具结果：c1"));
        assert!(text.contains("fn main() {}"));
    }

    #[test]
    fn tab_keeps_focus_toggle_when_nothing_to_complete() {
        assert!(slash_tab_complete("/help", 5, None).is_none());
        assert!(slash_tab_complete("hello", 5, None).is_none());
        assert!(slash_tab_complete("", 0, None).is_none());
        assert!(slash_tab_complete("/unknown", 8, None).is_none());
    }

    #[test]
    fn help_lines_and_subcommands_cover_completable_items() {
        let help = help_lines().join("\n");
        for (cmd, _) in SLASH_COMMANDS {
            assert!(help.contains(cmd), "help_lines misses {cmd}");
        }
        for (cmd, options) in SLASH_SUBCOMMANDS {
            let line = help
                .lines()
                .find(|l| l.trim_start().starts_with(cmd))
                .or_else(|| help.lines().find(|l| l.contains(cmd)))
                .unwrap_or_else(|| panic!("help_lines misses {cmd}"));
            for opt in *options {
                assert!(line.contains(opt), "{cmd} help line misses {opt}");
            }
        }
    }

    #[test]
    fn rustyline_helper_completes_slash_commands() {
        let history = DefaultHistory::new();
        let ctx = ReadlineContext::new(&history);
        let (start, pairs) = SlashHelper.complete("/sk", 3, &ctx).unwrap();
        assert_eq!(start, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].replacement, "/skills");
        let (_, pairs) = SlashHelper.complete("/skills o", 9, &ctx).unwrap();
        assert_eq!(
            pairs
                .iter()
                .map(|p| p.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["on", "off"]
        );
        let (_, pairs) = SlashHelper.complete("plain text", 10, &ctx).unwrap();
        assert!(pairs.is_empty());
    }
}
