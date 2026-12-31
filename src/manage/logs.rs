//! `lac logs` — inspect the structured operation / error log files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use serde_json::Value;

use super::{confirm, cyan, dim, green, human_size, red, yellow};
use crate::config::{Config, ConfigOverrides};
use crate::log;

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// 最多显示的条数（默认最近 40 条；0 表示全部）
    #[arg(short, long, default_value_t = 40)]
    pub limit: usize,
    /// 只显示 warn / error 级别的记录
    #[arg(long)]
    pub errors: bool,
    /// 只显示某个会话（日志记录中的 session 字段）
    #[arg(long)]
    pub session: Option<String>,
    /// 输出原始 JSON 行
    #[arg(long)]
    pub json: bool,
    /// 只显示日志目录与文件列表
    #[arg(long)]
    pub path: bool,
    /// 删除所有日志文件（需要确认或 --yes）
    #[arg(long)]
    pub clear: bool,
    /// 跳过确认（配合 --clear）
    #[arg(short = 'y', long)]
    pub yes: bool,
}

pub fn run(args: LogsArgs, workdir: &Path) -> Result<()> {
    // Best effort config load so a custom `log_dir` is honored; `lac logs`
    // still works when the config is broken (falls back to env/default dir).
    let cfg = Config::load(workdir, ConfigOverrides::default()).ok();
    if let Some(cfg) = &cfg {
        log::configure_from_config(cfg);
    }
    let dir = cfg
        .as_ref()
        .map(|c| c.effective_log_dir())
        .unwrap_or_else(|| resolve_dir(None));

    if args.clear {
        return clear_logs(&dir, args.yes);
    }
    if args.path {
        println!("{}", dir.display());
        let files = log::list_log_files(&dir);
        if files.is_empty() {
            println!("{}", dim("  （尚无日志文件）"));
        }
        for file in files {
            let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            println!("  {}  {}", name, dim(&human_size(size)));
        }
        return Ok(());
    }

    let mut records = log::read_records(&dir);
    if args.errors {
        records.retain(|r| matches!(r.level.as_str(), "warn" | "error"));
    }
    if let Some(session) = &args.session {
        records.retain(|r| r.session.as_deref() == Some(session.as_str()));
    }
    let total = records.len();
    if total == 0 {
        println!(
            "{}",
            dim(&format!(
                "没有符合条件的日志（目录：{}）{}",
                dir.display(),
                if dir.exists() {
                    ""
                } else {
                    "，日志目录尚未创建"
                }
            ))
        );
        return Ok(());
    }
    if args.limit > 0 && total > args.limit {
        records = records.split_off(total - args.limit);
    }
    if args.json {
        for record in &records {
            println!("{}", serde_json::to_string(record)?);
        }
        return Ok(());
    }
    if args.limit > 0 && total > args.limit {
        println!(
            "{}",
            dim(&format!(
                "最近 {} 条（共 {} 条匹配）· 目录：{}",
                records.len(),
                total,
                dir.display()
            ))
        );
    }
    for record in &records {
        let level = match record.level.as_str() {
            "error" => red("ERROR"),
            "warn" => yellow("WARN "),
            "debug" => dim("DEBUG"),
            _ => green("INFO "),
        };
        let session = record
            .session
            .as_deref()
            .map(|s| format!("  session={s}"))
            .unwrap_or_default();
        let data = format_data(&record.data);
        let sep = if data.is_empty() { "" } else { "  " };
        println!(
            "{}  {}  {:<24}{}{sep}{}",
            dim(&record.ts),
            level,
            cyan(&record.event),
            dim(&session),
            data
        );
    }
    Ok(())
}

fn format_data(data: &Value) -> String {
    match data {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn clear_logs(dir: &Path, assume_yes: bool) -> Result<()> {
    let files = log::list_log_files(dir);
    if files.is_empty() {
        println!(
            "{}",
            dim(&format!("没有日志文件（目录：{}）", dir.display()))
        );
        return Ok(());
    }
    let bytes: u64 = files
        .iter()
        .filter_map(|f| std::fs::metadata(f).ok())
        .map(|m| m.len())
        .sum();
    let question = format!(
        "将删除 {} 个日志文件（{}，目录 {}），确认？",
        files.len(),
        human_size(bytes),
        dir.display()
    );
    if !confirm(&question, assume_yes)? {
        println!("已取消。");
        return Ok(());
    }
    let mut removed = 0usize;
    for file in &files {
        std::fs::remove_file(file).with_context(|| format!("删除日志文件 {}", file.display()))?;
        removed += 1;
    }
    // The writer may still hold a handle to a now-unlinked file; reopen before
    // recording the clear event so it lands in a fresh file.
    log::reset_writer();
    println!("已删除 {} 个日志文件（{}）。", removed, human_size(bytes));
    log::info(
        "logs.cleared",
        serde_json::json!({ "files": removed, "bytes": bytes, "dir": dir.display().to_string() }),
    );
    Ok(())
}

/// Public helper for tests / other commands: resolves the log directory from
/// an optional explicit override, else the default (env / data dir).
pub fn resolve_dir(explicit: Option<&str>) -> PathBuf {
    match explicit.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => log::expand_dir(dir),
        None => log::default_dir(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_dir_prefers_explicit() {
        let dir = resolve_dir(Some("/tmp/custom-lac-logs"));
        assert_eq!(dir, PathBuf::from("/tmp/custom-lac-logs"));
    }

    #[test]
    fn formats_empty_and_non_empty_data() {
        assert_eq!(format_data(&Value::Null), "");
        assert_eq!(format_data(&serde_json::json!({})), "");
        let s = format_data(&serde_json::json!({"name": "read_file", "is_error": false}));
        assert!(s.contains("\"name\":\"read_file\""));
    }
}
