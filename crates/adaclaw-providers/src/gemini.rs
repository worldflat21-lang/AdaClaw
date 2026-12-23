//! Native Google Gemini REST API provider (`generateContent` / `streamGenerateContent`).
//!
//! Unlocks native Gemini capabilities beyond the OpenAI-compat shim:
//! - Native `systemInstruction`
//! - Native `functionDeclarations`, `functionCall`, and `functionResponse`
//! - Native multimodal `inlineData` images
//! - Native `thinkingConfig` and `thoughtSignature` preservation across tool loops
//! - Rich `usageMetadata` (cached tokens + thoughts token counts)
//!
//! Backwards-compatibility note: if a user explicitly configures a custom
//! `base_url` ending with `/openai`, the registry delegates to `OpenAiCompatProvider`.

use crate::capabilities::resolve_model_capabilities;
use crate::client::{build_http_client, parse_retry_after};
use crate::error::ProviderError;
use crate::registry::{ProviderOptions, ProviderSpec};
use crate::sse::SseLineBuffer;
use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities,
    ResponseFormat, StreamChunk, ThinkingBlock, ToolCall, Usage,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use secrecy::{ExposeSecret, Secret};
use serde_json::{Value, json};
use std::collections::HashMap;

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

pub struct GeminiProvider {
    key: Option<Secret<String>>,
    base_url: String,
    client: Client,
    default_max_tokens: Option<u32>,
}

impl GeminiProvider {
    pub fn with_options(key: Option<&str>, url: Option<&str>, opts: &ProviderOptions) -> Self {
        Self {
            key: key.map(|s| Secret::new(s.to_string())),
            base_url: url
                .unwrap_or(DEFAULT_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            client: build_http_client(opts.timeout_secs),
            default_max_tokens: opts.max_tokens,
        }
    }

    fn build_contents(req: &ChatRequest<'_>) -> Vec<Value> {
        // Track call_id -> tool_name so tool results can emit Gemini's required `name`.
        let mut id_to_name: HashMap<&str, &str> = HashMap::new();
        for m in req.messages {
            for tc in &m.tool_calls {
                id_to_name.insert(tc.id.as_str(), tc.name.as_str());
            }
        }

        let mut contents: Vec<Value> = Vec::new();
        let mut pending_responses: Vec<Value> = Vec::new();

        for m in req.messages.iter().filter(|m| m.role != "system") {
            if let Some(tcid) = &m.tool_call_id {
                let fn_name = id_to_name.get(tcid.as_str()).copied().unwrap_or("tool");
                let response_obj = serde_json::from_str::<Value>(&m.content)
                    .ok()
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({"result": m.content}));
                pending_responses.push(json!({
                    "functionResponse": {
                        "name": fn_name,
                        "response": response_obj,
                    }
                }));
                continue;
            }

            if !pending_responses.is_empty() {
                contents.push(json!({
                    "role": "user",
                    "parts": std::mem::take(&mut pending_responses),
                }));
            }

            let role = if m.role == "assistant" {
                "model"
            } else {
                "user"
            };
            let mut parts: Vec<Value> = Vec::new();

            // Echo thought parts / thoughtSignatures for Gemini 2.5 / 3 tool loops.
            for tb in &m.thinking_blocks {
                let mut part = json!({
                    "thought": true,
                    "text": tb.text,
                });
                if let Some(sig) = &tb.signature {
                    part["thoughtSignature"] = Value::String(sig.clone());
                }
                parts.push(part);
            }

            if !m.content.is_empty() {
                parts.push(json!({"text": m.content}));
            }

            for img in &m.images {
                parts.push(json!({
                    "inlineData": {
                        "mimeType": img.media_type,
                        "data": img.data_base64,
                    }
                }));
            }

            for (i, tc) in m.tool_calls.iter().enumerate() {
                let mut part = json!({
                    "functionCall": {
                        "name": tc.name,
                        "args": if tc.arguments.is_object() {
                            tc.arguments.clone()
                        } else {
                            json!({})
                        },
                    }
                });
                // Attach thoughtSignature on first functionCall if present on last thinking block.
                if i == 0
                    && let Some(sig) = m
                        .thinking_blocks
                        .iter()
                        .rev()
                        .find_map(|tb| tb.signature.as_ref())
                {
                    part["thoughtSignature"] = Value::String(sig.clone());
                }
                parts.push(part);
            }

            if !parts.is_empty() {
                contents.push(json!({"role": role, "parts": parts}));
            }
        }

        if !pending_responses.is_empty() {
            contents.push(json!({
                "role": "user",
                "parts": pending_responses,
            }));
        }

        contents
    }

    fn build_body(&self, req: &ChatRequest<'_>, tools: &[ToolSpec], temp: f64) -> Value {
        let mut gen_cfg = json!({
            "temperature": temp,
        });
        if let Some(mt) = req.options.max_tokens.or(self.default_max_tokens) {
            gen_cfg["maxOutputTokens"] = Value::from(mt);
        }
        if let Some(budget) = req.options.thinking_budget {
            gen_cfg["thinkingConfig"] = json!({
                "thinkingBudget": budget,
                "includeThoughts": true,
            });
        }
        if let Some(ref fmt) = req.options.response_format {
            match fmt {
                ResponseFormat::JsonObject => {
                    gen_cfg["responseMimeType"] = Value::String("application/json".into());
                }
                ResponseFormat::JsonSchema { schema, .. } => {
                    gen_cfg["responseMimeType"] = Value::String("application/json".into());
                    gen_cfg["responseSchema"] = schema.clone();
                }
                ResponseFormat::Text => {}
            }
        }

        let mut body = json!({
            "contents": Self::build_contents(req),
            "generationConfig": gen_cfg,
        });

        if let Some(sys) = req.combined_system() {
            body["systemInstruction"] = json!({
                "parts": [{"text": sys}],
            });
        }

        if !tools.is_empty() {
            let decls: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": sanitize_gemini_schema(&t.parameters),
                    })
                })
                .collect();
            body["tools"] = json!([{"functionDeclarations": decls}]);
        }

        body
    }

    fn parse_usage(data: &Value) -> Option<Usage> {
        let u = &data["usageMetadata"];
        if !u.is_object() {
            return None;
        }
        let prompt = u["promptTokenCount"].as_u64().unwrap_or(0) as u32;
        let completion = u["candidatesTokenCount"].as_u64().unwrap_or(0) as u32;
        let thoughts = u["thoughtsTokenCount"].as_u64().unwrap_or(0) as u32;
        let cached = u["cachedContentTokenCount"].as_u64().unwrap_or(0) as u32;
        let total = u["totalTokenCount"]
            .as_u64()
            .map(|t| t as u32)
            .unwrap_or(prompt + completion + thoughts);
        Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion + thoughts,
            total_tokens: total,
            cached_input_tokens: cached,
            cache_creation_input_tokens: 0,
            reasoning_tokens: thoughts,
        })
    }

    fn parse_candidate_parts(
        data: &Value,
        content: &mut String,
        reasoning: &mut String,
        thinking_blocks: &mut Vec<ThinkingBlock>,
        tool_calls: &mut Vec<ToolCall>,
    ) -> (Option<String>, Option<String>) {
        let mut text_delta = String::new();
        let mut rsn_delta = String::new();

        if let Some(parts) = data["candidates"][0]["content"]["parts"].as_array() {
            for part in parts {
                let sig = part["thoughtSignature"].as_str().map(str::to_string);
                if part["thought"].as_bool().unwrap_or(false) {
                    let t = part["text"].as_str().unwrap_or("");
                    if !t.is_empty() {
                        reasoning.push_str(t);
                        rsn_delta.push_str(t);
                    }
                    thinking_blocks.push(ThinkingBlock {
                        text: t.to_string(),
                        signature: sig,
                        redacted: false,
                    });
                } else if let Some(fc) = part.get("functionCall").filter(|v| v.is_object()) {
                    let name = fc["name"].as_str().unwrap_or("").to_string();
                    let args = if fc["args"].is_object() {
                        fc["args"].clone()
                    } else {
                        json!({})
                    };
                    if let Some(s) = sig {
                        thinking_blocks.push(ThinkingBlock {
                            text: String::new(),
                            signature: Some(s),
                            redacted: false,
                        });
                    }
                    if !name.is_empty() {
                        tool_calls.push(ToolCall {
                            id: format!("gemini_call_{}", tool_calls.len()),
                            name,
                            arguments: args,
                        });
                    }
                } else if let Some(t) = part["text"].as_str()
                    && !t.is_empty()
                {
                    content.push_str(t);
                    text_delta.push_str(t);
                }
            }
        }

        (
            if text_delta.is_empty() {
                None
            } else {
                Some(text_delta)
            },
            if rsn_delta.is_empty() {
                None
            } else {
                Some(rsn_delta)
            },
        )
    }

    async fn chat_inner(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Gemini API key not set"))?;
        let body = self.build_body(&req, tools, temp);
        let url = format!("{}/models/{}:generateContent", self.base_url, model);

        let resp = self
            .client
            .post(&url)
            .header("x-goog-api-key", key.expose_secret())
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
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut thinking_blocks = Vec::new();
        let mut tool_calls = Vec::new();
        Self::parse_candidate_parts(
            &data,
            &mut content,
            &mut reasoning,
            &mut thinking_blocks,
            &mut tool_calls,
        );

        Ok(ChatResponse {
            content,
            reasoning_content: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            thinking_blocks,
            tool_calls,
            usage: Self::parse_usage(&data),
        })
    }
}

/// Remove JSON Schema keywords that Gemini's OpenAPI-subset schema rejects
/// (e.g. `additionalProperties`, `$schema`).
fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "additionalProperties" | "$schema" | "default") {
                    continue;
                }
                out.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        "gemini"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 1_000_000,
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
        use futures_util::StreamExt;

        let key = self
            .key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Gemini API key not set"))?;
        let body = self.build_body(&req, tools, temp);
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, model
        );

        let resp = self
            .client
            .post(&url)
            .header("x-goog-api-key", key.expose_secret())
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
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut thinking_blocks = Vec::new();
            let mut tool_calls = Vec::new();
            let mut usage: Option<Usage> = None;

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
                    let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                        continue;
                    };
                    if let Ok(json) = serde_json::from_str::<Value>(data) {
                        if let Some(u) = Self::parse_usage(&json) {
                            usage = Some(u);
                        }
                        let (td, rd) = Self::parse_candidate_parts(
                            &json,
                            &mut content,
                            &mut reasoning,
                            &mut thinking_blocks,
                            &mut tool_calls,
                        );
                        if let Some(r) = rd {
                            yield Ok(StreamChunk::ReasoningDelta(r));
                        }
                        if let Some(t) = td {
                            yield Ok(StreamChunk::Delta(t));
                        }
                    }
                }
            }

            if let Some(line) = buf.flush_eof()
                && let Some(data) = line.trim().strip_prefix("data:").map(str::trim)
                && let Ok(json) = serde_json::from_str::<Value>(data)
            {
                if let Some(u) = Self::parse_usage(&json) {
                    usage = Some(u);
                }
                let (td, rd) = Self::parse_candidate_parts(
                    &json,
                    &mut content,
                    &mut reasoning,
                    &mut thinking_blocks,
                    &mut tool_calls,
                );
                if let Some(r) = rd {
                    yield Ok(StreamChunk::ReasoningDelta(r));
                }
                if let Some(t) = td {
                    yield Ok(StreamChunk::Delta(t));
                }
            }

            yield Ok(StreamChunk::Done(ChatResponse {
                content,
                reasoning_content: if reasoning.is_empty() { None } else { Some(reasoning) },
                thinking_blocks,
                tool_calls,
                usage,
            }));
        };

        Ok(Box::pin(s))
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
            .get(format!("{}/models", self.base_url))
            .header("x-goog-api-key", key.expose_secret())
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
        let models: Vec<String> = data["models"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        m["name"]
                            .as_str()
                            .map(|s| s.strip_prefix("models/").unwrap_or(s).to_string())
                    })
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

pub fn spec() -> ProviderSpec {
    ProviderSpec {
        name: "gemini",
        aliases: &[
            "gemini",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.0-flash",
            "gemini-3-pro",
            "gemini-3-flash",
        ],
        local: false,
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 1_000_000,
        },
        factory: Box::new(|key, url, opts| {
            // Preserve compatibility if a user explicitly configured Google's OpenAI-compat URL.
            if let Some(u) = url
                && u.contains("/openai")
            {
                let def = crate::openai_compat::COMPAT_DEFS
                    .iter()
                    .find(|d| d.name == "gemini-compat")
                    .expect("gemini-compat def");
                return Box::new(crate::openai_compat::OpenAiCompatProvider::with_options(
                    def, key, url, opts,
                ));
            }
            Box::new(GeminiProvider::with_options(key, url, opts))
        }),
    }
}
