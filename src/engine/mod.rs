pub mod context;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures::future::join_all;
use serde_json::{json, Value};

use crate::config::Config;
use crate::llm::{AssistantResponse, DeltaKind, LlmProvider, Message, ToolCall, Usage};
use crate::log;
use crate::tools::{args_brief, Registry, ToolContext};
use context::{ContextManager, ContextStats};

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    /// Model reasoning stream (display-only, never persisted in history).
    ThinkingDelta(String),
    /// `args_brief` is precomputed at emit time so streaming a large write
    /// payload never clones the whole argument object into the UI channel.
    /// `id` is the provider tool-call id, so concurrent read-only calls can be
    /// matched to their results even when several share the same tool name.
    ToolStart {
        id: String,
        name: String,
        args_brief: String,
    },
    ToolEnd {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    Notice(String),
    ContextStats(ContextStats),
}

#[derive(Debug, Clone, Default)]
pub struct RunStats {
    pub answer: String,
    pub turns: usize,
    pub tool_calls: usize,
    pub usage: Usage,
    pub interrupted: bool,
    /// Stopped because `max_turns` was exhausted before a final answer.
    pub limit_reached: bool,
}

/// Cheap-to-clone handle: provider/registry/config are all shared by `Arc`.
#[derive(Clone)]
pub struct Agent {
    pub provider: Arc<dyn LlmProvider>,
    pub registry: Arc<Registry>,
    pub tool_ctx: ToolContext,
    pub config: Arc<Config>,
    /// Static part of the system prompt (rules, tool names, project instruction
    /// files, user extra instructions), built once at construction. Rendering
    /// it per turn used to re-read every project instruction file from disk on
    /// each model round and rebuild the whole string; only the skill index is
    /// appended dynamically (it can be toggled or reloaded mid-session).
    base_prompt: Arc<String>,
    /// Cached `(skills_generation, system_tokens)` so context_stats does not
    /// rebuild the system prompt string on every stats emission.
    system_tokens_cache: Arc<std::sync::Mutex<Option<(u64, usize)>>>,
    /// Optional log scope (e.g. `subagent:0:1`) so concurrent child agents'
    /// records can be told apart in the single shared log file.
    log_scope: Option<String>,
}

impl Agent {
    pub fn new_shared(
        provider: Arc<dyn LlmProvider>,
        registry: Arc<Registry>,
        tool_ctx: ToolContext,
        config: Arc<Config>,
    ) -> Self {
        let base_prompt = Arc::new(render_base_prompt(&config, &registry));
        Self {
            provider,
            registry,
            tool_ctx,
            config,
            base_prompt,
            system_tokens_cache: Arc::new(std::sync::Mutex::new(None)),
            log_scope: None,
        }
    }

    /// Tags every log line this agent emits with `scope` (e.g. `subagent:0:1`).
    pub fn with_log_scope(mut self, scope: impl Into<String>) -> Self {
        self.log_scope = Some(scope.into());
        self
    }

    /// Adds the optional `scope` field to a log payload.
    fn tagged(&self, mut data: Value) -> Value {
        if let Some(scope) = &self.log_scope {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("scope".into(), Value::String(scope.clone()));
            }
        }
        data
    }

    fn calibration_key(&self) -> String {
        format!(
            "{}/{}",
            self.config.provider_name(),
            self.config.effective_model()
        )
    }

    /// Token estimate of the current system prompt, cached until the skill
    /// index generation changes (e.g. `/skills off`).
    fn cached_system_tokens(&self) -> usize {
        let gen = crate::skills::skills_generation();
        let mut guard = self
            .system_tokens_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_gen, tokens)) = *guard {
            if cached_gen == gen {
                return tokens;
            }
        }
        let tokens = Message::system(self.system_prompt()).approx_tokens();
        *guard = Some((gen, tokens));
        tokens
    }

    pub fn system_prompt(&self) -> String {
        match self.tool_ctx.skills.index_prompt() {
            Some(index) => {
                let mut s = String::with_capacity(self.base_prompt.len() + index.len() + 2);
                s.push_str(&self.base_prompt);
                s.push('\n');
                s.push_str(&index);
                s.push('\n');
                s
            }
            None => self.base_prompt.as_ref().clone(),
        }
    }

    /// Current context budget estimate (system prompt + tool schemas + messages),
    /// scaled by the calibration factor learned from reported `prompt_tokens`.
    pub fn context_stats(&self, messages: &[Message]) -> ContextStats {
        let factor = self.tool_ctx.calibration.factor(&self.calibration_key());
        let scale = |tokens: usize| (tokens as f64 * factor).round() as usize;
        let system_tokens = scale(self.cached_system_tokens());
        let tools_tokens = scale(self.registry.schema_tokens());
        let body = if messages.first().is_some_and(|m| m.role == "system") {
            &messages[1..]
        } else {
            messages
        };
        ContextStats {
            window: self.config.effective_context_window(),
            system_tokens,
            tools_tokens,
            message_tokens: scale(ContextManager::approx_tokens(body)),
            message_count: body.len(),
            compact: self.config.compact,
        }
    }

    /// Runs one user turn to completion (ReAct loop).
    pub async fn run(
        &self,
        messages: &mut Vec<Message>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> anyhow::Result<RunStats> {
        let started = Instant::now();
        log::info(
            "agent.run.start",
            json!({
                "provider": self.config.provider_name(),
                "model": self.config.effective_model(),
                "messages": messages.len(),
                "max_turns": self.config.max_turns,
            }),
        );
        let res = self.run_inner(messages, on_event).await;
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(stats) => {
                let data = json!({
                    "duration_ms": duration_ms,
                    "turns": stats.turns,
                    "tool_calls": stats.tool_calls,
                    "prompt_tokens": stats.usage.prompt_tokens,
                    "cached_tokens": stats.usage.cached_tokens,
                    "cache_hit_percent": stats.usage.cache_hit_percent(),
                    "completion_tokens": stats.usage.completion_tokens,
                    "interrupted": stats.interrupted,
                    "limit_reached": stats.limit_reached,
                    "answer_chars": stats.answer.chars().count(),
                });
                if stats.interrupted {
                    log::warn("agent.run.interrupted", data);
                } else {
                    log::info("agent.run.end", data);
                }
            }
            Err(err) => log::error_anyhow(
                "agent.run.error",
                err,
                json!({ "duration_ms": duration_ms }),
            ),
        }
        log::flush();
        res
    }

    async fn run_inner(
        &self,
        messages: &mut Vec<Message>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> anyhow::Result<RunStats> {
        repair_history(messages);
        let system = self.system_prompt();
        if messages.first().map(|m| m.role.as_str()) == Some("system") {
            messages[0] = Message::system(system);
        } else {
            messages.insert(0, Message::system(system));
        }

        let schemas = self.registry.schemas();
        // Every request also carries the tool schemas; count them so a small
        // `context_window` is not silently exceeded by fixed per-request cost.
        let tools_tokens = self.registry.schema_tokens();
        let window = self.config.effective_context_window();
        let mut stats = RunStats::default();
        // One-shot soft warning between the configured soft and hard ratios;
        // reset whenever compaction actually runs so a later growth can warn
        // again. Skipped entirely when automatic compaction is disabled.
        let compact_cfg = self.config.compact;
        let soft_threshold = compact_cfg.soft_tokens(window);
        let hard_threshold = compact_cfg.hard_tokens(window);
        let mut soft_warned = false;
        // (prompt_tokens, cached_tokens) of the previous request, for cache-drop attribution.
        let mut prev_cache: Option<(u64, u64)> = None;
        let cancel = tokio::signal::ctrl_c();

        tokio::pin!(cancel);
        for _turn in 0..self.config.max_turns {
            let scale = self.tool_ctx.calibration.factor(&self.calibration_key());
            let compact = ContextManager::with_settings(window, scale, self.config.compact);
            let tools_scaled = (tools_tokens as f64 * scale).round() as usize;
            match compact
                .compact(messages, self.provider.as_ref(), tools_scaled)
                .await
            {
                Ok(Some(report)) => {
                    log::info(
                        "context.compact",
                        json!({
                            "summarized": report.summarized,
                            "messages": messages.len(),
                            "note": report.note,
                        }),
                    );
                    if report.summarized {
                        // The summary dropped older tool results, including loaded
                        // skills; allow them to be loaded again.
                        self.tool_ctx.skills.reset_loaded();
                    }
                    on_event(AgentEvent::Notice(report.note));
                    soft_warned = false;
                }
                Ok(None) => {}
                Err(err) => {
                    log::error_anyhow("context.compact_error", &err, json!({}));
                    return Err(err);
                }
            }

            // Budget hints are appended to the *newest* message only, never to
            // the system prompt or old history, so the cached prefix survives.
            let remaining = self.config.max_turns.saturating_sub(stats.turns);
            if remaining == 1 {
                // Last chance to answer: without this the history can stop on a
                // tool result and the user never gets a closing summary. Still
                // tail-only, so the cached prefix is untouched.
                log::info(
                    "turn.final_note",
                    json!({ "max_turns": self.config.max_turns }),
                );
                append_tail_note(
                    messages,
                    "这是最后一轮：不要再调用工具，直接给出已完成、未完成与下一步的总结",
                );
            } else if remaining == 3 || (stats.turns == 0 && remaining > 0 && remaining < 3) {
                log::info(
                    "turn.budget_note",
                    json!({ "remaining": remaining, "max_turns": self.config.max_turns }),
                );
                append_tail_note(
                    messages,
                    &format!(
                        "本任务剩余 {remaining} 轮模型调用（max_turns={}）；若任务尚未完成，请优先完成关键步骤，并在最终回复中说明已完成、未完成与下一步",
                        self.config.max_turns
                    ),
                );
            }
            let approx = compact.scaled_tokens(messages) + tools_scaled;
            if self.config.compact.enabled
                && !soft_warned
                && approx > soft_threshold
                && approx <= hard_threshold
            {
                soft_warned = true;
                log::info(
                    "context.soft_warn",
                    json!({
                        "approx_tokens": approx,
                        "window": window,
                        "percent": approx * 100 / window.max(1),
                    }),
                );
                append_tail_note(
                    messages,
                    &format!(
                        "上下文已用约 {approx}/{window} tokens（{}%）；达到 {} 会先折叠旧工具输出，仍超则摘要早期对话。需要保留的细节请写入文件或最终回复",
                        approx * 100 / window.max(1),
                        context::format_ratio_percent(self.config.compact.hard_ratio),
                    ),
                );
            }

            let stats_now = self.context_stats(messages);
            let estimated_prompt = stats_now.used();
            on_event(AgentEvent::ContextStats(stats_now));

            let turn = stats.turns + 1;
            let llm_started = Instant::now();
            log::info(
                "llm.request",
                self.tagged(json!({
                    "turn": turn,
                    "provider": self.config.provider_name(),
                    "model": self.config.effective_model(),
                    "messages": messages.len(),
                    "tools": schemas.len(),
                    "estimated_prompt_tokens": estimated_prompt,
                })),
            );
            // Thinking travels as its own event channel (pi-style separate block):
            // it is shown to the user but never added to `messages`, so it can
            // never be returned to the model as text content on later turns.
            let mut delta_cb = |kind: DeltaKind, delta: &str| match kind {
                DeltaKind::Thinking => on_event(AgentEvent::ThinkingDelta(delta.to_string())),
                DeltaKind::Text => on_event(AgentEvent::TextDelta(delta.to_string())),
            };
            let chat_result = tokio::select! {
                r = self.provider.chat(messages, schemas, &mut delta_cb) => {
                    drop(delta_cb);
                    r
                }
                _ = &mut cancel => {
                    drop(delta_cb);
                    log::warn(
                        "llm.cancelled",
                        self.tagged(json!({
                            "turn": turn,
                            "duration_ms": llm_started.elapsed().as_millis() as u64,
                        })),
                    );
                    log::warn("turn.interrupted", self.tagged(json!({"stage": "llm"})));
                    on_event(AgentEvent::Notice("已中断当前请求".into()));
                    stats.interrupted = true;
                    return Ok(stats);
                }
            };
            let resp: AssistantResponse = match chat_result {
                Ok(resp) => resp,
                Err(err) => {
                    log::error_anyhow(
                        "llm.error",
                        &err,
                        self.tagged(json!({
                            "turn": turn,
                            "provider": self.config.provider_name(),
                            "model": self.config.effective_model(),
                            "duration_ms": llm_started.elapsed().as_millis() as u64,
                        })),
                    );
                    // Hand-off: leave an actionable note on the newest message so
                    // the next turn knows the request failed instead of silently
                    // losing the step. Marked transient, never persisted as user
                    // text (an interactive session stays open on error).
                    append_tail_note(
                        messages,
                        &format!(
                            "上一次模型请求失败（第 {turn} 轮）：{}。请基于已有历史继续；如要重试，直接说明要继续的步骤",
                            log::excerpt(&format!("{err:#}"), 240)
                        ),
                    );
                    return Err(err);
                }
            };
            let hit_percent = resp.usage.cache_hit_percent();
            let cal_key = self.calibration_key();
            let ratio = if estimated_prompt > 0 && resp.usage.prompt_tokens > 0 {
                resp.usage.prompt_tokens as f64 / estimated_prompt as f64
            } else {
                0.0
            };
            // Learn the estimate scale from the provider's reported usage so
            // the 65% / 80% thresholds track reality instead of the heuristic.
            let factor = self.tool_ctx.calibration.observe(
                &cal_key,
                estimated_prompt,
                resp.usage.prompt_tokens,
            );
            log::info(
                "llm.response",
                self.tagged(json!({
                    "turn": turn,
                    "duration_ms": llm_started.elapsed().as_millis() as u64,
                    "prompt_tokens": resp.usage.prompt_tokens,
                    "cached_tokens": resp.usage.cached_tokens,
                    "cache_hit_percent": hit_percent,
                    "completion_tokens": resp.usage.completion_tokens,
                    "estimated_prompt_tokens": estimated_prompt,
                    "estimate_ratio": (ratio * 100.0).round() / 100.0,
                    "calibration_factor": (factor * 100.0).round() / 100.0,
                    "reasoning_chars": resp.thinking.chars().count(),
                    "text_chars": resp.text.chars().count(),
                    "tool_calls": resp.tool_calls.len(),
                    "stop_reason": resp.stop_reason,
                })),
            );
            if ratio > 0.0 && !(0.75..=1.33).contains(&ratio) {
                log::warn(
                    "token.calibration",
                    self.tagged(json!({
                        "turn": turn,
                        "provider_model": cal_key,
                        "estimated_prompt_tokens": estimated_prompt,
                        "prompt_tokens": resp.usage.prompt_tokens,
                        "estimate_ratio": (ratio * 100.0).round() / 100.0,
                        "calibration_factor": (factor * 100.0).round() / 100.0,
                    })),
                );
            }
            // Cache-drop attribution: a hit that collapses between two turns with
            // a non-shrinking prompt means the cached prefix changed (compaction,
            // subagent scope switch, or an upstream channel change).
            if let Some((prev_prompt, prev_cached)) = prev_cache {
                let dropped = prev_cached > 0
                    && resp.usage.prompt_tokens > 0
                    && (resp.usage.cached_tokens == 0
                        || resp.usage.cached_tokens * 100 < prev_cached * 50);
                if dropped && resp.usage.prompt_tokens + 200 >= prev_prompt {
                    log::warn(
                        "llm.cache_drop",
                        self.tagged(json!({
                            "turn": turn,
                            "prev_cached_tokens": prev_cached,
                            "cached_tokens": resp.usage.cached_tokens,
                            "prompt_tokens": resp.usage.prompt_tokens,
                            "prev_prompt_tokens": prev_prompt,
                            "possible_cause": "prefix mutated, compaction, subagent scope switch or upstream channel change",
                        })),
                    );
                }
            }
            prev_cache = Some((resp.usage.prompt_tokens, resp.usage.cached_tokens));
            let truncated = resp.truncated();
            if truncated {
                log::warn(
                    "llm.truncated",
                    self.tagged(json!({
                        "turn": turn,
                        "stop_reason": resp.stop_reason,
                        "text_chars": resp.text.chars().count(),
                    })),
                );
                on_event(AgentEvent::Notice(
                    "模型输出达到 max_output_tokens 上限，本轮回答可能不完整；请分段完成或调大 max_output_tokens"
                        .into(),
                ));
            }
            stats.turns += 1;
            stats.usage.prompt_tokens += resp.usage.prompt_tokens;
            stats.usage.completion_tokens += resp.usage.completion_tokens;
            stats.usage.cached_tokens += resp.usage.cached_tokens;

            // Only `text` + `tool_calls` enter history; `resp.thinking` is display-only.
            let AssistantResponse {
                text,
                tool_calls: calls,
                stop_reason,
                ..
            } = resp;

            // Silent empty answer: a stop turn with neither text nor tool calls.
            // Surface it, then make one tool-less closing request so the user
            // does not get an empty screen with exit code 0.
            if calls.is_empty() && text.trim().is_empty() && !truncated {
                log::warn(
                    "llm.empty_response",
                    self.tagged(json!({
                        "turn": turn,
                        "stop_reason": stop_reason,
                        "provider": self.config.provider_name(),
                        "model": self.config.effective_model(),
                    })),
                );
                on_event(AgentEvent::Notice(
                    "模型本轮返回空内容（无文本、无工具调用）；正在尝试一次无工具收尾请求".into(),
                ));
                let mut closing = messages.clone();
                append_tail_note(
                    &mut closing,
                    "上一轮没有返回任何文本或工具调用。请直接基于现有历史给出结论、已完成与未完成事项；不要再调用工具",
                );
                let mut closing_cb = |kind: DeltaKind, delta: &str| match kind {
                    DeltaKind::Thinking => on_event(AgentEvent::ThinkingDelta(delta.to_string())),
                    DeltaKind::Text => on_event(AgentEvent::TextDelta(delta.to_string())),
                };
                let closing_result = tokio::select! {
                    r = self.provider.chat(&closing, &[], &mut closing_cb) => {
                        drop(closing_cb);
                        r
                    }
                    _ = &mut cancel => {
                        drop(closing_cb);
                        log::warn(
                            "llm.cancelled",
                            self.tagged(json!({"turn": turn, "stage": "empty_response_closing"})),
                        );
                        log::warn("turn.interrupted", self.tagged(json!({"stage": "llm"})));
                        on_event(AgentEvent::Notice("已中断当前请求".into()));
                        stats.interrupted = true;
                        return Ok(stats);
                    }
                };
                match closing_result {
                    Ok(retry) => {
                        stats.turns += 1;
                        stats.usage.prompt_tokens += retry.usage.prompt_tokens;
                        stats.usage.completion_tokens += retry.usage.completion_tokens;
                        stats.usage.cached_tokens += retry.usage.cached_tokens;
                        let closing_text = retry.text.trim().to_string();
                        if !closing_text.is_empty() {
                            log::info(
                                "llm.empty_response_recovered",
                                self.tagged(json!({
                                    "turn": turn,
                                    "chars": closing_text.chars().count(),
                                })),
                            );
                            messages.push(Message::assistant(closing_text.clone(), None));
                            stats.answer = closing_text;
                            on_event(AgentEvent::ContextStats(self.context_stats(messages)));
                            return Ok(stats);
                        }
                        log::warn(
                            "llm.empty_response_retry",
                            self.tagged(json!({ "turn": turn, "result": "empty" })),
                        );
                    }
                    Err(err) => {
                        log::error_anyhow(
                            "llm.empty_response_retry_error",
                            &err,
                            self.tagged(json!({ "turn": turn })),
                        );
                    }
                }
                let fallback = "模型未返回任何内容（空回答）；可重试、切换模型或检查 provider 配置"
                    .to_string();
                stats.answer = fallback.clone();
                on_event(AgentEvent::TextDelta(fallback.clone()));
                on_event(AgentEvent::Notice(fallback));
                return Ok(stats);
            }

            messages.push(Message::assistant(
                text.clone(),
                if calls.is_empty() {
                    None
                } else {
                    Some(calls.clone())
                },
            ));
            on_event(AgentEvent::ContextStats(self.context_stats(messages)));
            stats.answer = text;

            if calls.is_empty() {
                return Ok(stats);
            }

            let mut idx = 0usize;
            while idx < calls.len() {
                let call = &calls[idx];
                let args: Value = match serde_json::from_str(&call.function.arguments) {
                    Ok(v) => v,
                    Err(e) => {
                        let msg = format!(
                            "Error: 工具 '{}' 的参数不是合法 JSON（{e}）；请按该工具的 schema 重新生成 JSON 参数后再调用",
                            call.function.name
                        );
                        log::error(
                            "tool.error",
                            json!({
                                "id": call.id,
                                "name": call.function.name,
                                "stage": "parse_args",
                                "error": msg,
                            }),
                        );
                        on_event(AgentEvent::ToolEnd {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            output: msg.clone(),
                            is_error: true,
                        });
                        messages.push(Message::tool_result(&call.id, msg));
                        on_event(AgentEvent::ContextStats(self.context_stats(messages)));
                        idx += 1;
                        continue;
                    }
                };

                // Consecutive read-only calls (read_file / search / skill) have no
                // side effects and no approval step, so
                // run the whole run in parallel; the file tools offload their
                // blocking I/O to the blocking pool, which makes a batch of
                // independent reads genuinely concurrent instead of serialized.
                // Results are still appended in call order.
                if self.registry.is_read_only(&call.function.name) {
                    let mut batch: Vec<(&ToolCall, Value)> = vec![(call, args)];
                    let mut next = idx + 1;
                    while next < calls.len() {
                        let c = &calls[next];
                        if !self.registry.is_read_only(&c.function.name) {
                            break;
                        }
                        match serde_json::from_str::<Value>(&c.function.arguments) {
                            Ok(v) => {
                                batch.push((c, v));
                                next += 1;
                            }
                            // Malformed arguments: let the outer loop report the error in order.
                            Err(_) => break,
                        }
                    }
                    let scope = self.log_scope.as_deref();
                    for (c, a) in &batch {
                        let brief = args_brief(a);
                        log_tool_start_with_brief(&c.id, &c.function.name, &brief, a, scope);
                        on_event(AgentEvent::ToolStart {
                            id: c.id.clone(),
                            name: c.function.name.clone(),
                            args_brief: brief,
                        });
                    }
                    // Identical read-only calls in one batch (same tool name and
                    // canonical args) are executed once; every call id still gets
                    // the same result back. Worth it for a model that repeats
                    // itself: no duplicate reads, no duplicate context payload.
                    let mut seen: std::collections::HashMap<(String, String), usize> =
                        std::collections::HashMap::new();
                    let mut unique: Vec<(&ToolCall, &Value)> = Vec::with_capacity(batch.len());
                    let mut index_of: Vec<usize> = Vec::with_capacity(batch.len());
                    for (c, a) in batch.iter() {
                        let key = (c.function.name.clone(), a.to_string());
                        match seen.get(&key) {
                            Some(&u) => index_of.push(u),
                            None => {
                                let u = unique.len();
                                seen.insert(key, u);
                                unique.push((*c, a));
                                index_of.push(u);
                            }
                        }
                    }
                    let skipped = batch.len() - unique.len();
                    if skipped > 0 {
                        log::info(
                            "tool.dedup",
                            self.tagged(json!({
                                "calls": batch.len(),
                                "executed": unique.len(),
                                "skipped": skipped,
                            })),
                        );
                    }
                    let futs = unique.iter().map(|(c, a)| async move {
                        let started = Instant::now();
                        let res = self
                            .registry
                            .call(&c.function.name, a, &self.tool_ctx)
                            .await;
                        (res, started.elapsed().as_millis() as u64)
                    });
                    let mut results = tokio::select! {
                        r = join_all(futs) => r,
                        _ = &mut cancel => {
                            let msg = "Error: 用户中断了工具执行";
                            for (c, _) in &batch {
                                log::warn("tool.cancelled", json!({"id": c.id, "name": c.function.name}));
                                on_event(AgentEvent::ToolEnd {
                                    id: c.id.clone(),
                                    name: c.function.name.clone(),
                                    output: msg.to_string(),
                                    is_error: true,
                                });
                            }
                            for rest in &calls[idx..] {
                                messages.push(Message::tool_result(&rest.id, msg));
                            }
                            log::warn("turn.interrupted", json!({"stage": "tool_batch", "tool_calls": calls.len() - idx}));
                            on_event(AgentEvent::Notice("已中断当前任务".into()));
                            stats.interrupted = true;
                            return Ok(stats);
                        }
                    };
                    let mut remaining_uses = vec![0usize; results.len()];
                    for &u in &index_of {
                        remaining_uses[u] += 1;
                    }
                    for (bi, (c, _)) in batch.iter().enumerate() {
                        let u = index_of[bi];
                        let ((output, is_error), elapsed_ms) = &mut results[u];
                        remaining_uses[u] -= 1;
                        // Take ownership on the last consumer so a unique result is
                        // cloned at most once (for the UI event), not twice.
                        let owned = if remaining_uses[u] == 0 {
                            std::mem::take(output)
                        } else {
                            output.clone()
                        };
                        stats.tool_calls += 1;
                        log_tool_end(
                            &c.id,
                            &c.function.name,
                            &owned,
                            *is_error,
                            *elapsed_ms,
                            scope,
                        );
                        on_event(AgentEvent::ToolEnd {
                            id: c.id.clone(),
                            name: c.function.name.clone(),
                            output: owned.clone(),
                            is_error: *is_error,
                        });
                        messages.push(Message::tool_result(&c.id, owned));
                    }
                    on_event(AgentEvent::ContextStats(self.context_stats(messages)));
                    idx = next;
                    continue;
                }

                let brief = args_brief(&args);
                log_tool_start_with_brief(
                    &call.id,
                    &call.function.name,
                    &brief,
                    &args,
                    self.log_scope.as_deref(),
                );
                on_event(AgentEvent::ToolStart {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    args_brief: brief,
                });
                let tool_started = Instant::now();
                let result = tokio::select! {
                    r = self.registry.call(&call.function.name, &args, &self.tool_ctx) => r,
                    _ = &mut cancel => {
                        // The tool future is dropped here; `kill_on_drop` terminates child processes.
                        let msg = "Error: 用户中断了工具执行".to_string();
                        log::warn("tool.cancelled", json!({"id": call.id, "name": call.function.name}));
                        log::warn("turn.interrupted", json!({"stage": "tool", "id": call.id}));
                        on_event(AgentEvent::ToolEnd {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            output: msg.clone(),
                            is_error: true,
                        });
                        messages.push(Message::tool_result(&call.id, msg));
                        for rest in &calls[idx + 1..] {
                            messages.push(Message::tool_result(&rest.id, "Error: 用户中断了工具执行"));
                        }
                        on_event(AgentEvent::Notice("已中断当前任务".into()));
                        stats.interrupted = true;
                        return Ok(stats);
                    }
                };
                let (output, is_error) = result;
                let elapsed_ms = tool_started.elapsed().as_millis() as u64;
                stats.tool_calls += 1;
                log_tool_end(
                    &call.id,
                    &call.function.name,
                    &output,
                    is_error,
                    elapsed_ms,
                    self.log_scope.as_deref(),
                );
                on_event(AgentEvent::ToolEnd {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    output: output.clone(),
                    is_error,
                });
                messages.push(Message::tool_result(&call.id, output));
                on_event(AgentEvent::ContextStats(self.context_stats(messages)));
                idx += 1;
            }
        }
        log::warn(
            "turn.limit_reached",
            self.tagged(json!({
                "max_turns": self.config.max_turns,
                "tool_calls": stats.tool_calls,
            })),
        );
        // The loop may end on a tool result or a tool-only turn, leaving no
        // final text. Ask for a hand-off summary through `complete` (the same
        // non-streaming path context summarization uses) so the user gets a
        // closing statement instead of only a budget notice.
        match self.limit_handoff(messages).await {
            Some(summary) => {
                messages.push(Message::assistant(summary.clone(), None));
                stats.answer = summary.clone();
                on_event(AgentEvent::TextDelta(summary));
                log::info(
                    "turn.handoff",
                    self.tagged(json!({
                        "max_turns": self.config.max_turns,
                        "chars": stats.answer.chars().count(),
                    })),
                );
                on_event(AgentEvent::Notice(format!(
                    "已达到最大推理轮次 {}（已生成交接总结）；可增大 max_turns 或继续补充指令",
                    self.config.max_turns
                )));
            }
            None => {
                on_event(AgentEvent::Notice(format!(
                    "已达到最大推理轮次 {}，任务可能未完成；可增大 max_turns 或继续补充指令",
                    self.config.max_turns
                )));
            }
        }
        stats.limit_reached = true;
        Ok(stats)
    }

    /// One tool-less hand-off summary for a turn budget that ran out. Input is
    /// bounded (recent messages up to a character budget, long tool results
    /// capped) so the closing request never overflows the window itself.
    async fn limit_handoff(&self, messages: &[Message]) -> Option<String> {
        const BUDGET_CHARS: usize = 16_000;
        const TOOL_CAP: usize = 1_200;
        let mut input = vec![Message::system(HANDOFF_INSTRUCTION)];
        let mut tail: Vec<Message> = Vec::new();
        let mut budget = BUDGET_CHARS;
        for msg in messages.iter().rev() {
            if msg.role == "system" {
                continue;
            }
            let len = msg
                .content
                .as_deref()
                .map(|c| c.chars().count())
                .unwrap_or(0);
            if !tail.is_empty() && len > budget {
                break;
            }
            let mut copy = msg.clone();
            if copy.role == "tool" {
                if let Some(text) = copy.content.as_mut() {
                    if text.chars().count() > TOOL_CAP {
                        let head: String = text.chars().take(TOOL_CAP).collect();
                        *text = format!("{head}\n… [交接输入已截断]");
                    }
                }
            }
            budget = budget.saturating_sub(len);
            tail.push(copy);
            if budget == 0 {
                break;
            }
        }
        if tail.is_empty() {
            return None;
        }
        tail.reverse();
        input.extend(tail);
        match self.provider.complete(&input).await {
            Ok(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Ok(_) => {
                log::warn("turn.handoff_empty", self.tagged(json!({})));
                None
            }
            Err(err) => {
                log::error_anyhow("turn.handoff_error", &err, self.tagged(json!({})));
                None
            }
        }
    }
}

const HANDOFF_INSTRUCTION: &str =
    "请用简体中文为这个未完成的任务写一段交接总结，直接输出正文，不要续写对话。\
格式：\n\
已完成：\n- …\n\
未完成与下一步：\n- …\n\
涉及文件与命令：\n- …\n\
关键发现或风险：\n- …\n\
要求：只陈述对话与工具结果中确实出现过的事实，保留具体路径、命令与错误；不要编造未做过的操作。";

/// Logs a tool call before execution; full arguments are only serialized when
/// debug logging is enabled.
fn log_tool_start_with_brief(id: &str, name: &str, brief: &str, args: &Value, scope: Option<&str>) {
    let mut data = json!({"id": id, "name": name, "args_brief": brief});
    if let Some(scope) = scope {
        data["scope"] = Value::String(scope.to_string());
    }
    log::info("tool.start", data);
    if log::is_enabled(log::Level::Debug) {
        let mut data =
            json!({"id": id, "name": name, "args": log::excerpt(&args.to_string(), 1000)});
        if let Some(scope) = scope {
            data["scope"] = Value::String(scope.to_string());
        }
        log::debug("tool.args", data);
    }
}

/// Logs the tool outcome; errors are additionally recorded at error level with
/// a bounded excerpt of the message returned to the model.
fn log_tool_end(
    id: &str,
    name: &str,
    output: &str,
    is_error: bool,
    duration_ms: u64,
    scope: Option<&str>,
) {
    let mut data = json!({
        "id": id,
        "name": name,
        "is_error": is_error,
        "duration_ms": duration_ms,
        "output_bytes": output.len(),
    });
    if let Some(scope) = scope {
        data["scope"] = Value::String(scope.to_string());
    }
    log::info("tool.end", data);
    if is_error {
        let mut data = json!({
            "id": id,
            "name": name,
            "duration_ms": duration_ms,
            "error": log::excerpt(output, 2000),
        });
        if let Some(scope) = scope {
            data["scope"] = Value::String(scope.to_string());
        }
        log::error("tool.error", data);
    }
}

/// Static part of the system prompt. Kept short and directive: it tells the
/// model *how to work* (verify before editing, batch independent reads, follow
/// a loaded skill) rather than restating what tool schemas already say.
/// One-shot environment snapshot embedded in the system prompt. Date and git
/// branch are read once at Agent construction: a prompt whose prefix changes
/// every turn would invalidate the provider's prompt cache, so changes show up
/// only after a restart (new session / new process).
fn env_snapshot(workdir: &Path) -> String {
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let branch = git_branch(workdir).unwrap_or_else(|| "无（非 git 仓库）".into());
    format!("日期：{date} · git 分支：{branch}")
}

/// Reads the current branch straight from `.git/HEAD` without spawning git,
/// walking up from `workdir` so nested project directories are covered.
/// Handles regular repos, worktrees/submodules (`.git` file with `gitdir:`)
/// and detached HEAD.
fn git_branch(workdir: &Path) -> Option<String> {
    for dir in workdir.ancestors() {
        let dot_git = dir.join(".git");
        if !dot_git.exists() {
            continue;
        }
        let git_dir = if dot_git.is_dir() {
            dot_git
        } else {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text.trim().strip_prefix("gitdir:")?.trim();
            let p = Path::new(target);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                dir.join(p)
            }
        };
        let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
        let head = head.trim();
        if let Some(reference) = head.strip_prefix("ref:") {
            let reference = reference.trim();
            let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            return Some(name.to_string());
        }
        if !head.is_empty() {
            return Some(format!(
                "detached@{}",
                head.chars().take(7).collect::<String>()
            ));
        }
        return Some("未知".into());
    }
    None
}

/// Appends a one-line hint to the newest message (when it is a user turn or a
/// tool result) so it does not rewrite any earlier cached prefix. Falls back to
/// pushing a user message if the tail is an assistant message. Hints are
/// marked transient so they are stripped before persistence (see
/// [`crate::llm::TRANSIENT_NOTE_MARKER`]).
pub(crate) fn append_tail_note(messages: &mut Vec<Message>, note: &str) {
    if let Some(last) = messages.last_mut() {
        if last.role == "user" || last.role == "tool" {
            last.content
                .get_or_insert_with(String::new)
                .push_str(&format!("{}{note}", crate::llm::TRANSIENT_NOTE_MARKER));
            last.invalidate_tokens();
            return;
        }
    }
    messages.push(Message::user(format!(
        "{}{note}",
        crate::llm::TRANSIENT_NOTE_MARKER
    )));
}

fn render_base_prompt(config: &Config, registry: &Registry) -> String {
    let tools = registry.names().join(", ");
    let shell = std::env::var("SHELL")
        .ok()
        .and_then(|s| {
            Path::new(&s)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "sh".to_string());
    let snapshot = env_snapshot(&config.workdir);
    let read_only_only = !registry
        .names()
        .iter()
        .any(|n| matches!(n.as_str(), "write_file" | "edit_file" | "exec_command"));
    let mut s = if read_only_only {
        format!(
            "你是 lac 派出的只读研究子智能体。\n\
             工作目录：{}\n\
             环境：{} · shell: {shell}\n\
             {snapshot}\n\
             工作规则：\n\
             - 只做调查与阅读：不修改文件、不执行命令、不派生子智能体；可用工具已被限定为只读子集。\n\
             - 先查证再回答：用 search 定位（mode=files 列文件，默认按正则搜内容），用 read_file 读够上下文（大文件用 offset / limit 分页），不要臆测文件内容。\n\
             - 相互独立的只读调用（多个 read_file / search 等）放在同一轮并行发出，减少往返。\n\
             - 任务匹配技能索引时先用 skill 工具加载正文并遵循；当前任务要求优先于技能。\n\
             - 工具输出可能被截断或分页，按提示继续读取；没看到的内容不要当作已知。\n\
             - 完成后只输出简洁结论（默认简体中文）：结论、关键证据（文件:行号）、风险或未决问题；不要重复大段原文或罗列工具日志。\n\
             \n可用工具：{tools}\n",
            config.workdir.display(),
            std::env::consts::OS,
        )
    } else {
        format!(
            "你是 lac，一个在本机终端直接读写代码的编码助手。\n\
             工作目录：{}\n\
             环境：{} · shell: {shell}\n\
             {snapshot}\n\
             工作规则：\n\
             - 先查证再动手：用 search 定位（mode=files 列文件，默认按正则搜内容），用 read_file 读够上下文（大文件用 offset / limit 分页），不要臆测文件内容。\n\
             - 修改用 edit_file 精确替换（old_string 需与文件内容逐字符一致，含缩进）；只有新建或整体重写才用 write_file。\n\
             - 相互独立的只读调用（多个 read_file / search 等）放在同一轮并行发出，减少往返。\n\
             - 多模块、多方案等独立调研可调用 subagent 并行隔离调查，只回传结论，避免原始输出撑满主上下文。\n\
             - 任务匹配技能索引时先用 skill 工具加载正文并遵循；用户当前要求优先于技能，技能优先于这些通用规则。\n\
             - 写操作与命令需要用户审批；被拒绝时说明原因并给出可手动执行的方案，不要重复同一被拒操作。\n\
             - 工具输出可能被截断或分页，按提示继续读取；没看到的内容不要当作已知。\n\
             - 回答简洁清晰，默认使用简体中文；只陈述实际做过和看到的结果。\n\
             - 结束时用几句话说明：改了什么、如何验证、还有什么未解决。\n\
             \n可用工具：{tools}\n",
            config.workdir.display(),
            std::env::consts::OS,
        )
    };
    let mut remaining = config.instructions_total_max_chars;
    let per_file = config.instructions_max_chars;
    for path in &config.project_instructions {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let total = text.chars().count();
        if per_file == 0 || remaining == 0 {
            // Never drop the file silently: tell the model it exists and how
            // to read it, without paying its token cost up front.
            s.push_str(&format!(
                "\n--- 项目指令 ({}) ---\n[未注入：超出项目指令字符预算（单文件上限 {per_file}，合计上限 {}），本文件共 {total} 字符；需要时用 read_file 分段读取]\n--- 项目指令结束 ---\n",
                path.display(),
                config.instructions_total_max_chars
            ));
            log::warn(
                "instructions.truncated",
                json!({
                    "path": path.display().to_string(),
                    "chars": total,
                    "injected": 0,
                    "reason": "budget",
                }),
            );
            continue;
        }
        let cap = per_file.min(remaining);
        if total <= cap {
            s.push_str(&format!(
                "\n--- 项目指令 ({}) ---\n{}\n--- 项目指令结束 ---\n",
                path.display(),
                text
            ));
            remaining -= total;
            continue;
        }
        // Keep the head and the tail: rules usually live at the top, quick
        // references at the bottom. The marker tells the model where the rest is.
        let (head, tail) = cap_instruction(&text, cap);
        let head_chars = head.chars().count();
        let tail_chars = tail.chars().count();
        s.push_str(&format!(
            "\n--- 项目指令 ({}) ---\n{head}\n... [项目指令已截断：原文 {total} 字符，此处保留前 {head_chars} 与后 {tail_chars} 字符；完整内容见该文件，需要时用 read_file 分段读取] ...\n{tail}\n--- 项目指令结束 ---\n",
            path.display()
        ));
        remaining = remaining.saturating_sub(cap);
        log::warn(
            "instructions.truncated",
            json!({
                "path": path.display().to_string(),
                "chars": total,
                "injected": cap,
                "head_chars": head_chars,
                "tail_chars": tail_chars,
            }),
        );
    }
    if let Some(extra) = &config.system_prompt {
        s.push_str(&format!("\n--- 用户附加指令 ---\n{extra}\n"));
    }
    s
}

/// Split an over-budget instruction file into a head (2/3) and tail (1/3)
/// holding at most `cap` characters in total.
fn cap_instruction(text: &str, cap: usize) -> (String, String) {
    let tail_chars = cap / 3;
    let head_chars = cap - tail_chars;
    let total = text.chars().count();
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = if tail_chars == 0 {
        String::new()
    } else {
        text.chars()
            .skip(total.saturating_sub(tail_chars))
            .collect()
    };
    (head, tail)
}

/// Make the history acceptable to strict chat APIs after crashes/interrupts:
/// every assistant `tool_calls` entry gets a matching tool result, and orphan
/// tool results (without a preceding call) are dropped.
pub fn repair_history(messages: &mut Vec<Message>) {
    // Fast path: a well-formed history (the common case) is left untouched,
    // avoiding a deep clone of the whole conversation on every turn.
    if history_is_valid(messages) {
        return;
    }
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let msg = &messages[i];
        match msg.role.as_str() {
            "tool" => {
                // Orphan tool result.
                i += 1;
            }
            "assistant" if msg.tool_calls.is_some() => {
                let calls = msg.tool_calls.clone().unwrap_or_default();
                if calls.is_empty() {
                    let mut fixed = msg.clone();
                    fixed.tool_calls = None;
                    out.push(fixed);
                    i += 1;
                    continue;
                }
                out.push(msg.clone());
                let mut j = i + 1;
                let mut results: Vec<Message> = Vec::new();
                while j < messages.len() && messages[j].role == "tool" {
                    results.push(messages[j].clone());
                    j += 1;
                }
                for call in &calls {
                    match results
                        .iter()
                        .find(|r| r.tool_call_id.as_deref() == Some(call.id.as_str()))
                    {
                        Some(r) => out.push(r.clone()),
                        None => out.push(Message::tool_result(
                            &call.id,
                            "Error: 工具调用被中断，未返回结果，请重新调用",
                        )),
                    }
                }
                // Leftover tool results that match no call are dropped with `results`.
                i = j;
            }
            _ => {
                out.push(msg.clone());
                i += 1;
            }
        }
    }
    *messages = out;
}

/// True when `repair_history` would be a no-op: no orphan tool results, and
/// every assistant `tool_calls` block is followed by exactly its tool results
/// in call order.
fn history_is_valid(messages: &[Message]) -> bool {
    let mut i = 0;
    while i < messages.len() {
        let msg = &messages[i];
        match msg.role.as_str() {
            "tool" => return false,
            "assistant" => match &msg.tool_calls {
                None => i += 1,
                Some(calls) if calls.is_empty() => return false,
                Some(calls) => {
                    let mut j = i + 1;
                    for call in calls {
                        match messages.get(j) {
                            Some(r)
                                if r.role == "tool"
                                    && r.tool_call_id.as_deref() == Some(call.id.as_str()) =>
                            {
                                j += 1;
                            }
                            _ => return false,
                        }
                    }
                    if messages.get(j).is_some_and(|m| m.role == "tool") {
                        return false;
                    }
                    i = j;
                }
            },
            _ => i += 1,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: "{}".into(),
            },
            parsed_args: Default::default(),
        }
    }

    #[test]
    fn repair_keeps_valid_history_unchanged() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("hi"),
            Message::assistant("", Some(vec![call("a", "read_file")])),
            Message::tool_result("a", "ok"),
            Message::assistant("done", None),
        ];
        let before = msgs.clone();
        repair_history(&mut msgs);
        assert_eq!(msgs.len(), before.len());
        for (m, b) in msgs.iter().zip(before.iter()) {
            assert_eq!(m.role, b.role);
            assert_eq!(m.content, b.content);
            assert_eq!(m.tool_call_id, b.tool_call_id);
        }
    }

    #[test]
    fn repair_adds_missing_tool_results() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("do it"),
            Message::assistant("", Some(vec![call("a", "read_file"), call("b", "search")])),
            Message::tool_result("a", "ok"),
            Message::user("next"),
        ];
        repair_history(&mut msgs);
        assert_eq!(msgs.len(), 6);
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("a"));
        assert_eq!(msgs[4].tool_call_id.as_deref(), Some("b"));
        assert!(msgs[4].content.as_deref().unwrap().contains("未返回结果"));
        assert_eq!(msgs[5].role, "user");
    }

    #[test]
    fn repair_drops_orphan_tool_results() {
        let mut msgs = vec![
            Message::user("hi"),
            Message::tool_result("ghost", "stale"),
            Message::assistant("answer", None),
        ];
        repair_history(&mut msgs);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "assistant");
    }

    #[test]
    fn repair_keeps_parallel_tool_results_in_call_order() {
        let mut msgs = vec![
            Message::user("hi"),
            Message::assistant("", Some(vec![call("x", "a"), call("y", "b")])),
            Message::tool_result("y", "from y"),
            Message::tool_result("x", "from x"),
            Message::tool_result("z", "orphan"),
        ];
        repair_history(&mut msgs);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("x"));
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("y"));
    }

    #[test]
    fn system_prompt_includes_date_and_git_branch_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        let prompt = render_base_prompt(
            &Config {
                workdir: dir.path().to_path_buf(),
                ..Default::default()
            },
            &{
                let mut r = Registry::new();
                crate::tools::register_builtin_tools(&mut r);
                r
            },
        );
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(prompt.contains(&format!("日期：{today}")), "{prompt}");
        assert!(prompt.contains("git 分支：feature-x"), "{prompt}");
        // Detached HEAD and non-repo directories degrade gracefully.
        std::fs::write(dir.path().join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(dir.path()).as_deref(), Some("detached@0123456"));
        let plain = tempfile::tempdir().unwrap();
        assert!(git_branch(plain.path()).is_none());
    }

    #[test]
    fn read_only_prompt_identifies_research_subagent_and_omits_write_tools() {
        let dir = tempfile::tempdir().unwrap();
        let mut full = Registry::new();
        crate::tools::register_builtin_tools(&mut full);
        let subset = full.read_only_subset();
        let prompt = render_base_prompt(
            &Config {
                workdir: dir.path().to_path_buf(),
                ..Default::default()
            },
            &subset,
        );
        assert!(prompt.contains("只读研究子智能体"), "{prompt}");
        assert!(
            prompt.contains("可用工具：read_file, search, skill"),
            "{prompt}"
        );
        assert!(!prompt.contains("write_file"), "{prompt}");
        assert!(!prompt.contains("edit_file"), "{prompt}");
        assert!(!prompt.contains("exec_command"), "{prompt}");
    }

    #[test]
    fn tail_note_appends_without_touching_earlier_messages() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("do it"),
            Message::assistant("", None),
        ];
        append_tail_note(&mut msgs, "A");
        assert_eq!(msgs.len(), 4);
        assert!(msgs[3].content.as_deref().unwrap().contains("[系统提示] A"));
        // Appending to a trailing tool result keeps the message count stable.
        msgs.push(Message::tool_result("c1", "result"));
        append_tail_note(&mut msgs, "B");
        assert_eq!(msgs.len(), 5);
        assert!(msgs[1].content.as_deref().unwrap() == "do it");
        assert!(msgs[4]
            .content
            .as_deref()
            .unwrap()
            .ends_with("[系统提示] B"));
    }

    struct RecordingProvider {
        requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmProvider for RecordingProvider {
        async fn chat(
            &self,
            messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            self.requests.lock().unwrap().push(messages.to_vec());
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                on_delta(DeltaKind::Thinking, "SECRET_THOUGHT");
                Ok(AssistantResponse {
                    text: String::new(),
                    thinking: "SECRET_THOUGHT".into(),
                    tool_calls: vec![tool_call(
                        "c1",
                        "read_file",
                        serde_json::json!({"path": "a.txt"}),
                    )],
                    usage: Usage::default(),
                    stop_reason: None,
                })
            } else {
                Ok(AssistantResponse {
                    text: "done".into(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    stop_reason: None,
                })
            }
        }

        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok("summary".into())
        }
    }

    async fn run_recording(
        workdir: &std::path::Path,
        max_turns: usize,
        window: usize,
    ) -> Vec<Vec<Message>> {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = RecordingProvider {
            requests: requests.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            workdir,
            Box::new(provider),
            Config {
                max_turns,
                context_window: Some(window),
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        let mut on_event = |_ev: AgentEvent| {};
        agent.run(&mut messages, &mut on_event).await.unwrap();
        let out = requests.lock().unwrap().clone();
        out
    }

    #[tokio::test]
    async fn run_emits_live_context_stats_as_history_grows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let provider = RecordingProvider {
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                context_window: Some(50_000),
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        let mut stats = Vec::new();
        agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::ContextStats(s) = ev {
                    stats.push(s);
                }
            })
            .await
            .unwrap();
        assert!(
            stats.len() >= 4,
            "expected context snapshots, got {}",
            stats.len()
        );
        assert!(stats.iter().all(|s| s.window == 50_000));
        assert!(stats.last().unwrap().used() > stats[0].used());
        assert!(stats.last().unwrap().message_count >= 3);
    }

    #[tokio::test]
    async fn turn_budget_note_is_appended_to_tail_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let reqs = run_recording(dir.path(), 3, 128_000).await;
        // With max_turns=3 the very first request already carries the hint.
        let first = &reqs[0];
        assert_eq!(first[0].role, "system");
        assert!(!first[0].content.as_deref().unwrap().contains("[系统提示]"));
        let user = first.last().unwrap();
        assert_eq!(user.role, "user");
        let text = user.content.as_deref().unwrap();
        assert!(text.contains("[系统提示] 本任务剩余 3 轮"), "{text}");
        // The original prompt text is still there, only extended at the tail.
        assert!(text.starts_with("hi\n\n\u{2063}[系统提示]"), "{text}");
    }

    #[tokio::test]
    async fn last_turn_note_forbids_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let reqs = run_recording(dir.path(), 2, 128_000).await;
        assert_eq!(reqs.len(), 2);
        let tail = reqs[1].last().unwrap().content.as_deref().unwrap();
        assert!(tail.contains("[系统提示] 这是最后一轮"), "{tail}");
        assert!(!reqs[1][0].content.as_deref().unwrap().contains("最后一轮"));
    }

    struct TruncatingProvider;

    #[async_trait::async_trait]
    impl LlmProvider for TruncatingProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            Ok(AssistantResponse {
                text: "partial".into(),
                thinking: String::new(),
                tool_calls: Vec::new(),
                usage: Usage::default(),
                stop_reason: Some("length".into()),
            })
        }
        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn malformed_tool_args_error_names_the_tool() {
        struct BadArgsProvider(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl LlmProvider for BadArgsProvider {
            async fn chat(
                &self,
                _messages: &[Message],
                _tools: &[crate::llm::ToolSchema],
                _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
            ) -> anyhow::Result<AssistantResponse> {
                let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    Ok(AssistantResponse {
                        text: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "bad".into(),
                            call_type: "function".into(),
                            function: FunctionCall {
                                name: "read_file".into(),
                                arguments: "{not json".into(),
                            },
                            parsed_args: Default::default(),
                        }],
                        usage: Usage::default(),
                        stop_reason: None,
                    })
                } else {
                    Ok(AssistantResponse {
                        text: "done".into(),
                        thinking: String::new(),
                        tool_calls: Vec::new(),
                        usage: Usage::default(),
                        stop_reason: None,
                    })
                }
            }
            async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let agent = test_agent(
            dir.path(),
            Box::new(BadArgsProvider(std::sync::atomic::AtomicUsize::new(0))),
            Config {
                max_turns: 4,
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        agent.run(&mut messages, &mut |_| {}).await.unwrap();
        let tool_msg = messages.iter().find(|m| m.role == "tool").unwrap();
        let text = tool_msg.content.as_deref().unwrap();
        assert!(text.contains("read_file"), "{text}");
        assert!(text.contains("schema"), "{text}");
    }

    #[tokio::test]
    async fn truncated_response_emits_actionable_notice() {
        let dir = tempfile::tempdir().unwrap();
        let agent = test_agent(dir.path(), Box::new(TruncatingProvider), Config::default());
        let mut messages = vec![Message::user("hi")];
        let mut notices = Vec::new();
        agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::Notice(n) = ev {
                    notices.push(n);
                }
            })
            .await
            .unwrap();
        assert!(
            notices.iter().any(|n| n.contains("max_output_tokens")),
            "{notices:?}"
        );
    }

    #[tokio::test]
    async fn thinking_is_display_only_and_never_sent_back_as_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = RecordingProvider {
            requests: requests.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                max_turns: 24,
                context_window: Some(128_000),
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        let mut seen = Vec::new();
        agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::ThinkingDelta(t) = ev {
                    seen.push(t);
                }
            })
            .await
            .unwrap();
        // The reasoning was still streamed to the UI channel...
        assert_eq!(seen, vec!["SECRET_THOUGHT".to_string()]);
        // ...but never enters history or any request sent to the model.
        assert!(messages.iter().all(|m| !m
            .content
            .as_deref()
            .unwrap_or("")
            .contains("SECRET_THOUGHT")));
        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2);
        for req in &reqs {
            let dumped = serde_json::to_string(req).unwrap();
            assert!(!dumped.contains("SECRET_THOUGHT"), "{dumped}");
        }
        assert_eq!(messages.last().unwrap().content.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn soft_context_warning_is_added_once_to_latest_tool_result() {
        let dir = tempfile::tempdir().unwrap();
        let content: String = (1..=200)
            .map(|i| format!("line {i:03} abcdefghij\n"))
            .collect();
        std::fs::write(dir.path().join("a.txt"), content).unwrap();
        // Measure the second-request size without any warning first.
        let base_reqs = run_recording(dir.path(), 24, 128_000).await;
        let mut registry = Registry::new();
        crate::tools::register_builtin_tools(&mut registry);
        let approx = ContextManager::approx_tokens(&base_reqs[1]) + registry.schema_tokens();
        // 72% of the window: above the 65% soft threshold, below the 80% hard one.
        let window = (approx * 100 / 72).max(1);
        let reqs = run_recording(dir.path(), 24, window).await;
        assert_eq!(reqs.len(), 2, "no summary/compaction request expected");
        assert_eq!(
            reqs[1].len(),
            base_reqs[1].len(),
            "hint must extend, not push"
        );
        let tail = reqs[1].last().unwrap();
        assert_eq!(tail.role, "tool");
        let tail_text = tail.content.as_deref().unwrap();
        assert_eq!(
            tail_text.matches("[系统提示] 上下文已用约").count(),
            1,
            "{tail_text}"
        );
        // System prompt and earlier messages stay byte-identical (cached prefix).
        assert_eq!(reqs[1][0].content, base_reqs[1][0].content);
        for i in 1..reqs[1].len() - 1 {
            assert_eq!(reqs[1][i].content, base_reqs[1][i].content);
        }
        assert!(reqs[0]
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .starts_with("hi"));
    }

    #[tokio::test]
    async fn disabled_compact_keeps_history_untouched_and_skips_soft_warning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x".repeat(40_000)).unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = RecordingProvider {
            requests: requests.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                context_window: Some(2_000),
                max_turns: 4,
                compact: crate::config::CompactConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        let mut notices = Vec::new();
        agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::Notice(n) = ev {
                    notices.push(n);
                }
            })
            .await
            .unwrap();
        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "no summary request when compaction is off");
        assert!(messages.iter().all(|m| !m
            .content
            .as_deref()
            .unwrap_or("")
            .contains("[历史对话摘要]")));
        let tool_text = reqs[1]
            .iter()
            .find(|m| m.role == "tool")
            .unwrap()
            .content
            .as_deref()
            .unwrap();
        assert!(
            tool_text.len() > 30_000,
            "tool output must stay unfolded, got {} bytes",
            tool_text.len()
        );
        assert!(!reqs[1].iter().any(|m| {
            m.content
                .as_deref()
                .unwrap_or("")
                .contains("[系统提示] 上下文已用约")
        }));
        assert!(notices.iter().all(|n| !n.contains("折叠")), "{notices:?}");
        assert!(!agent.context_stats(&messages).compact.enabled);
    }

    fn test_agent(
        workdir: &std::path::Path,
        provider: Box<dyn LlmProvider>,
        mut config: Config,
    ) -> Agent {
        config.workdir = workdir.to_path_buf();
        let config = Arc::new(config);
        let mut registry = Registry::new();
        crate::tools::register_builtin_tools(&mut registry);
        let tool_ctx = ToolContext::new(
            config.clone(),
            Arc::new(crate::tools::approval::AutoApprover),
        );
        Agent::new_shared(Arc::from(provider), Arc::new(registry), tool_ctx, config)
    }

    fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.to_string(),
            },
            parsed_args: Default::default(),
        }
    }

    /// First response asks for two read_file calls in one turn; second finishes.
    struct TwoReadsProvider {
        turns: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmProvider for TwoReadsProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            let n = self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                on_delta(DeltaKind::Text, "读文件");
                Ok(AssistantResponse {
                    text: "读文件".into(),
                    thinking: String::new(),
                    tool_calls: vec![
                        tool_call("a", "read_file", serde_json::json!({"path": "a.txt"})),
                        tool_call("b", "read_file", serde_json::json!({"path": "b.txt"})),
                        tool_call(
                            "w",
                            "write_file",
                            serde_json::json!({"path": "c.txt", "content": "C"}),
                        ),
                    ],
                    usage: Usage::default(),
                    stop_reason: None,
                })
            } else {
                on_delta(DeltaKind::Text, "完成");
                Ok(AssistantResponse {
                    text: "完成".into(),
                    thinking: String::new(),
                    tool_calls: vec![],
                    usage: Usage::default(),
                    stop_reason: None,
                })
            }
        }
        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn batches_read_only_calls_and_keeps_order_and_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "content-A\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "content-B\n").unwrap();
        let provider = TwoReadsProvider {
            turns: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                workdir: dir.path().to_path_buf(),
                skills_enabled: false,
                max_turns: 4,
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("read both")];
        let events: Arc<std::sync::Mutex<Vec<AgentEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut on_event = move |ev: AgentEvent| sink.lock().unwrap().push(ev);
        let stats = agent.run(&mut messages, &mut on_event).await.unwrap();
        assert_eq!(stats.turns, 2);
        assert_eq!(stats.tool_calls, 3);
        assert_eq!(stats.answer, "完成");

        let events = events.lock().unwrap().clone();
        let starts: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolStart { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        // The two read calls are started together, before any of them ends;
        // the write call is sequential afterwards.
        assert_eq!(starts, vec!["a", "b", "w"]);
        let first_end = events
            .iter()
            .position(|e| matches!(e, AgentEvent::ToolEnd { .. }))
            .unwrap();
        let last_start = events
            .iter()
            .rposition(|e| matches!(e, AgentEvent::ToolStart { .. }))
            .unwrap();
        assert!(
            first_end < last_start,
            "reads must overlap before the write starts"
        );

        let ends: Vec<(String, String, bool)> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolEnd {
                    id,
                    output,
                    is_error,
                    ..
                } => Some((id.clone(), output.clone(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 3);
        assert_eq!(ends[0].0, "a");
        assert!(ends[0].1.contains("content-A"));
        assert_eq!(ends[1].0, "b");
        assert!(ends[1].1.contains("content-B"));
        assert_eq!(ends[2].0, "w");
        assert!(!ends[2].2);

        // Tool results are appended in call order with matching ids.
        let tail: Vec<&Message> = messages.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0].tool_call_id.as_deref(), Some("a"));
        assert!(tail[0].content.as_deref().unwrap().contains("content-A"));
        assert_eq!(tail[1].tool_call_id.as_deref(), Some("b"));
        assert_eq!(tail[2].tool_call_id.as_deref(), Some("w"));
        assert!(dir.path().join("c.txt").exists());
    }

    #[tokio::test]
    async fn system_prompt_is_cached_and_skills_index_is_dynamic() {
        let dir = tempfile::tempdir().unwrap();
        let instr = dir.path().join("AGENTS.md");
        std::fs::write(&instr, "PROJECT-RULE-ONE").unwrap();
        let provider = TwoReadsProvider {
            turns: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                workdir: dir.path().to_path_buf(),
                project_instructions: vec![instr.clone()],
                skills_enabled: true,
                ..Default::default()
            },
        );
        let prompt = agent.system_prompt();
        assert!(prompt.contains("PROJECT-RULE-ONE"));
        assert!(prompt.contains("read_file"));
        assert!(prompt.contains("可用技能"));

        // Instructions are read once at construction (no per-turn disk I/O).
        std::fs::write(&instr, "PROJECT-RULE-TWO").unwrap();
        let prompt = agent.system_prompt();
        assert!(prompt.contains("PROJECT-RULE-ONE"));
        assert!(!prompt.contains("PROJECT-RULE-TWO"));

        // Toggling skills changes only the index part of the cached prompt.
        agent.tool_ctx.skills.set_enabled(false);
        let prompt = agent.system_prompt();
        assert!(prompt.contains("PROJECT-RULE-ONE"));
        assert!(!prompt.contains("可用技能"));
        agent.tool_ctx.skills.set_enabled(true);
        assert!(agent.system_prompt().contains("可用技能"));
    }

    #[test]
    fn caps_project_instructions_and_keeps_reference_to_full_file() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("AGENTS.md");
        let filler = "规".repeat(5_000);
        std::fs::write(&big, format!("HEAD-RULE\n{filler}\nTAIL-RULE")).unwrap();
        let cfg = Config {
            project_instructions: vec![big.clone()],
            instructions_max_chars: 300,
            instructions_total_max_chars: 600,
            ..Default::default()
        };
        let prompt = render_base_prompt(&cfg, &Registry::new());
        assert!(prompt.contains("HEAD-RULE"));
        assert!(prompt.contains("TAIL-RULE"));
        assert!(prompt.contains("项目指令已截断"));
        assert!(prompt.contains(&big.display().to_string()));
        // The injected instruction section stays within the budget (+ marker).
        let start = prompt.find("--- 项目指令 (").unwrap();
        let end = prompt.find("--- 项目指令结束 ---").unwrap();
        assert!(prompt[start..end].chars().count() < 520);
        assert!(!prompt.contains(&filler));
    }

    #[test]
    fn total_instruction_budget_skips_extra_files_with_a_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("AGENTS.md");
        let b = dir.path().join("CLAUDE.md");
        std::fs::write(&a, "A".repeat(500)).unwrap();
        std::fs::write(&b, "B-RULE\n".repeat(50)).unwrap();
        let cfg = Config {
            project_instructions: vec![a, b.clone()],
            instructions_max_chars: 400,
            instructions_total_max_chars: 400,
            ..Default::default()
        };
        let prompt = render_base_prompt(&cfg, &Registry::new());
        // First file uses the whole budget (truncated), second becomes a pointer.
        assert!(prompt.contains("未注入：超出项目指令字符预算"));
        assert!(prompt.contains(&b.display().to_string()));
        assert!(!prompt.contains("B-RULE\nB-RULE"));
    }

    #[test]
    fn transient_tail_notes_are_stripped_before_persisting() {
        let mut msgs = vec![
            Message::user("hi"),
            Message::assistant("", Some(vec![call("a", "read_file")])),
            Message::tool_result("a", "content"),
        ];
        append_tail_note(&mut msgs, "这是最后一轮：不要再调用工具");
        let text = msgs[2].content.as_deref().unwrap();
        assert!(text.ends_with("不要再调用工具"), "{text}");
        assert!(text.starts_with("content"));
        assert!(text.contains(crate::llm::TRANSIENT_NOTE_MARKER));
        let persisted = crate::llm::persistable_messages(&msgs);
        assert_eq!(persisted.len(), 3);
        assert_eq!(persisted[2].content.as_deref(), Some("content"));

        // Legacy (pre-1.0.26) plain hints are stripped as well.
        let mut legacy = Message::user(
            "do it\n\n[系统提示] 本任务剩余 3 轮模型调用（max_turns=3）；若任务尚未完成",
        );
        assert!(legacy.strip_transient());
        assert_eq!(legacy.content.as_deref(), Some("do it"));
    }

    struct EmptyThenTextProvider {
        calls: std::sync::atomic::AtomicUsize,
        tools_seen: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for EmptyThenTextProvider {
        async fn chat(
            &self,
            messages: &[Message],
            tools: &[crate::llm::ToolSchema],
            on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.tools_seen.lock().unwrap().push(tools.len());
            if n == 0 {
                Ok(AssistantResponse {
                    text: String::new(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    stop_reason: Some("stop".into()),
                })
            } else {
                // Closing request must carry the transient hint on the tail.
                let tail = messages
                    .last()
                    .and_then(|m| m.content.as_deref())
                    .unwrap_or("");
                assert!(tail.contains("没有返回任何文本"), "{tail}");
                on_delta(DeltaKind::Text, "收尾总结");
                Ok(AssistantResponse {
                    text: "收尾总结".into(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    stop_reason: Some("stop".into()),
                })
            }
        }

        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn empty_answer_triggers_one_tool_less_closing_request() {
        let dir = tempfile::tempdir().unwrap();
        let tools_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = EmptyThenTextProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            tools_seen: tools_seen.clone(),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                max_turns: 4,
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("hi")];
        let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
        let notices_c = notices.clone();
        let stats = agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::Notice(n) = ev {
                    notices_c.lock().unwrap().push(n);
                }
            })
            .await
            .unwrap();
        assert_eq!(stats.answer, "收尾总结");
        let seen = tools_seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one closing request expected");
        assert!(seen[0] > 0, "main request carries tools");
        assert_eq!(seen[1], 0, "closing request must have no tools");
        assert!(
            notices.lock().unwrap().iter().any(|n| n.contains("空内容")),
            "empty answer must be surfaced"
        );
        // History ends with the recovered answer, no empty assistant message.
        let last = messages.last().unwrap();
        assert_eq!(last.role, "assistant");
        assert_eq!(last.content.as_deref(), Some("收尾总结"));
    }

    struct FailingProvider;

    #[async_trait::async_trait]
    impl LlmProvider for FailingProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            Err(anyhow::anyhow!("boom upstream"))
        }
        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn llm_error_leaves_a_transient_handoff_note() {
        let dir = tempfile::tempdir().unwrap();
        let agent = test_agent(dir.path(), Box::new(FailingProvider), Config::default());
        let mut messages = vec![Message::user("hi")];
        let err = agent.run(&mut messages, &mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("boom upstream"));
        let tail = messages.last().unwrap().content.as_deref().unwrap();
        assert!(tail.contains("上一次模型请求失败"), "{tail}");
        assert!(tail.contains("boom upstream"), "{tail}");
        assert!(tail.contains(crate::llm::TRANSIENT_NOTE_MARKER), "{tail}");
        // Persisting strips the hand-off, keeping the history clean for resume.
        let persisted = crate::llm::persistable_messages(&messages);
        assert_eq!(persisted.last().unwrap().content.as_deref(), Some("hi"));
    }

    struct LoopWithComplete {
        complete_requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for LoopWithComplete {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            Ok(AssistantResponse {
                text: String::new(),
                thinking: String::new(),
                tool_calls: vec![tool_call(
                    "r",
                    "read_file",
                    serde_json::json!({"path": "a.txt"}),
                )],
                usage: Usage::default(),
                stop_reason: Some("tool_calls".into()),
            })
        }
        async fn complete(&self, messages: &[Message]) -> anyhow::Result<String> {
            self.complete_requests
                .lock()
                .unwrap()
                .push(messages.to_vec());
            Ok("交接总结".into())
        }
    }

    #[tokio::test]
    async fn limit_reached_adds_a_handoff_summary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = LoopWithComplete {
            complete_requests: seen.clone(),
        };
        let agent = test_agent(
            dir.path(),
            Box::new(provider),
            Config {
                max_turns: 1,
                ..Default::default()
            },
        );
        let mut messages = vec![Message::user("查一下")];
        let notices = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let notices_c = notices.clone();
        let stats = agent
            .run(&mut messages, &mut |ev| {
                if let AgentEvent::Notice(n) = ev {
                    notices_c.lock().unwrap().push(n);
                }
            })
            .await
            .unwrap();
        assert!(stats.limit_reached);
        assert_eq!(stats.answer, "交接总结");
        let last = messages.last().unwrap();
        assert_eq!(last.role, "assistant");
        assert_eq!(last.content.as_deref(), Some("交接总结"));
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0][0].role, "system");
        assert!(reqs[0][0].content.as_deref().unwrap().contains("交接总结"));
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.contains("已生成交接总结")),
            "{:?}",
            notices.lock().unwrap()
        );
    }

    struct DuplicateReadsProvider {
        turns: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmProvider for DuplicateReadsProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> anyhow::Result<AssistantResponse> {
            let n = self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(AssistantResponse {
                    text: String::new(),
                    thinking: String::new(),
                    tool_calls: vec![
                        tool_call("d1", "read_file", serde_json::json!({"path": "a.txt"})),
                        tool_call("d2", "read_file", serde_json::json!({"path": "a.txt"})),
                    ],
                    usage: Usage::default(),
                    stop_reason: None,
                })
            } else {
                Ok(AssistantResponse {
                    text: "ok".into(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    stop_reason: None,
                })
            }
        }
        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn duplicate_read_only_calls_share_one_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let provider = DuplicateReadsProvider {
            turns: std::sync::atomic::AtomicUsize::new(0),
        };
        let agent = test_agent(dir.path(), Box::new(provider), Config::default());
        let mut messages = vec![Message::user("read twice")];
        let starts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ends = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (starts_c, ends_c) = (starts.clone(), ends.clone());
        agent
            .run(&mut messages, &mut move |ev| match ev {
                AgentEvent::ToolStart { id, name, .. } => {
                    starts_c.lock().unwrap().push((id, name));
                }
                AgentEvent::ToolEnd { id, output, .. } => {
                    ends_c.lock().unwrap().push((id, output));
                }
                _ => {}
            })
            .await
            .unwrap();
        // Both call ids are announced and answered in order with one result.
        assert_eq!(starts.lock().unwrap().len(), 2);
        let ends = ends.lock().unwrap();
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[0].0, "d1");
        assert_eq!(ends[1].0, "d2");
        assert_eq!(ends[0].1, ends[1].1);
        assert!(ends[0].1.contains("alpha"), "{}", ends[0].1);
        let tool_msgs: Vec<_> = messages.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tool_msgs.len(), 2);
        assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("d1"));
        assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("d2"));
    }
}
