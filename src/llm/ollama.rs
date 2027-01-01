use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;

use super::{
    error_message, function_tool_payloads, read_error, retry_stream_after, send_with_retry,
    trim_cr, AssistantResponse, DeltaKind, LineBuffer, Message, ToolCall, ToolPayload, ToolSchema,
    Usage, MAX_RETRIES,
};

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    stream: bool,
    options: Options,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolPayload<'a>>>,
}

#[derive(Serialize)]
struct Options {
    num_predict: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

pub struct OllamaProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    max_tokens: usize,
    temperature: Option<f32>,
    idle_timeout_secs: u64,
}

impl OllamaProvider {
    pub fn new(
        base_url: String,
        model: String,
        max_tokens: usize,
        temperature: Option<f32>,
    ) -> Self {
        Self {
            client: super::http_client(120, &[]),
            base_url,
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
            options: Options {
                num_predict: self.max_tokens,
                temperature: self.temperature,
            },
            tools: function_tool_payloads(tools),
        }
    }

    async fn send<R: Serialize>(&self, body: &R) -> Result<reqwest::Response> {
        send_with_retry("Ollama chat", || async {
            self.client
                .post(format!("{}/api/chat", self.base_url))
                .json(body)
                .send()
                .await
        })
        .await
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_line(
    line: &str,
    text: &mut String,
    thinking: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    usage: &mut Usage,
    stop_reason: &mut Option<String>,
    on_delta: &mut (dyn FnMut(DeltaKind, &str) + Send),
) -> Result<()> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(());
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Ok(());
    };
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(anyhow!("Ollama 返回错误：{}", error_message(err)));
    }
    if let Some(t) = v["message"]["thinking"].as_str() {
        if !t.is_empty() {
            // Separate thinking channel (pi-style): never appended to `text`.
            thinking.push_str(t);
            on_delta(DeltaKind::Thinking, t);
        }
    }
    if let Some(t) = v["message"]["content"].as_str() {
        if !t.is_empty() {
            text.push_str(t);
            on_delta(DeltaKind::Text, t);
        }
    }
    if let Some(calls) = v["message"]["tool_calls"].as_array() {
        for (i, c) in calls.iter().enumerate() {
            let name = c["function"]["name"].as_str().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let args = match &c["function"]["arguments"] {
                Value::String(s) => s.clone(),
                Value::Null => "{}".into(),
                other => other.to_string(),
            };
            let id = c["id"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{i}_{name}"));
            tool_calls.push(ToolCall {
                id,
                call_type: "function".into(),
                function: super::FunctionCall {
                    name: name.to_string(),
                    arguments: args,
                },
                parsed_args: Default::default(),
            });
        }
    }
    if v["done"].as_bool().unwrap_or(false) {
        usage.prompt_tokens = v["prompt_eval_count"].as_u64().unwrap_or(0);
        usage.completion_tokens = v["eval_count"].as_u64().unwrap_or(0);
        if let Some(reason) = v["done_reason"].as_str() {
            if !reason.is_empty() {
                *stop_reason = Some(reason.to_string());
            }
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl super::LlmProvider for OllamaProvider {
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
            let mut stream = resp.bytes_stream();
            let mut buffer = LineBuffer::new();
            let mut text = String::new();
            let mut thinking = String::new();
            let mut tool_calls = Vec::new();
            let mut usage = Usage::default();
            let mut stop_reason = None;
            let mut stream_error: Option<reqwest::Error> = None;

            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => {
                        buffer.push(&chunk);
                        while let Some(raw) = buffer.next_line() {
                            if let Ok(line) = std::str::from_utf8(trim_cr(raw)) {
                                apply_line(
                                    line,
                                    &mut text,
                                    &mut thinking,
                                    &mut tool_calls,
                                    &mut usage,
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
                    || !tool_calls.is_empty()
                    || stop_reason.is_some();
                if !produced && attempt < MAX_RETRIES {
                    retry_stream_after("Ollama stream", attempt, &err.to_string()).await;
                    attempt += 1;
                    continue;
                }
                return Err(anyhow!(err)).context("reading NDJSON stream");
            }
            buffer.push(b"\n");
            while let Some(raw) = buffer.next_line() {
                if let Ok(line) = std::str::from_utf8(trim_cr(raw)) {
                    apply_line(
                        line,
                        &mut text,
                        &mut thinking,
                        &mut tool_calls,
                        &mut usage,
                        &mut stop_reason,
                        on_delta,
                    )?;
                }
            }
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
        let req = self.request(messages, &[], false);
        let resp = self.send(&req).await?;
        if !resp.status().is_success() {
            return Err(anyhow!(read_error(resp).await));
        }
        let data: Value = resp.json().await?;
        if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
            return Err(anyhow!("Ollama 返回错误：{}", error_message(err)));
        }
        Ok(data["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_ollama_request_shape() {
        let p = OllamaProvider::new("http://localhost:11434".into(), "m".into(), 128, Some(0.5));
        let body = serde_json::to_value(p.request(&[Message::user("hi")], &[], true)).unwrap();
        assert_eq!(body["options"]["num_predict"], 128);
        assert_eq!(body["options"]["temperature"], 0.5);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn apply_line_surfaces_errors_and_stop_reason() {
        let mut text = String::new();
        let mut thinking = String::new();
        let mut calls = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = None;
        let mut on_delta = |_k: DeltaKind, _d: &str| {};
        apply_line(
            r#"{"message":{"content":"hi"},"done":true,"done_reason":"length","prompt_eval_count":3,"eval_count":2}"#,
            &mut text,
            &mut thinking,
            &mut calls,
            &mut usage,
            &mut stop_reason,
            &mut on_delta,
        )
        .unwrap();
        assert_eq!(text, "hi");
        assert_eq!(stop_reason.as_deref(), Some("length"));
        assert_eq!(usage.prompt_tokens, 3);
        let err = apply_line(
            r#"{"error":"model not found"}"#,
            &mut text,
            &mut thinking,
            &mut calls,
            &mut usage,
            &mut stop_reason,
            &mut on_delta,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("model not found"), "{err}");
    }
}
