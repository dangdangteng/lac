pub mod anthropic;
pub mod ollama;
pub mod openai;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, ProviderKind};

#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Cached `approx_tokens` result (0 = unset). Context counters rescan the
    /// whole history many times per turn; caching per message makes repeat scans
    /// O(message count) instead of O(history bytes).
    #[serde(skip)]
    tokens_cache: std::sync::atomic::AtomicUsize,
}

impl Clone for Message {
    fn clone(&self) -> Self {
        use std::sync::atomic::Ordering;
        Self {
            role: self.role.clone(),
            content: self.content.clone(),
            tool_calls: self.tool_calls.clone(),
            tool_call_id: self.tool_call_id.clone(),
            name: self.name.clone(),
            tokens_cache: std::sync::atomic::AtomicUsize::new(
                self.tokens_cache.load(Ordering::Relaxed),
            ),
        }
    }
}

/// Token estimate for one text field: ASCII at 4 bytes/token, other bytes
/// (3-byte CJK chars) at 1 token per character.
fn text_tokens(text: &str) -> usize {
    let non_ascii = text.bytes().filter(|b| *b >= 0x80).count();
    (text.len() - non_ascii) / 4 + non_ascii / 3
}

/// Approximate tokens for a streamed text delta, using the same heuristic as
/// `Message::approx_tokens` so header counters stay consistent while streaming.
pub fn approx_text_tokens(text: &str) -> usize {
    text_tokens(text)
}

/// Marker prefix for one-shot tail hints (`append_tail_note`): budget notes,
/// soft context warnings, the final-turn nudge and failure hand-offs.
///
/// Such hints are meant for the *current* request only. They stay in the
/// in-memory history so the cached prefix does not change mid-turn, but they
/// are stripped before persisting (and when resuming) — otherwise a resumed
/// session replays them as if the user or the tool had said them. The leading
/// U+2063 invisible separator makes the marker practically collision-free
/// with real file/command output.
pub const TRANSIENT_NOTE_MARKER: &str = "\n\n\u{2063}[系统提示] ";

/// Pre-1.0.26 hints were appended as plain `\n\n[系统提示] <known lead>`.
/// They may already sit in stored sessions; strip them on resume.
const LEGACY_TRANSIENT_PREFIXES: &[&str] = &[
    "\n\n[系统提示] 本任务剩余",
    "\n\n[系统提示] 这是最后一轮",
    "\n\n[系统提示] 上下文已用约",
    "\n\n[系统提示] 已达到最大推理轮次",
];

impl Message {
    /// Trims one-shot tail hints from `content` in place (see
    /// [`TRANSIENT_NOTE_MARKER`]). Returns true when anything was removed.
    pub fn strip_transient(&mut self) -> bool {
        let Some(content) = self.content.as_mut() else {
            return false;
        };
        let mut cut: Option<usize> = content.find(TRANSIENT_NOTE_MARKER);
        for prefix in LEGACY_TRANSIENT_PREFIXES {
            if let Some(pos) = content.find(prefix) {
                cut = Some(cut.map_or(pos, |c| c.min(pos)));
            }
        }
        match cut {
            Some(pos) => {
                content.truncate(pos);
                self.invalidate_tokens();
                true
            }
            None => false,
        }
    }

    /// Call whenever fields affecting [`Message::approx_tokens`] are mutated in place.
    pub fn invalidate_tokens(&self) {
        self.tokens_cache
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Clone of `messages` with all one-shot tail hints stripped, for persistence.
/// System messages are dropped by the caller as before.
pub fn persistable_messages(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| {
            let mut copy = m.clone();
            copy.strip_transient();
            copy
        })
        .collect()
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            tokens_cache: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            tokens_cache: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn assistant(text: impl Into<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(text.into()),
            tool_calls,
            tool_call_id: None,
            name: None,
            tokens_cache: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn tool_result(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(id.into()),
            name: None,
            tokens_cache: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Rough approximation of serialized size in tokens: ASCII ≈ 4 bytes per
    /// token, non-ASCII (CJK etc.) ≈ 1 token per 3-byte character. Computed
    /// arithmetically from field lengths: context compaction calls this on
    /// every turn, and serializing the whole history to JSON just to measure
    /// its length was a hot-path allocation sink.
    pub fn approx_tokens(&self) -> usize {
        let cached = self.tokens_cache.load(std::sync::atomic::Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let mut tokens = 8 + text_tokens(&self.role);
        if let Some(c) = &self.content {
            tokens += 3 + text_tokens(c);
        }
        if let Some(id) = &self.tool_call_id {
            tokens += 4 + text_tokens(id);
        }
        if let Some(name) = &self.name {
            tokens += 3 + text_tokens(name);
        }
        if let Some(calls) = &self.tool_calls {
            for call in calls {
                tokens += 12
                    + text_tokens(&call.id)
                    + text_tokens(&call.call_type)
                    + text_tokens(&call.function.name)
                    + text_tokens(&call.function.arguments);
            }
        }
        let tokens = tokens.max(1);
        self.tokens_cache
            .store(tokens, std::sync::atomic::Ordering::Relaxed);
        tokens
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_call_type")]
    pub call_type: String,
    pub function: FunctionCall,
    /// Parsed `function.arguments` cached across requests: Anthropic's body
    /// builder needs an object `input` on every turn, and context folding also
    /// inspects arguments. Malformed JSON caches as `{}` (matching prior behavior).
    #[serde(skip, default)]
    pub parsed_args: std::sync::Arc<std::sync::OnceLock<Value>>,
}

impl ToolCall {
    pub fn parsed_arguments(&self) -> &Value {
        self.parsed_args.get_or_init(|| {
            serde_json::from_str(&self.function.arguments).unwrap_or_else(|_| serde_json::json!({}))
        })
    }
}

fn default_call_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Prompt tokens served from the provider's prompt cache (KV reuse).
    pub cached_tokens: u64,
}

impl Usage {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }

    /// Percentage of prompt tokens served from cache (0–100, integer).
    pub fn cache_hit_percent(&self) -> u64 {
        if self.prompt_tokens == 0 {
            return 0;
        }
        (self.cached_tokens.saturating_mul(100) / self.prompt_tokens).min(100)
    }
}

#[derive(Debug, Clone, Default)]
pub struct AssistantResponse {
    /// User-visible answer text only. Never contains reasoning.
    pub text: String,
    /// Reasoning stream as a separate typed channel (pi-style thinking block):
    /// display/log only. It is never concatenated into `text`, never written to
    /// `Message` history, never persisted and never sent back to the model.
    pub thinking: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    /// Provider stop reason (`stop` / `length` / `tool_calls` / `end_turn` /
    /// `max_tokens` ...). Used to tell the model/user when the answer was cut
    /// off by the output token limit instead of finishing normally.
    pub stop_reason: Option<String>,
}

impl AssistantResponse {
    /// True when generation stopped because it hit the output token limit.
    pub fn truncated(&self) -> bool {
        matches!(
            self.stop_reason.as_deref(),
            Some("length") | Some("max_tokens")
        )
    }
}

/// Distinguishes model reasoning ("thinking") from user-visible answer text in
/// the streaming callback. Reasoning travels in its own channel (like pi's
/// typed `thinking` content block): it is never merged into answer text, never
/// persisted in `Message` history and never sent back to the model on later
/// turns (saves tokens and keeps the model's prompt prefix stable for cache
/// hits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    Text,
    Thinking,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Stream model output. `on_delta(kind, text)` is called for each visible
    /// answer fragment (`DeltaKind::Text`) and each reasoning fragment
    /// (`DeltaKind::Thinking`, a side channel kept out of `AssistantResponse::text`).
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> Result<AssistantResponse>;

    /// Non-streaming call used internally for context summarization.
    async fn complete(&self, messages: &[Message]) -> Result<String>;

    /// Bind subsequent requests to a stable session id. Gateways such as Magpie
    /// / OpenRouter use it to keep one conversation on the same upstream channel
    /// (so its prompt cache is reused) and to attribute requests. Providers that
    /// do not use affinity headers keep the default no-op.
    fn set_session(&self, _session: &str) {}

    /// Returns a provider handle whose affinity headers use a *derived* scope
    /// (e.g. `<parent>-sub<scope>`), or `None` when the provider has no
    /// affinity state worth isolating. Subagents call this so their different
    /// prompt prefix does not share (and evict) the parent's cache channel.
    fn scoped(&self, _scope: &str) -> Option<Arc<dyn LlmProvider>> {
        None
    }
}

/// Per-`provider/model` calibration factor mapping the local token estimate to
/// the provider's reported prompt tokens. Thresholds (default 65% / 80%, set
/// through `[compact]`) were driven by
/// the heuristic alone: over-estimating folds/summarizes early (irreversible
/// cache invalidation), under-estimating hits the window before compacting.
/// An exponential moving average over observed `prompt_tokens / estimate`
/// ratios keeps the estimate aligned with reality. Process-local: a fresh
/// process starts at 1.0 and re-learns within a couple of requests.
#[derive(Debug, Default)]
pub struct TokenCalibration {
    ratios: std::sync::Mutex<std::collections::HashMap<String, (f64, u32)>>,
}

impl TokenCalibration {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one observation `actual = prompt_tokens`, `estimated = local
    /// estimate` for `key` (`"provider/model"`). Returns the updated factor.
    pub fn observe(&self, key: &str, estimated: usize, actual: u64) -> f64 {
        if estimated == 0 || actual == 0 {
            return 1.0;
        }
        // Clamp single observations so one odd response cannot swing it wildly.
        let ratio = (actual as f64 / estimated as f64).clamp(0.3, 3.0);
        let Ok(mut map) = self.ratios.lock() else {
            return 1.0;
        };
        let entry = map.entry(key.to_string()).or_insert((ratio, 0));
        if entry.1 == 0 {
            entry.0 = ratio;
        } else {
            entry.0 = entry.0 * 0.7 + ratio * 0.3;
        }
        entry.1 = entry.1.saturating_add(1);
        clamp_factor(entry.0)
    }

    /// Current factor for `key`; 1.0 until at least two samples agree it
    /// differs from 1.0 (one sample could be a stray cache/provider quirk).
    pub fn factor(&self, key: &str) -> f64 {
        let Ok(map) = self.ratios.lock() else {
            return 1.0;
        };
        match map.get(key) {
            Some((ratio, samples)) if *samples >= 2 => clamp_factor(*ratio),
            _ => 1.0,
        }
    }
}

fn clamp_factor(ratio: f64) -> f64 {
    ratio.clamp(0.5, 2.0)
}

pub fn build_provider(config: &Config) -> Result<Box<dyn LlmProvider>> {
    let base_url = config.effective_base_url();
    let model = config.effective_model().to_string();
    // A custom base_url usually points at a local server (vLLM / llama.cpp / proxy)
    // that does not require a real key; fall back to a placeholder instead of failing.
    let key_or_local = |env: &str| -> Result<String> {
        match config.api_key_or_env() {
            Some(k) if !k.trim().is_empty() => Ok(k),
            _ if config.base_url.is_some() => Ok("local".to_string()),
            _ => Err(anyhow!(
                "{env} 未设置；请设置环境变量或在配置中指定 api_key（自定义 base_url 时可省略，或改用 --provider ollama）"
            )),
        }
    };
    match config.provider {
        ProviderKind::OpenAi => {
            let key = key_or_local("OPENAI_API_KEY")?;
            Ok(Box::new(
                openai::OpenAiProvider::new(
                    base_url,
                    key,
                    model,
                    config.max_output_tokens,
                    config.temperature,
                )
                .with_idle_timeout(config.stream_idle_timeout_secs),
            ))
        }
        ProviderKind::Anthropic => {
            let key = key_or_local("ANTHROPIC_API_KEY")?;
            Ok(Box::new(
                anthropic::AnthropicProvider::new(
                    base_url,
                    key,
                    model,
                    config.max_output_tokens,
                    config.temperature,
                )
                .with_idle_timeout(config.stream_idle_timeout_secs),
            ))
        }
        ProviderKind::Ollama => Ok(Box::new(
            ollama::OllamaProvider::new(
                base_url,
                model,
                config.max_output_tokens,
                config.temperature,
            )
            .with_idle_timeout(config.stream_idle_timeout_secs),
        )),
        ProviderKind::Magpie => {
            // The local Magpie gateway accepts loopback calls without a key; a
            // configured key (shared/LAN gateway or gateway key) is forwarded.
            let key = config
                .api_key_or_env()
                .filter(|k| !k.trim().is_empty())
                .unwrap_or_else(|| "magpie".to_string());
            // Accept Magpie-style `magpie/<model>` aliases as well as raw ids.
            let model = model.strip_prefix("magpie/").unwrap_or(&model).to_string();
            Ok(Box::new(
                openai::OpenAiProvider::with_headers_and_idle_timeout(
                    base_url,
                    key,
                    model,
                    config.max_output_tokens,
                    config.temperature,
                    &MAGPIE_CALLER_HEADERS,
                    config.stream_idle_timeout_secs,
                )
                .with_session_affinity()
                .with_instance(config.instance.as_deref().unwrap_or("")),
            ))
        }
    }
}

/// Headers that let Magpie attribute requests to `lac` in its usage view.
const MAGPIE_CALLER_HEADERS: [(&str, &str); 2] = [
    ("x-magpie-caller-agent", "lac"),
    ("x-magpie-caller-name", "lac"),
];

/// Largest number of retries after the first attempt for transient faults.
pub(crate) const MAX_RETRIES: u32 = 2;
/// First retry delay; doubled for every further attempt.
const RETRY_BASE_MS: u64 = 500;
/// Cap for a server supplied `Retry-After` (a misbehaving gateway must not
/// stall the CLI for minutes).
const RETRY_AFTER_CAP_MS: u64 = 30_000;

/// Exponential backoff for retry attempt `attempt` (0-based).
pub(crate) fn retry_backoff(attempt: u32) -> Duration {
    Duration::from_millis(RETRY_BASE_MS.saturating_mul(1u64 << attempt.min(5)))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    // Retry-After is delta-seconds or an HTTP date; only seconds are honoured.
    let secs: u64 = raw.parse().ok()?;
    Some(Duration::from_millis(
        secs.saturating_mul(1000).min(RETRY_AFTER_CAP_MS),
    ))
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error()
}

/// Sends a request built by `make`, retrying transient transport failures
/// (connection errors, 408/425/429/5xx) with exponential backoff and honouring
/// `Retry-After`. The final response is returned as-is (non-success statuses
/// are still reported by the caller via [`read_error`]).
pub(crate) async fn send_with_retry<F, Fut>(label: &str, make: F) -> Result<reqwest::Response>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    let mut attempt = 0u32;
    loop {
        match make().await {
            Ok(resp) => {
                let status = resp.status();
                if !is_retryable_status(status) || attempt >= MAX_RETRIES {
                    return Ok(resp);
                }
                let delay =
                    parse_retry_after(resp.headers()).unwrap_or_else(|| retry_backoff(attempt));
                crate::log::warn(
                    "llm.retry",
                    serde_json::json!({
                        "label": label,
                        "attempt": attempt + 1,
                        "status": status.as_u16(),
                        "delay_ms": delay.as_millis() as u64,
                    }),
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(err) => {
                let retryable = err.is_timeout() || err.is_connect() || err.is_request();
                if !retryable || attempt >= MAX_RETRIES {
                    return Err(anyhow!(err)).with_context(|| format!("calling {label} endpoint"));
                }
                let delay = retry_backoff(attempt);
                crate::log::warn(
                    "llm.retry",
                    serde_json::json!({
                        "label": label,
                        "attempt": attempt + 1,
                        "error": err.to_string(),
                        "delay_ms": delay.as_millis() as u64,
                    }),
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

/// Logs and waits before retrying a mid-stream read failure.
pub(crate) async fn retry_stream_after(label: &str, attempt: u32, error: &str) {
    let delay = retry_backoff(attempt);
    crate::log::warn(
        "llm.retry",
        serde_json::json!({
            "label": label,
            "attempt": attempt + 1,
            "error": error,
            "delay_ms": delay.as_millis() as u64,
        }),
    );
    tokio::time::sleep(delay).await;
}

/// Shared HTTP client: identifiable `User-Agent: lac/<version>` (Magpie and
/// other gateways key usage on it), optional default headers, and bounded
/// waits. There is deliberately no total request timeout (a long reasoning
/// answer legitimately streams for minutes); instead a short connect timeout
/// catches dead endpoints and `idle_timeout_secs` caps the silence between
/// two stream chunks so a stalled connection is still detected.
pub(crate) fn http_client(
    idle_timeout_secs: u64,
    headers: &[(&'static str, &'static str)],
) -> reqwest::Client {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            map.insert(n, v);
        }
    }
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(idle_timeout_secs.max(1)))
        .user_agent(concat!("lac/", env!("CARGO_PKG_VERSION")))
        .default_headers(map)
        .build()
        .unwrap_or_default()
}

/// Extracts a readable message from a provider error payload: either a plain
/// string or an object like `{"type":"overloaded_error","message":"..."}`.
pub(crate) fn error_message(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
    let kind = v
        .get("type")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty());
    match (kind, msg) {
        (Some(k), m) if !m.is_empty() => format!("{k}: {m}"),
        (_, m) if !m.is_empty() => m.to_string(),
        _ => v.to_string().chars().take(500).collect(),
    }
}

/// Accumulates partial tool call fragments coming from streaming APIs.
#[derive(Debug, Default)]
pub(crate) struct ToolCallAccumulator {
    pub slots: Vec<Option<(String, String, String)>>, // (id, name, arguments)
}

impl ToolCallAccumulator {
    pub fn push(&mut self, index: usize, id: Option<&str>, name: Option<&str>, args: Option<&str>) {
        if self.slots.len() <= index {
            self.slots.resize_with(index + 1, || None);
        }
        let slot =
            self.slots[index].get_or_insert_with(|| (String::new(), String::new(), String::new()));
        if let Some(v) = id {
            slot.0.push_str(v);
        }
        if let Some(v) = name {
            slot.1.push_str(v);
        }
        if let Some(v) = args {
            slot.2.push_str(v);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(|s| s.is_none())
    }

    pub fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .flatten()
            .filter(|(_, name, _)| !name.is_empty())
            .map(|(id, name, arguments)| ToolCall {
                id: if id.is_empty() {
                    format!("call_{}", name)
                } else {
                    id
                },
                call_type: "function".into(),
                function: FunctionCall { name, arguments },
                parsed_args: Default::default(),
            })
            .collect()
    }
}

pub(crate) async fn read_error(response: reqwest::Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    format!(
        "HTTP {status}: {}",
        body.chars().take(2000).collect::<String>()
    )
}

/// Borrowed function-tool payload shared by the OpenAI-compatible and Ollama
/// request bodies, so serializing a request never deep-clones the history or
/// builds an intermediate `Value` tree.
#[derive(Serialize)]
pub(crate) struct ToolPayload<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionPayload<'a>,
}

#[derive(Serialize)]
pub(crate) struct FunctionPayload<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub parameters: &'a Value,
}

pub(crate) fn function_tool_payloads(tools: &[ToolSchema]) -> Option<Vec<ToolPayload<'_>>> {
    if tools.is_empty() {
        return None;
    }
    Some(
        tools
            .iter()
            .map(|t| ToolPayload {
                kind: "function",
                function: FunctionPayload {
                    name: &t.name,
                    description: &t.description,
                    parameters: &t.parameters,
                },
            })
            .collect(),
    )
}

/// Incremental byte buffer that yields complete `\n`-terminated lines.
/// Unconsumed bytes are never re-scanned or shifted per line; decoding happens
/// once a line is complete, so a multi-byte UTF-8 character split across
/// network chunks is reassembled instead of being corrupted by a per-chunk
/// `from_utf8_lossy`.
pub(crate) struct LineBuffer {
    buf: Vec<u8>,
    start: usize,
}

impl LineBuffer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            start: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        } else if self.start >= 4096 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Next complete line without the trailing `\n` (a trailing `\r` is kept).
    pub fn next_line(&mut self) -> Option<&[u8]> {
        let rest = &self.buf[self.start..];
        let pos = rest.iter().position(|&b| b == b'\n')?;
        let line = &rest[..pos];
        self.start += pos + 1;
        Some(line)
    }
}

/// Strips the `\r` of CRLF line endings.
pub(crate) fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_approx_tokens_cache_invalidates_on_strip_transient() {
        let mut msg = Message::user(format!("问题{TRANSIENT_NOTE_MARKER}临时提示"));
        let before = msg.approx_tokens();
        assert_eq!(msg.approx_tokens(), before);
        assert!(msg.strip_transient());
        assert!(msg.approx_tokens() < before);
    }

    #[test]
    fn line_buffer_reassembles_split_utf8_and_handles_crlf() {
        let mut buf = LineBuffer::new();
        let data = "data: 中文\n".as_bytes();
        // Split in the middle of the 3-byte '中' character.
        let split = 6 + 1;
        buf.push(&data[..split]);
        assert!(buf.next_line().is_none());
        buf.push(&data[split..]);
        let line = buf.next_line().unwrap();
        assert_eq!(std::str::from_utf8(line).unwrap(), "data: 中文");
        assert!(buf.next_line().is_none());

        // A trailing partial line stays buffered until its newline arrives.
        buf.push(b"tail");
        assert!(buf.next_line().is_none());
        buf.push(b"\n");
        assert_eq!(buf.next_line().unwrap(), b"tail");
        assert!(buf.next_line().is_none());

        buf.push(b"a\r\nb\n\n");
        assert_eq!(trim_cr(buf.next_line().unwrap()), b"a");
        assert_eq!(buf.next_line().unwrap(), b"b");
        assert_eq!(buf.next_line().unwrap(), b"");
        assert!(buf.next_line().is_none());
    }

    #[test]
    fn retry_helpers_classify_transient_faults() {
        assert!(is_retryable_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(is_retryable_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(!is_retryable_status(reqwest::StatusCode::BAD_REQUEST));
        assert!(!is_retryable_status(reqwest::StatusCode::UNAUTHORIZED));
        assert_eq!(retry_backoff(0), Duration::from_millis(500));
        assert_eq!(retry_backoff(1), Duration::from_millis(1000));
        assert_eq!(retry_backoff(2), Duration::from_millis(2000));

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(2)));
        headers.insert(reqwest::header::RETRY_AFTER, "9999".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(RETRY_AFTER_CAP_MS))
        );
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn error_message_reads_string_and_object_errors() {
        assert_eq!(error_message(&serde_json::json!("boom")), "boom");
        assert_eq!(
            error_message(&serde_json::json!({"type":"overloaded_error","message":"busy"})),
            "overloaded_error: busy"
        );
        assert_eq!(
            error_message(&serde_json::json!({"message":"rate limited"})),
            "rate limited"
        );
    }

    #[test]
    fn approx_tokens_scales_with_payload() {
        let small = Message::user("hi");
        let large = Message::user("x".repeat(4000));
        assert!(small.approx_tokens() >= 1);
        assert!(large.approx_tokens() > small.approx_tokens() + 900);
    }

    #[test]
    fn token_calibration_learns_from_reported_usage() {
        let c = TokenCalibration::new();
        assert_eq!(c.factor("openai/m"), 1.0);
        // One sample is not enough to move the factor.
        c.observe("openai/m", 100, 150);
        assert_eq!(c.factor("openai/m"), 1.0);
        c.observe("openai/m", 100, 150);
        let f = c.factor("openai/m");
        assert!(f > 1.3 && f < 1.6, "factor {f}");
        // Other providers/models are independent.
        assert_eq!(c.factor("anthropic/claude"), 1.0);
        // Missing usage never moves the estimate.
        assert_eq!(c.observe("openai/m", 0, 100), 1.0);
        assert_eq!(c.observe("openai/m", 100, 0), 1.0);
        // Insane ratios are clamped to the supported range.
        let c2 = TokenCalibration::new();
        for _ in 0..10 {
            c2.observe("p/m", 100, 1_000_000);
        }
        assert!(c2.factor("p/m") <= 2.0);
    }
}
