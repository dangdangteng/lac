//! Self-management commands: install, uninstall, doctor, init, skill, logs, help.

/// Crate version (single source of truth: `Cargo.toml`), shown by `--version`,
/// help, doctor and `x-magpie-caller-agent`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Build target triple injected by `build.rs`, used by install/doctor/help.
pub const TARGET: &str = env!("LAC_TARGET");

pub mod doctor;
pub mod help;
pub mod init;
pub mod install;
pub mod logs;
pub mod skill;
pub mod uninstall;

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use clap::Subcommand;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 安装当前二进制到 PATH；PATH 中已有 lac 时直接替换
    Install(install::InstallArgs),
    /// 卸载 lac：删除二进制、配置与会话数据
    Uninstall(uninstall::UninstallArgs),
    /// 环境自检：配置、凭据、目录、工具与模型端点
    Doctor(doctor::DoctorArgs),
    /// 生成全局配置或项目级配置 / AGENTS.md 模板
    Init(init::InitArgs),
    /// 管理技能：列出、查看或新建技能模板
    #[command(alias = "skills")]
    Skill(skill::SkillArgs),
    /// 查看操作与错误日志（可按级别、会话筛选）
    Logs(logs::LogsArgs),
    /// 查看总体帮助或某个主题
    Help {
        /// 主题名；省略显示总览与主题列表
        topic: Option<String>,
    },
}

impl Command {
    /// Short command name used for logging and dispatch messages.
    pub fn name(&self) -> &'static str {
        match self {
            Command::Install(_) => "install",
            Command::Uninstall(_) => "uninstall",
            Command::Doctor(_) => "doctor",
            Command::Init(_) => "init",
            Command::Skill(_) => "skill",
            Command::Logs(_) => "logs",
            Command::Help { .. } => "help",
        }
    }
}

pub async fn run(cmd: Command, workdir: &Path) -> Result<()> {
    match cmd {
        Command::Install(args) => install::run(args),
        Command::Uninstall(args) => uninstall::run(args),
        Command::Doctor(args) => doctor::run(args, workdir).await,
        Command::Init(args) => init::run(args, workdir),
        Command::Skill(args) => skill::run(args, workdir),
        Command::Logs(args) => logs::run(args, workdir),
        Command::Help { topic } => help::run(topic.as_deref()),
    }
}

fn colors_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::io::stdout().is_terminal())
}

fn paint(code: &str, text: &str) -> String {
    if colors_enabled() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn bold(text: &str) -> String {
    paint("1", text)
}

pub fn dim(text: &str) -> String {
    paint("90", text)
}

pub fn green(text: &str) -> String {
    paint("32", text)
}

pub fn yellow(text: &str) -> String {
    paint("33", text)
}

pub fn red(text: &str) -> String {
    paint("31", text)
}

pub fn cyan(text: &str) -> String {
    paint("36", text)
}

/// Renders a byte count in a compact human readable form.
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Pads a label to a fixed display width (CJK aware) for aligned columns.
pub fn pad_label(label: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(label);
    format!("{label}{}", " ".repeat(width.saturating_sub(w)))
}

/// Counts files and bytes below a directory (ignores unreadable entries).
pub fn dir_stats(dir: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut files = 0usize;
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            files += 1;
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (bytes, files)
}

/// Asks a yes/no question. Falls back to `/dev/tty` when stdin is piped, and
/// refuses in non-interactive environments unless `assume_yes` is set.
pub fn confirm(question: &str, assume_yes: bool) -> Result<bool> {
    if assume_yes {
        return Ok(true);
    }
    let mut line = String::new();
    if std::io::stdin().is_terminal() {
        print!("{question} [y/N] ");
        std::io::stdout().flush().ok();
        std::io::stdin().read_line(&mut line)?;
    } else {
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty");
        match tty {
            Ok(mut tty) => {
                write!(tty, "{question} [y/N] ")?;
                tty.flush().ok();
                let mut reader = std::io::BufReader::new(tty);
                reader.read_line(&mut line)?;
            }
            Err(_) => {
                return Err(anyhow!(
                    "当前为非交互环境，无法询问确认；请显式传入 --yes 后重试"
                ));
            }
        }
    }
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.00 MB");
    }

    #[test]
    fn pad_label_counts_display_width() {
        assert_eq!(UnicodeWidthStr::width(pad_label("版本", 6).as_str()), 6);
        assert_eq!(pad_label("API Key", 6), "API Key");
    }
}
