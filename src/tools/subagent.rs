use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures::future::join_all;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use super::{Registry, Tool, ToolContext};
use crate::engine::{Agent, AgentEvent, RunStats};
use crate::error::Permission;
use crate::llm::{LlmProvider, Message};
use crate::log;

/// Upper bound on independent research tasks accepted by one `subagent` call.
pub const MAX_TASKS: usize = 4;
/// Child agents get their own turn budget capped here (and by parent `max_turns`).
const MAX_CHILD_TURNS: usize = 8;
/// Process-wide limit on concurrently running child agents shared by the tool.
const MAX_CONCURRENT: usize = 4;

#[derive(Clone)]
struct Task {
    title: String,
    prompt: String,
}

pub struct SubagentTool {
    provider: Arc<dyn LlmProvider>,
    child_registry: Arc<Registry>,
    permits: Arc<Semaphore>,
    /// Monotonic call counter so each subagent batch gets a distinct affinity
    /// scope and log scope (`subagent:<call>:<index>`).
    calls: std::sync::atomic::AtomicU64,
}

impl SubagentTool {
    pub fn new(provider: Arc<dyn LlmProvider>, child_registry: Arc<Registry>) -> Self {
        Self {
            provider,
            child_registry,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            calls: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Registers the read-only research subagent orchestrator. Its child registry is
/// a read-only snapshot of `registry` that excludes `subagent` itself, so child
/// agents cannot recurse or modify the workspace.
pub fn register(registry: &mut Registry, provider: Arc<dyn LlmProvider>) {
    let child_registry = Arc::new(registry.read_only_subset());
    registry.register(Arc::new(SubagentTool::new(provider, child_registry)));
}

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        "只读研究子智能体：并行调查独立问题并返回简洁结论（不改文件、不可递归）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "tasks": {
                    "type": "array",
                    "description": "独立调查任务（1-4 项），彼此并行、各自隔离上下文",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "短标题，用于结果标识"},
                            "prompt": {"type": "string", "description": "自包含的调查任务与期望输出"}
                        },
                        "required": ["prompt"]
                    }
                }
            },
            "required": ["tasks"]
        })
    }

    fn permission(&self) -> Permission {
        Permission::Read
    }

    fn is_error_output(&self, output: &str) -> bool {
        output.starts_with("Error: 子智能体全部失败")
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let tasks = parse_tasks(args)?;
        let started = Instant::now();
        let titles: Vec<String> = tasks.iter().map(|t| log::excerpt(&t.title, 120)).collect();
        log::info(
            "subagent.start",
            json!({
                "tasks": tasks.len(),
                "titles": titles,
                "max_child_turns": ctx.config.max_turns.clamp(1, MAX_CHILD_TURNS),
            }),
        );

        let call = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let futs = tasks.clone().into_iter().enumerate().map(|(index, task)| {
            // Children have a completely different prompt prefix than the
            // parent: give each its own derived affinity scope so they do not
            // share (and evict) the parent's cached upstream channel.
            let provider = self
                .provider
                .scoped(&format!("sub{call}-{index}"))
                .unwrap_or_else(|| self.provider.clone());
            let child_registry = self.child_registry.clone();
            let permits = self.permits.clone();
            let ctx = ctx.clone();
            async move {
                let task_started = Instant::now();
                let _permit = match permits.acquire().await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return (
                            index,
                            task,
                            Err(anyhow!("子智能体并发调度器已关闭，请重试")),
                            task_started.elapsed().as_millis() as u64,
                            Vec::new(),
                        )
                    }
                };
                log::info(
                    "subagent.task.start",
                    json!({
                        "index": index,
                        "title": log::excerpt(&task.title, 120),
                        "prompt_chars": task.prompt.chars().count(),
                    }),
                );

                let mut child_config = (*ctx.config).clone();
                child_config.max_turns = child_config.max_turns.clamp(1, MAX_CHILD_TURNS);
                // Reuse the parent's discovered skill definitions (only the
                // per-child `loaded` set is independent); rediscovering from disk
                // for every subagent task is pure repeated I/O.
                let child_skills = Arc::new(crate::skills::Skills::from_items(
                    ctx.skills.list().to_vec(),
                    ctx.skills.is_enabled(),
                ));
                let child_ctx = ToolContext {
                    workdir: ctx.workdir.clone(),
                    config: Arc::new(child_config),
                    approver: ctx.approver.clone(),
                    session_allow: ctx.session_allow.clone(),
                    skills: child_skills,
                    calibration: ctx.calibration.clone(),
                };
                let child_config = child_ctx.config.clone();
                let agent = Agent::new_shared(provider, child_registry, child_ctx, child_config)
                    .with_log_scope(format!("subagent:{call}:{index}"));

                // Every child starts with only its own task; parent history,
                // notes and tool output never leak into its context. The trace
                // of tool calls is kept so the summary can say what was
                // inspected (the parent can re-read the paths if it needs to).
                let mut messages = vec![Message::user(task.prompt.clone())];
                let mut trace: Vec<String> = Vec::new();
                let mut ignore = |ev: AgentEvent| {
                    if let AgentEvent::ToolStart {
                        name, args_brief, ..
                    } = ev
                    {
                        let item = if args_brief.is_empty() {
                            name
                        } else {
                            format!("{name} {args_brief}")
                        };
                        if trace.len() < 8 && !trace.contains(&item) {
                            trace.push(item);
                        }
                    }
                };
                let res = agent.run(&mut messages, &mut ignore).await;
                let elapsed_ms = task_started.elapsed().as_millis() as u64;
                match &res {
                    Ok(stats) => log::info(
                        "subagent.task.end",
                        json!({
                            "index": index,
                            "title": log::excerpt(&task.title, 120),
                            "duration_ms": elapsed_ms,
                            "turns": stats.turns,
                            "tool_calls": stats.tool_calls,
                            "tokens": stats.usage.total_tokens(),
                            "interrupted": stats.interrupted,
                            "limit_reached": stats.limit_reached,
                            "answer_chars": stats.answer.chars().count(),
                        }),
                    ),
                    Err(err) => log::error_anyhow(
                        "subagent.task.error",
                        err,
                        json!({
                            "index": index,
                            "title": log::excerpt(&task.title, 120),
                            "duration_ms": elapsed_ms,
                        }),
                    ),
                }
                (index, task, res, elapsed_ms, trace)
            }
        });
        let results = join_all(futs).await;
        let ok = results
            .iter()
            .filter(|(_, _, res, _, _)| res.is_ok())
            .count();
        let failed = results.len() - ok;
        let output = format_results(&results, ctx.config.max_tool_output_bytes);
        let duration_ms = started.elapsed().as_millis() as u64;
        if failed == 0 {
            log::info(
                "subagent.end",
                json!({
                    "tasks": results.len(),
                    "ok": ok,
                    "failed": failed,
                    "duration_ms": duration_ms,
                }),
            );
        } else {
            log::warn(
                "subagent.end",
                json!({
                    "tasks": results.len(),
                    "ok": ok,
                    "failed": failed,
                    "duration_ms": duration_ms,
                }),
            );
        }
        Ok(output)
    }
}

fn parse_tasks(args: &Value) -> Result<Vec<Task>> {
    let list = args
        .get("tasks")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            anyhow!("参数 'tasks' 必须是数组，例如 {{\"tasks\":[{{\"title\":\"...\",\"prompt\":\"...\"}}]}}")
        })?;
    if list.is_empty() {
        return Err(anyhow!("tasks 不能为空，请提供 1-4 个独立的调查任务"));
    }
    if list.len() > MAX_TASKS {
        return Err(anyhow!(
            "tasks 最多 {MAX_TASKS} 项（收到 {} 项）；请合并或拆分为更聚焦的任务后分批调用",
            list.len()
        ));
    }
    let mut tasks = Vec::with_capacity(list.len());
    for (index, item) in list.iter().enumerate() {
        let prompt = item
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("tasks[{index}].prompt 必须是非空字符串"))?;
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(60)
                    .collect()
            })
            .unwrap_or_else(|| format!("任务 {}", index + 1));
        tasks.push(Task {
            title,
            prompt: prompt.to_string(),
        });
    }
    Ok(tasks)
}

/// `(index, task, outcome, elapsed_ms, tool_trace)` as produced by one run.
type TaskResult = (usize, Task, Result<RunStats>, u64, Vec<String>);

fn format_results(results: &[TaskResult], max_bytes: usize) -> String {
    struct Entry {
        head: String,
        body: String,
    }

    let total = results.len();
    let ok = results
        .iter()
        .filter(|(_, _, res, _, _)| res.is_ok())
        .count();
    let mut out = if ok == 0 {
        format!(
            "Error: 子智能体全部失败（{total} 项）：请检查失败原因后再决定是否重试或缩小任务。\n"
        )
    } else {
        format!("子智能体结果（成功 {ok}/{total}）：\n")
    };

    // Reserve exact header bytes so per-task answers share the remaining budget
    // fairly instead of the first task consuming everything before truncation.
    let mut entries: Vec<Entry> = Vec::with_capacity(total);
    let mut overhead = out.len();
    for (index, task, res, elapsed_ms, trace) in results {
        let mut head = format!("\n[{}] {}\n", index + 1, task.title);
        let body = match res {
            Ok(stats) => {
                let mut flags = Vec::new();
                if stats.limit_reached {
                    flags.push("达到轮次上限");
                }
                if stats.interrupted {
                    flags.push("已中断");
                }
                let suffix = if flags.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", flags.join(" / "))
                };
                head.push_str(&format!(
                    "（{} 轮 · {} 次工具调用 · {} tokens · {}ms{}）\n",
                    stats.turns,
                    stats.tool_calls,
                    stats.usage.total_tokens(),
                    elapsed_ms,
                    suffix
                ));
                if !trace.is_empty() {
                    head.push_str(&format!("涉及：{}\n", trace.join(" · ")));
                }
                let answer = stats.answer.trim();
                if answer.is_empty() {
                    "（子智能体未返回文本结论）".to_string()
                } else {
                    answer.to_string()
                }
            }
            Err(err) => format!("失败：{err:#}"),
        };
        overhead += head.len() + 1;
        entries.push(Entry { head, body });
    }
    let remaining = max_bytes.saturating_sub(overhead);
    let per_task = remaining.checked_div(total).unwrap_or(0);
    for entry in entries {
        out.push_str(&entry.head);
        out.push_str(&truncate_task_output(&entry.body, per_task));
        out.push('\n');
    }
    out
}

fn truncate_task_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = "\n... [子智能体输出已截断：请减少 tasks 或让任务更聚焦]";
    if max_bytes <= marker.len() {
        return String::new();
    }
    let keep = max_bytes - marker.len();
    let mut cut = keep.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{}", &text[..cut], marker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApprovalMode, Config};
    use crate::llm::{AssistantResponse, DeltaKind, FunctionCall, ToolCall, ToolSchema, Usage};
    use crate::tools::approval::AutoApprover;
    use crate::tools::register_builtin_tools;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    struct MockProvider {
        requests: Mutex<Vec<Vec<Message>>>,
        schemas: Mutex<Vec<Vec<String>>>,
        calls: AtomicUsize,
        barrier: Option<Arc<tokio::sync::Barrier>>,
        fail_marker: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for MockProvider {
        async fn chat(
            &self,
            messages: &[Message],
            tools: &[ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> Result<AssistantResponse> {
            let call_no = self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(messages.to_vec());
            self.schemas
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.name.clone()).collect());
            let task = messages
                .get(1)
                .and_then(|m| m.content.clone())
                .unwrap_or_default();
            if let Some(marker) = self.fail_marker {
                if task.contains(marker) {
                    return Err(anyhow!("mock provider failure for {task}"));
                }
            }
            if let Some(barrier) = &self.barrier {
                if messages.len() == 2 {
                    barrier.wait().await;
                }
            }
            if messages.len() == 2 {
                return Ok(AssistantResponse {
                    text: String::new(),
                    thinking: String::new(),
                    tool_calls: vec![ToolCall {
                        id: format!("call-{call_no}"),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: "read_file".into(),
                            arguments: json!({"path": "a.txt"}).to_string(),
                        },
                        parsed_args: Default::default(),
                    }],
                    usage: Usage::default(),
                    stop_reason: None,
                });
            }
            Ok(AssistantResponse {
                text: format!("结论：{task}"),
                thinking: String::new(),
                tool_calls: Vec::new(),
                usage: Usage::default(),
                stop_reason: None,
            })
        }

        async fn complete(&self, _messages: &[Message]) -> Result<String> {
            Ok("summary".into())
        }
    }

    fn setup() -> (tempfile::TempDir, ToolContext, Registry, Arc<MockProvider>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello from a\n").unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        let provider = Arc::new(MockProvider {
            requests: Mutex::new(Vec::new()),
            schemas: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            barrier: None,
            fail_marker: None,
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, provider.clone());
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        (dir, ctx, registry, provider)
    }

    #[tokio::test]
    async fn runs_tasks_in_isolated_read_only_contexts_and_prevents_recursion() {
        let (_dir, ctx, registry, provider) = setup();
        let (out, is_error) = registry
            .call(
                "subagent",
                &json!({
                    "tasks": [
                        {"title": "读取 a", "prompt": "请读取 a.txt 并总结"},
                        {"prompt": "再检查一次 a.txt"}
                    ]
                }),
                &ctx,
            )
            .await;
        assert!(!is_error, "{out}");
        assert!(out.contains("成功 2/2"), "{out}");
        assert!(out.contains("[1] 读取 a"), "{out}");
        assert!(out.contains("[2] 任务 2"), "{out}");
        assert!(out.contains("结论：请读取 a.txt 并总结"), "{out}");
        // Two tasks × (tool call turn + final answer turn) = 4 requests.
        assert_eq!(provider.calls.load(Ordering::SeqCst), 4);
        for schemas in provider.schemas.lock().unwrap().iter() {
            assert!(schemas.contains(&"read_file".to_string()), "{schemas:?}");
            assert!(!schemas.contains(&"subagent".to_string()), "{schemas:?}");
            assert!(!schemas.contains(&"write_file".to_string()), "{schemas:?}");
            assert!(!schemas.contains(&"edit_file".to_string()), "{schemas:?}");
            assert!(
                !schemas.contains(&"exec_command".to_string()),
                "{schemas:?}"
            );
        }
        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        for req in reqs.iter() {
            // Each child starts from system + its own task, never parent history.
            assert!(req.len() >= 2);
            assert_eq!(req[0].role, "system");
            assert!(req[0]
                .content
                .as_deref()
                .unwrap()
                .contains("只读研究子智能体"));
            assert!(req[0]
                .content
                .as_deref()
                .unwrap()
                .contains("可用工具：read_file, search, skill"));
            assert_eq!(req[1].role, "user");
        }
        assert_eq!(reqs.iter().filter(|req| req.len() == 2).count(), 2);
        assert!(reqs.iter().any(|req| req[1]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("请读取 a.txt 并总结")));
    }

    #[tokio::test]
    async fn runs_independent_tasks_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let provider = Arc::new(MockProvider {
            requests: Mutex::new(Vec::new()),
            schemas: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            barrier: Some(barrier),
            fail_marker: None,
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, provider);
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            registry.call(
                "subagent",
                &json!({
                    "tasks": [
                        {"title": "A", "prompt": "任务 A"},
                        {"title": "B", "prompt": "任务 B"}
                    ]
                }),
                &ctx,
            ),
        )
        .await
        .expect("tasks should reach the barrier concurrently, not run serially");
        assert!(!res.1, "{}", res.0);
        assert!(res.0.contains("成功 2/2"), "{}", res.0);
    }

    #[tokio::test]
    async fn rejects_invalid_tasks_with_actionable_errors() {
        let (_dir, ctx, registry, provider) = setup();
        let (out, is_error) = registry.call("subagent", &json!({"tasks": []}), &ctx).await;
        assert!(is_error);
        assert!(out.contains("Error:"), "{out}");
        assert!(out.contains("tasks 不能为空"), "{out}");

        let five: Vec<Value> = (0..5)
            .map(|i| json!({"prompt": format!("task {i}")}))
            .collect();
        let (out, is_error) = registry
            .call("subagent", &json!({"tasks": five}), &ctx)
            .await;
        assert!(is_error);
        assert!(out.contains("最多 4 项"), "{out}");

        let (out, is_error) = registry
            .call("subagent", &json!({"tasks": [{"title": "空"}]}), &ctx)
            .await;
        assert!(is_error);
        assert!(out.contains("tasks[0].prompt"), "{out}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn aggregates_partial_and_total_failures() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        let partial_provider = Arc::new(MockProvider {
            requests: Mutex::new(Vec::new()),
            schemas: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            barrier: None,
            fail_marker: Some("boom"),
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, partial_provider);
        let ctx = ToolContext::new(cfg.clone(), Arc::new(AutoApprover));
        let (out, is_error) = registry
            .call(
                "subagent",
                &json!({
                    "tasks": [
                        {"title": "ok", "prompt": "读取 a.txt"},
                        {"title": "bad", "prompt": "boom"}
                    ]
                }),
                &ctx,
            )
            .await;
        assert!(!is_error, "{out}");
        assert!(out.contains("成功 1/2"), "{out}");
        assert!(out.contains("失败："), "{out}");

        let fail_provider = Arc::new(MockProvider {
            requests: Mutex::new(Vec::new()),
            schemas: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            barrier: None,
            fail_marker: Some("boom"),
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, fail_provider);
        let (out, is_error) = registry
            .call(
                "subagent",
                &json!({"tasks": [{"title": "bad", "prompt": "boom"}]}),
                &ctx,
            )
            .await;
        assert!(is_error, "{out}");
        assert!(out.starts_with("Error: 子智能体全部失败"), "{out}");
    }

    #[tokio::test]
    async fn bounds_child_turns_and_reports_limit() {
        struct LoopProvider;
        #[async_trait::async_trait]
        impl LlmProvider for LoopProvider {
            async fn chat(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
            ) -> Result<AssistantResponse> {
                Ok(AssistantResponse {
                    text: "还在查".into(),
                    thinking: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "loop".into(),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: "read_file".into(),
                            arguments: json!({"path": "a.txt"}).to_string(),
                        },
                        parsed_args: Default::default(),
                    }],
                    usage: Usage::default(),
                    stop_reason: None,
                })
            }

            async fn complete(&self, _messages: &[Message]) -> Result<String> {
                Ok("summary".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_turns: 2,
            ..Default::default()
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, Arc::new(LoopProvider));
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let (out, _) = registry
            .call("subagent", &json!({"tasks": [{"prompt": "一直查"}]}), &ctx)
            .await;
        assert!(out.contains("达到轮次上限"), "{out}");
        assert!(out.contains("2 轮"), "{out}");
        // Traceability: the summary lists the paths/tools the child touched.
        assert!(out.contains("涉及：read_file path=a.txt"), "{out}");
    }

    #[tokio::test]
    async fn truncates_each_task_fairly_within_output_budget() {
        struct LongProvider;
        #[async_trait::async_trait]
        impl LlmProvider for LongProvider {
            async fn chat(
                &self,
                messages: &[Message],
                _tools: &[ToolSchema],
                _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
            ) -> Result<AssistantResponse> {
                let task = messages
                    .get(1)
                    .and_then(|m| m.content.as_deref())
                    .unwrap_or("");
                Ok(AssistantResponse {
                    text: format!("{task}:{}", "x".repeat(2000)),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    stop_reason: None,
                })
            }

            async fn complete(&self, _messages: &[Message]) -> Result<String> {
                Ok("summary".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_tool_output_bytes: 1200,
            ..Default::default()
        });
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        register(&mut registry, Arc::new(LongProvider));
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let (out, _) = registry
            .call(
                "subagent",
                &json!({"tasks": [{"prompt": "A"}, {"prompt": "B"}]}),
                &ctx,
            )
            .await;
        assert!(out.contains("成功 2/2"), "{out}");
        assert_eq!(
            out.matches("子智能体输出已截断").count(),
            2,
            "every task should get a fair share and a marker: {out}"
        );
        assert!(out.len() <= 1200, "output exceeds budget: {}", out.len());
    }

    #[test]
    fn schema_stays_compact() {
        let (_dir, _ctx, registry, _provider) = setup();
        let total: usize = registry
            .schemas()
            .iter()
            .map(|t| {
                t.name.len()
                    + t.description.len()
                    + serde_json::to_string(&t.parameters).unwrap().len()
            })
            .sum();
        assert!(registry.names().contains(&"subagent".to_string()));
        assert!(total < 4000, "tool schemas grew to {total} bytes");
    }
}
