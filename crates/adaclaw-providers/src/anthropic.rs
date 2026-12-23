use crate::capabilities::resolve_model_capabilities;
use crate::client::{build_http_client, parse_retry_after};
use crate::error::ProviderError;
use crate::registry::{ProviderOptions, ProviderSpec};
use crate::sse::SseLineBuffer;
use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities,
    StreamChunk, ThinkingBlock, ToolCall, Usage,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use secrecy::{ExposeSecret, Secret};
use serde_json::{Value, json};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;
const MAX_BLOCK_INDEX: usize = 128;

pub struct AnthropicProvider {
    key: Option<Secret<String>>,
    base_url: String,
    client: Client,
    max_tokens: u32,
}

impl AnthropicProvider {
    pub fn new(key: Option<&str>, url: Option<&str>, max_tokens: Option<u32>) -> Self {
        Self::with_options(
            key,
            url,
            &ProviderOptions {
                max_tokens,
                timeout_secs: None,
            },
        )
    }

    pub fn with_options(key: Option<&str>, url: Option<&str>, opts: &ProviderOptions) -> Self {
        // Normalize base_url: strip trailing `/` and trailing `/v1` so users who
        // configure `https://api.anthropic.com/v1` don't get `/v1/v1/messages`.
        let raw = url.unwrap_or(DEFAULT_BASE_URL).trim_end_matches('/');
        let base_url = raw.strip_suffix("/v1").unwrap_or(raw).to_string();
        Self {
            key: key.map(|s| Secret::new(s.to_string())),
            base_url,
            client: build_http_client(opts.timeout_secs),
            max_tokens: opts.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        }
    }

    /// Build the Anthropic `messages` array.
    ///
    /// - Coalesces consecutive `tool` results into a single `user` message.
    /// - Echoes `thinking` and `redacted_thinking` blocks on assistant messages
    ///   (required by Anthropic Extended Thinking during tool-call loops).
    /// - Adds an `ephemeral` cache breakpoint on the last user message when
    ///   `enable_prompt_cache` is active.
    fn build_messages(req: &ChatRequest<'_>) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        let mut pending_results: Vec<Value> = Vec::new();

        for m in req.messages.iter().filter(|m| m.role != "system") {
            if let Some(tcid) = &m.tool_call_id {
                pending_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tcid,
                    "content": m.content,
                }));
                continue;
            }

            if !pending_results.is_empty() {
                out.push(json!({
                    "role": "user",
                    "content": std::mem::take(&mut pending_results),
                }));
            }

            if !m.tool_calls.is_empty() || !m.thinking_blocks.is_empty() {
                let mut blocks: Vec<Value> = Vec::new();
                // Thinking blocks MUST precede text and tool_use blocks in Anthropic Messages API.
                for tb in &m.thinking_blocks {
                    if tb.redacted {
                        blocks.push(json!({
                            "type": "redacted_thinking",
                            "data": tb.text,
                        }));
                    } else {
                        let mut b = json!({
                            "type": "thinking",
                            "thinking": tb.text,
                        });
                        if let Some(sig) = &tb.signature {
                            b["signature"] = Value::String(sig.clone());
                        }
                        blocks.push(b);
                    }
                }
                if !m.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": m.content}));
                }
                for c in &m.tool_calls {
                    let input = if c.arguments.is_object() {
                        c.arguments.clone()
                    } else {
                        json!({})
                    };
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": c.id,
                        "name": c.name,
                        "input": input,
                    }));
                }
                out.push(json!({"role": "assistant", "content": blocks}));
            } else if !m.images.is_empty() {
                let mut blocks: Vec<Value> = Vec::new();
                if !m.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": m.content}));
                }
                for img in &m.images {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.media_type,
                            "data": img.data_base64,
                        },
                    }));
                }
                out.push(json!({"role": m.role, "content": blocks}));
            } else {
                out.push(json!({"role": m.role, "content": m.content}));
            }
        }

        if !pending_results.is_empty() {
            out.push(json!({
                "role": "user",
                "content": pending_results,
            }));
        }

        // Prompt caching breakpoint on the last user/tool-result turn so growing
        // multi-turn history hits the prompt cache on subsequent iterations.
        if req.options.enable_prompt_cache
            && let Some(last_user) = out.iter_mut().rev().find(|m| m["role"] == "user")
        {
            match &mut last_user["content"] {
                Value::String(s) => {
                    let text = std::mem::take(s);
                    last_user["content"] = json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": {"type": "ephemeral"},
                    }]);
                }
                Value::Array(arr) => {
                    if let Some(last_block) = arr.last_mut() {
                        last_block["cache_control"] = json!({"type": "ephemeral"});
                    }
                }
                _ => {}
            }
        }

        out
    }

    /// Build Anthropic top-level `system` field.
    ///
    /// Uses structured block arrays with `"cache_control": {"type": "ephemeral"}`
    /// whenever `req.system_blocks` is populated or `enable_prompt_cache` is enabled.
    fn build_system(req: &ChatRequest<'_>) -> Option<Value> {
        let in_msg: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .filter(|s| !s.trim().is_empty())
            .collect();

        if !req.system_blocks.is_empty() {
            let mut blocks: Vec<Value> = req
                .system_blocks
                .iter()
                .filter(|b| !b.text.trim().is_empty())
                .map(|b| {
                    let mut v = json!({
                        "type": "text",
                        "text": b.text,
                    });
                    if b.cache_control || req.options.enable_prompt_cache {
                        v["cache_control"] = json!({"type": "ephemeral"});
                    }
                    v
                })
                .collect();
            for s in in_msg {
                blocks.push(json!({"type": "text", "text": s}));
            }
            if blocks.is_empty() {
                None
            } else {
                Some(Value::Array(blocks))
            }
        } else {
            let combined = Self::fold_system(req.system, req.messages)?;
            if req.options.enable_prompt_cache {
                Some(json!([{
                    "type": "text",
                    "text": combined,
                    "cache_control": {"type": "ephemeral"},
                }]))
            } else {
                Some(Value::String(combined))
            }
        }
    }

    fn fold_system(req_system: Option<&str>, messages: &[ChatMessage]) -> Option<String> {
        let in_msg: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect();
        match (req_system, in_msg.is_empty()) {
            (sys, true) => sys.map(str::to_string),
            (Some(sys), false) => Some(format!("{}\n\n{}", sys, in_msg.join("\n\n"))),
            (None, false) => Some(in_msg.join("\n\n")),
        }
    }

    fn build_tools(tools: &[ToolSpec], enable_cache: bool) -> Vec<Value> {
        let mut out: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        if enable_cache && let Some(last) = out.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
        out
    }

    fn build_request_body(
        &self,
        req: &ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
        stream: bool,
    ) -> Value {
        let messages = Self::build_messages(req);
        let mut max_tokens = req.options.max_tokens.unwrap_or(self.max_tokens);

        // Determine Extended Thinking budget if explicitly requested.
        let thinking_budget = req.options.thinking_budget.or_else(|| {
            req.options
                .reasoning_effort
                .as_deref()
                .map(|effort| match effort {
                    "low" => 2048,
                    "high" => 16384,
                    _ => 8192,
                })
        });

        let mut body = json!({
            "model": model,
            "messages": messages,
        });

        if let Some(budget) = thinking_budget {
            let budget = budget.max(1024);
            if max_tokens <= budget {
                max_tokens = budget + 4096;
            }
            // Anthropic requires omitting temperature (or temperature == 1.0) when thinking is enabled.
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        } else {
            body["temperature"] = Value::from(temp);
        }
        body["max_tokens"] = Value::from(max_tokens);

        if let Some(sys) = Self::build_system(req) {
            body["system"] = sys;
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(Self::build_tools(tools, req.options.enable_prompt_cache));
        }
        if stream {
            body["stream"] = Value::Bool(true);
        }
        body
    }

    async fn chat_inner(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        let body = self.build_request_body(&req, tools, model, temp, false);

        let key = self
            .key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Anthropic API key not set"))?;

        let resp = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", key.expose_secret())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = parse_retry_after(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(ProviderError::from_status(
                status,
                &text,
                retry_after,
            )));
        }

        let data: Value = resp.json().await?;
        let empty = Vec::new();
        let blocks = data["content"].as_array().unwrap_or(&empty);

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut thinking_blocks = Vec::new();
        let mut tool_calls = Vec::new();

        for block in blocks {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(t) = block["text"].as_str() {
                        content.push_str(t);
                    }
                }
                Some("thinking") => {
                    let t = block["thinking"].as_str().unwrap_or("").to_string();
                    if !t.is_empty() {
                        reasoning.push_str(&t);
                    }
                    thinking_blocks.push(ThinkingBlock {
                        text: t,
                        signature: block["signature"].as_str().map(str::to_string),
                        redacted: false,
                    });
                }
                Some("redacted_thinking") => {
                    thinking_blocks.push(ThinkingBlock {
                        text: block["data"].as_str().unwrap_or("").to_string(),
                        signature: None,
                        redacted: true,
                    });
                }
                Some("tool_use") => {
                    let input = if block["input"].is_object() {
                        block["input"].clone()
                    } else {
                        json!({})
                    };
                    tool_calls.push(ToolCall {
                        id: block["id"].as_str().unwrap_or("").to_string(),
                        name: block["name"].as_str().unwrap_or("").to_string(),
                        arguments: input,
                    });
                }
                _ => {}
            }
        }

        let usage = {
            let u = &data["usage"];
            if u.is_object() {
                let input = u["input_tokens"].as_u64().unwrap_or(0) as u32;
                let cache_read = u["cache_read_input_tokens"].as_u64().unwrap_or(0) as u32;
                let cache_create = u["cache_creation_input_tokens"].as_u64().unwrap_or(0) as u32;
                let completion = u["output_tokens"].as_u64().unwrap_or(0) as u32;
                let prompt_total = input + cache_read + cache_create;
                Some(Usage {
                    prompt_tokens: prompt_total,
                    completion_tokens: completion,
                    total_tokens: prompt_total + completion,
                    cached_input_tokens: cache_read,
                    cache_creation_input_tokens: cache_create,
                    reasoning_tokens: 0,
                })
            } else {
                None
            }
        };

        Ok(ChatResponse {
            content,
            reasoning_content: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            thinking_blocks,
            tool_calls,
            usage,
        })
    }

    async fn stream_messages(&self, body: Value) -> Result<ChatStream> {
        use futures_util::StreamExt;

        let key = self
            .key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Anthropic API key not set"))?;

        let resp = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", key.expose_secret())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = parse_retry_after(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(ProviderError::from_status(
                status,
                &text,
                retry_after,
            )));
        }

        let s = async_stream::stream! {
            let byte_stream = resp.bytes_stream();
            futures_util::pin_mut!(byte_stream);
            let mut buf = SseLineBuffer::new();
            let mut asm = AnthropicStreamAssembler::default();

            while let Some(chunk) = byte_stream.next().await {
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
                    if let Ok(json) = serde_json::from_str::<Value>(data) {
                        match asm.push_event(&json) {
                            Ok(AnthropicStreamEvent::Text(delta)) => {
                                yield Ok(StreamChunk::Delta(delta));
                            }
                            Ok(AnthropicStreamEvent::Thinking(delta)) => {
                                yield Ok(StreamChunk::ReasoningDelta(delta));
                            }
                            Ok(AnthropicStreamEvent::None) => {}
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                }
            }

            if let Some(line) = buf.flush_eof() {
                let line = line.trim();
                if let Some(data) = line.strip_prefix("data:").map(str::trim)
                    && let Ok(json) = serde_json::from_str::<Value>(data)
                {
                    match asm.push_event(&json) {
                        Ok(AnthropicStreamEvent::Text(delta)) => {
                            yield Ok(StreamChunk::Delta(delta));
                        }
                        Ok(AnthropicStreamEvent::Thinking(delta)) => {
                            yield Ok(StreamChunk::ReasoningDelta(delta));
                        }
                        Ok(AnthropicStreamEvent::None) => {}
                        Err(e) => {
                            yield Err(e);
                            return;
                        }
                    }
                }
            }

            yield Ok(StreamChunk::Done(asm.finish()));
        };

        Ok(Box::pin(s))
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 200_000,
        }
    }

    fn model_capabilities(&self, model: &str) -> ProviderCapabilities {
        resolve_model_capabilities(self.name(), model, &self.capabilities())
    }

    async fn chat(&self, req: ChatRequest<'_>, model: &str, temp: f64) -> Result<ChatResponse> {
        self.chat_inner(req, &[], model, temp).await
    }

    async fn chat_with_tools(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        self.chat_inner(req, tools, model, temp).await
    }

    async fn chat_stream(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatStream> {
        let body = self.build_request_body(&req, tools, model, temp, true);
        self.stream_messages(body).await
    }

    async fn chat_with_system(
        &self,
        system: Option<&str>,
        msg: &str,
        model: &str,
        temp: f64,
    ) -> Result<String> {
        let messages = vec![ChatMessage::new("user", msg)];
        let req = ChatRequest::new(&messages, system);
        Ok(self.chat(req, model, temp).await?.content)
    }

    async fn list_models(&self) -> Result<Option<Vec<String>>> {
        let Some(key) = &self.key else {
            return Ok(None);
        };
        let resp = match self
            .client
            .get(format!("{}/v1/models", self.base_url))
            .header("x-api-key", key.expose_secret())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        if !resp.status().is_success() {
            return Ok(None);
        }
        let data: Value = resp.json().await?;
        let models: Vec<String> = data["data"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m["id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if models.is_empty() {
            Ok(None)
        } else {
            Ok(Some(models))
        }
    }
}

// ── Streaming assembler ──────────────────────────────────────────────────────

#[derive(Default, Clone)]
enum AnthBlockKind {
    #[default]
    Text,
    ToolUse,
    Thinking,
    RedactedThinking,
}

#[derive(Default, Clone)]
struct AnthBlock {
    kind: AnthBlockKind,
    id: String,
    name: String,
    json: String,
    thinking: String,
    signature: String,
}

pub enum AnthropicStreamEvent {
    Text(String),
    Thinking(String),
    None,
}

#[derive(Default)]
pub struct AnthropicStreamAssembler {
    content: String,
    reasoning: String,
    blocks: Vec<AnthBlock>,
    input_tokens: u32,
    cache_read_input_tokens: u32,
    cache_creation_input_tokens: u32,
    output_tokens: u32,
}

impl AnthropicStreamAssembler {
    /// Process one Anthropic SSE JSON event, returning text/thinking deltas or
    /// surfacing mid-stream `type == "error"` events as `Err`.
    pub fn push_event(&mut self, evt: &Value) -> Result<AnthropicStreamEvent> {
        match evt["type"].as_str() {
            Some("error") => {
                let err_type = evt["error"]["type"].as_str().unwrap_or("stream_error");
                let err_msg = evt["error"]["message"]
                    .as_str()
                    .unwrap_or("Anthropic mid-stream error");
                let status = if err_type == "overloaded_error" {
                    529
                } else if err_type == "rate_limit_error" {
                    429
                } else {
                    500
                };
                Err(anyhow::Error::new(ProviderError::from_status(
                    status,
                    &format!("{}: {}", err_type, err_msg),
                    None,
                )))
            }
            Some("message_start") => {
                let u = &evt["message"]["usage"];
                self.input_tokens = u["input_tokens"].as_u64().unwrap_or(0) as u32;
                self.cache_read_input_tokens =
                    u["cache_read_input_tokens"].as_u64().unwrap_or(0) as u32;
                self.cache_creation_input_tokens =
                    u["cache_creation_input_tokens"].as_u64().unwrap_or(0) as u32;
                Ok(AnthropicStreamEvent::None)
            }
            Some("content_block_start") => {
                let idx = evt["index"].as_u64().unwrap_or(0) as usize;
                if idx >= MAX_BLOCK_INDEX {
                    return Ok(AnthropicStreamEvent::None);
                }
                if self.blocks.len() <= idx {
                    self.blocks.resize(idx + 1, AnthBlock::default());
                }
                let cb = &evt["content_block"];
                match cb["type"].as_str() {
                    Some("tool_use") => {
                        self.blocks[idx] = AnthBlock {
                            kind: AnthBlockKind::ToolUse,
                            id: cb["id"].as_str().unwrap_or("").to_string(),
                            name: cb["name"].as_str().unwrap_or("").to_string(),
                            ..Default::default()
                        };
                    }
                    Some("thinking") => {
                        self.blocks[idx] = AnthBlock {
                            kind: AnthBlockKind::Thinking,
                            thinking: cb["thinking"].as_str().unwrap_or("").to_string(),
                            signature: cb["signature"].as_str().unwrap_or("").to_string(),
                            ..Default::default()
                        };
                    }
                    Some("redacted_thinking") => {
                        self.blocks[idx] = AnthBlock {
                            kind: AnthBlockKind::RedactedThinking,
                            thinking: cb["data"].as_str().unwrap_or("").to_string(),
                            ..Default::default()
                        };
                    }
                    _ => {
                        self.blocks[idx] = AnthBlock::default();
                    }
                }
                Ok(AnthropicStreamEvent::None)
            }
            Some("content_block_delta") => {
                let d = &evt["delta"];
                let idx = evt["index"].as_u64().unwrap_or(0) as usize;
                match d["type"].as_str() {
                    Some("text_delta") => match d["text"].as_str() {
                        Some(t) if !t.is_empty() => {
                            self.content.push_str(t);
                            Ok(AnthropicStreamEvent::Text(t.to_string()))
                        }
                        _ => Ok(AnthropicStreamEvent::None),
                    },
                    Some("thinking_delta") => match d["thinking"].as_str() {
                        Some(t) if !t.is_empty() => {
                            self.reasoning.push_str(t);
                            if let Some(b) = self.blocks.get_mut(idx) {
                                b.thinking.push_str(t);
                            }
                            Ok(AnthropicStreamEvent::Thinking(t.to_string()))
                        }
                        _ => Ok(AnthropicStreamEvent::None),
                    },
                    Some("signature_delta") => {
                        if let (Some(b), Some(sig)) =
                            (self.blocks.get_mut(idx), d["signature"].as_str())
                        {
                            b.signature.push_str(sig);
                        }
                        Ok(AnthropicStreamEvent::None)
                    }
                    Some("input_json_delta") => {
                        if let (Some(b), Some(frag)) =
                            (self.blocks.get_mut(idx), d["partial_json"].as_str())
                        {
                            b.json.push_str(frag);
                        }
                        Ok(AnthropicStreamEvent::None)
                    }
                    _ => Ok(AnthropicStreamEvent::None),
                }
            }
            Some("message_delta") => {
                if let Some(o) = evt["usage"]["output_tokens"].as_u64() {
                    self.output_tokens = o as u32;
                }
                Ok(AnthropicStreamEvent::None)
            }
            _ => Ok(AnthropicStreamEvent::None),
        }
    }

    /// Backwards-compatible wrapper returning only text delta.
    pub fn push(&mut self, evt: &Value) -> Option<String> {
        match self.push_event(evt) {
            Ok(AnthropicStreamEvent::Text(s)) => Some(s),
            _ => None,
        }
    }

    pub fn finish(self) -> ChatResponse {
        let mut tool_calls = Vec::new();
        let mut thinking_blocks = Vec::new();

        for b in self.blocks {
            match b.kind {
                AnthBlockKind::ToolUse if !b.name.is_empty() => {
                    let arguments = if b.json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&b.json).unwrap_or_else(|_| json!({}))
                    };
                    tool_calls.push(ToolCall {
                        id: b.id,
                        name: b.name,
                        arguments,
                    });
                }
                AnthBlockKind::Thinking => {
                    thinking_blocks.push(ThinkingBlock {
                        text: b.thinking,
                        signature: if b.signature.is_empty() {
                            None
                        } else {
                            Some(b.signature)
                        },
                        redacted: false,
                    });
                }
                AnthBlockKind::RedactedThinking => {
                    thinking_blocks.push(ThinkingBlock {
                        text: b.thinking,
                        signature: None,
                        redacted: true,
                    });
                }
                _ => {}
            }
        }

        let prompt_total =
            self.input_tokens + self.cache_read_input_tokens + self.cache_creation_input_tokens;
        let usage = if prompt_total > 0 || self.output_tokens > 0 {
            Some(Usage {
                prompt_tokens: prompt_total,
                completion_tokens: self.output_tokens,
                total_tokens: prompt_total + self.output_tokens,
                cached_input_tokens: self.cache_read_input_tokens,
                cache_creation_input_tokens: self.cache_creation_input_tokens,
                reasoning_tokens: 0,
            })
        } else {
            None
        };

        ChatResponse {
            content: self.content,
            reasoning_content: if self.reasoning.is_empty() {
                None
            } else {
                Some(self.reasoning)
            },
            thinking_blocks,
            tool_calls,
            usage,
        }
    }
}

pub fn spec() -> ProviderSpec {
    ProviderSpec {
        name: "anthropic",
        aliases: &[
            "claude",
            "claude-sonnet-4",
            "claude-opus-4",
            "claude-haiku-4",
            "claude-3-7-sonnet",
            "claude-3-5-sonnet",
            "claude-3",
        ],
        local: false,
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 200_000,
        },
        factory: Box::new(|key, url, opts| {
            Box::new(AnthropicProvider::with_options(key, url, opts))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::provider::{RequestOptions, SystemBlock, ToolCall};

    #[test]
    fn base_url_strips_duplicate_v1() {
        let p = AnthropicProvider::new(Some("k"), Some("https://api.anthropic.com/v1/"), None);
        assert_eq!(p.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn build_messages_round_trips_thinking_signatures_and_tool_use() {
        let history = vec![
            ChatMessage::new("user", "check files"),
            ChatMessage::assistant_tool_calls_with_thinking(
                "",
                vec![ToolCall {
                    id: "t1".into(),
                    name: "shell".into(),
                    arguments: json!({"command": "ls"}),
                }],
                vec![ThinkingBlock {
                    text: "need to list files".into(),
                    signature: Some("sig_abc".into()),
                    redacted: false,
                }],
            ),
            ChatMessage::tool_result("t1", "README.md"),
        ];
        let req = ChatRequest::new(&history, None);
        let msgs = AnthropicProvider::build_messages(&req);
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[1]["content"][0]["signature"], "sig_abc");
        assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn build_system_adds_cache_control_blocks() {
        let blocks = vec![
            SystemBlock::cached("Static identity"),
            SystemBlock::dynamic("Dynamic memory"),
        ];
        let history = vec![ChatMessage::new("user", "hi")];
        let req = ChatRequest::with_blocks(&history, &blocks, RequestOptions::default());
        let sys = AnthropicProvider::build_system(&req).unwrap();
        assert_eq!(sys[0]["cache_control"]["type"], "ephemeral");
        assert!(sys[1].get("cache_control").is_none());
    }

    #[test]
    fn stream_assembler_zero_arg_tool_and_thinking_and_error() {
        let mut asm = AnthropicStreamAssembler::default();
        asm.push_event(&json!({
            "type": "message_start",
            "message": {"usage": {"input_tokens": 10, "cache_read_input_tokens": 50}}
        }))
        .unwrap();
        asm.push_event(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "thinking", "thinking": ""}
        }))
        .unwrap();
        let ev = asm
            .push_event(&json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "hmm"}
            }))
            .unwrap();
        assert!(matches!(ev, AnthropicStreamEvent::Thinking(ref s) if s == "hmm"));
        asm.push_event(&json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "signature_delta", "signature": "sig123"}
        }))
        .unwrap();
        // Zero-arg tool_use with no input_json_delta
        asm.push_event(&json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {"type": "tool_use", "id": "toolu_0", "name": "get_time"}
        }))
        .unwrap();

        // Mid-stream error must surface as Err
        let err = asm.push_event(&json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": "Overloaded"}
        }));
        assert!(err.is_err());

        let resp = asm.finish();
        assert_eq!(resp.thinking_blocks.len(), 1);
        assert_eq!(resp.thinking_blocks[0].signature.as_deref(), Some("sig123"));
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].arguments, json!({}));
        let u = resp.usage.unwrap();
        assert_eq!(u.cached_input_tokens, 50);
        assert_eq!(u.prompt_tokens, 60);
    }
}
