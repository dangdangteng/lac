//! `lac doctor` — environment self-check: config, credentials, directories, tools, endpoint.

use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Args, ValueEnum};

use super::{bold, dim, dir_stats, green, human_size, pad_label, red, yellow, TARGET, VERSION};
use crate::config::{self, Config, ConfigOverrides, ProviderKind};
use crate::tools::{register_builtin_tools, Registry};

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// 发送一次轻量 GET 请求探测模型端点连通性（不消耗 token）
    #[arg(long)]
    pub net: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Warn,
    Fail,
    Info,
}

#[derive(Default)]
struct Report {
    warns: usize,
    fails: usize,
}

impl Report {
    fn item(&mut self, level: Level, label: &str, detail: &str) {
        match level {
            Level::Warn => self.warns += 1,
            Level::Fail => self.fails += 1,
            _ => {}
        }
        let symbol = match level {
            Level::Ok => green("✓"),
            Level::Warn => yellow("!"),
            Level::Fail => red("✗"),
            Level::Info => dim("·"),
        };
        let padded = pad_label(label, 12);
        let label = if level == Level::Info {
            dim(&padded)
        } else {
            padded
        };
        println!("  {symbol} {label} {detail}");
    }
}

fn section(title: &str) {
    println!("\n{}", bold(title));
}

fn is_writable_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".lac-doctor-{}.tmp", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub async fn run(args: DoctorArgs, workdir: &Path) -> Result<()> {
    let mut r = Report::default();
    println!("{} · 环境自检", bold("lac doctor"));
    println!("{}", dim(&"─".repeat(48)));

    section("基本信息");
    r.item(Level::Ok, "版本", &format!("{VERSION}（{TARGET}）"));
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.canonicalize().unwrap_or(p));
    match &exe {
        Some(path) => {
            r.item(Level::Ok, "可执行文件", &path.display().to_string());
            if path.components().any(|c| c.as_os_str() == "target") {
                r.item(
                    Level::Info,
                    "安装方式",
                    "cargo target 目录中的开发构建；如需全局可用：lac install",
                );
            }
        }
        None => r.item(Level::Warn, "可执行文件", "无法定位当前可执行文件"),
    }
    if is_writable_dir(workdir) {
        r.item(
            Level::Ok,
            "工作目录",
            &format!("{}（可写）", workdir.display()),
        );
    } else {
        r.item(
            Level::Fail,
            "工作目录",
            &format!("{}（不存在或不可写）", workdir.display()),
        );
    }

    section("配置");
    match config::global_config_path() {
        Some(path) if path.exists() => r.item(Level::Ok, "全局配置", &path.display().to_string()),
        Some(path) => r.item(
            Level::Info,
            "全局配置",
            &format!("{}（未创建，可用 `lac init` 生成）", path.display()),
        ),
        None => r.item(Level::Warn, "全局配置", "无法确定系统配置目录"),
    }
    let project_cfg = workdir.join(".lac").join("config.toml");
    if project_cfg.exists() {
        r.item(Level::Ok, "项目配置", &project_cfg.display().to_string());
    } else {
        r.item(
            Level::Info,
            "项目配置",
            "未创建（可用 `lac init --project` 生成）",
        );
    }

    let cfg_opt = match Config::load(workdir, ConfigOverrides::default()) {
        Ok(cfg) => {
            crate::log::configure_from_config(&cfg);
            if cfg.project_instructions.is_empty() {
                r.item(
                    Level::Info,
                    "项目指令",
                    "未发现 AGENTS.md / AGENTS.md / CLAUDE.md / LAC.md",
                );
            } else {
                let joined = cfg
                    .project_instructions
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("，");
                r.item(Level::Ok, "项目指令", &joined);
            }
            Some(cfg)
        }
        Err(err) => {
            r.item(Level::Fail, "配置解析", &format!("{err:#}"));
            None
        }
    };

    if let Some(cfg) = &cfg_opt {
        section("模型");
        let provider_name = cfg
            .provider
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        r.item(Level::Ok, "Provider", &provider_name);
        r.item(Level::Ok, "模型", cfg.effective_model());
        r.item(Level::Ok, "端点", &cfg.effective_base_url());
        match cfg.provider {
            ProviderKind::Ollama => r.item(Level::Info, "API Key", "本地 Ollama 无需 API Key"),
            ProviderKind::Magpie => {
                let (url, source) = crate::config::magpie_gateway();
                let origin = if cfg.base_url.is_some() {
                    "配置 base_url".to_string()
                } else {
                    format!("来源 {source}")
                };
                r.item(
                    Level::Info,
                    "Magpie 网关",
                    &format!("{url}（{origin}），本地调用无需 API Key"),
                );
                if cfg.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
                    r.item(Level::Ok, "API Key", "已设置（配置文件或命令行）");
                } else if std::env::var("MAGPIE_API_KEY")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
                {
                    r.item(Level::Ok, "API Key", "已设置（环境变量 MAGPIE_API_KEY）");
                } else {
                    r.item(
                        Level::Info,
                        "API Key",
                        "未设置（本地网关可省略；共享网关可设置 MAGPIE_API_KEY）",
                    );
                }
            }
            ProviderKind::OpenAi | ProviderKind::Anthropic => {
                let env_name = if cfg.provider == ProviderKind::Anthropic {
                    "ANTHROPIC_API_KEY"
                } else {
                    "OPENAI_API_KEY"
                };
                if cfg.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
                    r.item(Level::Ok, "API Key", "已设置（配置文件或命令行）");
                } else if std::env::var(env_name)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
                {
                    r.item(
                        Level::Ok,
                        "API Key",
                        &format!("已设置（环境变量 {env_name}）"),
                    );
                } else if cfg.base_url.is_some() {
                    r.item(
                        Level::Warn,
                        "API Key",
                        &format!(
                            "未设置（自定义 base_url 可省略；若端点需要认证请设置 {env_name}）"
                        ),
                    );
                } else {
                    r.item(
                        Level::Fail,
                        "API Key",
                        &format!("未设置，请 export {env_name}=... 或写入配置 api_key"),
                    );
                }
            }
        }
        let approval = cfg
            .approval
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        let allowed = if cfg.allowed_commands.is_empty() {
            String::new()
        } else {
            format!("，命令白名单 {} 条", cfg.allowed_commands.len())
        };
        r.item(Level::Ok, "审批策略", &format!("{approval}{allowed}"));
        let window = cfg.effective_context_window();
        let window_source = if cfg.context_window.is_some() {
            "配置指定"
        } else {
            "按模型自动推断"
        };
        r.item(
            Level::Ok,
            "上下文",
            &format!(
                "窗口 {} tokens（{window_source}） · 最多 {} 轮 · 单次输出上限 {}",
                window, cfg.max_turns, cfg.max_output_tokens
            ),
        );
    }

    section("环境");
    match config::sessions_dir() {
        Some(dir) if dir.exists() => {
            let (bytes, files) = dir_stats(&dir);
            let summary = format!("{}（{files} 个会话，{}）", dir.display(), human_size(bytes));
            if is_writable_dir(&dir) {
                r.item(Level::Ok, "会话目录", &summary);
            } else {
                r.item(Level::Fail, "会话目录", &format!("{summary}，但不可写"));
            }
        }
        Some(dir) => r.item(
            Level::Info,
            "会话目录",
            &format!("{}（尚未创建，首次对话时生成）", dir.display()),
        ),
        None => r.item(Level::Warn, "会话目录", "无法确定用户主目录（~/.lac）"),
    }

    let (log_enabled, log_dir) = match &cfg_opt {
        Some(cfg) => (cfg.log_enabled, cfg.effective_log_dir()),
        None => (true, crate::log::default_dir()),
    };
    let log_state = if log_enabled { "启用" } else { "已禁用" };
    if log_dir.exists() {
        let (bytes, files) = dir_stats(&log_dir);
        let summary = format!(
            "{}（{files} 个文件，{}；日志{log_state}）",
            log_dir.display(),
            human_size(bytes)
        );
        if is_writable_dir(&log_dir) {
            r.item(Level::Ok, "日志", &summary);
        } else {
            r.item(Level::Fail, "日志", &format!("{summary}，但不可写"));
        }
    } else {
        r.item(
            Level::Info,
            "日志",
            &format!("{}（尚未创建；日志{log_state}）", log_dir.display()),
        );
    }

    match Command::new("sh").arg("-c").arg("exit 0").status() {
        Ok(status) if status.success() => r.item(Level::Ok, "Shell", "sh 可用"),
        _ => r.item(Level::Fail, "Shell", "无法执行 sh，exec_command 将不可用"),
    }
    match Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let version = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            r.item(Level::Ok, "Git", &version);
        }
        _ => r.item(Level::Warn, "Git", "未找到 git，Git 工具不可用"),
    }

    let mut registry = Registry::new();
    register_builtin_tools(&mut registry);
    r.item(
        Level::Ok,
        "内置工具",
        &format!(
            "{} 个核心已注册（另含 subagent 只读研究编排）",
            registry.names().len()
        ),
    );

    if let Some(cfg) = &cfg_opt {
        if cfg.mcp.is_empty() {
            r.item(Level::Info, "MCP", "未配置");
        } else {
            let mut names: Vec<&str> = cfg.mcp.keys().map(String::as_str).collect();
            names.sort_unstable();
            r.item(
                Level::Info,
                "MCP",
                &format!(
                    "已配置 {} 个 server：{}（启动时连接）",
                    names.len(),
                    names.join("、")
                ),
            );
        }
        let book = crate::skills::Skills::discover(cfg);
        let builtin = book.list().iter().filter(|s| s.path.is_none()).count();
        let user = book.list().len().saturating_sub(builtin);
        let detail = format!(
            "{} 个（内置 {builtin}，用户 {user}）· 索引约 {} 字符{}",
            book.list().len(),
            book.index_chars(),
            if book.is_enabled() {
                ""
            } else {
                " · 索引已禁用"
            }
        );
        if book.is_enabled() {
            r.item(Level::Ok, "技能", &detail);
        } else {
            r.item(Level::Info, "技能", &detail);
        }
        for warning in book.warnings() {
            r.item(Level::Warn, "技能警告", warning);
        }
    }

    section("端点探测");
    if args.net {
        if let Some(cfg) = &cfg_opt {
            let (level, detail) = probe_endpoint(cfg).await;
            r.item(level, "模型端点", &detail);
        } else {
            r.item(Level::Info, "模型端点", "跳过（配置未能加载）");
        }
    } else {
        r.item(
            Level::Info,
            "模型端点",
            "未启用（加 --net 发送一次轻量 GET 探测连通性）",
        );
    }

    println!("\n{}", dim(&"─".repeat(48)));
    if r.fails > 0 {
        println!(
            "{} {}",
            red("✗"),
            red(&format!("发现 {} 项需要处理，{} 项提示", r.fails, r.warns))
        );
        let _ = std::io::stdout().flush();
        std::process::exit(1);
    } else if r.warns > 0 {
        println!("{} 环境可用（{} 项提示）", green("✓"), r.warns);
    } else {
        println!("{} 环境就绪", green("✓"));
    }
    Ok(())
}

async fn probe_endpoint(cfg: &Config) -> (Level, String) {
    let base = cfg.effective_base_url();
    let url = match cfg.provider {
        ProviderKind::OpenAi | ProviderKind::Anthropic | ProviderKind::Magpie => {
            format!("{base}/models")
        }
        ProviderKind::Ollama => format!("{base}/api/tags"),
    };
    let client = match reqwest::Client::builder()
        .user_agent(format!("lac/{VERSION}"))
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(err) => return (Level::Fail, format!("初始化 HTTP 客户端失败：{err}")),
    };
    let mut req = client.get(&url);
    match cfg.provider {
        ProviderKind::OpenAi | ProviderKind::Magpie => {
            if let Some(key) = cfg.api_key_or_env() {
                req = req.bearer_auth(key);
            }
        }
        ProviderKind::Anthropic => {
            if let Some(key) = cfg.api_key_or_env() {
                req = req.header("x-api-key", key);
            }
            req = req.header("anthropic-version", "2023-06-01");
        }
        ProviderKind::Ollama => {}
    }

    let started = Instant::now();
    match req.send().await {
        Ok(resp) => {
            let elapsed = started.elapsed().as_millis();
            let status = resp.status();
            let detail = format!("{url} · HTTP {} · {elapsed} ms", status.as_u16());
            if status.is_success() {
                (Level::Ok, detail)
            } else if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                if cfg.api_key_or_env().is_some() {
                    (
                        Level::Fail,
                        format!("{detail}（凭据被拒绝，请检查 API Key）"),
                    )
                } else {
                    (Level::Warn, format!("{detail}（端点可达，但需要 API Key）"))
                }
            } else if status.is_server_error() {
                (Level::Fail, format!("{detail}（服务端错误）"))
            } else {
                (
                    Level::Warn,
                    format!("{detail}（请确认 base_url 与路径是否正确）"),
                )
            }
        }
        Err(err) => {
            let reason = if err.is_timeout() {
                "请求超时".to_string()
            } else if err.is_connect() {
                "无法建立连接".to_string()
            } else {
                err.to_string()
            };
            (Level::Fail, format!("请求 {url} 失败：{reason}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_dir_probe_works() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_writable_dir(dir.path()));
        assert!(!is_writable_dir(&dir.path().join("missing")));
        // Probe file must be cleaned up.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn report_counts_warn_and_fail() {
        let mut r = Report::default();
        r.item(Level::Ok, "a", "b");
        r.item(Level::Info, "a", "b");
        r.item(Level::Warn, "a", "b");
        r.item(Level::Fail, "a", "b");
        assert_eq!(r.warns, 1);
        assert_eq!(r.fails, 1);
    }
}
