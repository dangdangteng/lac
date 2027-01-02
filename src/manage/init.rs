//! `lac init` — generate a starter global config and optional project templates.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use clap::Args;

use super::{bold, dim, green};
use crate::config::global_config_path;

const GLOBAL_CONFIG_TEMPLATE: &str = r#"# lac 全局配置
# 完整说明：lac help config ｜ 完整示例见仓库 config.example.toml
# 优先级（低 → 高）：全局配置 < 项目 .lac/config.toml < LAC_* 环境变量 < 命令行参数

provider = "openai"       # openai（任意 OpenAI 兼容端点）| anthropic | ollama | magpie（本地 Magpie 网关）
# model = ""              # 留空使用 provider 默认模型
# base_url = "..."        # 自定义端点，例如 https://api.deepseek.com/v1
# api_key = "sk-..."      # 建议改用环境变量 OPENAI_API_KEY / ANTHROPIC_API_KEY

approval = "prompt"       # prompt：写操作/命令需要确认 | auto：全部允许 | strict：仅只读 + 白名单
max_turns = 24
# context_window = 128000   # 可选：留空/注释时按当前模型自动推断（如 gpt-4o 128k、claude 200k、qwen2.5-coder 32k、freeauto 1m）
# [compact]                 # 当前对话上下文压缩开关与 3 个压缩比（也可用 /compact on|off|status 临时切换）
# enabled = true
# soft_ratio = 0.65         # 软提醒阈值（占窗口比例）
# hard_ratio = 0.80         # 自动折叠/摘要阈值（需 >= soft_ratio）
# keep_ratio = 0.50         # 摘要后保留最近消息的比例
# max_output_tokens = 8192
# shell_timeout_secs = 120
# stream_idle_timeout_secs = 120  # 流式响应两次数据间最大静默秒数（也可设 LAC_STREAM_IDLE_TIMEOUT）
# allowed_commands = ["cargo test", "cargo build", "git status"]
# system_prompt = "始终用中文回复。"
# instructions_max_chars = 4000     # 单个项目指令文件最多注入的字符数（默认 4000）
# instructions_total_max_chars = 6000  # 项目指令合计上限（默认 6000）

# 技能（按需加载）：系统提示只放索引，正文由模型用 skill 工具加载
# skills_enabled = true
# skill_dirs = ["~/my-skills"]
# 新建技能模板：lac skill new <name>（项目技能写入 .lac/skills/<name>/SKILL.md）

# 操作与错误日志（JSONL，默认开启；lac logs 查看）
# log_enabled = true
# log_level = "info"          # debug | info | warn | error
# log_dir = "~/.lac/log"
"#;

const PROJECT_CONFIG_TEMPLATE: &str = r#"# lac 项目级配置（仅对当前项目生效，覆盖全局配置）

# approval = "prompt"       # prompt | auto | strict
# allowed_commands = ["cargo test", "cargo clippy", "cargo build"]
# context_window = 128000   # 可选：显式覆盖模型推断的上下文窗口
# [compact]                 # 当前对话上下文压缩开关与 3 个压缩比
# enabled = true
# soft_ratio = 0.65
# hard_ratio = 0.80
# keep_ratio = 0.50
# system_prompt = "本项目的额外约定……"

# 项目专属技能放在 .lac/skills/<name>/SKILL.md（也可用 lac skill new <name> 生成模板）

# 项目专属 MCP server
# [mcp.fs]
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
"#;

const AGENT_TEMPLATE: &str = r##"# AGENTS.md

本文件会被 `lac` 自动注入 system prompt，用来告诉 AI 在本仓库工作的约定。

## 项目简介

（用一两句话说明项目做什么、技术栈与目录结构）

## 常用命令

```bash
cargo check --all-targets
cargo test
cargo clippy --all-targets
```

## 约定

- 修改代码后运行测试与 clippy，保持零警告。
- 不修改生成目录 / 第三方依赖目录。
- 回复使用中文；代码标识符与注释用英文。
"##;

#[derive(Debug, Args)]
pub struct InitArgs {
    /// 同时在当前工作目录生成项目级 .lac/config.toml 与 AGENTS.md
    #[arg(long)]
    pub project: bool,
    /// 覆盖已存在的文件
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteOutcome {
    Created,
    Overwritten,
    Skipped,
}

pub fn run(args: InitArgs, workdir: &Path) -> Result<()> {
    println!("{}", bold("lac init"));

    let global = global_config_path().ok_or_else(|| anyhow!("无法确定系统配置目录"))?;
    let outcome = write_template(&global, GLOBAL_CONFIG_TEMPLATE, args.force)?;
    report(&global, outcome, "全局配置");

    if args.project {
        let project_cfg = workdir.join(".lac").join("config.toml");
        let outcome = write_template(&project_cfg, PROJECT_CONFIG_TEMPLATE, args.force)?;
        report(&project_cfg, outcome, "项目配置");

        let agent = workdir.join("AGENTS.md");
        let outcome = write_template(&agent, AGENT_TEMPLATE, args.force)?;
        report(&agent, outcome, "项目指令模板");
    }

    println!("\n下一步：");
    println!("  1. 设置 API Key：export OPENAI_API_KEY=...（使用 Ollama 则无需 Key）");
    println!("  2. 运行 {} 检查环境", bold("lac doctor"));
    println!("  3. 在项目目录运行 {} 开始对话", bold("lac"));
    if !args.project {
        println!(
            "  {} 在项目目录运行 `lac init --project` 可生成项目级配置与 AGENTS.md 模板。",
            dim("提示：")
        );
    }
    Ok(())
}

fn write_template(path: &Path, content: &str, force: bool) -> Result<WriteOutcome> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录 {}", parent.display()))?;
    }
    let existed = path.exists();
    if existed && !force {
        return Ok(WriteOutcome::Skipped);
    }
    std::fs::write(path, content).with_context(|| format!("写入 {}", path.display()))?;
    Ok(if existed {
        WriteOutcome::Overwritten
    } else {
        WriteOutcome::Created
    })
}

fn report(path: &Path, outcome: WriteOutcome, what: &str) {
    match outcome {
        WriteOutcome::Created => {
            println!("{} 已创建 {}（{what}）", green("✓"), path.display())
        }
        WriteOutcome::Overwritten => {
            println!("{} 已覆盖 {}（{what}）", green("✓"), path.display())
        }
        WriteOutcome::Skipped => println!(
            "{} 已存在，跳过 {}（加 --force 可覆盖）",
            dim("·"),
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_valid_toml() {
        toml::from_str::<toml::Value>(GLOBAL_CONFIG_TEMPLATE).unwrap();
        toml::from_str::<toml::Value>(PROJECT_CONFIG_TEMPLATE).unwrap();
    }

    #[test]
    fn write_template_respects_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        assert_eq!(
            write_template(&path, "first", false).unwrap(),
            WriteOutcome::Created
        );
        assert_eq!(
            write_template(&path, "second", false).unwrap(),
            WriteOutcome::Skipped
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(
            write_template(&path, "second", true).unwrap(),
            WriteOutcome::Overwritten
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
    }
}
