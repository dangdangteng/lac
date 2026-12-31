use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use serde_json::{json, Value};

use super::{
    error_message, read_error, retry_stream_after, send_with_retry, trim_cr, AssistantResponse,
    DeltaKind, LineBuffer, Message, ToolCall, ToolSchema, Usage, MAX_RETRIES,
};

pub struct AnthropicProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    max_tokens: usize,
    temperature: Option<f32>,
    idle_timeout_secs: u64,
}

impl AnthropicProvider {
    pub fn new(
        base_url: String,
        api_key: String,
        model: String,
        max_tokens: usize,
        temperature: Option<f32>,
    ) -> Self {
        Self {
            client: super::http_client(120, &[]),
            base_url,
            api_key,
            model,
            max_tokens,
            temperature,
            idle_timeout_secs: 120,
        }
    }

    /// Sets the stream idle timeout (seconds without new data before failing).
    pub fn with_idle_timeout(mut self, secs: u64) -> Self {
        self.idle_timeout_secs = secs.max(1);
        self.client = super::http_client(self.idle_timeout_secs, &[]);
        self
    }

    /// Builds the Messages API body. `cache` marks the stable prefix (system
    /// prompt + tool schemas) with ephemeral prompt-cache breakpoints so
    /// multi-turn sessions reuse it instead of re-billing/re-prefilling it;
    /// one-off calls (`complete`, e.g. summarization) must not write cache.
    fn body(&self, messages: &[Message], tools: &[ToolSchema], stream: bool, cache: bool) -> Value {
        let mut system = String::new();
        // Anthropic requires alternating roles, so consecutive same-role
        // messages are merged as they are appended (no second pass, no cloning
        // of the previous content array).
        let mut merged: Vec<Value> = Vec::new();
        let mut last_role: &'static str = "";
        let mut push_blocks = |role: &'static str, blocks: Vec<Value>| {
            if last_role == role {
                if let Some(arr) = merged.last_mut().and_then(|m| m["content"].as_array_mut()) {
                    arr.extend(blocks);
                    return;
                }
            }
            last_role = role;
            merged.push(json!({ "role": role, "content": blocks }));
        };

        for msg in messages {
            match msg.role.as_str() {
                "system" => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(msg.content.as_deref().unwrap_or(""));
                }
                "tool" => push_blocks(
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.as_deref().unwrap_or_default(),
                        "content": msg.content.as_deref().unwrap_or_default()
                    })],
                ),
                "assistant" => {
                    let mut blocks: Vec<Value> = Vec::new();
                    if let Some(text) = msg.content.as_deref().filter(|s| !s.is_empty()) {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    if let Some(calls) = &msg.tool_calls {
                        for call in calls {
                            let input: Value = serde_json::from_str(&call.function.arguments)
                                .unwrap_or_else(|_| json!({}));
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.function.name,
                                "input": input
                            }));
                        }
                    }
                    if blocks.is_empty() {
                        // Nothing to send (e.g. an interrupted empty assistant turn);
                        // skipping keeps roles alternating.
                        continue;
                    }
                    push_blocks("assistant", blocks);
                }
                _ => push_blocks(
                    "user",
                    vec![json!({
                        "type": "text",
                        "text": msg.content.as_deref().unwrap_or("")
                    })],
                ),
            }
        }

        // Rolling cache breakpoint on the last block of the latest message:
        // together with the system + last tool breakpoints this stays within
        // Anthropic's limit of 4 and lets each new turn reuse the whole
        // conversation prefix instead of re-prefilling it. The breakpoint
        // rolls forward with every turn, always ending at the newest message.
        if cache {
            if let Some(last_block) = merged
                .last_mut()
                .and_then(|m| m["content"].as_array_mut())
                .and_then(|blocks| blocks.last_mut())
            {
                last_block["cache_control"] = json!({"type": "ephemeral"});
            }
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": merged,
            "stream": stream
        });
        if !system.is_empty() {
            body["system"] = if cache {
                json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": {"type": "ephemeral"}
                }])
            } else {
                json!(system)
            };
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if !tools.is_empty() {
            let mut list: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters
                    })
                })
                .collect();
            if cache {
                if let Some(last) = list.last_mut() {
                    last["cache_control"] = json!({"type": "ephemeral"});
                }
            }
            body["tools"] = Value::Array(list);
        }
        body
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        send_with_retry("Anthropic messages", || async {
            self.client
                .post(format!("{}/messages", self.base_url))
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .json(body)
                .send()
                .await
        })
        .await
    }
}

type ToolBlock = Option<(String, String, String)>; // (id, name, json args)

/// Consumes every complete SSE line currently buffered and dispatches complete
/// event blocks (blank-line separated).
#[allow(clippy::too_many_arguments)]
fn drain_events(
    buffer: &mut LineBuffer,
    event_type: &mut String,
    data: &mut String,
    text: &mut String,
    thinking: &mut String,
    usage: &mut Usage,
    blocks: &mut Vec<ToolBlock>,
    stop_reason: &mut Option<String>,
    on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
) -> Result<()> {
    while let Some(raw) = buffer.next_line() {
        let Ok(line) = std::str::from_utf8(trim_cr(raw)) else {
            continue;
        };
        if line.is_empty() {
            if !data.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    apply_event(
                        event_type,
                        &v,
                        text,
                        thinking,
                        usage,
                        blocks,
                        stop_reason,
                        on_delta,
                    )?;
                }
            }
            event_type.clear();
            data.clear();
            continue;
        }
        if let Some(v) = line.strip_prefix("event:") {
            event_type.clear();
            event_type.push_str(v.trim());
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push_str(v.trim());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_event(
    event_type: &str,
    v: &Value,
    text: &mut String,
    thinking: &mut String,
    usage: &mut Usage,
    blocks: &mut Vec<ToolBlock>,
    stop_reason: &mut Option<String>,
    on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
) -> Result<()> {
    match event_type {
        "error" => {
            return Err(anyhow!(
                "Anthropic 流返回错误：{}",
                error_message(&v["error"])
            ));
        }
        "message_start" => {
            let u = &v["message"]["usage"];
            usage.prompt_tokens = u["input_tokens"].as_u64().unwrap_or(0);
            usage.cached_tokens = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
        }
        "content_block_start" => {
            let idx = v["index"].as_u64().unwrap_or(0) as usize;
            let block = &v["content_block"];
            if block["type"] == "tool_use" {
                if blocks.len() <= idx {
                    blocks.resize_with(idx + 1, || None);
                }
                blocks[idx] = Some((
                    block["id"].as_str().unwrap_or("").to_string(),
                    block["name"].as_str().unwrap_or("").to_string(),
                    String::new(),
                ));
            }
        }
        "content_block_delta" => {
            let idx = v["index"].as_u64().unwrap_or(0) as usize;
            let delta = &v["delta"];
            match delta["type"].as_str() {
                Some("text_delta") => {
                    if let Some(t) = delta["text"].as_str() {
                        text.push_str(t);
                        on_delta(DeltaKind::Text, t);
                    }
                }
                Some("thinking_delta") => {
                    if let Some(t) = delta["thinking"].as_str() {
                        if !t.is_empty() {
                            // Separate typed thinking channel (pi-style): display
                            // only, never appended to the answer `text`.
                            thinking.push_str(t);
                            on_delta(DeltaKind::Thinking, t);
                        }
                    }
                }
                Some("input_json_delta") => {
                    if let Some(part) = delta["partial_json"].as_str() {
                        if let Some(slot) = blocks.get_mut(idx).and_then(|b| b.as_mut()) {
                            slot.2.push_str(part);
                        }
                    }
                }
                _ => {}
            }
        }
        "message_delta" => {
            usage.completion_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0);
            if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                if !reason.is_empty() {
                    *stop_reason = Some(reason.to_string());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[async_trait::async_trait]
impl super::LlmProvider for AnthropicProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> Result<AssistantResponse> {
        let mut attempt = 0u32;
        loop {
            let resp = self.send(&self.body(messages, tools, true, true)).await?;
            if !resp.status().is_success() {
                return Err(anyhow!(read_error(resp).await));
            }
            let mut stream = resp.bytes_stream();
            let mut buffer = LineBuffer::new();
            let mut text = String::new();
            let mut thinking = String::new();
            let mut usage = Usage::default();
            let mut blocks: Vec<ToolBlock> = Vec::new();
            let mut event_type = String::new();
            let mut data = String::new();
            let mut stop_reason = None;
            let mut stream_error: Option<reqwest::Error> = None;

            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => {
                        buffer.push(&chunk);
                        drain_events(
                            &mut buffer,
                            &mut event_type,
                            &mut data,
                            &mut text,
                            &mut thinking,
                            &mut usage,
                            &mut blocks,
                            &mut stop_reason,
                            on_delta,
                        )?;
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
                    || blocks.iter().any(|b| b.is_some())
                    || stop_reason.is_some();
                if !produced && attempt < MAX_RETRIES {
                    retry_stream_after("Anthropic stream", attempt, &err.to_string()).await;
                    attempt += 1;
                    continue;
                }
                return Err(anyhow!(err)).context("reading SSE");
            }
            // Terminate a final block even if the stream did not end with a blank line.
            buffer.push(b"\n\n");
            drain_events(
                &mut buffer,
                &mut event_type,
                &mut data,
                &mut text,
                &mut thinking,
                &mut usage,
                &mut blocks,
                &mut stop_reason,
                on_delta,
            )?;
            let tool_calls = blocks
                .into_iter()
                .flatten()
                .filter(|(_, name, _)| !name.is_empty())
                .map(|(id, name, arguments)| ToolCall {
                    id,
                    call_type: "function".into(),
                    function: super::FunctionCall {
                        name,
                        arguments: if arguments.is_empty() {
                            "{}".into()
                        } else {
                            arguments
                        },
                    },
                })
                .collect();
            return Ok(AssistantResponse {
                text,
                thinking,
                tool_calls,
                usage,
                stop_reason,
            });
        }
    }

    async fn complete(&self, messages: &[Message]) -> Result<String> {
        let resp = self.send(&self.body(messages, &[], false, false)).await?;
        if !resp.status().is_success() {
            return Err(anyhow!(read_error(resp).await));
        }
        let data: Value = resp.json().await?;
        if data["type"] == "error" {
            return Err(anyhow!(
                "Anthropic 返回错误：{}",
                error_message(&data["error"])
            ));
        }
        let text = data["content"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_tool_results_and_merges_roles() {
        let p = AnthropicProvider::new("http://x".into(), "k".into(), "m".into(), 100, None);
        let body = p.body(
            &[
                Message::system("be concise"),
                Message::user("hi"),
                Message::tool_result("t1", "ok"),
                Message::user("again"),
            ],
            &[],
            false,
            false,
        );
        assert_eq!(body["system"], "be concise");
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"][0]["type"], "text");
        assert_eq!(msgs[0]["content"][0]["text"], "hi");
        assert_eq!(msgs[0]["content"][1]["type"], "tool_result");
        assert_eq!(msgs[0]["content"][2]["text"], "again");

        // Consecutive assistant messages merge into one assistant turn.
        let body = p.body(
            &[
                Message::user("q"),
                Message::assistant("a1", None),
                Message::assistant("a2", None),
            ],
            &[],
            false,
            false,
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn chat_marks_stable_prefix_for_prompt_cache() {
        let p = AnthropicProvider::new("http://x".into(), "k".into(), "m".into(), 100, None);
        let tools = [ToolSchema {
            name: "read_file".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = p.body(
            &[Message::system("sys"), Message::user("hi")],
            &tools,
            true,
            true,
        );
        assert_eq!(body["system"][0]["type"], "text");
        assert_eq!(body["system"][0]["text"], "sys");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        // Rolling breakpoint on the latest message block caches the history too.
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs.last().unwrap()["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        // Older messages keep no breakpoint (only the latest is marked).
        let multi = p.body(
            &[
                Message::system("sys"),
                Message::user("u1"),
                Message::assistant("a1", None),
                Message::user("u2"),
            ],
            &tools,
            true,
            true,
        );
        let msgs = multi["messages"].as_array().unwrap();
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
        assert!(msgs[1]["content"][0].get("cache_control").is_none());
        // Only the newest message carries the rolling breakpoint.
        assert_eq!(
            msgs.last().unwrap()["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        // One-off (complete) requests must not write a cache entry.
        let plain = p.body(
            &[Message::system("sys"), Message::user("hi")],
            &tools,
            false,
            false,
        );
        assert_eq!(plain["system"], "sys");
        assert!(plain["tools"][0].get("cache_control").is_none());
        assert!(plain["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
    }

    #[test]
    fn drains_sse_events_spanning_chunks() {
        let mut buffer = LineBuffer::new();
        let mut event_type = String::new();
        let mut data = String::new();
        let mut text = String::new();
        let mut accumulated = String::new();
        let mut usage = Usage::default();
        let mut blocks = Vec::new();
        let mut stop_reason = None;
        let streamed = std::sync::Mutex::new(String::new());
        let thinking = std::sync::Mutex::new(String::new());
        let mut on_delta = |kind: DeltaKind, d: &str| match kind {
            DeltaKind::Text => streamed.lock().unwrap().push_str(d),
            DeltaKind::Thinking => thinking.lock().unwrap().push_str(d),
        };
        let raw = "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n\
                   event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"想一下\"}}\n\n\
                   event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好\"}}\n\n";
        let bytes = raw.as_bytes();

        // Split at arbitrary byte boundaries, including inside UTF-8 characters.
        for chunk in bytes.chunks(7) {
            buffer.push(chunk);
            drain_events(
                &mut buffer,
                &mut event_type,
                &mut data,
                &mut text,
                &mut accumulated,
                &mut usage,
                &mut blocks,
                &mut stop_reason,
                &mut on_delta,
            )
            .unwrap();
        }
        assert_eq!(text, "你好");
        assert_eq!(streamed.lock().unwrap().as_str(), "你好");
        assert_eq!(thinking.lock().unwrap().as_str(), "想一下");
        assert_eq!(accumulated, "想一下");
        assert!(!text.contains("想一下"));
        assert_eq!(usage.prompt_tokens, 5);
        assert!(blocks.is_empty());

        // error events become Err instead of a silent empty answer.
        buffer.push(
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n",
        );
        let err = drain_events(
            &mut buffer,
            &mut event_type,
            &mut data,
            &mut text,
            &mut accumulated,
            &mut usage,
            &mut blocks,
            &mut stop_reason,
            &mut on_delta,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("busy"), "{err}");
    }
}
