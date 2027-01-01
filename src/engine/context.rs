use anyhow::Result;
use serde_json::json;

use crate::config::CompactConfig;
use crate::llm::{LlmProvider, Message};
use crate::log;

/// Result of one compaction pass. `summarized` means older turns were replaced
/// by a summary, so skills loaded before that point are no longer in the context.
#[derive(Debug, Clone)]
pub struct CompactReport {
    pub note: String,
    pub summarized: bool,
}

pub struct ContextManager {
    pub window: usize,
    /// Multiplier applied to the local heuristic estimate, learned from the
    /// provider's reported `prompt_tokens` (see `llm::TokenCalibration`).
    /// Defaults to 1.0 so callers that never calibrate behave exactly as before.
    scale: f64,
    /// Switch and ratios from the `[compact]` config for this conversation.
    compact: CompactConfig,
}

/// `0.65 -> "65%"`, `0.625 -> "62.5%"` for help/report text.
pub fn format_ratio_percent(ratio: f64) -> String {
    let pct = ratio * 100.0;
    if (pct - pct.round()).abs() < 0.05 {
        format!("{:.0}%", pct)
    } else {
        format!("{:.1}%", pct)
    }
}

/// Human-readable token count for context stats (10000 -> "10k", 1000000 -> "1m").
pub fn format_token_count(tokens: usize) -> String {
    let fmt = |value: f64, unit: &str| {
        let s = format!("{value:.1}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s}{unit}")
    };
    if tokens >= 1_000_000 {
        fmt(tokens as f64 / 1_000_000.0, "m")
    } else if tokens >= 1_000 {
        fmt(tokens as f64 / 1_000.0, "k")
    } else {
        tokens.to_string()
    }
}

/// Estimated request budget breakdown: system prompt + tool schemas + messages.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextStats {
    pub window: usize,
    pub system_tokens: usize,
    pub tools_tokens: usize,
    pub message_tokens: usize,
    pub message_count: usize,
    /// Compaction switch and ratios in effect for this conversation.
    pub compact: CompactConfig,
}

impl ContextStats {
    pub fn used(&self) -> usize {
        self.system_tokens + self.tools_tokens + self.message_tokens
    }

    pub fn fixed_tokens(&self) -> usize {
        self.system_tokens + self.tools_tokens
    }

    pub fn conversation_percent(&self) -> f64 {
        self.message_tokens as f64 / self.window.max(1) as f64 * 100.0
    }

    pub fn percent(&self) -> f64 {
        self.used() as f64 / self.window.max(1) as f64 * 100.0
    }

    pub fn remaining(&self) -> usize {
        self.window.saturating_sub(self.used())
    }

    pub fn report_lines(&self, model: &str) -> Vec<String> {
        let used = self.used();
        let pct = self.percent();
        let share = |tokens: usize| tokens as f64 / self.window.max(1) as f64 * 100.0;
        let soft = self.compact.soft_ratio * 100.0;
        let hard = self.compact.hard_ratio * 100.0;
        let status = if !self.compact.enabled {
            "已关闭自动压缩（/compact on 恢复，手动 /compact 仍可用）".to_string()
        } else if pct >= hard {
            format!(
                "已超过 {} 自动压缩阈值，下一轮会先压缩",
                format_ratio_percent(self.compact.hard_ratio)
            )
        } else if pct >= soft {
            format!(
                "已进入 {} 软提醒区间",
                format_ratio_percent(self.compact.soft_ratio)
            )
        } else {
            "正常".to_string()
        };
        let remaining_pct = if used > self.window {
            0.0
        } else {
            self.remaining() as f64 / self.window.max(1) as f64 * 100.0
        };
        vec![
            format!(
                "上下文统计（窗口 {}，模型 {}）",
                format_token_count(self.window),
                model
            ),
            format!(
                "  对话消息 {} / {} tokens（{:.1}%，{} 条）",
                format_token_count(self.message_tokens),
                format_token_count(self.window),
                self.conversation_percent(),
                self.message_count
            ),
            format!(
                "  固定开销 {}（{:.1}%）：系统提示 {} · 工具 schema {}（清空对话后仍随请求发送）",
                format_token_count(self.fixed_tokens()),
                share(self.fixed_tokens()),
                format_token_count(self.system_tokens),
                format_token_count(self.tools_tokens)
            ),
            format!(
                "  合计已用 {} / {} tokens（{:.1}%）",
                format_token_count(used),
                format_token_count(self.window),
                pct
            ),
            format!(
                "  剩余 {} tokens（{:.1}%）；阈值：{} 软提醒 / {} 自动压缩 / 摘要保留 {}（自动压缩：{}）；状态：{}",
                format_token_count(self.remaining()),
                remaining_pct,
                format_ratio_percent(self.compact.soft_ratio),
                format_ratio_percent(self.compact.hard_ratio),
                format_ratio_percent(self.compact.keep_ratio),
                if self.compact.enabled { "开启" } else { "关闭" },
                status
            ),
        ]
    }
}

impl ContextManager {
    /// Default-ratio manager for unit tests.
    #[cfg(test)]
    pub fn new(window: usize) -> Self {
        Self::with_settings(window, 1.0, CompactConfig::default())
    }

    /// Like [`ContextManager::new`] with a learned estimate scale factor.
    #[cfg(test)]
    pub fn with_scale(window: usize, scale: f64) -> Self {
        Self::with_settings(window, scale, CompactConfig::default())
    }

    /// Full construction from the `[compact]` config (switch + three ratios).
    pub fn with_settings(window: usize, scale: f64, compact: CompactConfig) -> Self {
        Self {
            window,
            scale: scale.clamp(0.5, 2.0),
            compact,
        }
    }

    pub fn approx_tokens(messages: &[Message]) -> usize {
        messages.iter().map(|m| m.approx_tokens()).sum()
    }

    /// Calibrated token estimate used for the 65% / 80% thresholds.
    pub fn scaled_tokens(&self, messages: &[Message]) -> usize {
        (Self::approx_tokens(messages) as f64 * self.scale).round() as usize
    }

    /// Keep the prompt prefix append-only while below the configured hard
    /// ratio so the provider's prompt cache keeps hitting; at the hard ratio
    /// fold old tool outputs and, if still over budget, summarize older turns
    /// via the provider (one unavoidable cache invalidation). When automatic
    /// compaction is disabled this is a no-op; manual compaction still runs.
    pub async fn compact(
        &self,
        messages: &mut Vec<Message>,
        provider: &dyn LlmProvider,
        extra_tokens: usize,
    ) -> Result<Option<CompactReport>> {
        self.compact_inner(messages, provider, extra_tokens, false)
            .await
    }

    /// Explicit user-requested compaction (`/compact`, `/context compact`):
    /// compress even below the hard threshold (and while automatic compaction
    /// is disabled) instead of preserving the cached prefix untouched.
    pub async fn compact_manual(
        &self,
        messages: &mut Vec<Message>,
        provider: &dyn LlmProvider,
        extra_tokens: usize,
    ) -> Result<Option<CompactReport>> {
        self.compact_inner(messages, provider, extra_tokens, true)
            .await
    }

    async fn compact_inner(
        &self,
        messages: &mut Vec<Message>,
        provider: &dyn LlmProvider,
        extra_tokens: usize,
        force: bool,
    ) -> Result<Option<CompactReport>> {
        if !force && !self.compact.enabled {
            // Per-conversation switch (`[compact] enabled` / `/compact off`):
            // leave the prompt prefix untouched until the user compacts manually.
            return Ok(None);
        }
        let threshold = (self.window as f64 * self.compact.hard_ratio) as usize;
        let tokens = self.scaled_tokens(messages) + extra_tokens;
        if !force && tokens <= threshold {
            // Deliberately do not rewrite old messages here: mutating any
            // earlier message invalidates the KV/prompt cache for every later
            // turn. Cached prompt tokens are cheap to resend and keep TTFT low,
            // so prefix stability beats early trimming.
            return Ok(None);
        }

        // Phase 1: shorten older tool outputs in place. Loaded skill bodies are
        // instructions the model is actively following, so they stay intact.
        let folded = fold_old_tool_outputs(messages, 6);
        if folded && crate::log::is_enabled(crate::log::Level::Debug) {
            log::debug(
                "context.fold",
                json!({
                    "phase": "hard",
                    "keep_recent": 6,
                    "messages": messages.len(),
                    "approx_tokens": self.scaled_tokens(messages),
                    "scale": self.scale,
                }),
            );
        }
        if !force && self.scaled_tokens(messages) + extra_tokens <= threshold {
            return Ok(Some(CompactReport {
                note: if folded {
                    "已折叠旧工具输出以释放上下文".into()
                } else {
                    "上下文仍然偏大，但旧工具输出已无可折叠内容".into()
                },
                summarized: false,
            }));
        }

        // Phase 2: summarize older turns. The split must land on a user message so
        // an assistant `tool_calls` message is never separated from its tool results.
        let stop = |note: &str| {
            if force {
                Some(CompactReport {
                    note: note.to_string(),
                    summarized: false,
                })
            } else {
                folded.then(|| CompactReport {
                    note: note.to_string(),
                    summarized: false,
                })
            }
        };
        if messages.len() < 8 {
            return Ok(stop(if folded {
                "已折叠旧工具输出，但历史过短，无法进一步摘要"
            } else {
                "当前上下文过短（少于 8 条消息），无法进一步摘要"
            }));
        }
        // The system prompt lives at index 0 normally, but `/compact` can run on
        // a resumed history that has no system message yet: treat index 0 as
        // part of the summarizable prefix and keep a placeholder system slot so
        // the next `run()` can install the real prompt without losing the summary.
        let has_system = messages.first().is_some_and(|m| m.role == "system");
        let body_start = usize::from(has_system);
        // Keep the newest `keep_ratio` share of the history verbatim and
        // summarize everything before it. The cut must still land on a user
        // message so tool_calls and their results are never separated.
        let keep_count =
            ((messages.len() as f64 * self.compact.keep_ratio).round() as usize).max(1);
        let target = messages
            .len()
            .saturating_sub(keep_count)
            .max(body_start + 1);
        let is_user_boundary = |i: usize| i > body_start && messages[i].role == "user";
        let Some(split) = (target..messages.len())
            .find(|&i| is_user_boundary(i))
            .or_else(|| {
                (body_start + 1..messages.len())
                    .rev()
                    .find(|&i| is_user_boundary(i))
            })
        else {
            return Ok(stop(if folded {
                "已折叠旧工具输出，但找不到安全的摘要切分点"
            } else {
                "找不到安全的摘要切分点（需在用户消息处切分），未压缩上下文"
            }));
        };
        // The summarization request is a one-off, so its own input is bounded:
        // long tool results are capped (they dominate the payload) and the
        // structured instruction keeps what continuation actually needs.
        let mut to_summarize = Vec::with_capacity(split - body_start + 1);
        to_summarize.push(Message::system(SUMMARY_INSTRUCTION));
        for msg in &messages[body_start..split] {
            let mut compact = msg.clone();
            if compact.role == "tool" {
                if let Some(text) = compact.content.as_mut() {
                    let total = text.chars().count();
                    if total > MAX_SUMMARY_TOOL_CHARS + 120 {
                        let head: String = text.chars().take(MAX_SUMMARY_TOOL_CHARS).collect();
                        *text = format!("{head}\n… [摘要输入已截断，原长 {total} 字符]");
                    }
                }
            }
            to_summarize.push(compact);
        }
        let summary = match provider.complete(&to_summarize).await {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_) => {
                log::warn("context.summary_empty", json!({"split": split}));
                return Ok(stop(if folded {
                    "摘要请求失败，已保留原上下文（旧工具输出已折叠）"
                } else {
                    "摘要请求失败，已保留原上下文，未压缩"
                }));
            }
            Err(err) => {
                log::error_anyhow(
                    "context.summary_failed",
                    &err,
                    json!({"split": split, "messages": messages.len()}),
                );
                return Ok(stop(if folded {
                    "摘要请求失败，已保留原上下文（旧工具输出已折叠）"
                } else {
                    "摘要请求失败，已保留原上下文，未压缩"
                }));
            }
        };
        let kept = messages.len() - split;
        log::info(
            "context.summarize",
            json!({
                "split": split,
                "kept": kept,
                "summary_chars": summary.chars().count(),
            }),
        );
        let system_msg = if has_system {
            messages[0].clone()
        } else {
            Message::system("")
        };
        // Move the retained tail instead of cloning half the conversation
        // (including large tool outputs) on every compaction.
        let tail = messages.split_off(split);
        let mut next = Vec::with_capacity(tail.len() + 2);
        next.push(system_msg);
        next.push(Message::system(format!("[历史对话摘要]\n{summary}")));
        next.extend(tail);
        *messages = next;
        Ok(Some(CompactReport {
            note: format!(
                "已压缩早期对话为摘要（保留最近 {} 条消息）",
                messages.len() - 2
            ),
            summarized: true,
        }))
    }
}

/// Shorten tool results older than the last `keep_recent` messages in place.
/// Loaded skill bodies (`[skill:` marker) are instructions the model is actively
/// following, so they stay intact. Returns true when anything was folded.
///
/// The fold marker names the originating tool call (name + brief args) so the
/// model knows *what* was dropped and can re-read it deliberately instead of
/// guessing or re-running everything.
fn fold_old_tool_outputs(messages: &mut [Message], keep_recent: usize) -> bool {
    let cutoff = messages.len().saturating_sub(keep_recent);
    // tool_call_id -> "name args_brief" from earlier assistant turns.
    let mut origins: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for msg in messages.iter() {
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                let brief = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                    .map(|v| crate::tools::args_brief(&v))
                    .unwrap_or_else(|_| call.function.arguments.chars().take(60).collect());
                let label = if brief.is_empty() {
                    call.function.name.clone()
                } else {
                    format!("{} {}", call.function.name, brief)
                };
                origins.insert(call.id.clone(), label);
            }
        }
    }
    let mut folded = false;
    for msg in messages.iter_mut().take(cutoff) {
        if msg.role == "tool" {
            let origin = msg
                .tool_call_id
                .as_deref()
                .and_then(|id| origins.get(id))
                .cloned();
            if let Some(text) = msg.content.as_mut() {
                if text.len() > 600
                    && !text.contains("[已折叠")
                    && !text.starts_with(crate::skills::MARKER)
                {
                    let total_chars = text.chars().count();
                    let head: String = text.chars().take(300).collect();
                    let tail: String = text
                        .chars()
                        .rev()
                        .take(200)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    let source = origin.unwrap_or_else(|| "工具输出".to_string());
                    *text = format!(
                        "{head}\n... [已折叠 {} 字符 · {source}；需要时用 read_file/search 重新获取] ...\n{tail}",
                        total_chars
                    );
                    msg.invalidate_tokens();
                    folded = true;
                }
            }
        }
    }
    folded
}

/// Upper bound for one tool result included in the summarization request.
const MAX_SUMMARY_TOOL_CHARS: usize = 1600;

const SUMMARY_INSTRUCTION: &str =
    "请用简体中文把以下对话压缩成继续工作所需的检查点，直接输出摘要正文，不要续写对话。\
格式：\n\
目标：\n- …\n\
约束与偏好：\n- …\n\
已完成：\n- …\n\
关键决策与发现：\n- …\n\
涉及文件（读/改）：\n- 路径\n\
待办与下一步：\n- …\n\
关键上下文（命令、错误、未决问题）：\n- …\n\
要求：保留具体路径、命令、标识符与错误信息；省略寒暄与重复内容。";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{DeltaKind, FunctionCall, Message, ToolCall};

    #[test]
    fn estimates_tokens() {
        let msgs = vec![Message::user("hello world")];
        assert!(ContextManager::approx_tokens(&msgs) > 0);
    }

    struct MockProvider;
    #[async_trait::async_trait]
    impl LlmProvider for MockProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[crate::llm::ToolSchema],
            _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
        ) -> Result<crate::llm::AssistantResponse> {
            Ok(crate::llm::AssistantResponse::default())
        }
        async fn complete(&self, _messages: &[Message]) -> Result<String> {
            Ok("summary".into())
        }
    }

    #[tokio::test]
    async fn keeps_prefix_untouched_below_hard_threshold_for_cache() {
        // 128K window => ~25_600-token threshold; 150_000 chars ≈ 37_500 tokens
        // is still below it, so compacting must leave old messages byte-for-byte
        // intact (any rewrite would invalidate the prompt cache prefix).
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("big", "x".repeat(150_000)),
        ];
        for i in 0..4 {
            msgs.push(Message::user(format!("u{i}")));
            msgs.push(Message::assistant("ok", None));
        }
        let before: Vec<Option<String>> = msgs.iter().map(|m| m.content.clone()).collect();
        let cm = ContextManager::new(128_000);
        let report = cm.compact(&mut msgs, &MockProvider, 0).await.unwrap();
        assert!(report.is_none());
        let after: Vec<Option<String>> = msgs.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            before, after,
            "prefix must stay append-only below hard threshold"
        );
    }

    #[tokio::test]
    async fn trims_old_tool_output_at_hard_threshold() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("big", "x".repeat(150_000)),
        ];
        // 10K window => 8K-token threshold; ~37.5K tokens exceeds it.
        for i in 0..4 {
            msgs.push(Message::user(format!("u{i}")));
            msgs.push(Message::assistant("ok", None));
        }
        let cm = ContextManager::new(10_000);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.note.contains("折叠"));
        assert!(!report.summarized);
        assert!(msgs[1].content.as_ref().unwrap().contains("已折叠"));
    }

    #[tokio::test]
    async fn trims_old_tool_output_without_summarizing() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("t1", "x".repeat(40_000)),
            Message::user("next"),
            Message::assistant("ok", None),
            Message::user("next2"),
            Message::assistant("ok", None),
            Message::user("next3"),
            Message::assistant("ok", None),
        ];
        let cm = ContextManager::new(10_000);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.note.contains("折叠"));
        assert!(!report.summarized);
        assert!(msgs[1].content.as_ref().unwrap().contains("已折叠"));
        assert_eq!(msgs.len(), 8);
    }

    #[tokio::test]
    async fn summarizes_only_at_user_boundary() {
        let mut msgs = vec![Message::system("sys")];
        // Build a long history where the halfway index falls inside a tool exchange.
        msgs.push(Message::user("first"));
        msgs.push(Message::assistant(
            "",
            Some(vec![ToolCall {
                id: "c1".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                parsed_args: Default::default(),
            }]),
        ));
        msgs.push(Message::tool_result("c1", "y".repeat(4000)));
        for i in 0..6 {
            msgs.push(Message::user(format!("follow {i}")));
            msgs.push(Message::assistant("z".repeat(2000), None));
        }
        let cm = ContextManager::new(1_000);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.note.contains("摘要"));
        assert!(report.summarized);
        // [system, summary, user..., ...]
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[历史对话摘要]"));
        assert_eq!(msgs[2].role, "user");
        assert!(msgs
            .iter()
            .skip(2)
            .all(|m| m.role == "user" || m.role == "assistant"));
    }

    #[tokio::test]
    async fn summarizes_without_existing_system_message() {
        // Resumed history before any run: no system message at index 0.
        let mut msgs: Vec<Message> = vec![Message::user("first")];
        for i in 0..6 {
            msgs.push(Message::assistant("z".repeat(2000), None));
            msgs.push(Message::user(format!("follow {i}")));
        }
        let cm = ContextManager::new(1_000);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.summarized);
        assert_eq!(msgs[0].role, "system");
        assert!(msgs[0].content.as_deref().unwrap().is_empty());
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[历史对话摘要]"));
        assert_eq!(msgs[2].role, "user");
        // The first user message was summarized, not duplicated as a system slot.
        assert!(msgs.iter().all(|m| m.content.as_deref() != Some("first")));
    }

    #[tokio::test]
    async fn summary_request_is_structured_and_caps_tool_outputs() {
        struct CaptureProvider {
            seen: std::sync::Mutex<Vec<Vec<Message>>>,
        }
        #[async_trait::async_trait]
        impl LlmProvider for CaptureProvider {
            async fn chat(
                &self,
                _messages: &[Message],
                _tools: &[crate::llm::ToolSchema],
                _on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
            ) -> Result<crate::llm::AssistantResponse> {
                Ok(crate::llm::AssistantResponse::default())
            }
            async fn complete(&self, messages: &[Message]) -> Result<String> {
                self.seen.lock().unwrap().push(messages.to_vec());
                Ok("summary".into())
            }
        }

        // 8 messages: the cut lands at index 4, so the tool result at index 3
        // is part of the summarization prefix without having been folded.
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("first"),
            Message::assistant(
                "",
                Some(vec![ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    parsed_args: Default::default(),
                }]),
            ),
            Message::tool_result("c1", "x".repeat(9000)),
            Message::user("u4"),
            Message::assistant("a5", None),
            Message::user("u6"),
            Message::assistant("a7", None),
        ];
        let provider = CaptureProvider {
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let cm = ContextManager::new(100);
        let report = cm.compact(&mut msgs, &provider, 0).await.unwrap().unwrap();
        assert!(report.summarized);
        assert!(report.note.contains("保留最近 4 条消息"), "{}", report.note);
        // Tail preserved in order: [system, summary, u4, a5, u6, a7]
        assert_eq!(msgs.len(), 6);
        assert_eq!(msgs[2].content.as_deref(), Some("u4"));
        assert_eq!(msgs[3].content.as_deref(), Some("a5"));
        assert_eq!(msgs[4].content.as_deref(), Some("u6"));
        assert_eq!(msgs[5].content.as_deref(), Some("a7"));

        let seen = provider.seen.lock().unwrap();
        let req = &seen[0];
        assert!(req[0].content.as_deref().unwrap().contains("摘要正文"));
        let tool_msg = req.iter().find(|m| m.role == "tool").unwrap();
        let text = tool_msg.content.as_ref().unwrap();
        assert!(
            text.contains("摘要输入已截断"),
            "{}",
            &text[text.len() - 60..]
        );
        assert!(text.chars().count() < MAX_SUMMARY_TOOL_CHARS + 100);
    }

    #[tokio::test]
    async fn keeps_loaded_skill_output_intact_when_folding() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("s1", format!("[skill:commit]\n{}", "步骤".repeat(2000))),
            Message::user("next"),
            Message::assistant("ok", None),
            Message::user("next2"),
            Message::assistant("ok", None),
            Message::user("next3"),
            Message::assistant("ok", None),
        ];
        let cm = ContextManager::new(1_000);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        // The skill output was not folded; it only disappeared via summarization,
        // which marks the report as summarized so callers reset loaded state.
        assert!(report.summarized);
        assert!(!msgs[1].content.as_ref().unwrap().contains("已折叠"));
    }

    #[test]
    fn formats_token_counts_for_k_and_m_windows() {
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(10_000), "10k");
        assert_eq!(format_token_count(128_000), "128k");
        assert_eq!(format_token_count(1_000_000), "1m");
        assert_eq!(format_token_count(1_500_000), "1.5m");
    }

    #[test]
    fn context_stats_reports_one_million_window_ratio_and_breakdown() {
        let stats = ContextStats {
            window: 1_000_000,
            system_tokens: 2_000,
            tools_tokens: 1_000,
            message_tokens: 7_000,
            message_count: 4,
            compact: CompactConfig::default(),
        };
        assert_eq!(stats.used(), 10_000);
        assert_eq!(stats.remaining(), 990_000);
        assert!((stats.percent() - 1.0).abs() < 1e-9);
        assert_eq!(stats.fixed_tokens(), 3_000);
        let text = stats.report_lines("openai/gpt-4o").join("\n");
        assert!(text.contains("窗口 1m"));
        assert!(
            text.contains("对话消息 7k / 1m tokens（0.7%，4 条）"),
            "got: {text}"
        );
        assert!(text.contains("固定开销 3k（0.3%）：系统提示 2k · 工具 schema 1k"));
        assert!(
            text.contains("合计已用 10k / 1m tokens（1.0%）"),
            "got: {text}"
        );
        assert!(text.contains("剩余 990k tokens（99.0%）"));
        assert!(
            text.contains("阈值：65% 软提醒 / 80% 自动压缩 / 摘要保留 50%（自动压缩：开启）"),
            "got: {text}"
        );
        assert!(text.contains("状态：正常"));
    }

    #[test]
    fn context_stats_reports_custom_ratios_and_disabled_compaction() {
        let custom = CompactConfig {
            enabled: false,
            soft_ratio: 0.5,
            hard_ratio: 0.7,
            keep_ratio: 0.25,
        };
        let mut stats = ContextStats {
            window: 100_000,
            system_tokens: 0,
            tools_tokens: 0,
            message_tokens: 0,
            message_count: 0,
            compact: custom,
        };
        let text = stats.report_lines("openai/gpt-4o").join("\n");
        assert!(
            text.contains("阈值：50% 软提醒 / 70% 自动压缩 / 摘要保留 25%（自动压缩：关闭）"),
            "got: {text}"
        );
        assert!(text.contains("状态：已关闭自动压缩"), "got: {text}");
        // Disabled compaction never reports the hard threshold as active.
        stats.message_tokens = 80_000;
        let text = stats.report_lines("openai/gpt-4o").join("\n");
        assert!(!text.contains("下一轮会先压缩"), "got: {text}");
        // Enabled with custom ratios: 80% is above hard (70) and soft (50).
        stats.compact.enabled = true;
        let text = stats.report_lines("openai/gpt-4o").join("\n");
        assert!(
            text.contains("状态：已超过 70% 自动压缩阈值，下一轮会先压缩"),
            "got: {text}"
        );
        stats.message_tokens = 60_000;
        let text = stats.report_lines("openai/gpt-4o").join("\n");
        assert!(text.contains("状态：已进入 50% 软提醒区间"), "got: {text}");
        assert_eq!(format_ratio_percent(0.65), "65%");
        assert_eq!(format_ratio_percent(0.625), "62.5%");
    }

    #[tokio::test]
    async fn manual_compact_forces_summary_below_threshold() {
        let mut msgs = vec![Message::system("sys")];
        for i in 0..6 {
            msgs.push(Message::user(format!("question {i}")));
            msgs.push(Message::assistant(format!("answer {i}"), None));
        }
        let before = ContextManager::approx_tokens(&msgs);
        // Huge window: automatic compaction would keep the prefix untouched.
        let cm = ContextManager::new(1_000_000);
        let auto = cm.compact(&mut msgs, &MockProvider, 0).await.unwrap();
        assert!(auto.is_none());
        let report = cm
            .compact_manual(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.summarized);
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[历史对话摘要]"));
        assert!(ContextManager::approx_tokens(&msgs) < before);
        assert!(msgs
            .iter()
            .all(|m| m.content.as_deref() != Some("question 0")));
    }

    #[tokio::test]
    async fn manual_compact_reports_when_history_is_too_short() {
        let mut msgs = vec![Message::system("sys"), Message::user("hi")];
        let cm = ContextManager::new(1_000_000);
        let report = cm
            .compact_manual(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(!report.summarized);
        assert!(report.note.contains("过短"), "{}", report.note);
    }

    #[test]
    fn fold_marker_names_the_tool_and_args() {
        let call = ToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"src/main.rs"}"#.into(),
            },
            parsed_args: Default::default(),
        };
        let mut msgs = vec![
            Message::user("go"),
            Message::assistant("", Some(vec![call])),
            Message::tool_result("c1", "x".repeat(2000)),
            Message::user("next"),
            Message::assistant("ok", None),
            Message::user("more"),
        ];
        assert!(fold_old_tool_outputs(&mut msgs, 2));
        let folded = msgs[2].content.as_deref().unwrap();
        assert!(folded.contains("[已折叠"), "{folded}");
        assert!(folded.contains("read_file path=src/main.rs"), "{folded}");
        assert!(folded.contains("重新获取"), "{folded}");
        assert!(folded.len() < 1000);
    }

    #[test]
    fn scaled_tokens_applies_learned_factor() {
        let msgs = vec![Message::user("hello world this is a test message")];
        let base = ContextManager::approx_tokens(&msgs);
        assert_eq!(ContextManager::new(1000).scaled_tokens(&msgs), base);
        let scaled = ContextManager::with_scale(1000, 1.5).scaled_tokens(&msgs);
        assert_eq!(scaled, (base as f64 * 1.5).round() as usize);
        // Out-of-range factors are clamped.
        let clamped = ContextManager::with_scale(1000, 99.0).scaled_tokens(&msgs);
        assert_eq!(clamped, (base as f64 * 2.0).round() as usize);
    }

    #[tokio::test]
    async fn disabled_compaction_skips_auto_but_manual_still_compacts() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("t1", "x".repeat(40_000)),
            Message::user("next"),
            Message::assistant("ok", None),
            Message::user("next2"),
            Message::assistant("ok", None),
            Message::user("next3"),
            Message::assistant("ok", None),
        ];
        let before: Vec<Option<String>> = msgs.iter().map(|m| m.content.clone()).collect();
        let disabled = CompactConfig {
            enabled: false,
            ..Default::default()
        };
        let cm = ContextManager::with_settings(10_000, 1.0, disabled);
        assert!(cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .is_none());
        let after: Vec<Option<String>> = msgs.iter().map(|m| m.content.clone()).collect();
        assert_eq!(before, after, "disabled compaction must not touch history");
        let report = cm
            .compact_manual(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.summarized);
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[历史对话摘要]"));
    }

    #[tokio::test]
    async fn custom_ratios_control_threshold_and_retained_tail() {
        let mut msgs = vec![Message::system("sys"), Message::user("u0")];
        for i in 1..=3 {
            msgs.push(Message::assistant(
                format!("a{i} {}", "z".repeat(6000)),
                None,
            ));
            msgs.push(Message::user(format!("u{i}")));
        }
        msgs.push(Message::assistant("a4", None));
        // 9 messages, ~4.5K tokens: above 30% of 10K, below the default 80%.
        let custom = CompactConfig {
            hard_ratio: 0.3,
            keep_ratio: 0.25,
            ..Default::default()
        };
        let cm = ContextManager::with_settings(10_000, 1.0, custom);
        let report = cm
            .compact(&mut msgs, &MockProvider, 0)
            .await
            .unwrap()
            .unwrap();
        assert!(report.summarized, "{}", report.note);
        // keep_ratio 0.25 of 9 -> keep 2 newest messages (split on user u3).
        assert_eq!(msgs.len(), 4, "system + summary + u3 + a4");
        assert_eq!(msgs[2].content.as_deref(), Some("u3"));
        assert_eq!(msgs[3].content.as_deref(), Some("a4"));
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[历史对话摘要]"));

        // Default config stays below the 80% threshold for the same payload.
        let mut default_msgs = vec![Message::system("sys"), Message::user("u0")];
        for i in 1..=3 {
            default_msgs.push(Message::assistant(
                format!("a{i} {}", "z".repeat(6000)),
                None,
            ));
            default_msgs.push(Message::user(format!("u{i}")));
        }
        default_msgs.push(Message::assistant("a4", None));
        let default_cm = ContextManager::new(10_000);
        assert!(default_cm
            .compact(&mut default_msgs, &MockProvider, 0)
            .await
            .unwrap()
            .is_none());
    }
}
