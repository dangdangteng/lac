//! `lac install` — put the running binary on PATH, replacing an existing lac.
//!
//! Resolution order for the target:
//! 1. `--to <PATH>` (directory → `<dir>/lac`, or an explicit file path)
//! 2. the first `lac` found in PATH (verified by `lac --version`), replaced in place
//! 3. `~/.local/bin` (or `~/.cargo/bin` when that is the one already on PATH)
//!
//! The low-level atomic replacement helpers live here.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use clap::Args;

use super::{bold, confirm, dim, green, human_size, yellow, TARGET, VERSION};

const EXE_NAME: &str = if cfg!(windows) { "lac.exe" } else { "lac" };

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// 安装目录（自动追加 lac）或完整目标文件路径；省略时替换 PATH 中已有的 lac，找不到则装到 ~/.local/bin
    #[arg(long, value_name = "PATH")]
    pub to: Option<PathBuf>,
    /// 跳过确认，直接安装
    #[arg(short = 'y', long)]
    pub yes: bool,
}

pub fn run(args: InstallArgs) -> Result<()> {
    let exe = std::env::current_exe().context("无法定位当前可执行文件")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let bytes =
        std::fs::read(&exe).with_context(|| format!("读取当前可执行文件 {}", exe.display()))?;
    if !looks_like_executable(&bytes) {
        bail!("当前可执行文件格式异常（仅支持 ELF / Mach-O / PE），未做任何修改");
    }

    let existing = find_path_installs();
    let target = resolve_target(&args, &existing)?;
    let target_cmp = target.canonicalize().unwrap_or_else(|_| target.clone());

    println!("{} {}（{}）", bold("lac install"), VERSION, TARGET);
    println!(
        "二进制来源：{}（{}）",
        exe.display(),
        human_size(bytes.len() as u64)
    );
    println!("安装目标：{}", target.display());

    if target_cmp == exe {
        println!("{} 当前运行的 lac 已安装在该位置，无需替换。", green("✓"));
        report_path(&target);
        return Ok(());
    }
    if target.exists() {
        println!(
            "{} 检测到已有 lac，将被替换：{}",
            yellow("!"),
            target.display()
        );
    }
    for other in existing.iter().filter(|p| **p != target && **p != exe) {
        println!("  PATH 中另有 lac（保留不动）：{}", other.display());
    }
    if !confirm(&format!("确认安装到 {}？", target.display()), args.yes)? {
        println!("已取消安装。");
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录 {}", parent.display()))?;
    }
    match install_bytes(&bytes, &target)? {
        InstallResult::Replaced => {
            println!("{} 已安装：{}", green("✓"), target.display());
            if let Some(v) = probe_version(&target) {
                println!("  自报版本：{}", dim(&v));
            }
            report_path(&target);
            Ok(())
        }
        InstallResult::Saved { path, reason } => {
            println!("{} 无法写入 {}", yellow("!"), target.display());
            println!("  原因：{reason}");
            println!("  新二进制已保存到：{}", path.display());
            println!("  请手动完成安装（可能需要管理员权限）：");
            println!(
                "    sudo mkdir -p '{}' && sudo mv '{}' '{}'",
                target.parent().unwrap_or(Path::new(".")).display(),
                path.display(),
                target.display()
            );
            Err(anyhow!("未能自动写入目标位置，请按上方提示手动完成"))
        }
    }
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn expand_tilde(raw: &Path) -> PathBuf {
    let s = raw.to_string_lossy();
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| raw.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    raw.to_path_buf()
}

fn resolve_target(args: &InstallArgs, existing: &[PathBuf]) -> Result<PathBuf> {
    if let Some(raw) = &args.to {
        if raw.as_os_str().is_empty() {
            bail!("--to 不能为空");
        }
        let raw = expand_tilde(raw);
        let s = raw.to_string_lossy();
        let path = if raw.is_dir() || s.ends_with('/') || s.ends_with('\\') {
            raw.join(EXE_NAME)
        } else if let Some(name) = raw.file_name().and_then(|n| n.to_str()) {
            if name == EXE_NAME || raw.extension().is_some() || raw.exists() {
                raw.clone()
            } else {
                // A new path without an executable-looking suffix is treated as a directory.
                raw.join(EXE_NAME)
            }
        } else {
            raw.join(EXE_NAME)
        };
        return Ok(absolutize(&path));
    }
    if let Some(first) = existing.first() {
        return Ok(first.clone());
    }
    Ok(default_install_dir()?.join(EXE_NAME))
}

/// All `lac` binaries reachable through PATH, in PATH order, deduplicated by
/// canonical path. Unrelated programs that happen to be named `lac` are skipped
/// unless `lac --version` reports a lac version line.
fn find_path_installs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let Some(path) = std::env::var_os("PATH") else {
        return out;
    };
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(EXE_NAME);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let resolved = candidate.canonicalize().unwrap_or(candidate);
        if out.contains(&resolved) || !is_lac_binary(&resolved) {
            continue;
        }
        out.push(resolved);
    }
    out
}

fn is_lac_binary(path: &Path) -> bool {
    if let Ok(cur) = std::env::current_exe() {
        if cur.canonicalize().ok() == path.canonicalize().ok() {
            return true;
        }
    }
    match Command::new(path).arg("--version").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|line| line.trim_start().starts_with("lac "))
            .unwrap_or(false),
        _ => false,
    }
}

fn default_install_dir() -> Result<PathBuf> {
    let home =
        dirs::home_dir().ok_or_else(|| anyhow!("无法确定用户主目录，请用 --to 指定安装目录"))?;
    let local = home.join(".local").join("bin");
    let cargo = home.join(".cargo").join("bin");
    if path_has_dir(&local) {
        Ok(local)
    } else if cargo.is_dir() && path_has_dir(&cargo) {
        Ok(cargo)
    } else {
        Ok(local)
    }
}

fn path_has_dir(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let dir_str = dir.to_string_lossy();
    let dir_trim = dir_str.trim_end_matches(['/', '\\']);
    std::env::split_paths(&path).any(|entry| {
        if entry.as_os_str().is_empty() {
            return false;
        }
        let entry_str = entry.to_string_lossy();
        let entry_trim = entry_str.trim_end_matches(['/', '\\']);
        entry_trim == dir_trim
            || (entry.exists()
                && dir.exists()
                && entry.canonicalize().ok() == dir.canonicalize().ok())
    })
}

fn report_path(target: &Path) {
    if let Some(parent) = target.parent() {
        if !path_has_dir(parent) {
            println!();
            println!(
                "{} {} 不在 PATH 中，请将其加入 shell 配置（~/.zshrc 或 ~/.bashrc）：",
                yellow("提示："),
                parent.display()
            );
            println!("  export PATH=\"{}:$PATH\"", parent.display());
        }
    }
    let now = find_path_installs();
    let target_cmp = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    if let Some(first) = now.first() {
        if *first != target_cmp {
            println!();
            println!(
                "{} PATH 中最先命中的仍是 {}（不是刚安装的 {}），请移除它或调整 PATH 顺序。",
                yellow("注意："),
                first.display(),
                target_cmp.display()
            );
        }
    }
    for other in now.iter().filter(|p| **p != target_cmp) {
        println!("  提示：PATH 中还有其他 lac 副本：{}", other.display());
    }
}

// ---------------------------------------------------------------------------
// Shared installation primitives
// ---------------------------------------------------------------------------

pub(crate) enum InstallResult {
    Replaced,
    /// Target directory is not writable: the new binary was saved elsewhere and
    /// the user is given the exact command to finish the replacement.
    Saved {
        path: PathBuf,
        reason: String,
    },
}

pub(crate) fn write_executable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = file.metadata()?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

fn is_permission_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

fn save_to_temp(bytes: &[u8]) -> Result<PathBuf> {
    let saved =
        std::env::temp_dir().join(format!("lac-install-{}-{}", VERSION, std::process::id()));
    write_executable(&saved, bytes).with_context(|| format!("写入临时文件 {}", saved.display()))?;
    Ok(saved)
}

pub(crate) fn install_bytes(bytes: &[u8], dest: &Path) -> Result<InstallResult> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("无效的目标路径 {}", dest.display()))?;
    let tmp = parent.join(format!(".lac-install-{}.tmp", std::process::id()));

    if let Err(err) = write_executable(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        if is_permission_error(&err) {
            let path = save_to_temp(bytes)?;
            return Ok(InstallResult::Saved {
                path,
                reason: format!("目标目录不可写（{err}）"),
            });
        }
        return Err(err).with_context(|| format!("写入临时文件 {}", tmp.display()));
    }

    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(InstallResult::Replaced),
        Err(first) => {
            // Some platforms refuse to replace a running or existing binary in one
            // step; move the old one aside, install the new one, then clean up.
            let backup = parent.join(format!(".lac-old-{}.bak", std::process::id()));
            if std::fs::rename(dest, &backup).is_ok() {
                return match std::fs::rename(&tmp, dest) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&backup);
                        Ok(InstallResult::Replaced)
                    }
                    Err(err) => {
                        let _ = std::fs::rename(&backup, dest);
                        let _ = std::fs::remove_file(&tmp);
                        Err(err).with_context(|| format!("替换 {} 失败", dest.display()))
                    }
                };
            }
            let _ = std::fs::remove_file(&tmp);
            if is_permission_error(&first) {
                let path = save_to_temp(bytes)?;
                return Ok(InstallResult::Saved {
                    path,
                    reason: format!("无法替换目标文件（{first}）"),
                });
            }
            Err(first).with_context(|| format!("替换 {} 失败", dest.display()))
        }
    }
}

pub(crate) fn probe_version(exe: &Path) -> Option<String> {
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?.trim();
    if first.is_empty() {
        None
    } else {
        Some(first.to_string())
    }
}

/// Rejects obviously wrong payloads (HTML error pages, text files) before they
/// can overwrite the running binary.
pub(crate) fn looks_like_executable(bytes: &[u8]) -> bool {
    if cfg!(windows) {
        return bytes.starts_with(b"MZ");
    }
    const MACHO: [[u8; 4]; 6] = [
        [0xcf, 0xfa, 0xed, 0xfe],
        [0xce, 0xfa, 0xed, 0xfe],
        [0xfe, 0xed, 0xfa, 0xcf],
        [0xfe, 0xed, 0xfa, 0xce],
        [0xca, 0xfe, 0xba, 0xbe],
        [0xbe, 0xba, 0xfe, 0xca],
    ];
    bytes.starts_with(b"\x7fELF")
        || bytes
            .get(..4)
            .is_some_and(|magic| MACHO.iter().any(|m| magic == m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_resolution_handles_dir_and_file_forms() {
        let args = InstallArgs {
            to: None,
            yes: false,
        };
        let existing = vec![PathBuf::from("/opt/bin/lac")];
        assert_eq!(
            resolve_target(&args, &existing).unwrap(),
            PathBuf::from("/opt/bin/lac")
        );
        let dir = tempfile::tempdir().unwrap();
        let to_dir = InstallArgs {
            to: Some(dir.path().to_path_buf()),
            yes: false,
        };
        assert_eq!(
            resolve_target(&to_dir, &existing).unwrap(),
            dir.path().join(EXE_NAME)
        );
        let to_new_dir = InstallArgs {
            to: Some(dir.path().join("custom-bin")),
            yes: false,
        };
        assert_eq!(
            resolve_target(&to_new_dir, &[]).unwrap(),
            dir.path().join("custom-bin").join(EXE_NAME)
        );
        let to_file = InstallArgs {
            to: Some(dir.path().join("lac")),
            yes: false,
        };
        assert_eq!(
            resolve_target(&to_file, &[]).unwrap(),
            dir.path().join("lac")
        );
    }

    #[test]
    fn replays_install_bytes_over_existing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("lac");
        std::fs::write(&dest, b"old").unwrap();
        let result = install_bytes(b"new-bytes", &dest).unwrap();
        assert!(matches!(result, InstallResult::Replaced));
        assert_eq!(std::fs::read(&dest).unwrap(), b"new-bytes");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
