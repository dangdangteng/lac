pub mod approval;
pub mod fs;
pub mod mcp;
pub mod shell;
pub mod subagent;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::config::Config;
use crate::error::{ApprovalDecision, Permission};
use crate::llm::ToolSchema;
use crate::log;

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, description: &str, permission: Permission) -> Result<ApprovalDecision>;
}

#[derive(Clone)]
pub struct ToolContext {
    pub workdir: PathBuf,
    pub config: Arc<Config>,
    pub approver: Arc<dyn Approver>,
    pub session_allow: Arc<AtomicBool>,
    pub skills: Arc<crate::skills::Skills>,
    /// Learned `prompt_tokens / estimate` scale shared by the parent agent and
    /// every subagent it spawns (see `llm::TokenCalibration`).
    pub calibration: Arc<crate::llm::TokenCalibration>,
}

impl ToolContext {
    pub fn new(config: Arc<Config>, approver: Arc<dyn Approver>) -> Self {
        let skills = Arc::new(crate::skills::Skills::discover(&config));
        Self {
            workdir: config.workdir.clone(),
            config,
            approver,
            session_allow: Arc::new(AtomicBool::new(false)),
            skills,
            calibration: Arc::new(crate::llm::TokenCalibration::new()),
        }
    }

    /// Resolve a user/model supplied path against the workspace and enforce the boundary.
    pub fn resolve_path(&self, input: &str) -> Result<PathBuf> {
        if self.config.workspace_only && has_parent_traversal(input) {
            return Err(anyhow!("不允许使用 '..' 路径成分"));
        }
        let raw = Path::new(input);
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.workdir.join(raw)
        };
        if !self.config.workspace_only {
            return Ok(candidate);
        }
        let root = self
            .workdir
            .canonicalize()
            .unwrap_or_else(|_| self.workdir.clone());
        let resolved = canonicalize_best_effort(&candidate)?;
        if resolved.starts_with(&root) {
            Ok(resolved)
        } else {
            Err(anyhow!(
                "路径越界：'{}' 不在工作目录 '{}' 内",
                input,
                root.display()
            ))
        }
    }
}

fn canonicalize_best_effort(path: &Path) -> Result<PathBuf> {
    if let Ok(p) = path.canonicalize() {
        return Ok(p);
    }
    // Walk up to the nearest existing ancestor, canonicalize it, then append the tail.
    let mut tail = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if cur.exists() {
            let base = cur.canonicalize()?;
            let mut out = base;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let file_name = cur
            .file_name()
            .ok_or_else(|| anyhow!("无法解析路径 {}", path.display()))?
            .to_os_string();
        tail.push(file_name);
        if !cur.pop() {
            return Err(anyhow!("无法解析路径 {}", path.display()));
        }
    }
}

/// Reject `..` components before any filesystem access, even outside workspace_only.
pub fn has_parent_traversal(input: &str) -> bool {
    Path::new(input)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> Value;
    fn permission(&self) -> Permission;

    /// Lets a tool mark a *successful* execution as an error for the UI and
    /// logs without changing the text the model sees.
    fn is_error_output(&self, _output: &str) -> bool {
        false
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String>;
}

pub struct Registry {
    tools: HashMap<String, Arc<dyn Tool>>,
    /// Cache of serialized tool schemas. `Agent::run` and `system_prompt` need
    /// them on every turn, and building them re-runs every tool's `parameters()`
    /// (fresh `json!` trees) plus sorting; the registry is immutable at runtime.
    schema_cache: OnceLock<Vec<ToolSchema>>,
    /// Cached `schema_tokens(schemas)`; avoids re-serializing every tool's
    /// `parameters` JSON on each context-stats emission.
    schema_tokens_cache: OnceLock<usize>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            schema_cache: OnceLock::new(),
            schema_tokens_cache: OnceLock::new(),
        }
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.schema_cache = OnceLock::new();
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn schemas(&self) -> &[ToolSchema] {
        self.schema_cache.get_or_init(|| {
            let mut list: Vec<_> = self
                .tools
                .values()
                .map(|t| ToolSchema {
                    name: t.name().to_string(),
                    description: t.description().to_string(),
                    parameters: t.parameters(),
                })
                .collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            list
        })
    }

    /// Cached token cost of the schemas in this registry.
    pub fn schema_tokens(&self) -> usize {
        *self
            .schema_tokens_cache
            .get_or_init(|| schema_tokens(self.schemas()))
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Snapshot of read-only tools for child agents: excludes the orchestrator
    /// itself so subagents cannot recurse, and never includes write/execute tools.
    pub fn read_only_subset(&self) -> Registry {
        let mut subset = Registry::new();
        for (name, tool) in &self.tools {
            if name != "subagent" && tool.permission() == Permission::Read {
                subset.tools.insert(name.clone(), tool.clone());
            }
        }
        subset
    }

    /// True when the tool is read-only (no approval needed, safe to run in
    /// parallel with other read-only calls). Unknown tools return false so
    /// they go through the sequential path and report the usual error.
    pub fn is_read_only(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|t| t.permission() == Permission::Read)
    }

    /// Execute a tool call with permission enforcement; errors are returned as text
    /// so the model can self-correct instead of aborting the agent loop.
    pub async fn call(&self, name: &str, args: &Value, ctx: &ToolContext) -> (String, bool) {
        let tool = match self.get(name) {
            Some(t) => t,
            None => {
                let hint = if name == "grep" || name == "list_files" {
                    "（列文件/搜内容请用 search）"
                } else {
                    ""
                };
                let names = self.names().join(", ");
                return (
                    format!("Error: 未知工具 '{name}'{hint}；可用工具：{names}"),
                    true,
                );
            }
        };

        let permission = tool.permission();
        // Read-only tools never reach the approver; building the approval
        // preview (which walks write/edit payload lines) for every read call
        // was pure waste on the hot path.
        if permission != Permission::Read {
            let description = describe_call(name, args);
            match self
                .check_permission(permission, name, args, &description, ctx)
                .await
            {
                Ok(None) => {}
                // Actionable rejection: the model is told whether retrying with
                // a different approach can help or the policy forbids it outright.
                Ok(Some(message)) => return (message, true),
                Err(e) => return (format!("Error: {e:#}"), true),
            }
        }

        match tool.execute(args, ctx).await {
            Ok(output) => {
                let is_error = tool.is_error_output(&output);
                (
                    truncate_output(output, ctx.config.max_tool_output_bytes, name),
                    is_error,
                )
            }
            Err(e) => (format!("Error: {e:#}"), true),
        }
    }

    async fn check_permission(
        &self,
        permission: Permission,
        name: &str,
        args: &Value,
        description: &str,
        ctx: &ToolContext,
    ) -> Result<Option<String>> {
        if permission == Permission::Read {
            return Ok(None);
        }
        // Explicitly allowed shell command prefixes bypass the prompt.
        if name == "exec_command" {
            if let Some(cmd) = args.get("command").and_then(|v| v.as_str()) {
                if ctx.config.is_command_allowed(cmd) {
                    log::info(
                        "approval.result",
                        json!({"tool": name, "decision": "allow", "source": "allowlist"}),
                    );
                    return Ok(None);
                }
            }
        }
        match ctx.config.approval {
            crate::config::ApprovalMode::Auto => {
                log::info(
                    "approval.result",
                    json!({"tool": name, "decision": "allow", "source": "auto"}),
                );
                return Ok(None);
            }
            crate::config::ApprovalMode::Strict => {
                log::info(
                    "approval.result",
                    json!({"tool": name, "decision": "deny", "source": "strict"}),
                );
                return Ok(Some(
                    "Error: 当前为 strict 审批策略，写操作与命令一律被拒；不要重试，请直接向用户说明需要手动执行的命令或修改步骤"
                        .into(),
                ));
            }
            crate::config::ApprovalMode::Prompt => {}
        }
        if ctx.session_allow.load(Ordering::Relaxed) {
            log::info(
                "approval.result",
                json!({"tool": name, "decision": "allow", "source": "session"}),
            );
            return Ok(None);
        }
        let preview = log::excerpt(description, 300);
        match ctx.approver.approve(description, permission).await {
            Ok(ApprovalDecision::Allow) => {
                log::info(
                    "approval.result",
                    json!({"tool": name, "decision": "allow", "source": "prompt", "detail": preview}),
                );
                Ok(None)
            }
            Ok(ApprovalDecision::AllowSession) => {
                ctx.session_allow.store(true, Ordering::Relaxed);
                log::info(
                    "approval.result",
                    json!({"tool": name, "decision": "allow_session", "source": "prompt", "detail": preview}),
                );
                Ok(None)
            }
            Ok(ApprovalDecision::Deny) => {
                log::warn(
                    "approval.result",
                    json!({"tool": name, "decision": "deny", "source": "prompt", "detail": preview}),
                );
                Ok(Some(
                    "Error: 用户拒绝了该工具调用；不要原样重试，请换一个方案或询问用户意图".into(),
                ))
            }
            Err(err) => {
                log::error_anyhow("approval.error", &err, json!({"tool": name}));
                Err(err)
            }
        }
    }
}

/// One-line summary of tool arguments, used in tool call headers.
pub fn args_brief(args: &Value) -> String {
    for key in ["path", "command", "pattern", "url", "tool"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
            let one_line: String = v.lines().next().unwrap_or("").chars().take(90).collect();
            return format!("{key}={one_line}");
        }
    }
    if let Some(tasks) = args.get("tasks").and_then(|v| v.as_array()) {
        let labels: Vec<String> = tasks
            .iter()
            .take(2)
            .map(|t| {
                let raw = t
                    .get("title")
                    .and_then(|v| v.as_str())
                    .or_else(|| t.get("prompt").and_then(|v| v.as_str()))
                    .unwrap_or("?");
                raw.lines().next().unwrap_or("").chars().take(24).collect()
            })
            .collect();
        let more = if tasks.len() > 2 {
            format!(" 等 {} 项", tasks.len())
        } else {
            String::new()
        };
        return format!("tasks={}（{}）{more}", tasks.len(), labels.join(" / "))
            .chars()
            .take(90)
            .collect();
    }
    args.to_string().chars().take(90).collect()
}

/// Human-readable, multi-line description shown in the approval prompt.
/// Shows enough of a write/edit payload for the user to judge the change.
pub fn describe_call(name: &str, args: &Value) -> String {
    const PREVIEW_LINES: usize = 8;
    let line = |l: &str| l.chars().take(120).collect::<String>();
    match name {
        "write_file" => {
            let path = args["path"].as_str().unwrap_or("?");
            let content = args["content"].as_str().unwrap_or("");
            let total = content.lines().count();
            let mut s = format!("write_file → {path}（{total} 行，{} 字节）", content.len());
            for l in content.lines().take(PREVIEW_LINES) {
                s.push_str(&format!("\n  + {}", line(l)));
            }
            if total > PREVIEW_LINES {
                s.push_str(&format!("\n  + ... 其余 {} 行", total - PREVIEW_LINES));
            }
            s
        }
        "edit_file" => {
            let path = args["path"].as_str().unwrap_or("?");
            let old = args["old_string"].as_str().unwrap_or("");
            let new = args["new_string"].as_str().unwrap_or("");
            let all = args["replace_all"].as_bool().unwrap_or(false);
            let mut s = format!(
                "edit_file → {path}{}",
                if all { "（替换全部匹配）" } else { "" }
            );
            let old_lines = old.lines().count();
            for l in old.lines().take(PREVIEW_LINES) {
                s.push_str(&format!("\n  - {}", line(l)));
            }
            if old_lines > PREVIEW_LINES {
                s.push_str(&format!("\n  - ... 共 {old_lines} 行"));
            }
            let new_lines = new.lines().count();
            for l in new.lines().take(PREVIEW_LINES) {
                s.push_str(&format!("\n  + {}", line(l)));
            }
            if new_lines > PREVIEW_LINES {
                s.push_str(&format!("\n  + ... 共 {new_lines} 行"));
            }
            s
        }
        "exec_command" => {
            let cmd = args["command"].as_str().unwrap_or("");
            let cmd: String = cmd.chars().take(600).collect();
            match args["cwd"].as_str() {
                Some(cwd) => format!("exec_command（cwd={cwd}）:\n  {cmd}"),
                None => format!("exec_command:\n  {cmd}"),
            }
        }
        _ => format!("{name} {}", args_brief(args)),
    }
}

/// Truncates an owned tool output in place: when the output already fits (the
/// common case) no copy is allocated at all, avoiding a second full copy of
/// every tool result on the hot path.
fn truncate_output(mut s: String, max_bytes: usize, tool: &str) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let total = s.len();
    // Tell the model how to get the missing part instead of leaving it to guess
    // and repeat the same call. Reserve room for the marker so the hint itself
    // is never cut off by the byte budget.
    let hint = match tool {
        "exec_command" => {
            "；完整输出可用 `命令 > out.log` 写入文件后用 read_file 分页读取，或让命令只输出关键部分"
        }
        "search" => "；可缩小 path/glob、减少 max_results 或使用更精确的 pattern",
        "read_file" => "；请用更小的 limit 或 offset 分页读取",
        "subagent" => "；请减少 tasks 数量或让各任务更聚焦后重试",
        _ => "；请缩小请求范围",
    };
    let marker = format!("\n... [输出已截断，共 {total} 字节{hint}]");
    let keep = max_bytes.saturating_sub(marker.len());
    let mut cut = keep;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str(&marker);
    s
}

/// Rough token cost of the tool schemas sent with every request (`≈ bytes/4`),
/// so context-window checks include the fixed per-request schema overhead.
pub fn schema_tokens(schemas: &[crate::llm::ToolSchema]) -> usize {
    let bytes: usize = schemas
        .iter()
        .map(|s| {
            s.name.len()
                + s.description.len()
                + serde_json::to_string(&s.parameters)
                    .map(|j| j.len())
                    .unwrap_or(0)
        })
        .sum();
    (bytes / 4).max(1)
}

pub fn register_builtin_tools(registry: &mut Registry) {
    registry.register(Arc::new(fs::ReadFileTool));
    registry.register(Arc::new(fs::WriteFileTool));
    registry.register(Arc::new(fs::EditFileTool));
    registry.register(Arc::new(fs::SearchTool));
    registry.register(Arc::new(shell::ExecCommandTool));
    registry.register(Arc::new(crate::skills::SkillTool));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_parent_traversal() {
        assert!(has_parent_traversal("../secret"));
        assert!(!has_parent_traversal("src/main.rs"));
    }

    #[tokio::test]
    async fn unknown_tool_error_lists_available_tools_and_hints_search() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: crate::config::ApprovalMode::Auto,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(approval::AutoApprover));
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        let (msg, is_error) = registry.call("grep", &json!({}), &ctx).await;
        assert!(is_error);
        assert!(msg.contains("未知工具 'grep'"), "{msg}");
        assert!(msg.contains("search"), "{msg}");
        assert!(msg.contains("read_file"), "{msg}");
    }

    #[test]
    fn truncates_long_output() {
        let out = truncate_output("a".repeat(100), 10, "search");
        assert!(out.contains("输出已截断"));
        assert!(
            out.contains("max_results"),
            "hint should be actionable: {out}"
        );
        // Fitting output is returned as-is, without an extra copy.
        assert_eq!(truncate_output("ok".to_string(), 10, "search"), "ok");
        // Per-tool hints point at the right way to fetch the rest.
        let out = truncate_output("x".repeat(100), 10, "exec_command");
        assert!(out.contains("read_file"), "{out}");
    }

    #[test]
    fn ships_only_six_core_tools_with_compact_schema() {
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        assert_eq!(
            registry.names(),
            vec![
                "edit_file",
                "exec_command",
                "read_file",
                "search",
                "skill",
                "write_file"
            ]
        );
        let schema_bytes: usize = registry
            .schemas()
            .iter()
            .map(|t| {
                t.name.len()
                    + t.description.len()
                    + serde_json::to_string(&t.parameters).unwrap().len()
            })
            .sum();
        // Keep fixed per-request tool overhead small (was ~4100B with 10 tools).
        assert!(
            schema_bytes < 3200,
            "tool schemas grew to {schema_bytes} bytes"
        );
    }

    #[test]
    fn classifies_read_only_tools() {
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        assert!(registry.is_read_only("read_file"));
        assert!(registry.is_read_only("search"));
        assert!(registry.is_read_only("skill"));
        assert!(!registry.is_read_only("write_file"));
        assert!(!registry.is_read_only("exec_command"));
        assert!(!registry.is_read_only("nope"));
        let subset = registry.read_only_subset();
        assert_eq!(subset.names(), vec!["read_file", "search", "skill"]);
    }

    #[test]
    fn brief_args_summarizes_path_and_subagent_tasks() {
        assert!(args_brief(&json!({"path": "src/main.rs"})).contains("path=src/main.rs"));
        let brief = args_brief(&json!({
            "tasks": [
                {"title": "模块 A", "prompt": "查 A"},
                {"prompt": "查 B 的入口\n详细..."}
            ]
        }));
        assert!(brief.contains("tasks=2"), "{brief}");
        assert!(brief.contains("模块 A"), "{brief}");
        assert!(brief.contains("查 B 的入口"), "{brief}");
    }

    #[test]
    fn describe_call_shows_edit_preview() {
        let d = describe_call(
            "edit_file",
            &json!({"path": "a.rs", "old_string": "let x = 1;\nlet y = 2;", "new_string": "let x = 3;"}),
        );
        assert!(d.contains("a.rs"));
        assert!(d.contains("- let x = 1;"));
        assert!(d.contains("+ let x = 3;"));
        assert!(
            describe_call("exec_command", &json!({"command": "cargo test"})).contains("cargo test")
        );
    }
}
