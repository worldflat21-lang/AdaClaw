use crate::capabilities::resolve_model_capabilities;
use crate::client::build_http_client;
use crate::error::ProviderError;
use crate::registry::{ProviderOptions, ProviderSpec};
use crate::sse::SseLineBuffer;
use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities,
    StreamChunk, ToolCall, Usage,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};

const DEFAULT_BASE_URL: &str = "http://localhost:11434";

pub struct OllamaProvider {
    base_url: String,
    client: Client,
    default_max_tokens: Option<u32>,
}

impl OllamaProvider {
    pub fn new(_key: Option<&str>, url: Option<&str>) -> Self {
        Self::with_options(None, url, &ProviderOptions::default())
    }

    pub fn with_options(_key: Option<&str>, url: Option<&str>, opts: &ProviderOptions) -> Self {
        Self {
            base_url: url
                .unwrap_or(DEFAULT_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            client: build_http_client(opts.timeout_secs),
            default_max_tokens: opts.max_tokens,
        }
    }

    fn build_messages(req: &ChatRequest<'_>) -> Vec<Value> {
        let mut msgs = Vec::new();
        if let Some(sys) = req.combined_system() {
            msgs.push(json!({"role": "system", "content": sys}));
        }
        for m in req.messages {
            if let Some(_tcid) = &m.tool_call_id {
                msgs.push(json!({
                    "role": "tool",
                    "content": m.content,
                }));
            } else if !m.tool_calls.is_empty() {
                let calls: Vec<Value> = m
                    .tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "function": {
                                "name": c.name,
                                "arguments": c.arguments,
                            }
                        })
                    })
                    .collect();
                msgs.push(json!({
                    "role": "assistant",
                    "content": m.content,
                    "tool_calls": calls,
                }));
            } else if !m.images.is_empty() {
                let imgs: Vec<Value> = m
                    .images
                    .iter()
                    .map(|img| Value::String(img.data_base64.clone()))
                    .collect();
                msgs.push(json!({
                    "role": m.role,
                    "content": m.content,
                    "images": imgs,
                }));
            } else {
                msgs.push(json!({"role": m.role, "content": m.content}));
            }
        }
        msgs
    }

    fn build_body(
        &self,
        req: &ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
        stream: bool,
    ) -> Value {
        let mut options = json!({ "temperature": temp });
        if let Some(mt) = req.options.max_tokens.or(self.default_max_tokens) {
            options["num_predict"] = Value::from(mt);
        }
        let mut body = json!({
            "model": model,
            "messages": Self::build_messages(req),
            "stream": stream,
            "options": options,
        });
        if !tools.is_empty() {
            body["tools"] = Value::Array(crate::openai_proto::build_tools(tools));
        }
        body
    }

    fn parse_tool_calls(message: &Value) -> Vec<ToolCall> {
        message["tool_calls"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, tc)| {
                        let f = &tc["function"];
                        let name = f["name"].as_str()?.to_string();
                        let args = match &f["arguments"] {
                            Value::Object(_) => f["arguments"].clone(),
                            Value::String(s) => {
                                serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                            }
                            _ => json!({}),
                        };
                        Some(ToolCall {
                            id: tc["id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("ollama_call_{}", i)),
                            name,
                            arguments: args,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parse_usage(data: &Value) -> Option<Usage> {
        let prompt = data["prompt_eval_count"].as_u64()? as u32;
        let completion = data["eval_count"].as_u64().unwrap_or(0) as u32;
        Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            ..Default::default()
        })
    }

    async fn chat_inner(
        &self,
        req: ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
    ) -> Result<ChatResponse> {
        let body = self.build_body(&req, tools, model, temp, false);

        let resp = self
            .client
            .post(format!("{}/api/chat", self.base_url))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(ProviderError::from_status(
                status, &text, None,
            )));
        }

        let data: Value = resp.json().await?;
        let msg = &data["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let reasoning_content = msg["thinking"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        Ok(ChatResponse {
            content,
            reasoning_content,
            thinking_blocks: Vec::new(),
            tool_calls: Self::parse_tool_calls(msg),
            usage: Self::parse_usage(&data),
        })
    }
}

#[async_trait]
impl Provider for OllamaProvider {
    fn name(&self) -> &str {
        "ollama"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: false,
            prompt_caching: false,
            context_window: 32_768,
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

        let body = self.build_body(&req, tools, model, temp, true);
        let resp = self
            .client
            .post(format!("{}/api/chat", self.base_url))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(ProviderError::from_status(
                status, &text, None,
            )));
        }

        // Ollama streams newline-delimited JSON objects (`done: true` on the final frame).
        let s = async_stream::stream! {
            let byte_stream = resp.bytes_stream();
            futures_util::pin_mut!(byte_stream);
            let mut buf = SseLineBuffer::new();
            let mut content = String::new();
            let mut reasoning = String::new();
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
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
                        if let Some(err) = json["error"].as_str() {
                            yield Err(anyhow::anyhow!("Ollama stream error: {}", err));
                            return;
                        }
                        let msg = &json["message"];
                        if let Some(t) = msg["thinking"].as_str()
                            && !t.is_empty()
                        {
                            reasoning.push_str(t);
                            yield Ok(StreamChunk::ReasoningDelta(t.to_string()));
                        }
                        if let Some(c) = msg["content"].as_str()
                            && !c.is_empty()
                        {
                            content.push_str(c);
                            yield Ok(StreamChunk::Delta(c.to_string()));
                        }
                        let tcs = Self::parse_tool_calls(msg);
                        if !tcs.is_empty() {
                            tool_calls.extend(tcs);
                        }
                        if json["done"].as_bool().unwrap_or(false) {
                            usage = Self::parse_usage(&json);
                        }
                    }
                }
            }

            yield Ok(StreamChunk::Done(ChatResponse {
                content,
                reasoning_content: if reasoning.is_empty() { None } else { Some(reasoning) },
                thinking_blocks: Vec::new(),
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

    async fn warmup(&self) -> Result<()> {
        let resp = self
            .client
            .get(format!("{}/api/tags", self.base_url))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => Err(anyhow::anyhow!("Ollama warmup failed: HTTP {}", r.status())),
            Err(e) => Err(anyhow::anyhow!(
                "Ollama not reachable at {}: {}",
                self.base_url,
                e
            )),
        }
    }

    async fn list_models(&self) -> Result<Option<Vec<String>>> {
        let resp = match self
            .client
            .get(format!("{}/api/tags", self.base_url))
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
                    .filter_map(|m| m["name"].as_str().map(str::to_string))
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
        name: "ollama",
        aliases: &["ollama", "llama3", "llama3.2", "deepseek-r1"],
        local: true,
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: false,
            prompt_caching: false,
            context_window: 32_768,
        },
        factory: Box::new(|key, url, opts| Box::new(OllamaProvider::with_options(key, url, opts))),
    }
}
