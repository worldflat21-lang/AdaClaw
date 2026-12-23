//! Shared OpenAI Chat Completions wire-format helpers.
//!
//! Used by both [`crate::openai`] and [`crate::openai_compat`]. Handles:
//! - Structured `system_blocks` / `system` (with `developer` role option for o-series / GPT-5)
//! - Native tool calls, tool results, and multimodal image blocks
//! - Structured outputs (`response_format`: `json_object` / `json_schema`)
//! - Byte-safe SSE streaming via [`crate::sse::SseLineBuffer`] (no CJK UTF-8 corruption)
//! - Streaming `reasoning_content` + `<think>...</think>` separation into `StreamChunk::ReasoningDelta`
//! - Extended `Usage` parsing (`cached_tokens`, `reasoning_tokens`)

use crate::client::parse_retry_after;
use crate::sse::{SseLineBuffer, ThinkTagStreamFilter};
use adaclaw_core::provider::{
    ChatRequest, ChatResponse, ChatStream, ResponseFormat, StreamChunk, ToolCall, Usage,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use serde_json::{Value, json};

/// Guard against malicious/corrupted SSE streams sending huge tool-call indices.
const MAX_TOOL_CALL_INDEX: usize = 128;

/// Build the OpenAI `messages` array.
///
/// When `use_developer_role` is `true` (OpenAI reasoning models: o1/o3/o4/gpt-5),
/// system instructions are emitted with `"role": "developer"`.
pub fn build_messages_with_role(req: &ChatRequest<'_>, use_developer_role: bool) -> Vec<Value> {
    let mut msgs = Vec::new();
    if let Some(sys) = req.combined_system() {
        let sys_role = if use_developer_role {
            "developer"
        } else {
            "system"
        };
        msgs.push(json!({"role": sys_role, "content": sys}));
    }
    for m in req.messages {
        if let Some(tcid) = &m.tool_call_id {
            msgs.push(json!({
                "role": "tool",
                "tool_call_id": tcid,
                "content": m.content,
            }));
        } else if !m.tool_calls.is_empty() {
            let calls: Vec<Value> = m
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": {
                            "name": c.name,
                            "arguments": c.arguments.to_string(),
                        },
                    })
                })
                .collect();
            msgs.push(json!({
                "role": "assistant",
                "content": if m.content.is_empty() {
                    Value::Null
                } else {
                    Value::String(m.content.clone())
                },
                "tool_calls": calls,
            }));
        } else if !m.images.is_empty() {
            let mut parts: Vec<Value> = Vec::new();
            if !m.content.is_empty() {
                parts.push(json!({"type": "text", "text": m.content}));
            }
            for img in &m.images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", img.media_type, img.data_base64),
                    },
                }));
            }
            msgs.push(json!({"role": m.role, "content": parts}));
        } else {
            msgs.push(json!({"role": m.role, "content": m.content}));
        }
    }
    msgs
}

/// Convenience wrapper emitting standard `"system"` role.
pub fn build_messages(req: &ChatRequest<'_>) -> Vec<Value> {
    build_messages_with_role(req, false)
}

/// Convert tool specs into the OpenAI `tools` array.
pub fn build_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                },
            })
        })
        .collect()
}

/// Serialize `ResponseFormat` into the OpenAI `response_format` JSON object.
pub fn build_response_format(fmt: &ResponseFormat) -> Value {
    match fmt {
        ResponseFormat::Text => json!({"type": "text"}),
        ResponseFormat::JsonObject => json!({"type": "json_object"}),
        ResponseFormat::JsonSchema {
            name,
            schema,
            strict,
        } => json!({
            "type": "json_schema",
            "json_schema": {
                "name": name,
                "schema": schema,
                "strict": strict,
            }
        }),
    }
}

/// Parse `tool_calls` out of an OpenAI `choices[0].message` object.
pub fn parse_tool_calls(message: &Value) -> Vec<ToolCall> {
    message["tool_calls"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|tc| {
                    let func = &tc["function"];
                    let name = func["name"].as_str()?.to_string();
                    let arguments = match func["arguments"].as_str() {
                        Some(s) if s.trim().is_empty() => json!({}),
                        Some(s) => serde_json::from_str::<Value>(s)
                            .unwrap_or_else(|_| func["arguments"].clone()),
                        None if func["arguments"].is_null() => json!({}),
                        None => func["arguments"].clone(),
                    };
                    Some(ToolCall {
                        id: tc["id"].as_str().unwrap_or("").to_string(),
                        name,
                        arguments,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parse the `usage` object from an OpenAI response root, including cached and
/// reasoning token counts when reported.
pub fn parse_usage(data: &Value) -> Option<Usage> {
    let u = &data["usage"];
    if !u.is_object() {
        return None;
    }
    let cached = u["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
        .unwrap_or(0) as u32;
    let reasoning = u["completion_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .unwrap_or(0) as u32;
    Some(Usage {
        prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0) as u32,
        completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0) as u32,
        total_tokens: u["total_tokens"].as_u64().unwrap_or(0) as u32,
        cached_input_tokens: cached,
        cache_creation_input_tokens: 0,
        reasoning_tokens: reasoning,
    })
}

// ── Streaming (Server-Sent Events) ───────────────────────────────────────────

#[derive(Default, Clone)]
struct ToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

/// Output chunks produced by one SSE JSON frame.
#[derive(Debug, Default)]
pub struct OpenAiPushOutput {
    pub content_delta: Option<String>,
    pub reasoning_delta: Option<String>,
}

/// Assembles a streamed OpenAI / OpenAI-compat chat completion from `data:` chunks.
#[derive(Default)]
pub struct OpenAiStreamAssembler {
    content: String,
    reasoning: String,
    think_filter: ThinkTagStreamFilter,
    tool_calls: Vec<ToolCallBuilder>,
    usage: Option<Usage>,
}

impl OpenAiStreamAssembler {
    /// Process one SSE chunk; returns any incremental text and/or reasoning deltas.
    pub fn push_detailed(&mut self, chunk: &Value) -> OpenAiPushOutput {
        if let Some(u) = parse_usage(chunk) {
            self.usage = Some(u);
        }
        let delta = &chunk["choices"][0]["delta"];

        if let Some(tcs) = delta["tool_calls"].as_array() {
            for tc in tcs {
                let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                if idx >= MAX_TOOL_CALL_INDEX {
                    continue;
                }
                if self.tool_calls.len() <= idx {
                    self.tool_calls.resize(idx + 1, ToolCallBuilder::default());
                }
                let b = &mut self.tool_calls[idx];
                if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) {
                    b.id = id.to_string();
                }
                let f = &tc["function"];
                if let Some(name) = f["name"].as_str().filter(|s| !s.is_empty()) {
                    b.name = name.to_string();
                }
                if let Some(args) = f["arguments"].as_str() {
                    b.arguments.push_str(args);
                }
            }
        }

        let mut out = OpenAiPushOutput::default();

        // Explicit `reasoning_content` (DeepSeek-R1, Qwen, etc.)
        if let Some(r) = delta["reasoning_content"].as_str()
            && !r.is_empty()
        {
            self.reasoning.push_str(r);
            out.reasoning_delta = Some(r.to_string());
        }

        // Visible `content` — also runs streaming `<think>...</think>` splitter.
        if let Some(text) = delta["content"].as_str()
            && !text.is_empty()
        {
            let filtered = self.think_filter.push(text);
            if !filtered.reasoning.is_empty() {
                self.reasoning.push_str(&filtered.reasoning);
                match &mut out.reasoning_delta {
                    Some(existing) => existing.push_str(&filtered.reasoning),
                    None => out.reasoning_delta = Some(filtered.reasoning),
                }
            }
            if !filtered.visible.is_empty() {
                self.content.push_str(&filtered.visible);
                out.content_delta = Some(filtered.visible);
            }
        }

        out
    }

    /// Backwards-compatible convenience wrapper returning only the visible text delta.
    pub fn push(&mut self, chunk: &Value) -> Option<String> {
        self.push_detailed(chunk).content_delta
    }

    /// Produce the final response once the stream ends.
    pub fn finish(mut self) -> ChatResponse {
        let tail = self.think_filter.finish();
        if !tail.reasoning.is_empty() {
            self.reasoning.push_str(&tail.reasoning);
        }
        if !tail.visible.is_empty() {
            self.content.push_str(&tail.visible);
        }

        let tool_calls = self
            .tool_calls
            .into_iter()
            .filter(|b| !b.name.is_empty())
            .map(|b| {
                let arguments = if b.arguments.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&b.arguments).unwrap_or_else(|_| json!({}))
                };
                ToolCall {
                    id: b.id,
                    name: b.name,
                    arguments,
                }
            })
            .collect();

        let reasoning_content = if self.reasoning.is_empty() {
            None
        } else {
            Some(self.reasoning)
        };

        ChatResponse {
            content: self.content,
            reasoning_content,
            thinking_blocks: Vec::new(),
            tool_calls,
            usage: self.usage,
        }
    }
}

/// Issue a streaming OpenAI-compatible chat request and return a stream of
/// [`StreamChunk`]s. `body` must already include `"stream": true`.
pub async fn stream_chat(
    client: &reqwest::Client,
    url: String,
    bearer: Option<String>,
    body: Value,
) -> Result<ChatStream> {
    use futures_util::StreamExt;

    let mut builder = client.post(&url).json(&body);
    if let Some(b) = &bearer {
        builder = builder.header("Authorization", format!("Bearer {}", b));
    }
    let resp = builder.send().await?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let retry_after = parse_retry_after(resp.headers());
        let text = resp.text().await.unwrap_or_default();
        return Err(anyhow::Error::new(
            crate::error::ProviderError::from_status(status, &text, retry_after),
        ));
    }

    let s = async_stream::stream! {
        let byte_stream = resp.bytes_stream();
        futures_util::pin_mut!(byte_stream);
        let mut buf = SseLineBuffer::new();
        let mut asm = OpenAiStreamAssembler::default();
        let mut saw_done = false;

        'outer: while let Some(chunk) = byte_stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    yield Err(anyhow::Error::new(e));
                    return;
                }
            };
            if let Err(e) = buf.push_bytes(&chunk) {
                yield Err(e);
                return;
            }
            while let Some(line) = buf.next_line() {
                let line = line.trim();
                let data = match line.strip_prefix("data:") {
                    Some(d) => d.trim(),
                    None => continue,
                };
                if data == "[DONE]" {
                    saw_done = true;
                    break 'outer;
                }
                if let Ok(json) = serde_json::from_str::<Value>(data) {
                    if let Some(err_obj) = json.get("error").filter(|v| !v.is_null()) {
                        let msg = err_obj["message"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| err_obj.to_string());
                        yield Err(anyhow::anyhow!("Upstream SSE stream error: {}", msg));
                        return;
                    }
                    let pushed = asm.push_detailed(&json);
                    if let Some(r) = pushed.reasoning_delta {
                        yield Ok(StreamChunk::ReasoningDelta(r));
                    }
                    if let Some(delta) = pushed.content_delta {
                        yield Ok(StreamChunk::Delta(delta));
                    }
                }
            }
        }

        // Flush any trailing line without a newline at EOF.
        if !saw_done && let Some(line) = buf.flush_eof() {
            let line = line.trim();
            if let Some(data) = line.strip_prefix("data:").map(str::trim)
                && data != "[DONE]"
                && let Ok(json) = serde_json::from_str::<Value>(data)
            {
                let pushed = asm.push_detailed(&json);
                if let Some(r) = pushed.reasoning_delta {
                    yield Ok(StreamChunk::ReasoningDelta(r));
                }
                if let Some(delta) = pushed.content_delta {
                    yield Ok(StreamChunk::Delta(delta));
                }
            }
        }

        yield Ok(StreamChunk::Done(asm.finish()));
    };

    Ok(Box::pin(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::provider::ChatMessage;
    use adaclaw_core::tool::ToolAnnotations;

    #[test]
    fn build_messages_encodes_tool_result_turn() {
        let history = vec![ChatMessage::tool_result("call_1", "the result")];
        let req = ChatRequest::new(&history, None);
        let msgs = build_messages(&req);
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[0]["tool_call_id"], "call_1");
        assert_eq!(msgs[0]["content"], "the result");
    }

    #[test]
    fn build_messages_uses_developer_role_for_reasoning_models() {
        let history = vec![ChatMessage::new("user", "hi")];
        let req = ChatRequest::new(&history, Some("be concise"));
        let msgs = build_messages_with_role(&req, true);
        assert_eq!(msgs[0]["role"], "developer");
        assert_eq!(msgs[0]["content"], "be concise");
    }

    #[test]
    fn build_messages_echoes_assistant_tool_calls() {
        let calls = vec![ToolCall {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            arguments: json!({"command": "ls"}),
        }];
        let history = vec![ChatMessage::assistant_tool_calls("", calls)];
        let req = ChatRequest::new(&history, None);
        let msgs = build_messages(&req);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["content"], Value::Null);
        let tc = &msgs[0]["tool_calls"][0];
        assert_eq!(tc["id"], "call_1");
        assert_eq!(tc["function"]["name"], "shell");
        assert_eq!(tc["function"]["arguments"], "{\"command\":\"ls\"}");
    }

    #[test]
    fn build_tools_shapes_function_schema() {
        let specs = vec![ToolSpec {
            name: "shell".to_string(),
            description: "run a command".to_string(),
            parameters: json!({"type": "object"}),
            annotations: ToolAnnotations::default(),
        }];
        let tools = build_tools(&specs);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "shell");
    }

    #[test]
    fn parse_usage_reads_cached_and_reasoning_tokens() {
        let data = json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "total_tokens": 150,
                "prompt_tokens_details": {"cached_tokens": 80},
                "completion_tokens_details": {"reasoning_tokens": 30}
            }
        });
        let u = parse_usage(&data).unwrap();
        assert_eq!(u.prompt_tokens, 100);
        assert_eq!(u.cached_input_tokens, 80);
        assert_eq!(u.reasoning_tokens, 30);
    }

    #[test]
    fn assembler_zero_arg_tool_defaults_to_empty_object() {
        let mut asm = OpenAiStreamAssembler::default();
        asm.push(&json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"call_empty","function":{"name":"get_time","arguments":""}}
        ]}}]}));
        let resp = asm.finish();
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].arguments, json!({}));
    }

    #[test]
    fn assembler_extracts_reasoning_content_and_think_tags() {
        let mut asm = OpenAiStreamAssembler::default();
        let o1 = asm.push_detailed(&json!({"choices":[{"delta":{"reasoning_content":"step 1"}}]}));
        assert_eq!(o1.reasoning_delta.as_deref(), Some("step 1"));
        let o2 = asm.push_detailed(&json!({"choices":[{"delta":{"content":"answer"}}]}));
        assert_eq!(o2.content_delta.as_deref(), Some("answer"));
        let resp = asm.finish();
        assert_eq!(resp.reasoning_content.as_deref(), Some("step 1"));
        assert_eq!(resp.content, "answer");
    }
}
