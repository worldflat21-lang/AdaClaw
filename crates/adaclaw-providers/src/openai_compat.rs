//! Table-driven OpenAI-compatible provider.

use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ChatStream, Provider, ProviderCapabilities,
};
use adaclaw_core::tool::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use secrecy::{ExposeSecret, Secret};
use serde_json::Value;

use crate::capabilities::resolve_model_capabilities;
use crate::client::{build_http_client, parse_retry_after};
use crate::error::ProviderError;
use crate::registry::{ProviderOptions, ProviderSpec};

pub struct OpenAiCompatDef {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub default_base_url: &'static str,
    pub capabilities: ProviderCapabilities,
    /// Optional model-name substring that requires `temperature >= min_temperature`
    /// (e.g. Kimi K2.5 requires `temperature >= 1.0`, while older moonshot models do not).
    pub min_temperature: Option<(Option<&'static str>, f64)>,
    /// Whether this vendor accepts `"stream_options": {"include_usage": true}`.
    pub supports_stream_usage_option: bool,
}

pub static COMPAT_DEFS: &[OpenAiCompatDef] = &[
    OpenAiCompatDef {
        name: "deepseek",
        aliases: &["deepseek-chat", "deepseek-reasoner", "ds"],
        default_base_url: "https://api.deepseek.com/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "groq",
        aliases: &["groq"],
        default_base_url: "https://api.groq.com/openai/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: false,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "openrouter",
        aliases: &["openrouter"],
        default_base_url: "https://openrouter.ai/api/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: false,
            prompt_caching: true,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "gemini-compat",
        aliases: &["gemini-openai"],
        default_base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: true,
            context_window: 1_000_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "mistral",
        aliases: &["mistral", "mistral-large", "codestral", "pixtral"],
        default_base_url: "https://api.mistral.ai/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: false,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: false,
    },
    OpenAiCompatDef {
        name: "xai",
        aliases: &[
            "xai",
            "grok",
            "grok-2",
            "grok-2-vision",
            "grok-3",
            "grok-4",
            "grok-beta",
        ],
        default_base_url: "https://api.x.ai/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "qwen",
        aliases: &[
            "qwen",
            "dashscope",
            "qwen-max",
            "qwen-plus",
            "qwen-turbo",
            "qwen-long",
        ],
        default_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "glm",
        aliases: &[
            "glm", "zhipu", "zai", "glm-4", "glm-4.5", "glm-4.6", "glm-4.7", "glm-5",
        ],
        default_base_url: "https://api.z.ai/api/paas/v4",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            streaming: true,
            reasoning: true,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: false,
    },
    OpenAiCompatDef {
        name: "moonshot",
        aliases: &["moonshot", "kimi", "kimi-k2.5", "kimi-latest"],
        default_base_url: "https://api.moonshot.cn/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: true,
            prompt_caching: false,
            context_window: 128_000,
        },
        // Only Kimi K2.5 enforces temperature >= 1.0.
        min_temperature: Some((Some("k2.5"), 1.0)),
        supports_stream_usage_option: true,
    },
    OpenAiCompatDef {
        name: "minimax",
        aliases: &["minimax", "MiniMax-M2", "MiniMax-M2.1", "MiniMax-M2.5"],
        default_base_url: "https://api.minimax.io/v1",
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            streaming: true,
            reasoning: true,
            prompt_caching: false,
            context_window: 128_000,
        },
        min_temperature: None,
        supports_stream_usage_option: false,
    },
];

pub struct OpenAiCompatProvider {
    def: &'static OpenAiCompatDef,
    key: Option<Secret<String>>,
    base_url: String,
    client: Client,
    default_max_tokens: Option<u32>,
}

impl OpenAiCompatProvider {
    pub fn new(def: &'static OpenAiCompatDef, key: Option<&str>, url: Option<&str>) -> Self {
        Self::with_options(def, key, url, &ProviderOptions::default())
    }

    pub fn with_options(
        def: &'static OpenAiCompatDef,
        key: Option<&str>,
        url: Option<&str>,
        opts: &ProviderOptions,
    ) -> Self {
        Self {
            def,
            key: key.map(|s| Secret::new(s.to_string())),
            base_url: url
                .unwrap_or(def.default_base_url)
                .trim_end_matches('/')
                .to_string(),
            client: build_http_client(opts.timeout_secs),
            default_max_tokens: opts.max_tokens,
        }
    }

    fn effective_temperature(&self, model: &str, temp: f64) -> f64 {
        match self.def.min_temperature {
            Some((Some(needle), min)) if model.to_ascii_lowercase().contains(needle) => {
                temp.max(min)
            }
            Some((None, min)) => temp.max(min),
            _ => temp,
        }
    }

    fn build_body(
        &self,
        req: &ChatRequest<'_>,
        tools: &[ToolSpec],
        model: &str,
        temp: f64,
        stream: bool,
    ) -> Value {
        let messages = crate::openai_proto::build_messages(req);
        let effective_temp = self.effective_temperature(model, temp);

        let mut body = serde_json::json!({
            "model": model,
            "messages": messages,
            "temperature": effective_temp,
        });
        if let Some(mt) = req.options.max_tokens.or(self.default_max_tokens) {
            body["max_tokens"] = Value::from(mt);
        }
        if let Some(ref fmt) = req.options.response_format {
            body["response_format"] = crate::openai_proto::build_response_format(fmt);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(crate::openai_proto::build_tools(tools));
        }
        if stream {
            body["stream"] = Value::Bool(true);
            if self.def.supports_stream_usage_option {
                body["stream_options"] = serde_json::json!({"include_usage": true});
            }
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
        let body = self.build_body(&req, tools, model, temp, false);

        let mut builder = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .json(&body);

        if let Some(key) = &self.key {
            builder = builder.header("Authorization", format!("Bearer {}", key.expose_secret()));
        }

        let resp = builder.send().await?;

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
        let message = &data["choices"][0]["message"];
        let raw_content = message["content"].as_str().unwrap_or("").to_string();

        let explicit_reasoning = message["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (content, reasoning_content) = if explicit_reasoning.is_some() {
            (raw_content, explicit_reasoning)
        } else {
            let (vis, think) = Self::strip_think_tags(&raw_content);
            if think.is_some() {
                (vis, think)
            } else {
                (raw_content, None)
            }
        };

        Ok(ChatResponse {
            content,
            reasoning_content,
            thinking_blocks: Vec::new(),
            tool_calls: crate::openai_proto::parse_tool_calls(message),
            usage: crate::openai_proto::parse_usage(&data),
        })
    }

    fn strip_think_tags(content: &str) -> (String, Option<String>) {
        let mut visible = String::new();
        let mut thinking = String::new();
        let mut remaining = content;

        loop {
            match remaining.find("<think>") {
                Some(start) => {
                    visible.push_str(&remaining[..start]);
                    let after_open = &remaining[start + "<think>".len()..];
                    match after_open.find("</think>") {
                        Some(end) => {
                            thinking.push_str(&after_open[..end]);
                            remaining = &after_open[end + "</think>".len()..];
                        }
                        None => {
                            thinking.push_str(after_open);
                            break;
                        }
                    }
                }
                None => {
                    visible.push_str(remaining);
                    break;
                }
            }
        }

        let thinking_opt = if thinking.is_empty() {
            None
        } else {
            Some(thinking.trim_start().to_string())
        };
        (visible.trim_start().to_string(), thinking_opt)
    }
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    fn name(&self) -> &str {
        self.def.name
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.def.capabilities.clone()
    }

    fn model_capabilities(&self, model: &str) -> ProviderCapabilities {
        resolve_model_capabilities(self.name(), model, &self.def.capabilities)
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
        let body = self.build_body(&req, tools, model, temp, true);
        let bearer = self.key.as_ref().map(|k| k.expose_secret().to_string());
        crate::openai_proto::stream_chat(
            &self.client,
            format!("{}/chat/completions", self.base_url),
            bearer,
            body,
        )
        .await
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
        let mut builder = self.client.get(format!("{}/models", self.base_url));
        if let Some(key) = &self.key {
            builder = builder.header("Authorization", format!("Bearer {}", key.expose_secret()));
        }
        let resp = match builder.send().await {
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

pub fn spec_for(name: &'static str) -> ProviderSpec {
    let def = COMPAT_DEFS
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("openai_compat: no def for '{name}'"));

    ProviderSpec {
        name: def.name,
        aliases: def.aliases,
        local: false,
        capabilities: def.capabilities.clone(),
        factory: Box::new(move |key, url, opts| {
            Box::new(OpenAiCompatProvider::with_options(def, key, url, opts))
                as Box<dyn adaclaw_core::provider::Provider>
        }),
    }
}
