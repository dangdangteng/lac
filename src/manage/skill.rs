//! `lac skill` — list, inspect and scaffold skills without needing a model or config.

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use unicode_width::UnicodeWidthStr;

use super::{bold, cyan, dim, green, yellow};
use crate::config::{self, Config, ConfigOverrides};
use crate::skills::{self, Skills};

#[derive(Debug, Args)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// 列出发现的技能（内置、全局、自定义目录、项目）
    List,
    /// 查看某个技能的完整正文与来源
    Show {
        /// 技能名
        name: String,
    },
    /// 新建技能模板（默认写入项目 .lac/skills/<name>/SKILL.md）
    New {
        /// 技能名（小写字母、数字、- 与 _）
        name: String,
        /// 写入全局技能目录（所有项目可用）
        #[arg(long)]
        global: bool,
        /// 覆盖已存在的文件
        #[arg(long)]
        force: bool,
    },
}

pub fn run(args: SkillArgs, workdir: &Path) -> Result<()> {
    match args.action.unwrap_or(Action::List) {
        Action::List => list(workdir),
        Action::Show { name } => show(workdir, &name),
        Action::New {
            name,
            global,
            force,
        } => new(workdir, &name, global, force),
    }
}

/// Discovery is best-effort: a broken config should not block skill management.
fn discover(workdir: &Path) -> Skills {
    let cfg = Config::load(workdir, ConfigOverrides::default()).unwrap_or_else(|_| Config {
        workdir: workdir.to_path_buf(),
        ..Default::default()
    });
    Skills::discover(&cfg)
}

fn pad(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(UnicodeWidthStr::width(text)))
    )
}

fn list(workdir: &Path) -> Result<()> {
    let skills = discover(workdir);
    for warning in skills.warnings() {
        println!("{} {warning}", yellow("!"));
    }
    let items = skills.list();
    println!(
        "{}  {} 个技能 · 索引约 {} 字符 · 索引已{}",
        bold("技能列表"),
        items.len(),
        skills.index_chars(),
        if skills.is_enabled() {
            "启用"
        } else {
            "禁用"
        }
    );
    if items.is_empty() {
        println!("未发现任何技能。可用 `lac skill new <name>` 创建模板。");
        return Ok(());
    }
    println!("{}", dim(&"─".repeat(64)));
    let name_w = items
        .iter()
        .map(|s| UnicodeWidthStr::width(s.name.as_str()))
        .max()
        .unwrap_or(4)
        .max(4);
    let source_w = items
        .iter()
        .map(|s| UnicodeWidthStr::width(s.source))
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "  {}  {}  {}  描述 / 触发",
        pad("NAME", name_w),
        pad("来源", source_w),
        pad("字数", 7)
    );
    for s in items {
        let desc = match s.when.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
            Some(w) => format!("{}（触发：{w}）", s.description),
            None => s.description.clone(),
        };
        println!(
            "  {}  {}  {}  {}",
            pad(&s.name, name_w),
            pad(s.source, source_w),
            pad(&format!("{} 字", s.body_chars()), 7),
            desc
        );
    }
    println!(
        "\n{}",
        dim("查看正文：lac skill show <name> · 新建：lac skill new <name> [--global]")
    );
    Ok(())
}

fn show(workdir: &Path, name: &str) -> Result<()> {
    let skills = discover(workdir);
    let Some(skill) = skills.get(name) else {
        bail!("未知技能 '{name}'；运行 `lac skill list` 查看已有技能");
    };
    println!(
        "{} {}",
        bold(&skill.name),
        dim(&format!("（{}）", skill.where_label()))
    );
    println!("{} {}", cyan("描述："), skill.description);
    if let Some(when) = &skill.when {
        println!("{} {}", cyan("触发："), when);
    }
    if let Some(dir) = &skill.dir {
        println!("{} {}", cyan("资源目录："), dir.display());
    }
    println!("{} {}", cyan("字数："), skill.body_chars());
    println!("{}", dim(&"─".repeat(44)));
    println!("{}", skill.body);
    Ok(())
}

fn new(workdir: &Path, name: &str, global: bool, force: bool) -> Result<()> {
    let name = name.trim().to_ascii_lowercase();
    if !skills::is_valid_name(&name) {
        bail!("技能名 '{name}' 非法：仅允许小写字母、数字、- 与 _，且以字母或数字开头");
    }
    let root = if global {
        config::global_config_dir()
            .ok_or_else(|| anyhow!("无法确定全局配置目录；可去掉 --global 创建项目技能"))?
    } else {
        workdir.join(".lac")
    };
    let dir = root.join("skills").join(&name);
    let path = dir.join("SKILL.md");
    if path.exists() && !force {
        bail!("{} 已存在；加 --force 覆盖", path.display());
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("创建目录 {}", dir.display()))?;
    std::fs::write(&path, template(&name)).with_context(|| format!("写入 {}", path.display()))?;
    println!("{} 已创建技能模板：{}", green("✓"), path.display());
    println!("  填写 description / when / 步骤后，会话中执行 /skills reload 或重启 lac 生效。");
    println!("  查看：lac skill show {name}");
    Ok(())
}

fn template(name: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: 一句话说明这个技能解决什么问题（会出现在系统提示索引中，建议不超过 40 字）\nwhen: 触发场景或关键词（用 / 分隔）\n---\n\n# {name}\n\n## 何时使用\n\n- 描述适用任务；不适用时说明如何判断。\n\n## 步骤\n\n1. 先确认前提与相关文件。\n2. 按顺序执行并验证结果。\n\n## 输出要求\n\n- 汇报做了什么、验证结果与未解决的问题。\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_is_parseable_as_skill() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        new(workdir, "my-flow", false, false).unwrap();
        let path = workdir.join(".lac/skills/my-flow/SKILL.md");
        assert!(path.is_file());
        // Second creation without --force is refused.
        assert!(new(workdir, "my-flow", false, false).is_err());
        assert!(new(workdir, "Bad Name", false, false).is_err());

        let cfg = Config {
            workdir: workdir.to_path_buf(),
            ..Default::default()
        };
        let skills = Skills::discover(&cfg);
        let skill = skills
            .get("my-flow")
            .expect("template should be discovered");
        assert!(skill.description.contains("一句话说明"));
        assert!(skill.dir.is_some());
    }
}
