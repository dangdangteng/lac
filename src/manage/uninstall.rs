//! `lac uninstall` — remove the binary, config and session data with a clear plan first.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::Args;

use super::{bold, confirm, dim, dir_stats, green, human_size, pad_label, red, yellow, VERSION};
use crate::config::{data_root_dir, global_config_dir};

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// 不询问确认，直接删除
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// 只列出将删除的内容，不实际删除
    #[arg(long)]
    pub dry_run: bool,
    /// 保留配置目录
    #[arg(long)]
    pub keep_config: bool,
    /// 保留会话等数据目录
    #[arg(long)]
    pub keep_sessions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Binary,
    ConfigDir,
    DataDir,
    Symlink,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Binary => "可执行文件",
            Kind::ConfigDir => "配置目录",
            Kind::DataDir => "数据目录",
            Kind::Symlink => "PATH 符号链接",
        }
    }

    fn is_dir(self) -> bool {
        matches!(self, Kind::ConfigDir | Kind::DataDir)
    }
}

#[derive(Debug)]
struct Target {
    kind: Kind,
    path: PathBuf,
    size: u64,
    detail: String,
}

struct Plan {
    targets: Vec<Target>,
    notes: Vec<String>,
}

pub fn run(args: UninstallArgs) -> Result<()> {
    let plan = build_plan(&args)?;
    println!("{} {}", bold("lac uninstall"), VERSION);

    for note in &plan.notes {
        println!("{}", dim(&format!("• {note}")));
    }

    if plan.targets.is_empty() {
        println!("未发现需要卸载的内容。");
        return Ok(());
    }

    println!("将删除以下 {} 项：", plan.targets.len());
    for target in &plan.targets {
        let label = format!("[{}]", target.kind.label());
        let size = if target.kind.is_dir() || target.kind == Kind::Symlink {
            target.detail.clone()
        } else {
            let s = human_size(target.size);
            if target.detail.is_empty() {
                s
            } else {
                format!("{} · {}", s, target.detail)
            }
        };
        println!(
            "  {} {}  {}",
            pad_label(&label, 18),
            target.path.display(),
            dim(&format!("（{size}）"))
        );
    }

    if args.dry_run {
        println!("\n{} 未做任何修改（--dry-run）。", dim("提示："));
        return Ok(());
    }

    let question = format!(
        "确认卸载 lac 并删除以上 {} 项？此操作不可撤销",
        plan.targets.len()
    );
    if !confirm(&question, args.yes)? {
        println!("已取消卸载。");
        return Ok(());
    }

    // Remove data/config and symlinks first, keep the binary as long as possible
    // so a failed cleanup can still be re-run with `lac uninstall`.
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut binary_target: Option<Target> = None;
    let mut kept_notes: Vec<String> = Vec::new();

    for target in plan.targets {
        if target.kind == Kind::Binary {
            binary_target = Some(target);
            continue;
        }
        let tag = format!("[{}]", target.kind.label());
        match remove_target(&target) {
            Ok(()) => println!("{} 已删除 {} {}", green("✓"), tag, target.path.display()),
            Err(err) => {
                let message = format!("{err:#}");
                println!(
                    "{} 删除失败 {} {}：{message}",
                    red("✗"),
                    tag,
                    target.path.display()
                );
                failures.push((target.path.display().to_string(), message));
            }
        }
    }

    if !failures.is_empty() {
        println!("\n以下内容未能删除，请手动处理：");
        for (path, _) in &failures {
            println!("  rm -rf '{}'", path);
        }
        if let Some(binary) = binary_target {
            println!(
                "{} 可执行文件已保留（{}），排除问题后可重新运行 `lac uninstall`。",
                yellow("!"),
                binary.path.display()
            );
        }
        return Err(anyhow!("卸载未完成：{} 项删除失败", failures.len()));
    }

    if let Some(binary) = binary_target {
        match std::fs::remove_file(&binary.path) {
            Ok(()) => {
                let tag = format!("[{}]", binary.kind.label());
                println!("{} 已删除 {} {}", green("✓"), tag, binary.path.display());
            }
            Err(err) => {
                println!(
                    "{} 无法删除可执行文件 {}：{err}",
                    red("✗"),
                    binary.path.display()
                );
                println!("  请手动执行：rm -f '{}'", binary.path.display());
                return Err(anyhow!("未能删除可执行文件，卸载未完成"));
            }
        }
    }

    kept_notes.push(
        "如终端仍缓存了命令位置，请重开终端或执行 `hash -r`（bash）/ `rehash`（zsh）。".to_string(),
    );
    println!("\n{} lac {} 已卸载，感谢使用。", green("✓"), VERSION);
    for note in kept_notes {
        println!("  {}", dim(&note));
    }
    Ok(())
}

fn build_plan(args: &UninstallArgs) -> Result<Plan> {
    let exe = std::env::current_exe().context("无法定位当前可执行文件")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let mut targets: Vec<Target> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let cfg_dir = global_config_dir();
    let root = data_root_dir();

    if let Some(root) = &root {
        if root.exists() {
            match (args.keep_config, args.keep_sessions) {
                (false, false) => {
                    targets.push(dir_target(Kind::DataDir, root, "配置、会话与日志"));
                }
                (true, false) => {
                    for (name, what) in [("sessions", "会话数据"), ("log", "日志")] {
                        let dir = root.join(name);
                        if dir.exists() {
                            targets.push(dir_target(Kind::DataDir, &dir, what));
                        }
                    }
                    let cfg_label = cfg_dir
                        .as_ref()
                        .map(|d| d.display().to_string())
                        .unwrap_or_else(|| "~/.lac/config".to_string());
                    notes.push(format!("已按 --keep-config 保留配置：{cfg_label}"));
                }
                (false, true) => {
                    if let Some(dir) = cfg_dir.as_ref().filter(|d| d.exists()) {
                        targets.push(dir_target(Kind::ConfigDir, dir, "配置"));
                    }
                    notes.push(format!(
                        "已按 --keep-sessions 保留会话与日志：{}",
                        root.display()
                    ));
                }
                (true, true) => notes.push(format!(
                    "已按 --keep-config / --keep-sessions 保留配置、会话与日志：{}",
                    root.display()
                )),
            }
        }
    }

    if exe.components().any(|c| c.as_os_str() == "target") {
        notes.push(
            "当前是 cargo target 目录中的开发构建：只删除该二进制，不影响源码目录。".to_string(),
        );
    }

    // PATH entries named `lac`: remove symlinks that point at this binary, and
    // report other copies instead of silently touching them.
    let mut others = Vec::new();
    for candidate in path_lac_entries() {
        let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
            continue;
        };
        let is_link = meta.file_type().is_symlink();
        let resolved = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if resolved == exe {
            if is_link && !targets.iter().any(|t| t.path == candidate) {
                let dest = std::fs::read_link(&candidate)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| exe.display().to_string());
                targets.push(Target {
                    kind: Kind::Symlink,
                    path: candidate,
                    size: 0,
                    detail: format!("-> {dest}"),
                });
            }
        } else if is_link || meta.is_file() {
            others.push(candidate);
        }
    }
    if !others.is_empty() {
        let list = others
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("、");
        notes.push(format!("PATH 中另有其他 lac 副本（未删除）：{list}"));
    }

    let exe_size = std::fs::metadata(&exe).map(|m| m.len()).unwrap_or(0);
    targets.push(Target {
        kind: Kind::Binary,
        path: exe,
        size: exe_size,
        detail: String::new(),
    });

    Ok(Plan { targets, notes })
}

fn dir_target(kind: Kind, dir: &Path, what: &str) -> Target {
    let (size, files) = dir_stats(dir);
    Target {
        kind,
        path: dir.to_path_buf(),
        size,
        detail: format!("{what}，{files} 个文件，{}", human_size(size)),
    }
}

fn path_lac_entries() -> Vec<PathBuf> {
    let name = if cfg!(windows) { "lac.exe" } else { "lac" };
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if std::fs::symlink_metadata(&candidate).is_ok() {
            out.push(candidate);
        }
    }
    out
}

/// Only app-owned directories may be deleted recursively: `~/.lac` itself and
/// its `config`, `sessions` and `log` subdirectories.
fn is_lac_owned_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == ".lac" {
        return true;
    }
    matches!(name, "config" | "sessions" | "log")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(".lac")
}

fn remove_target(target: &Target) -> Result<()> {
    if target.kind.is_dir() {
        if !is_lac_owned_dir(&target.path) {
            bail!("拒绝删除非 lac 目录：{}", target.path.display());
        }
        std::fs::remove_dir_all(&target.path)
            .with_context(|| format!("删除目录 {}", target.path.display()))
    } else {
        std::fs::remove_file(&target.path)
            .with_context(|| format!("删除文件 {}", target.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_app_owned_paths_are_recursive_targets() {
        assert!(is_lac_owned_dir(Path::new("/home/u/.lac")));
        assert!(is_lac_owned_dir(Path::new("/home/u/.lac/config")));
        assert!(is_lac_owned_dir(Path::new("/home/u/.lac/sessions")));
        assert!(is_lac_owned_dir(Path::new("/home/u/.lac/log")));
        assert!(!is_lac_owned_dir(Path::new(
            "/home/u/.lac/config/config.toml"
        )));
        assert!(!is_lac_owned_dir(Path::new("/home/u/.lac/other")));
        assert!(!is_lac_owned_dir(Path::new("/home/u/sessions")));
        assert!(!is_lac_owned_dir(Path::new("/home/u/.config/lac")));
        assert!(!is_lac_owned_dir(Path::new("/")));
    }

    #[test]
    fn dir_stats_counts_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(dir.path().join("config.toml"), b"abc").unwrap();
        std::fs::write(dir.path().join("sessions").join("a.jsonl"), b"12345").unwrap();
        let (bytes, files) = dir_stats(dir.path());
        assert_eq!(files, 2);
        assert_eq!(bytes, 8);
    }
}
