use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

use super::{
    error_message, function_tool_payloads, read_error, retry_stream_after, send_with_retry,
    trim_cr, AssistantResponse, DeltaKind, LineBuffer, Message, ToolCallAccumulator, ToolPayload,
    ToolSchema, Usage, MAX_RETRIES,
};

/// Borrowed request payload: serialized in one pass directly from the history
/// (no intermediate `Value` tree, no cloning of messages or tool schemas).
#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    stream: bool,
    max_tokens: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolPayload<'a>>>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    max_tokens: usize,
    temperature: Option<f32>,
    /// Send session affinity headers (`session_id`, `x-client-request-id`,
    /// `x-session-affinity`). Enabled for Magpie so a conversation stays on the
    /// same upstream channel and reuses its prompt cache across turns.
    affinity: bool,
    session: std::sync::RwLock<Option<String>>,
    /// Optional `--instance` label forwarded as `x-lac-instance` header.
    instance: Option<String>,
    /// Default headers applied to every request (rebuilt with the client when
    /// the idle timeout changes).
    headers: Vec<(&'static str, &'static str)>,
    /// Max silence between two stream chunks before giving up.
    idle_timeout_secs: u64,
}

impl OpenAiProvider {
    pub fn new(
        base_url: String,
        api_key: String,
        model: String,
        max_tokens: usize,
        temperature: Option<f32>,
    ) -> Self {
        Self::with_headers(base_url, api_key, model, max_tokens, temperature, &[])
    }

    /// Like `new`, plus default headers sent on every request (e.g. Magpie
    /// caller identification so usage is attributed to `lac`).
    pub fn with_headers(
        base_url: String,
        api_key: String,
        model: String,
        max_tokens: usize,
        temperature: Option<f32>,
        headers: &[(&'static str, &'static str)],
    ) -> Self {
        Self::with_headers_and_idle_timeout(
            base_url,
            api_key,
            model,
            max_tokens,
            temperature,
            headers,
            120,
        )
    }

    /// Single-pass construction: avoids building one `reqwest::Client` only to
    /// discard it in `with_idle_timeout` right after.
    #[allow(clippy::too_many_arguments)]
    pub fn with_headers_and_idle_timeout(
        base_url: String,
        api_key: String,
        model: String,
        max_tokens: usize,
        temperature: Option<f32>,
        headers: &[(&'static str, &'static str)],
        idle_timeout_secs: u64,
    ) -> Self {
        let idle_timeout_secs = idle_timeout_secs.max(1);
        Self {
            client: super::http_client(idle_timeout_secs, headers),
            base_url,
            api_key,
            model,
            max_tokens,
            temperature,
            affinity: false,
            session: std::sync::RwLock::new(None),
            instance: None,
            headers: headers.to_vec(),
            idle_timeout_secs,
        }
    }

    /// Sets the stream idle timeout (seconds without new data before failing).
    pub fn with_idle_timeout(mut self, secs: u64) -> Self {
        self.idle_timeout_secs = secs.max(1);
        self.client = super::http_client(self.idle_timeout_secs, &self.headers);
        self
    }

    /// Enables session affinity headers (see [`OpenAiProvider::affinity`]).
    pub fn with_session_affinity(mut self) -> Self {
        self.affinity = true;
        self
    }

    /// Sets an instance label sent as `x-lac-instance` (when header-safe).
    pub fn with_instance(mut self, instance: &str) -> Self {
        let clean: String = instance
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(48)
            .collect();
        self.instance = (!clean.is_empty()).then_some(clean);
        self
    }

    fn request<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolSchema],
        stream: bool,
    ) -> ChatRequest<'a> {
        ChatRequest {
            model: &self.model,
            messages,
            stream,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            stream_options: stream.then_some(StreamOptions {
                include_usage: true,
            }),
            tools: function_tool_payloads(tools),
        }
    }

    async fn send<R: Serialize>(&self, body: &R) -> Result<reqwest::Response> {
        send_with_retry("OpenAI-compatible chat", || async {
            let mut req = self
                .client
                .post(format!("{}/chat/completions", self.base_url))
                .bearer_auth(&self.api_key)
                .json(body);
            for (name, value) in self.affinity_headers() {
                req = req.header(name, value);
            }
            if let Some(instance) = &self.instance {
                req = req.header("x-lac-instance", instance);
            }
            req.send().await
        })
        .await
    }

    /// Session affinity headers sent with every request when enabled and bound.
    fn affinity_headers(&self) -> Vec<(&'static str, String)> {
        if !self.affinity {
            return Vec::new();
        }
        let Some(id) = self.session.read().ok().and_then(|s| s.clone()) else {
            return Vec::new();
        };
        if id.is_empty() {
            return Vec::new();
        }
        vec![
            ("session_id", id.clone()),
            ("x-client-request-id", id.clone()),
            ("x-session-affinity", id),
        ]
    }
}

/// Borrowed SSE frame: only fields actually used are deserialized, and string
/// payloads borrow straight from the line buffer (Cow only allocates when the
/// provider escapes characters). Parsing a full `serde_json::Value` DOM per
/// token was a major CPU/allocation hotspot on long streams.
#[derive(Deserialize)]
struct SseChunk<'a> {
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default, borrow)]
    choices: Vec<SseChoice<'a>>,
}

#[derive(Deserialize)]
struct SseChoice<'a> {
    #[serde(default, borrow)]
    delta: SseDelta<'a>,
    #[serde(default, borrow)]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
struct SseDelta<'a> {
    #[serde(default, borrow)]
    content: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    tool_calls: Option<Vec<SseToolCall<'a>>>,
}

#[derive(Deserialize)]
struct SseToolCall<'a> {
    #[serde(default)]
    index: Option<u64>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    function: SseFunction<'a>,
}

#[derive(Deserialize, Default)]
struct SseFunction<'a> {
    #[serde(default, borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    arguments: Option<Cow<'a, str>>,
}

#[allow(clippy::too_many_arguments)]
fn apply_sse_line(
    line: &str,
    usage: &mut Usage,
    text: &mut String,
    thinking: &mut String,
    acc: &mut ToolCallAccumulator,
    stop_reason: &mut Option<String>,
    on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
) -> Result<()> {
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(());
    }
    let Ok(chunk) = serde_json::from_str::<SseChunk<'_>>(data) else {
        return Ok(());
    };
    if let Some(err) = chunk.error.filter(|e| !e.is_null()) {
        return Err(anyhow!("模型流返回错误：{}", error_message(&err)));
    }
    if let Some(u) = chunk.usage {
        *usage = parse_usage(&u);
    }
    let Some(choice) = chunk.choices.into_iter().next() else {
        return Ok(());
    };
    if let Some(reason) = choice.finish_reason.as_deref().filter(|r| !r.is_empty()) {
        *stop_reason = Some(reason.to_string());
    }
    let delta = choice.delta;
    // Reasoning models (DeepSeek / OpenReasoning / OpenRouter) stream their
    // thinking under `reasoning_content` or `reasoning`. Keep it in its own
    // channel (never appended to `text`, never replayed as content, matching
    // pi's typed thinking block).
    if let Some(t) = delta
        .reasoning_content
        .as_deref()
        .or(delta.reasoning.as_deref())
        .filter(|t| !t.is_empty())
    {
        thinking.push_str(t);
        on_delta(DeltaKind::Thinking, t);
    }
    if let Some(t) = delta.content.as_deref().filter(|t| !t.is_empty()) {
        text.push_str(t);
        on_delta(DeltaKind::Text, t);
    }
    if let Some(calls) = delta.tool_calls {
        for call in calls {
            let idx = call.index.unwrap_or(0) as usize;
            acc.push(
                idx,
                call.id.as_deref(),
                call.function.name.as_deref(),
                call.function.arguments.as_deref(),
            );
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl super::LlmProvider for OpenAiProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> Result<AssistantResponse> {
        let mut attempt = 0u32;
        loop {
            let req = self.request(messages, tools, true);
            let resp = self.send(&req).await?;
            if !resp.status().is_success() {
                return Err(anyhow!(read_error(resp).await));
            }
            let is_sse = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.contains("event-stream"))
                .unwrap_or(false);

            if !is_sse {
                let data: Value = resp.json().await.context("parsing non-stream response")?;
                if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
                    return Err(anyhow!("模型返回错误：{}", error_message(err)));
                }
                let message = &data["choices"][0]["message"];
                let mut thinking = String::new();
                if let Some(r) = message["reasoning_content"]
                    .as_str()
                    .or_else(|| message["reasoning"].as_str())
                {
                    if !r.is_empty() {
                        thinking.push_str(r);
                        on_delta(DeltaKind::Thinking, r);
                    }
                }
                let text = message["content"].as_str().unwrap_or("").to_string();
                if !text.is_empty() {
                    on_delta(DeltaKind::Text, &text);
                }
                let tool_calls = data["choices"][0]["message"]["tool_calls"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .filter_map(|(i, v)| {
                                Some(super::ToolCall {
                                    id: v["id"]
                                        .as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| format!("call_{i}")),
                                    call_type: "function".into(),
                                    function: super::FunctionCall {
                                        name: v["function"]["name"].as_str()?.into(),
                                        arguments: v["function"]["arguments"]
                                            .as_str()
                                            .unwrap_or("{}")
                                            .into(),
                                    },
                                    parsed_args: Default::default(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let stop_reason = data["choices"][0]["finish_reason"]
                    .as_str()
                    .map(str::to_string);
                return Ok(AssistantResponse {
                    text,
                    thinking,
                    tool_calls,
                    usage: parse_usage(&data["usage"]),
                    stop_reason,
                });
            }

            let mut stream = resp.bytes_stream();
            let mut buffer = LineBuffer::new();
            let mut text = String::new();
            let mut thinking = String::new();
            let mut acc = ToolCallAccumulator::default();
            let mut usage = Usage::default();
            let mut stop_reason = None;
            let mut stream_error: Option<reqwest::Error> = None;

            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => {
                        buffer.push(&chunk);
                        while let Some(raw) = buffer.next_line() {
                            if let Ok(line) = std::str::from_utf8(trim_cr(raw)) {
                                apply_sse_line(
                                    line,
                                    &mut usage,
                                    &mut text,
                                    &mut thinking,
                                    &mut acc,
                                    &mut stop_reason,
                                    on_delta,
                                )?;
                            }
                        }
                    }
                    Err(err) => {
                        stream_error = Some(err);
                        break;
                    }
                }
            }
            if let Some(err) = stream_error {
                let produced = !text.is_empty()
                    || !thinking.is_empty()
                    || !acc.is_empty()
                    || stop_reason.is_some();
                if !produced && attempt < MAX_RETRIES {
                    retry_stream_after("OpenAI-compatible stream", attempt, &err.to_string()).await;
                    attempt += 1;
                    continue;
                }
                return Err(anyhow!(err)).context("reading SSE stream");
            }
            // Flush a final line that was not newline-terminated.
            buffer.push(b"\n");
            while let Some(raw) = buffer.next_line() {
                if let Ok(line) = std::str::from_utf8(trim_cr(raw)) {
                    apply_sse_line(
                        line,
                        &mut usage,
                        &mut text,
                        &mut thinking,
                        &mut acc,
                        &mut stop_reason,
                        on_delta,
                    )?;
                }
            }
            return Ok(AssistantResponse {
                text,
                thinking,
                tool_calls: acc.finish(),
                usage,
                stop_reason,
            });
        }
    }

    async fn complete(&self, messages: &[Message]) -> Result<String> {
        let req = self.request(messages, &[], false);
        let resp = self.send(&req).await?;
        if !resp.status().is_success() {
            return Err(anyhow!(read_error(resp).await));
        }
        let data: Value = resp.json().await?;
        if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
            return Err(anyhow!("模型返回错误：{}", error_message(err)));
        }
        Ok(data["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    fn set_session(&self, session: &str) {
        if let Ok(mut slot) = self.session.write() {
            *slot = (!session.is_empty()).then(|| session.to_string());
        }
    }

    fn scoped(&self, scope: &str) -> Option<std::sync::Arc<dyn super::LlmProvider>> {
        let derived = self.derived_session(scope)?;
        // Reuse the parent's reqwest::Client (cheap Arc clone): headers and
        // idle timeout are identical, so subagents share the connection pool
        // while `affinity` + derived session keep their upstream channel isolated.
        let mut child = Self {
            client: self.client.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            affinity: true,
            session: std::sync::RwLock::new(None),
            instance: self.instance.clone(),
            headers: self.headers.clone(),
            idle_timeout_secs: self.idle_timeout_secs,
        };
        if let Some(instance) = &self.instance {
            child = child.with_instance(instance);
        }
        child.set_session(&derived);
        Some(std::sync::Arc::new(child))
    }
}

impl OpenAiProvider {
    /// Affinity id for a derived scope (`<parent>-<scope>`), or `None` when
    /// affinity is disabled or the scope is empty.
    fn derived_session(&self, scope: &str) -> Option<String> {
        if !self.affinity || scope.is_empty() {
            return None;
        }
        let parent = self
            .session
            .read()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_else(|| "lac".to_string());
        Some(format!("{parent}-{scope}"))
    }
}

fn parse_usage(v: &Value) -> Usage {
    let cached = v["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| v["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| v["cache_read_input_tokens"].as_u64())
        .or_else(|| v["input_tokens_details"]["cached_tokens"].as_u64())
        .unwrap_or(0);
    Usage {
        prompt_tokens: v["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: v["completion_tokens"].as_u64().unwrap_or(0),
        cached_tokens: cached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_sse_line_handles_escaped_text_usage_and_tool_calls() {
        let mut usage = Usage::default();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut acc = ToolCallAccumulator::default();
        let mut stop = None;
        let mut deltas = Vec::new();
        let mut cb = |kind, s: &str| deltas.push((kind, s.to_string()));
        let mut feed = |line: &str| {
            apply_sse_line(
                line,
                &mut usage,
                &mut text,
                &mut thinking,
                &mut acc,
                &mut stop,
                &mut cb,
            )
            .unwrap();
        };
        feed(r#"data: {"choices":[{"delta":{"reasoning_content":"think"}}]}"#);
        feed(r#"data: {"choices":[{"delta":{"content":"a\"b\nc"}}]}"#);
        feed(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":42,"prompt_tokens_details":{"cached_tokens":10},"completion_tokens":5}}"#,
        );
        feed("data: [DONE]");
        drop(cb);
        assert_eq!(thinking, "think");
        assert_eq!(text, "a\"b\nc");
        assert_eq!(usage.prompt_tokens, 42);
        assert_eq!(usage.cached_tokens, 10);
        assert_eq!(stop.as_deref(), Some("tool_calls"));
        assert_eq!(deltas.len(), 2);
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "read_file");
    }
    use crate::llm::Message;

    #[test]
    fn serializes_request_without_extra_clones() {
        let p = OpenAiProvider::new("http://localhost".into(), "k".into(), "m".into(), 100, None);
        let tools = [ToolSchema {
            name: "read".into(),
            description: "read file".into(),
            parameters: serde_json::json!({"type":"object"}),
        }];
        let messages = [Message::user("hi")];
        let streamed = serde_json::to_value(p.request(&messages, &tools, true)).unwrap();
        assert_eq!(streamed["tools"][0]["function"]["name"], "read");
        assert_eq!(streamed["stream_options"]["include_usage"], true);
        assert_eq!(streamed["messages"][0]["content"], "hi");
        let plain = serde_json::to_value(p.request(&messages, &[], false)).unwrap();
        assert!(plain.get("tools").is_none());
        assert!(plain.get("stream_options").is_none());
        assert!(plain.get("temperature").is_none());
    }

    #[test]
    fn session_affinity_headers_follow_binding() {
        use super::super::LlmProvider;
        let p = OpenAiProvider::new("http://localhost".into(), "k".into(), "m".into(), 100, None);
        p.set_session("sess-1");
        // Disabled by default (plain OpenAI-compatible endpoints).
        assert!(p.affinity_headers().is_empty());

        let p = p.with_session_affinity();
        // Clearing the id leaves no headers.
        p.set_session("");
        assert!(p.affinity_headers().is_empty());
        p.set_session("20261230-125119-e76d");
        let headers = p.affinity_headers();
        let names: Vec<&str> = headers.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            names,
            ["session_id", "x-client-request-id", "x-session-affinity"]
        );
        assert!(headers.iter().all(|(_, v)| v == "20261230-125119-e76d"));
        // Clearing the id removes the headers again.
        p.set_session("");
        assert!(p.affinity_headers().is_empty());
    }

    #[test]
    fn scoped_derives_an_isolated_affinity_id() {
        use super::super::LlmProvider;
        let plain =
            OpenAiProvider::new("http://localhost".into(), "k".into(), "m".into(), 100, None);
        assert!(plain.derived_session("sub0-0").is_none());
        let p = plain.with_session_affinity();
        // Unbound providers derive from the generic "lac" root.
        assert_eq!(p.derived_session("sub0-0").as_deref(), Some("lac-sub0-0"));
        p.set_session("20261230-125119-e76d");
        assert_eq!(
            p.derived_session("sub0-1").as_deref(),
            Some("20261230-125119-e76d-sub0-1")
        );
        assert!(p.scoped("sub0-1").is_some());
        assert!(p.scoped("").is_none());
        // The parent keeps its own binding.
        assert!(p
            .affinity_headers()
            .iter()
            .all(|(_, v)| v == "20261230-125119-e76d"));
    }

    #[test]
    fn applies_sse_tool_call_deltas() {
        let mut usage = Usage::default();
        let mut text = String::new();
        let mut acc = ToolCallAccumulator::default();
        let seen = std::sync::Mutex::new(String::new());
        let thinking = std::sync::Mutex::new(String::new());
        let mut on_delta = |kind: DeltaKind, d: &str| match kind {
            DeltaKind::Text => seen.lock().unwrap().push_str(d),
            DeltaKind::Thinking => thinking.lock().unwrap().push_str(d),
        };
        let lines = [
            r#"data: {"choices":[{"delta":{"reasoning_content":"先想"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"he"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"llo"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"skill","arguments":"{\"name\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"commit\"}"}}]}}],"usage":{"prompt_tokens":7,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4}}}"#,
            "data: [DONE]",
        ];
        let mut accumulated_thinking = String::new();
        let mut stop_reason = None;
        for line in lines {
            apply_sse_line(
                line,
                &mut usage,
                &mut text,
                &mut accumulated_thinking,
                &mut acc,
                &mut stop_reason,
                &mut on_delta,
            )
            .unwrap();
        }
        assert!(stop_reason.is_none());
        assert_eq!(text, "hello");
        assert_eq!(seen.lock().unwrap().as_str(), "hello");
        assert_eq!(thinking.lock().unwrap().as_str(), "先想");
        assert_eq!(accumulated_thinking, "先想");
        assert!(!text.contains("先想"));
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.cached_tokens, 4);
        assert_eq!(usage.cache_hit_percent(), 57);

        // finish_reason / error payloads are surfaced instead of ignored.
        let mut stop_reason = None;
        apply_sse_line(
            r#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            &mut usage,
            &mut text,
            &mut accumulated_thinking,
            &mut acc,
            &mut stop_reason,
            &mut on_delta,
        )
        .unwrap();
        assert_eq!(stop_reason.as_deref(), Some("length"));
        let err = apply_sse_line(
            r#"data: {"error":{"message":"upstream overloaded","type":"server_error"}}"#,
            &mut usage,
            &mut text,
            &mut accumulated_thinking,
            &mut acc,
            &mut stop_reason,
            &mut on_delta,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("upstream overloaded"), "{err}");
        assert_eq!(seen.lock().unwrap().as_str(), "hello");
        assert_eq!(thinking.lock().unwrap().as_str(), "先想");

        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(calls[0].function.name, "skill");
        assert_eq!(calls[0].function.arguments, r#"{"name":"commit"}"#);
    }
    #[test]
    fn instance_label_is_header_safe() {
        let p = OpenAiProvider::new("http://localhost".into(), "k".into(), "m".into(), 100, None)
            .with_instance("worker 1/测试");
        assert_eq!(p.instance.as_deref(), Some("worker1"));
        let blank =
            OpenAiProvider::new("http://localhost".into(), "k".into(), "m".into(), 100, None)
                .with_instance("   ");
        assert!(blank.instance.is_none());
    }
}
